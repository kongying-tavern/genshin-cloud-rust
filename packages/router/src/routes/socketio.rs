//! Socket.IO 兼容推送通道（`socketioxide`），挂在 Java 的 Socket.IO 上下文路径
//! `/ws`（`WS_SOCKETIO_PATH` 可覆盖）。
//!
//! Java 上游与最新前端（`map_register_v3`，`socket.io-client` 4.x）的推送
//! 协议都是 **Socket.IO**，Java 的服务端上下文路径是 `/ws`
//! （`application-base.yml` → `socketio.context: /ws`，网关路由
//! `Path=/ws,/ws/**`），前端以 `io(VITE_WS_BASE, { path, query: { userId } })`
//! 连接且 `VITE_WS_BASE` 以 `/ws` 结尾——请求形如
//! `/ws/?EIO=4&transport=websocket&userId=…`。本模块在同一上下文路径提供同一
//! 协议，前端照常连接；收到的事件仍是 `{event, message, data, time}` 信封
//! （事件名统一为 `message`，载荷为信封的 JSON **字符串**——前端
//! `socket.on("message", s => JSON.parse(s))`）。
//!
//! 与裸 WS（`GET /ws/{userId}`，保留作过渡）**共用 `/ws` 上下文**：socketioxide
//! 自身只按路径前缀分流（`starts_with(req_path)`），直接挂在 `/ws` 会把裸端点
//! 一并吞掉。因此由 [`SocketIoContextLayer`] 先按请求判定去向（纯函数
//! [`target`]）：
//! - 上下文本体（`/ws`、`/ws/`）恒归 Socket.IO——这是 engine.io 端点，但**仅放行
//!   WebSocket 升级请求**（`Connection: upgrade` + `Upgrade: websocket`）；其余
//!   任何非升级 HTTP 请求（包括裸探测 `GET /ws/`、轮询握手
//!   `GET /ws/?EIO=4&transport=polling` 等）均不进入 socketioxide，直接由本层
//!   返回 Java 网关（Spring Cloud Gateway `lb:ws://` 路由）的 400 JSON 错误体
//!   与 Spring Security 默认头。前端固定使用 `transports: ['websocket']`，因此
//!   不提供轮询传输，与 Java 公网入口完全一致；
//! - 更深的路径仅当携带 engine.io 协议参数（`EIO` + `transport`，例如
//!   `/ws/<sid>/?EIO=4&transport=polling&sid=…` 或升级请求）才归 Socket.IO，
//!   其中非升级请求同样返回网关 400、升级请求放行给 socketioxide；不带协议
//!   参数的路径交给路由——裸端点 `/ws/{userId}` 因此原样可达；
//! - 上下文之外的路径一律交给路由（按路径段判定，`/wsfoo` 不属于 `/ws`）。
//!
//! 与裸 WS 的复用关系：
//! - 鉴权复用 `crate::routes::ws::ws_handshake_key`（token 双通道 /
//!   `WS_AUTH_REQUIRED` 逃生阀 / 主体一致性 / userId 形态校验，规则相同）。
//!   路径对齐不放宽鉴权：Java 网关匿名可连是有意偏离，这里默认要求
//!   token，失败一律断开；
//! - **升级前鉴权**（round-8 P1-01）：两个通道的差别只在鉴权发生的时机——
//!   裸端点在 axum handler 里先跑 `ws_handshake_key` 再 `on_upgrade`，
//!   失败返回裸状态码、从不升级；本通道若把鉴权留在命名空间回调里
//!   （`handle_connect`），升级（101）在鉴权之前就已发生，未认证连接会
//!   真实占住一个文件描述符——容器默认 soft limit 1024，约 1400 个这样的
//!   连接就能让进程无法 accept 任何新连接（实测 /health 连续 10s 无响应）。
//!   因此由本层在分流到 socketioxide **之前**执行 [`gate_upgrade`]：
//!   先按 IP 限升级速率（[`upgrade_rate_limit`]，默认 120 次/分钟，复用
//!   `enforce_ip_rate_limit` 的 Redis 计数 + 进程内兜底），再跑同一份
//!   `ws_handshake_key`；失败返回与裸端点相同的裸状态码（401/403/429），
//!   不升级、不占 fd。命名空间回调里的鉴权保留作纵深防御（`handle_connect`
//!   的入参是同一请求，结果必然一致）；
//! - 事件投递复用 `functions::ws::ws_register` 注册表——广播、定向、上限
//!   与背压对两种通道**同一份实现**（单用户 8 连接 / 全局 2048 / 128 容量）；
//! - 心跳：socket.io 协议自带 engine.io 心跳（socketioxide 处理），应用层
//!   另实现 Java 的 `rttcheck` 回环（带时间戳回显），**在鉴权通过后才注册**
//!   （round-8 P2-02）；
//! - 优雅停机：复用 `functions::ws::shutdown_subscribe`，收到停机即断开。
//!
//! 分层位置：本层由组合根（main）包在 `router()` 外侧，engine.io 101 升级应答
//! 不经过路由内的超时 / CORS / 安全头 / 访问日志层；本层拦截的非升级 400 与
//! 未通过升级门的裸状态码应答，前者显式携带 Spring Security 安全头与禁缓存
//! 三件套（由 `crate::framework::gateway_error_response` 构造），后者与裸端点
//! 的鉴权拒绝同形（仅状态行、无 body）。

use std::{
    collections::HashMap,
    convert::Infallible,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll, ready},
};

use anyhow::Result;
use axum::{
    body::Body,
    extract::{ConnectInfo, FromRequestParts, Request},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use socketioxide::{SocketIo, layer::SocketIoLayer, service::SocketIoService};
use tower::{Layer, Service};

use crate::middlewares::ExtractIP;
use crate::routes::{SharedDb, ws::ws_handshake_key};
use _database::DatabaseConnectionMap;
use _functions::functions::{system::rate_limit::enforce_ip_rate_limit, ws};

/// 默认上下文路径 = Java 的 `socketio.context`，也是管理端 `VITE_WS_BASE`
/// 的结尾段。
const DEFAULT_PATH: &str = "/ws";

/// 升级请求的默认每 IP 速率上限（次/分钟）。engine.io 升级在服务端是一条
/// 常驻连接 + 一个文件描述符，必须像其它公开端点一样限速；默认值远高于
/// 正常客户端的重连频率（页面刷新 / 网络抖动），又足以把滥用速率压到
/// 无法积累出资源耗尽。
const DEFAULT_UPGRADE_RATE_LIMIT_PER_MINUTE: u32 = 120;

/// 读取 `WS_UPGRADE_RATE_LIMIT_PER_MINUTE`（非法值回退默认并告警）。
/// 独立成纯函数便于单测。
fn upgrade_rate_limit(raw: Option<&str>) -> u32 {
    const FALLBACK: u32 = DEFAULT_UPGRADE_RATE_LIMIT_PER_MINUTE;
    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return FALLBACK;
    };
    match raw.parse::<u32>() {
        Ok(0) | Err(_) => {
            log::warn!(
                "WS_UPGRADE_RATE_LIMIT_PER_MINUTE={raw:?} is not a positive integer, \
                 falling back to {FALLBACK}"
            );
            FALLBACK
        },
        Ok(limit) => limit,
    }
}

/// 把 `/ws` 上下文层包在 `router` 外侧（Socket.IO 通道 + 与裸端点的分流）。
///
/// 上下文路径读 `WS_SOCKETIO_PATH`（默认 [`DEFAULT_PATH`]），解析规则见
/// [`resolve_path`]。
pub(crate) fn mount(router: axum::Router, db: SharedDb) -> Result<axum::Router> {
    let path = resolve_path(std::env::var("WS_SOCKETIO_PATH").ok().as_deref())?;
    // 生效路径进启动日志：前端连不上多半是上下文路径错配，缺这一行就看不出
    // 实际挂在哪。
    log::info!("Socket.IO context path: {path}");
    let (layer, io) = SocketIo::builder().req_path(path.clone()).build_layer();
    register_namespace(io, db.clone());
    Ok(router.layer(SocketIoContextLayer {
        socketio: layer,
        path: Arc::from(path),
        db,
    }))
}

/// 解析 Socket.IO 上下文路径：`WS_SOCKETIO_PATH` 未设置或为空白 → 默认
/// `/ws`；否则规整为「以 `/` 开头、不以 `/` 结尾」——engine.io-client 总是
/// 请求 `path + "/"`，规整后 socketioxide 的 `req_path` 与分流判定用的是
/// 同一个规范形。至少要有一个路径段（`/` 会让所有请求落进上下文），且不
/// 能含 `?` / `#` / 空白（请求路径里不会出现，写进去只会让通道静默失联）：
/// 两者都在启动时报错。
pub(crate) fn resolve_path(raw: Option<&str>) -> Result<String> {
    let raw = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or(DEFAULT_PATH);
    let mut path = String::with_capacity(raw.len() + 1);
    if !raw.starts_with('/') {
        path.push('/');
    }
    path.push_str(raw);
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    if path.len() < 2 {
        anyhow::bail!(
            "WS_SOCKETIO_PATH must be an absolute path with at least one segment, e.g. /ws (got {raw:?})"
        );
    }
    if path
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#'))
    {
        anyhow::bail!(
            "WS_SOCKETIO_PATH must be a plain path without '?', '#' or whitespace, e.g. /ws (got {raw:?})"
        );
    }
    Ok(path)
}

/// `/ws` 上下文下请求的去向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    /// 交给 Socket.IO 上下文（仅 WebSocket 升级放行给 socketioxide，其余一律
    /// 由本层直接返回 Java 网关 400）。
    SocketIo,
    /// 交给路由（裸端点 `/ws/{userId}` 及一切无关路径）。
    Router,
}

/// 分流判定（纯函数，规则见模块文档）。`ctx` 为已解析的上下文路径。
pub(crate) fn target(path: &str, query: Option<&str>, ctx: &str) -> Target {
    // 不在上下文之下：按路径段判定，`/wsfoo` 不属于 `/ws`。
    let Some(rest) = path.strip_prefix(ctx) else {
        return Target::Router;
    };
    // 上下文本体（`/ws`）与其 engine.io 端点（`/ws/`）。
    if rest.is_empty() || rest == "/" {
        return Target::SocketIo;
    }
    if !rest.starts_with('/') {
        return Target::Router;
    }
    // 更深的路径：带 engine.io 协议参数才是 Socket.IO 流量，否则是裸端点。
    match query {
        Some(q) if has_param(q, "EIO") && has_param(q, "transport") => Target::SocketIo,
        _ => Target::Router,
    }
}

/// 查询串是否含名为 `name` 的参数（与 engine.io 自身解析同一口径：按键名
/// 前缀匹配，不做百分号解码——`EIO` / `transport` 键名无需转义）。
fn has_param(query: &str, name: &str) -> bool {
    query.split('&').any(|pair| {
        pair.strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('='))
    })
}

/// 判定请求是否为 WebSocket 升级请求：`Connection` 含 `upgrade` token
/// （逗号分隔、大小写不敏感、兼容多行头）且 `Upgrade` 含 `websocket` token。
pub(crate) fn is_websocket_upgrade(headers: &HeaderMap) -> bool {
    let has_upgrade_conn = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));
    let has_ws_upgrade = headers
        .get_all(header::UPGRADE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case("websocket"));
    has_upgrade_conn && has_ws_upgrade
}

/// `/ws` 上下文仲裁层：包在 [`SocketIoLayer`] 外侧，按 [`target`] 把
/// engine.io 请求交给 Socket.IO，其余请求交给路由；升级请求先过
/// [`gate_upgrade`]（round-8 P1-01，理由见模块文档）。
#[derive(Clone)]
struct SocketIoContextLayer {
    socketio: SocketIoLayer,
    /// 已解析的上下文路径（与 socketioxide 的 `req_path` 同值）。
    path: Arc<str>,
    /// 升级门需要的连接句柄（鉴权 + 限流都查 Redis）。
    db: SharedDb,
}

impl<S> Layer<S> for SocketIoContextLayer
where
    S: Service<Request<Body>, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Service = SocketIoContextService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        SocketIoContextService {
            path: self.path.clone(),
            db: self.db.clone(),
            router: inner.clone(),
            // socketioxide 要求一个内层服务，但分流只把上下文之下的请求交给
            // 它（自身前缀判定恒成立），这个内层永远不会被调用。
            socketio: self.socketio.layer(inner),
        }
    }
}

/// [`SocketIoContextLayer`] 产生的服务：持有一份路由供直通，一份 Socket.IO
/// 服务供 engine.io 请求。
#[derive(Clone)]
struct SocketIoContextService<S: Clone> {
    path: Arc<str>,
    db: SharedDb,
    router: S,
    socketio: SocketIoService<S>,
}

/// 分流后的响应 future。两个分支的 future 类型不同（engine.io 的响应体是
/// 它自己的包装类型），统一装箱——每个请求多一次小分配，换取零 unsafe /
/// 零手写 pin 投影。
type BoxResponse = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

impl<S> Service<Request<Body>> for SocketIoContextService<S>
where
    S: Service<Request<Body>, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = BoxResponse;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.router.poll_ready(cx))?;
        self.socketio.poll_ready(cx)
    }

    fn call(&mut self, req: Request<Body>) -> Self::Future {
        if target(req.uri().path(), req.uri().query(), &self.path) == Target::SocketIo {
            if !is_websocket_upgrade(req.headers()) {
                let path = req.uri().path().to_owned();
                return Box::pin(async move {
                    Ok(crate::framework::gateway_error_response(
                        StatusCode::BAD_REQUEST,
                        &path,
                    ))
                });
            }
            // 升级门先于 socketioxide：鉴权与限流任何一项失败都不产生 101，
            // 请求以裸状态码结束（round-8 P1-01，理由见模块文档）。
            let db = self.db.clone();
            let mut socketio = self.socketio.clone();
            return Box::pin(async move {
                let req = match gate_upgrade(db.as_ref(), req).await {
                    Ok(req) => req,
                    Err(status) => return Ok(bare_status(status)),
                };
                // 状态、头与 extensions 原样透传：101 升级响应只需 body 归一为
                // axum 的 Body（升级由 hyper 依据 101 + Upgrade 头完成）。
                let fut = socketio.call(req);
                Ok(fut.await?.map(Body::new))
            });
        }
        Box::pin(self.router.call(req))
    }
}

/// 与裸端点相同的拒绝形态：仅状态行、无 body（裸 WS 的
/// `Result<Response, StatusCode>` 由 axum 渲染成同样的应答）。
fn bare_status(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
}

/// 升级前置门：先按 IP 限升级速率，再跑与裸端点 / 命名空间回调同一份
/// `ws_handshake_key` 鉴权。任何一项失败都返回拒绝状态码（调用方以裸状态
/// 码应答，不升级）；通过则把请求原样交还（提取器只读，parts 装回后与进入
/// 时等价）。
async fn gate_upgrade(
    db: &DatabaseConnectionMap,
    req: Request<Body>,
) -> Result<Request<Body>, StatusCode> {
    // 速率上限读环境变量（默认 120 次/分钟/IP）；限流器自带 Redis 计数与
    // 进程内兜底，Redis 抖动不会让全站 WS 拒绝服务。
    let limit = upgrade_rate_limit(
        std::env::var("WS_UPGRADE_RATE_LIMIT_PER_MINUTE")
            .ok()
            .as_deref(),
    );
    let (mut parts, body) = req.into_parts();
    // 客户端地址与路由侧同口径：代理头受 `TRUST_PROXY_HEADERS` 管控（复用
    // `ExtractIP`，它只读 headers、不看 state），无代理头时回退 socket 对端。
    let native_ip = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0);
    let ExtractIP(proxy_ip) = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .unwrap_or(ExtractIP(None));
    if let Some(ip) = proxy_ip.or(native_ip)
        && enforce_ip_rate_limit(db, "ws_upgrade", ip, limit, 60)
            .await
            .is_err()
    {
        tracing::warn!("socket.io upgrade rate-limited (ip={})", ip.ip());
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    let (user_id, token) = handshake_query(&parts.uri);
    if let Err(status) = ws_handshake_key(db, &parts.headers, token, &user_id).await {
        tracing::warn!(
            "socket.io upgrade rejected pre-handshake (user_id={user_id:?}, status={status})"
        );
        return Err(status);
    }
    Ok(Request::from_parts(parts, body))
}

/// 在 `SocketIo` 实例上注册 `/` 命名空间的连接处理器。
fn register_namespace(io: SocketIo, db: SharedDb) {
    io.ns("/", move |s: socketioxide::extract::SocketRef| {
        let db = db.clone();
        async move { handle_connect(s, db).await }
    });
}

/// 连接握手：鉴权（复用裸 WS 的 `ws_handshake_key`，规则完全一致）→
/// 注册表注册 → 事件转发任务 + `rttcheck` 回环。失败一律断开。
async fn handle_connect(s: socketioxide::extract::SocketRef, db: SharedDb) {
    let (user_id, token, headers) = {
        let parts = s.req_parts();
        let (user_id, token) = handshake_query(&parts.uri);
        (user_id, token, parts.headers.clone())
    };

    // 鉴权规则与裸 WS 完全一致：成功得注册键（= 认证主体），失败即断开。
    // 升级门（`gate_upgrade`）已在 101 之前用同一入参鉴过一次；这里是纵深
    // 防御，同时也保证 `rttcheck` 只在鉴权通过后才可调用（round-8 P2-02）。
    if let Err(status) = ws_handshake_key(db.as_ref(), &headers, token, &user_id).await {
        tracing::warn!("socket.io handshake rejected (user_id={user_id:?}, status={status})");
        let _ = s.disconnect();
        return;
    }

    // rttcheck 回环（Java SocketIOConfiguration 同名事件）：立即回显时间戳，
    // 前端据此计算 RTT。Java 侧带 debounce；回显本身开销极小，这里直接回。
    // 注册放在鉴权之后：未认证连接在断开前不得消耗任何事件处理。
    s.on(
        "rttcheck",
        |s: socketioxide::extract::SocketRef,
         socketioxide::extract::Data::<serde_json::Value>(data)| async move {
            let id = data.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let now = chrono::Utc::now().timestamp_millis();
            let _ = s.emit(
                "rttcheck",
                &serde_json::json!({
                    "id": id,
                    "receiveTimestamp": now - 1,
                    "sendTimestamp": now,
                }),
            );
        },
    );

    // 注册进共享注册表：广播 / 定向 / 上限 / 背压与裸 WS 同一份实现。
    let Ok((mut rx, guard)) = ws::ws_register(user_id) else {
        let _ = s.disconnect();
        return;
    };
    // 事件转发：注册表通道里的每条信封（已序列化的 JSON 文本）以事件名
    // `message`、**字符串载荷**推给客户端（前端 JSON.parse 还原信封）。
    tokio::spawn(async move {
        let _guard = guard;
        let mut shutdown = ws::shutdown_subscribe();
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_ok() && *shutdown.borrow() {
                        let _ = s.disconnect();
                        break;
                    }
                },
                msg = rx.recv() => match msg {
                    // 客户端已断开时 emit 返回 Err → 退出并释放注册表。
                    Some(payload) => {
                        if s.emit("message", &payload).is_err() {
                            break;
                        }
                    },
                    None => {
                        let _ = s.disconnect();
                        break;
                    },
                },
            }
        }
    });
}

/// 握手身份输入：engine.io 握手 URL 上的 `userId` 与可选 `token`，即
/// `(user_id, token)`。socket.io-client 把自定义 query 放在握手 URL 上
/// （`?userId=..&token=..`），因此 query 与 `Authorization` 头两条 token
/// 通道都与裸 WS 一致可用。
fn handshake_query(uri: &axum::http::Uri) -> (String, Option<String>) {
    let params = parse_query(uri.query().unwrap_or(""));
    (
        params.get("userId").cloned().unwrap_or_default(),
        params.get("token").cloned(),
    )
}

/// 极简 query 解析（`k=v&k=v`，值做百分号解码）。JWT 是 base64url + 点、
/// userId 是字母数字——都不含需转义字符，与 axum `Query` 的解码语义一致。
fn parse_query(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        let mut it = pair.splitn(2, '=');
        let k = urlencoding::decode(it.next().unwrap_or(""))
            .unwrap_or_default()
            .into_owned();
        let v = urlencoding::decode(it.next().unwrap_or(""))
            .unwrap_or_default()
            .into_owned();
        if !k.is_empty() {
            map.insert(k, v);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把 URI 拆成分流判定用的 `(path, query)`。
    fn split(uri: &str) -> (&str, Option<&str>) {
        match uri.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (uri, None),
        }
    }

    /// 默认上下文 = Java 的 `/ws`；未设置与空白等价。
    #[test]
    fn default_path_is_the_java_context() {
        assert_eq!(resolve_path(None).unwrap(), "/ws");
        assert_eq!(resolve_path(Some("")).unwrap(), "/ws");
        assert_eq!(resolve_path(Some("   ")).unwrap(), "/ws");
    }

    /// 覆盖值被规整：恢复旧默认 `/socket.io` 原样可用，前后斜杠不影响语义。
    #[test]
    fn override_is_normalized() {
        assert_eq!(resolve_path(Some("/socket.io")).unwrap(), "/socket.io");
        assert_eq!(resolve_path(Some("/ws/")).unwrap(), "/ws");
        assert_eq!(resolve_path(Some("ws")).unwrap(), "/ws");
        assert_eq!(resolve_path(Some(" /push/// ")).unwrap(), "/push");
    }

    /// 只有根（`/`）没有路径段：会让所有请求落进上下文，启动即拒绝。
    #[test]
    fn root_only_override_is_rejected() {
        assert!(resolve_path(Some("/")).is_err());
        assert!(resolve_path(Some("//")).is_err());
    }

    /// 请求路径里不会出现的字符（`?` / `#` / 内部空白）：写进去只会让通道
    /// 静默失联，同样启动即拒绝。
    #[test]
    fn non_path_override_is_rejected() {
        for raw in ["/ws?x", "/ws#x", "/w s"] {
            assert!(resolve_path(Some(raw)).is_err(), "{raw}");
        }
    }

    /// engine.io 握手（websocket / 轮询）与前端形态的握手 URL 都归 Socket.IO。
    #[test]
    fn engine_io_handshake_goes_to_socketio() {
        for uri in [
            "/ws/?EIO=4&transport=websocket",
            "/ws/?EIO=4&transport=polling",
            "/ws/?EIO=4&transport=websocket&userId=42",
            "/ws?EIO=4&transport=websocket",
        ] {
            let (path, query) = split(uri);
            assert_eq!(target(path, query, "/ws"), Target::SocketIo, "{uri}");
        }
    }

    /// 轮询会话与升级请求（`/ws/<sid>/` + `sid`）带全 engine.io 参数，归 Socket.IO。
    #[test]
    fn polling_session_requests_go_to_socketio() {
        for uri in [
            "/ws/yBOrN_k5AAAAPollar/?EIO=4&transport=polling&sid=yBOrN_k5AAAAPollar&t=NP.4wx",
            "/ws/yBOrN_k5AAAAPollar/?EIO=4&transport=websocket&sid=yBOrN_k5AAAAPollar",
        ] {
            let (path, query) = split(uri);
            assert_eq!(target(path, query, "/ws"), Target::SocketIo, "{uri}");
        }
    }

    /// 裸端点 `GET /ws/{userId}`（含浏览器通道 `?token=`）不被 Socket.IO 吞掉。
    #[test]
    fn raw_endpoint_stays_on_router() {
        for uri in ["/ws/42", "/ws/42?token=abc", "/ws/alice-01_x"] {
            let (path, query) = split(uri);
            assert_eq!(target(path, query, "/ws"), Target::Router, "{uri}");
        }
    }

    /// 上下文本体的裸探测（无 engine.io 参数）归 Socket.IO：由 engine.io 以
    /// 400 + JSON 应答，对齐 Java 的 `ws.endpoint.probe`。
    #[test]
    fn bare_probe_goes_to_socketio() {
        for uri in ["/ws/", "/ws"] {
            let (path, query) = split(uri);
            assert_eq!(target(path, query, "/ws"), Target::SocketIo, "{uri}");
        }
    }

    /// 上下文之外一律交给路由；按路径段判定，`/wsfoo` 不属于 `/ws`。
    #[test]
    fn unrelated_paths_stay_on_router() {
        for uri in [
            "/api/area/add",
            "/health",
            "/wsfoo",
            "/socket.io/?EIO=4&transport=websocket",
        ] {
            let (path, query) = split(uri);
            assert_eq!(target(path, query, "/ws"), Target::Router, "{uri}");
        }
    }

    /// 覆盖上下文后分流随之移动：旧默认 `/socket.io` 下 `/ws/42` 只是普通路径。
    #[test]
    fn override_moves_the_context() {
        assert_eq!(
            target(
                "/socket.io/",
                Some("EIO=4&transport=websocket&userId=42"),
                "/socket.io"
            ),
            Target::SocketIo
        );
        assert_eq!(target("/socket.io/", None, "/socket.io"), Target::SocketIo);
        assert_eq!(target("/ws/42", None, "/socket.io"), Target::Router);
        assert_eq!(
            target("/ws/", Some("EIO=4&transport=websocket"), "/socket.io"),
            Target::Router
        );
    }

    /// 前端形态的握手（`io(origin, { path: '/ws', query: { userId } })`）：
    /// `userId` 取自握手 URL；token 缺省为 None，带 `?token=` 时取出。
    #[test]
    fn frontend_shaped_handshake_yields_user_id_and_optional_token() {
        let uri = "/ws/?EIO=4&transport=websocket&userId=42"
            .parse::<axum::http::Uri>()
            .unwrap();
        assert_eq!(handshake_query(&uri), ("42".into(), None));

        let uri = "/ws/?EIO=4&transport=websocket&userId=42&token=t.k"
            .parse::<axum::http::Uri>()
            .unwrap();
        assert_eq!(handshake_query(&uri), ("42".into(), Some("t.k".into())));

        // 缺 userId → 空串（握手鉴权按形态校验拒绝，对齐 Java 的缺参断开）。
        let uri = "/ws/?EIO=4&transport=websocket"
            .parse::<axum::http::Uri>()
            .unwrap();
        assert_eq!(handshake_query(&uri), (String::new(), None));
    }

    /// WebSocket 升级判定：多 token `Connection`、大小写不敏感、多行头均应命中；
    /// 普通请求、仅 `keep-alive`、缺少任一头均拒绝。
    #[test]
    fn websocket_upgrade_detection_checks_connection_and_upgrade_tokens() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, "keep-alive, Upgrade".parse().unwrap());
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());
        assert!(is_websocket_upgrade(&headers));

        // 大小写不敏感 + 多行 Connection 头
        let mut headers = HeaderMap::new();
        headers.append(header::CONNECTION, "keep-alive".parse().unwrap());
        headers.append(header::CONNECTION, "UPGRADE".parse().unwrap());
        headers.insert(header::UPGRADE, "WebSocket".parse().unwrap());
        assert!(is_websocket_upgrade(&headers));

        // 负例：空头 / 仅 keep-alive / 仅 Upgrade / 仅 Connection: upgrade / 非 websocket 升级
        assert!(!is_websocket_upgrade(&HeaderMap::new()));

        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, "keep-alive".parse().unwrap());
        assert!(!is_websocket_upgrade(&headers));

        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());
        assert!(!is_websocket_upgrade(&headers));

        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, "upgrade".parse().unwrap());
        assert!(!is_websocket_upgrade(&headers));

        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, "upgrade".parse().unwrap());
        headers.insert(header::UPGRADE, "h2c".parse().unwrap());
        assert!(!is_websocket_upgrade(&headers));
    }

    /// 升级限速读取 `WS_UPGRADE_RATE_LIMIT_PER_MINUTE`：未设置 / 空白 → 默认
    /// 120；合法正整数原样生效；`0`、负数、非数字回退默认（`0` 等于全面禁用
    /// 升级，不能被当作合法上限）。
    #[test]
    fn upgrade_rate_limit_parses_env_with_safe_fallback() {
        assert_eq!(
            upgrade_rate_limit(None),
            DEFAULT_UPGRADE_RATE_LIMIT_PER_MINUTE
        );
        assert_eq!(
            upgrade_rate_limit(Some("")),
            DEFAULT_UPGRADE_RATE_LIMIT_PER_MINUTE
        );
        assert_eq!(
            upgrade_rate_limit(Some("  ")),
            DEFAULT_UPGRADE_RATE_LIMIT_PER_MINUTE
        );
        assert_eq!(upgrade_rate_limit(Some("30")), 30);
        assert_eq!(upgrade_rate_limit(Some(" 600 ")), 600);
        assert_eq!(
            upgrade_rate_limit(Some("0")),
            DEFAULT_UPGRADE_RATE_LIMIT_PER_MINUTE
        );
        assert_eq!(
            upgrade_rate_limit(Some("-1")),
            DEFAULT_UPGRADE_RATE_LIMIT_PER_MINUTE
        );
        assert_eq!(
            upgrade_rate_limit(Some("abc")),
            DEFAULT_UPGRADE_RATE_LIMIT_PER_MINUTE
        );
    }

    /// 升级门的拒绝形态与裸端点一致：仅状态行、空 body。
    #[test]
    fn bare_status_has_empty_body() {
        let response = bare_status(StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(header::CONTENT_LENGTH), None);
    }
}
