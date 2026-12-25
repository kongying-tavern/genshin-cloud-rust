mod api;
mod cdn;
pub mod dsp;
// observability 公开给 HTTP 层测试：不启动二进制时也能安装 Prometheus
// recorder 并通过 oneshot 断言 /health 与 /metrics 的形状。
pub mod observability;
mod socketio;
mod system;
// `ws` 公开给 HTTP 层测试：oneshot 无法走真实 WS 升级，握手鉴权契约
// （`ws_handshake_key`）只能在函数层直测。
pub mod ws;

use std::{
    convert::Infallible,
    future::Future,
    pin::Pin,
    task::{Context, Poll, ready},
};

use anyhow::Result;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request},
    http::header::{HeaderValue, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS},
    http::{Method, StatusCode},
    middleware::{from_extractor, from_fn},
    response::{IntoResponse, Response},
    routing::{any, get},
};

use tower::{Layer, Service};
use tower_http::cors::Cors;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::TimeoutLayer;

use crate::framework;
use _utils::errors::DomainError;
use _utils::models::CommonResponse;

/// 请求路径共享的连接句柄：main 把 init_db_conn 返回的同一 Arc 同时
/// 放进全局（供鉴权中间件的非阻塞读取）与 axum State（供 handler 业务
/// 调用注入）——两个入口拿到的是同一个实例。
///
/// 为什么鉴权中间件不走 State 而继续读全局（`DB_CONN.get()`）：
/// - `from_extractor::<ExtractAuthInfo>()` 层在创建时烘焙 `()` 状态（实现
///   即 `from_extractor_with_state(())`），提取器必须保持 `FromRequestParts<S>`
///   的状态无关实现；若改成内部抓 `State<SharedDb>`，该类型就只满足
///   `FromRequestParts<SharedDb>`，中间件层的 `()` 状态用法随即失配——
///   同一提取器无法对两个状态并存（role/admin 家族内部复用 auth 提取，
///   连带同样受限）；
/// - 中间件层改为消费注入连接后，「全局未初始化 ⇒ 无法认证」的立即 401
///   短路语义消失，无 DB 的 401 测试路径会被迫依赖 mock 连接的行为；
/// - `ExtractIP` / `ExtractUserAgent` 不碰连接，但同住中间件层，一并维持
///   状态无关实现。
pub type SharedDb = std::sync::Arc<_database::DatabaseConnectionMap>;

/// Handler 统一错误响应类型：HTTP 200 + R 包装（Java `RestException` 契约）。
///
/// Java 侧 `@RestControllerAdvice` 对 `GenshinApiException` 与兜底 `Throwable`
/// 都返回 HTTP 200 的 `R{errorStatus, message, data}`；前端 axios 只从 2xx 响应
/// 体读取 `data.error`/`data.message` 展示业务文案（非 2xx 走 axios 错误分支，
/// 只能拿到 "Request failed with status code xxx"）。因此这里保持 200 + JSON，
/// 鉴权失败（401/403）不走本类型，仍返回真实状态码以触发前端登出。
pub type RouteError = (StatusCode, Json<CommonResponse<()>>);

/// 业务错误的 R 包装：HTTP 200 + `{error:true, errorStatus:500, message}`。
fn route_error(message: impl Into<String>) -> RouteError {
    (
        StatusCode::OK,
        Json(
            CommonResponse::<()>::new(Err(anyhow::anyhow!(message.into())))
                .with_status(StatusCode::INTERNAL_SERVER_ERROR.as_u16()),
        ),
    )
}

/// 携带真实 HTTP 状态码的 R 包装错误（用于 401/403 等需要前端按状态码
/// 触发登出的分支；正文仍是 JSON R 结构）。
pub fn status_error(code: u16, message: impl Into<String>) -> RouteError {
    let status = StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(
            CommonResponse::<()>::new(Err(anyhow::anyhow!(message.into())))
                .with_status(status.as_u16()),
        ),
    )
}

/// 将 handler 返回的错误映射为统一 R 包装，按**三层判定**（顺序固定）：
///
/// 1. **领域错误**：沿 `err.chain()` 逐层 `downcast_ref::<DomainError>()`
///    （业务层显式构造的分类，见 `_utils::errors`），命中后按变体映射：
///    `Business(msg)` → `route_error(msg)`（HTTP 200 + errorStatus 500 +
///    原文案，Java `RestException` 契约）；`BadRequest(msg)` → 真实 400 +
///    R 包装；`Forbidden(msg)` → 真实 403 + R 包装。
/// 2. **内部错误类型**：链上任一层可 downcast 为 `sea_orm::DbErr` /
///    `reqwest::Error` / `std::io::Error` / `minio::s3::error::Error` ——
///    记完整错误链日志，向客户端返回通用
///    「请求失败」（Java 同文案），不泄露 SQL / 连接 / 存储等内部细节。
/// 3. **兜底**：既非领域错误也非内部类型（未迁移到 `DomainError` 的
///    角落）→ 保持旧行为，`route_error(原文)` 返回最外层文案。
///
/// 注意：anyhow 的 `downcast_ref` 只查**最外层**；`context(...)` 包裹后
/// 领域/内部类型位于链的内层，必须沿 `chain()` 逐层 downcast。
pub fn internal_error<E: Into<anyhow::Error>>(e: E) -> RouteError {
    let err: anyhow::Error = e.into();
    for cause in err.chain() {
        if let Some(domain) = cause.downcast_ref::<DomainError>() {
            return match domain {
                DomainError::Business(msg) => route_error(msg.clone()),
                DomainError::BadRequest(msg) => {
                    status_error(StatusCode::BAD_REQUEST.as_u16(), msg.clone())
                },
                DomainError::Forbidden(msg) => {
                    status_error(StatusCode::FORBIDDEN.as_u16(), msg.clone())
                },
            };
        }
    }
    if chain_contains_internal(&err) {
        let detail = err
            .chain()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        tracing::error!("internal server error: {detail}");
        return route_error("请求失败");
    }
    route_error(err.to_string())
}

/// 内部错误类型判定（清单与语义见 [`internal_error`] 文档第 2 层）。
/// 这些错误经 `?` 直接传播进 anyhow 时类型保留在链上，可精确识别；
/// 业务层已 `map_err` 压成文案的例外见各调用点注释。
fn chain_contains_internal(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.downcast_ref::<sea_orm::DbErr>().is_some()
            || cause.downcast_ref::<reqwest::Error>().is_some()
            || cause.downcast_ref::<std::io::Error>().is_some()
            || cause.downcast_ref::<minio::s3::error::Error>().is_some()
    })
}

/// 请求级超时上限。60s：挡住慢请求长期占用 handler 的面（慢 SQL、挂起
/// 的上游调用），同时给 `POST /api/score/data`（`ExtractAdmin` 鉴权、
/// limit 上限 100_000 的重查询）留足余量；CDN 代理内部另有更短的 15s
/// 上游超时，不会先撞到这里。
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// 把 `/ws` 上下文层（Socket.IO 通道 + 与裸端点的分流，读
/// `WS_SOCKETIO_PATH`，默认 `/ws`）包在 `router` 外侧并返回。由组合根
/// （main）在 `router(db)` 之后应用；Socket.IO 与裸 WS `/ws/{userId}` 共用
/// `/ws` 上下文，按请求分流（规则见 `socketio::target`）。
pub fn socketio_layer(router: Router, db: SharedDb) -> Result<Router> {
    socketio::mount(router, db)
}

/// 将装配好的 `Router`（含组合根追加的 `/ws` 上下文层）包装为服务级入口，在
/// 整棵路由之外补齐两件 Java 网关行为：
///
/// 1. **未配置 CORS 白名单时的真预检拒绝**（[`framework::gateway_preflight_rejection`]）：
///    在一切路由、中间件与 `/ws` 上下文层之前应答——Java 的网关安全层从不放行
///    跨域预检（`/api` 401，其余 403 + 三条 `Vary`）。必须放在最外层：`/ws`
///    上下文层位于 `router()` 之外，预检若先进入路由会撞上 Socket.IO 的非升级
///    400，与 Java 实测的 403 不符。已配置白名单时预检照旧交给 tower-http
///    （`CORS_ALLOW_ORIGIN` 的放行语义不变）；
/// 2. **bare `OPTIONS` 的 Spring 自动 `OPTIONS` 应答与 `Allow` 规整**
///    （[`framework::spring_auto_options_response`] /
///    [`framework::normalize_allow_header`]）：bare `OPTIONS` 撞出的带 `Allow`
///    的 405（axum `MethodRouter` 方法不匹配兜底）改写为 200 + `Allow: …,OPTIONS`
///    并标 [`framework::SpringAutoOptions`]；`Allow` 规整对非 405 一律剥离
///    （带该标记的应答除外），405 规整为 Java 的大写字母序 `", "` 格式。
///
/// axum 在所有 `Router::layer` 之外才由 `MethodRouter` 附着 `Allow`，因此第 2 件
/// 必须作为服务级响应映射执行；组合根（`main.rs`）经本函数交付传输层。
pub fn service(
    router: Router,
) -> impl Service<Request, Response = Response, Error = Infallible, Future: Send + 'static>
+ Clone
+ Send
+ 'static {
    GatewayParityService {
        inner: router,
        cors_configured: !parse_allowed_origins(&cors_allowed_origins()).is_empty(),
    }
}

/// [`service`] 的载体（取舍见其文档）：预检拦截在 `call` 入口、`Allow` 规整在
/// 响应出口，两者都必须位于整棵路由之外。白名单配置与 [`cors_layer`] 读的是
/// 同一份 `CORS_ALLOW_ORIGIN` 解析（[`cors_allowed_origins`]），保证两处对
/// 「是否配置了白名单」的判定一致。
#[derive(Clone)]
struct GatewayParityService<S> {
    inner: S,
    cors_configured: bool,
}

/// 两个分支（入口短路 / 响应映射）的 future 形状不同，统一装箱——与
/// `socketio::SocketIoContextService` 同一取舍：每请求一次小分配换零 unsafe。
type BoxParityFuture = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

impl<S> Service<Request> for GatewayParityService<S>
where
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = BoxParityFuture;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        let is_preflight = framework::is_cors_preflight(req.method(), req.headers());
        if is_preflight && !self.cors_configured {
            let path = req.uri().path().to_owned();
            return Box::pin(async move { Ok(framework::gateway_preflight_rejection(&path)) });
        }
        // bare `OPTIONS` 的自动 `OPTIONS` 改写只在服务边界可行：axum 由
        // `MethodRouter` 的最外层 future 在所有 `Router::layer` 之外附着
        // `Allow`，路由内的任何层看到的 405 都还没有 `Allow` 可追加。
        let is_bare_options = req.method() == Method::OPTIONS && !is_preflight;
        let future = self.inner.call(req);
        Box::pin(async move {
            future.await.map(|response| {
                let response = if is_bare_options
                    && response.status() == StatusCode::METHOD_NOT_ALLOWED
                    && response.headers().contains_key(axum::http::header::ALLOW)
                {
                    framework::spring_auto_options_response(response)
                } else {
                    response
                };
                framework::normalize_allow_header(response)
            })
        })
    }
}

/// 组装整棵路由树。
///
/// 泛型走向：所有子路由（`api::router` / `system::router` 及其下各域）都
/// 以 `Router<SharedDb>` 组装（`nest`/`merge` 要求子路由与外层同状态型），
/// 连接**值**不逐层传递——它只在链尾由本函数一次性 `with_state(db)` 收敛
/// 为 `Router<()>` 注入。因此各子路由函数只改返回类型、不增参数；中间层
/// 若强行传 db 只会得到未使用变量（值在组合根才被消费）。
pub async fn router(db: SharedDb) -> Result<Router> {
    // 安装 Prometheus recorder（main 已装时幂等；集成测试直接装配 router 时
    // 也要能渲染 /metrics）。
    observability::init_metrics();

    // DSP（数据防护）启动期装配：读 `DSP_*` 并校验，不合法直接拒绝启动
    // （发生在 main 绑端口之前）。关闭时 `/dsp/verify` 不注册，`/dsp/*` 落到
    // 下方 `classify_unmatched_path` 的公开前缀 404。
    let dsp_enabled = dsp::install()?.is_some();

    // 中间件顺序（自外向内；每层只看得见其内侧产生的响应，`Router::layer`
    // 只作用于调用之前已注册的路由）：
    //   access_log → chunked_json → date_header → 禁缓存三件套 → 安全头 ×4
    //   → Timeout(408) → BodyLimit(413) → ExtractUserAgent → ExtractIP
    //   → cors_vary → CORS 分流（OptionsAwareCorsLayer）→ 框架拒绝改写 → 路由
    // handler 输出的响应头（含 /oauth/token 的缓存指令）产生于所有响应头层的
    // 内侧，因而对它们可见。在 `router()` 返回之后由组合根追加的层（如
    // Socket.IO）与服务级预检拦截 + `Allow` 规整（[`service`]）位于
    // access_log 之外。
    let routed = Router::new()
        // `/oauth/token` 用 `any` 接住所有方法：Java 先在过滤器层做客户端鉴权，
        // 鉴权通过后才由端点对非允许方法返回 405（见 `system::oauth::oauth`）。
        .route("/oauth/token", any(system::oauth::oauth))
        .route("/.well-known/jwks.json", get(jwks))
        .route("/health", get(observability::health))
        .route("/metrics", get(observability::metrics));
    // DSP 校验接口只在启用时注册（handler 免鉴权，安全边界是第二段 HMAC）。
    let routed = if dsp_enabled {
        routed.merge(dsp::verify_router())
    } else {
        routed
    };
    let ret = routed
        .nest("/system", system::router().await?)
        .route("/ws/{user_id}", get(ws::ws_handler))
        // The domain endpoints live under /api/* (Java contract — the
        // frontend's production build and direct clients call these paths).
        // They are ALSO merged at the root: the Vite dev proxy rewrites
        // `/api/*` → `/*` before forwarding (vite.config `rewrite`), so a
        // dev-mode frontend hits the unprefixed paths. Both must work.
        .merge(api::router().await?)
        .nest("/api", api::router().await?)
        .fallback(not_found)
        // (最内层) 框架级拒绝 → Spring 错误体：axum 提取器 / 方法路由的纯文本
        // 400/405/415/422 就地改写，放最内层才能看到 handler 与 405 兜底的响应。
        //
        // `/cdn` 代理刻意挂在本层**之后**：`Router::layer` 只作用于此前已注册
        // 的路由，上游的错误体因此原样透传，不会被替换成应用自己的 JSON。
        .layer(from_fn(framework::rewrite_framework_rejection))
        .nest_service("/cdn", cdn::cdn_proxy())
        // CORS 分流层（OptionsAwareCorsLayer，取舍见其文档）：非 OPTIONS 与
        // 已配置白名单下的真预检走 tower-http Cors（CORS_ALLOW_ORIGIN 语义
        // 不变）；bare OPTIONS 绕过 CORS 直入路由（Java 不短路非 CORS 的
        // OPTIONS，tower-http 0.7 却把一切 OPTIONS 当预检放行）；未配置白名单
        // 的预检已由 service 在最外层拦截，此处仅作 cors_layer_from 单独使用
        // 时的兜底。
        .layer(cors_layer())
        // `Vary` 按 Java 口径仅写给 CORS 预检（三条独立头）或实际带
        // `Access-Control-Allow-Origin` 的跨域响应；必须包在 CORS 层外——预检
        // 响应由 CORS 层短路返回，不再经过内层。
        .layer(from_fn(framework::cors_vary))
        .layer(from_extractor::<crate::middlewares::ExtractUserAgent>())
        .layer(from_extractor::<crate::middlewares::ExtractIP>())
        .layer(DefaultBodyLimit::max(1024 * 1024 * 16)) // 16 MiB
        // 请求级 60s 超时（理由见 REQUEST_TIMEOUT），超时以 408 拒绝
        // （tower-http 0.7 已弃用默认状态码的 `TimeoutLayer::new`）。
        // 注意 tower-http 的 Timeout 只约束「响应 future」（收到请求 →
        // 响应头就绪）：WebSocket 的 101 握手响应立即返回，升级完成后的
        // 长连 socket 不在覆盖范围，不会被 60s 掐断——勿因「WS 看似不受
        // 限」而误删本层。
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        // 安全响应头（overriding 保证逐响应存在，含超时 408 / 404 兜底 / 405）
        // —— Spring Security `HeadersConfigurer` 的默认集：
        // - nosniff：禁止浏览器对响应体做 MIME 嗅探——/cdn 图片代理硬编码
        //   `Content-Type: image/png`（不随真实文件类型变化），该路径尤其
        //   需要这层兜底；
        // - X-Frame-Options: DENY；
        // - X-XSS-Protection：字面量随生成组件而异（双端实测）——网关自产响应
        //   `1 ; mode=block`、api-core 产出 `1; mode=block`，由
        //   `framework::xss_protection_header` 按响应归属取值；
        // - Referrer-Policy: no-referrer：不向第三方泄漏站内 URL。
        // HSTS 留给 TLS 终结层（本服务纯 HTTP，在此声明反而误导）。
        .layer(SetResponseHeaderLayer::overriding(
            X_CONTENT_TYPE_OPTIONS,
            framework::X_CONTENT_TYPE_OPTIONS_VALUE,
        ))
        .layer(SetResponseHeaderLayer::overriding(
            X_FRAME_OPTIONS,
            framework::X_FRAME_OPTIONS_VALUE,
        ))
        .layer(from_fn(framework::xss_protection_header))
        .layer(SetResponseHeaderLayer::overriding(
            REFERRER_POLICY,
            framework::REFERRER_POLICY_VALUE,
        ))
        // 禁缓存三件套（Cache-Control / Pragma / Expires）：端点已声明缓存指令
        // 时整组不写（/oauth/token 自带 no-store），判定见 `framework::cache_headers`。
        .layer(from_fn(framework::cache_headers))
        // `Date` 头补齐：关闭 hyper `auto_date_header` 后，仅跳过带
        // `GatewayGenerated` 标记的网关自产响应（鉴权 401/403、未路由 404），
        // 其余路由响应补齐 IMF-fixdate。
        .layer(from_fn(framework::date_header))
        // 路由产出的非空 JSON 改用流式无定长体（HTTP/1 走 chunked 分帧，对齐
        // Java api-core）；网关自产响应与非 JSON 响应原样保留 `Content-Length`。
        .layer(from_fn(framework::chunked_json))
        // 访问日志 + HTTP 指标：最后添加 => 最外层，观察到的 status 是最终值
        // （含超时 408 / fallback 404），且全仓仅此一处打印，不会重复。
        .layer(axum::middleware::from_fn(observability::access_log))
        // 组合根收敛（见 router 文档注释）：layer 均为状态无关层（CORS /
        // 提取器中间件 / 限额 / 超时 / 响应头），挂完后再 with_state，
        // 中间件包裹关系与收敛前完全一致。
        .with_state(db);

    Ok(ret)
}

/// 未匹配路径在 Java 网关路由表（`bootstrap.yml` + `TokenConvertFilter`）中的归类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnmatchedPath {
    /// 网关路由且受鉴权保护：前缀路由 `/api`、`/api/**`、`/system`、`/system/**`，
    /// 以及 EXACT 精确路由 `/login`（不在 pass-filter 内，实测无 token 时
    /// `GET /login`、`GET /login/` 均回 403）。兜底前先跑与提取器同源的鉴权
    /// （缺头 401/403，无效令牌 401），令牌有效后再返回 api-core 侧的 MVC 404。
    RoutedProtected,
    /// 网关路由且无需 Bearer 鉴权的路径：`/v3`、`/swagger-ui`、`/dsp` 为前缀
    /// 路由（`/dsp/**` 在 pass-filter 内，DSP 关闭时 api-core 无映射，同样回
    /// MVC 404）；`/oauth/token`、`/oauth/authorize`、`/oauth/check_token` 为
    /// EXACT 精确路由（Spring `Path=` 精确模式只多容忍一个尾斜杠），更深的子路径
    /// （`/oauth/token/extra`）网关未配置路由，归 [`UnmatchedPath::Unrouted`]。
    /// 命中时直达 api-core 侧 MVC 404（带三条独立 `Vary` 与 `Date`）。
    RoutedPublic,
    /// 网关未配置路由的路径（`/`、`/does-not-exist`、`/oauth/does-not-exist`、
    /// `/login/callback`、`/api-does-not-exist` 等）：由网关直接回 WebFlux 404
    /// （`message: null`，无 `Date` / 无 `Vary` / 保留 `Content-Length`）。
    Unrouted,
}

/// 按路径段判定 `path` 是否落在 `prefix` 之下（精确相等或紧跟 `/`）。
fn matches_segment_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 判定 `path` 是否为网关的 EXACT 精确路由（Spring Cloud Gateway `Path=/login`
/// 形态）：路径本身，或恰好多一个尾斜杠（`/login/`）。再深一层（`/login//`、
/// `/login/callback`）都不算——精确模式不做前缀展开，子路径一律未路由。
fn matches_exact_path(path: &str, exact: &str) -> bool {
    path == exact || path.strip_prefix(exact) == Some("/")
}

/// 纯函数：将未命中任何已注册路由的请求路径按 Java 网关路由表分类。
pub(crate) fn classify_unmatched_path(path: &str) -> UnmatchedPath {
    const PROTECTED_PREFIXES: [&str; 2] = ["/api", "/system"];
    /// 受网关过滤器保护、但按 EXACT 精确路径路由的（`/login` 不在
    /// pass-filter 内：无 token 回 403 而非直达 api-core）。
    const PROTECTED_EXACT: [&str; 1] = ["/login"];
    /// `/dsp`：DSP 校验接口的前缀（Java 网关 `- id: dsp, Path=/dsp/**` +
    /// pass-filter `/dsp/**`）。DSP 关闭时本仓库不注册 `/dsp/verify`，未命中
    /// 后按此归类回 api-core 式 404，与 Java 上「无 mapping」的形态一致。
    const PUBLIC_ROUTED_PREFIXES: [&str; 3] = ["/v3", "/swagger-ui", "/dsp"];
    // Java 网关按 EXACT 精确路径路由、且落在 pass-filter `/oauth/**` 内的三条
    // （实测：`/oauth/token/extra` 未路由回网关 404）。
    const PUBLIC_ROUTED_EXACT: [&str; 3] =
        ["/oauth/token", "/oauth/authorize", "/oauth/check_token"];
    if PROTECTED_PREFIXES
        .iter()
        .any(|prefix| matches_segment_prefix(path, prefix))
        || PROTECTED_EXACT
            .iter()
            .any(|exact| matches_exact_path(path, exact))
    {
        UnmatchedPath::RoutedProtected
    } else if PUBLIC_ROUTED_PREFIXES
        .iter()
        .any(|prefix| matches_segment_prefix(path, prefix))
        || PUBLIC_ROUTED_EXACT
            .iter()
            .any(|exact| matches_exact_path(path, exact))
    {
        UnmatchedPath::RoutedPublic
    } else {
        UnmatchedPath::Unrouted
    }
}

/// 未知路由兜底，按 Java 网关路由表与鉴权顺序分流：
///
/// - `/api`、`/api/**` 与 `/system`、`/system/**`（含本仓库不提供的 Java 域
///   `/api/route/**`、`/api/punctuate/**`、`/api/punctuate_audit/**`），以及
///   EXACT 精确路由 `/login`（不在 pass-filter 内）：先复
///   用 [`crate::middlewares::authenticate_request_parts`] 鉴权（缺头按路径给
///   401 / 403 空体、无效令牌给 401 空体，均标 `GatewayGenerated`、无 `Date` /
///   `Vary`）；认证通过后才返回 api-core 侧的 Spring MVC 404（`message: ""`，
///   带三条独立 `Vary` 与 `Date`，chunked）；
/// - 其余已路由公开路径（`/v3`、`/swagger-ui`、`/dsp` 为前缀路由；
///   `/oauth/token`、`/oauth/authorize`、`/oauth/check_token` 为 EXACT 精确
///   路由，仅路径本身或恰好多一个尾斜杠）：直接返回上述 api-core 404；
/// - 未路由路径（`/`、`/does-not-exist`、`/oauth/does-not-exist`、
///   `/login/callback`、`/api-does-not-exist` 等）：直接返回网关 WebFlux 404
///   （`message: null`，标 `GatewayGenerated`、无 `Date` / `Vary`、保留
///   `Content-Length`）。
async fn not_found(req: Request) -> Response {
    let (mut parts, _body) = req.into_parts();
    let path = parts.uri.path().to_owned();
    match classify_unmatched_path(&path) {
        UnmatchedPath::Unrouted => framework::gateway_not_found_response(&path),
        UnmatchedPath::RoutedPublic => framework::spring_not_found_response(&path),
        UnmatchedPath::RoutedProtected => {
            if let Err(rejection) = crate::middlewares::authenticate_request_parts(&mut parts).await
            {
                return *rejection;
            }
            framework::spring_not_found_response(&path)
        },
    }
}

/// 可配置的 CORS 策略：
/// - `CORS_ALLOW_ORIGIN` 设置允许的源（逗号分隔），未设置时**不允许**任何
///   跨域请求（浏览器前端应走同源/Vite 代理）；
/// - 允许的源会收到 `Authorization` 头放行与标准的 GET/POST/PUT/DELETE。
///
/// 返回 [`OptionsAwareCorsLayer`] 而非裸 `CorsLayer`：在 CORS 放行语义完全
/// 不变的前提下按请求分流预检 / bare `OPTIONS`（理由见该层文档）。
fn cors_layer() -> OptionsAwareCorsLayer {
    cors_layer_from(cors_allowed_origins())
}

/// `CORS_ALLOW_ORIGIN` 的解析：逗号分隔白名单；未设置 / 空白 / 切分后为空
/// （只写了逗号）= 未配置（`None`）。[`cors_layer`] 与 [`service`] 的预检拦截
/// 共享同一份解析，保证两处对「是否配置了白名单」的判定一致。
fn cors_allowed_origins() -> Option<Vec<String>> {
    let origins: Vec<String> = std::env::var("CORS_ALLOW_ORIGIN")
        .ok()?
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    (!origins.is_empty()).then_some(origins)
}

/// 把白名单逐项规整为可写入响应头的 `HeaderValue`（首尾空白裁掉；裁完为空或
/// 仍非法的项丢弃——`AllowOrigin` 按字节精确比对，带空白的项永远匹配不上）。
/// 「已配置」以规整后的结果为准：[`cors_layer_from`] 与 [`service`] 都据此判定，
/// 避免只写了逗号或全是非法值时两处口径不一。
fn parse_allowed_origins(allowed: &Option<Vec<String>>) -> Vec<HeaderValue> {
    allowed
        .iter()
        .flatten()
        .filter_map(|origin| origin.trim().parse().ok())
        .filter(|origin: &HeaderValue| !origin.is_empty())
        .collect()
}

/// [`cors_layer`] 的纯函数形态：显式传入允许的源列表（`None` / 空 = 不允许
/// 任何源），便于不经进程级环境变量测试已配置 CORS 的分支。
///
/// `Vary` 钉死为空：tower-http 0.7 默认对每个响应无条件追加 `Vary: origin`，
/// 与 Java（普通响应与鉴权拒绝均不带 `Vary`）不一致；改由
/// [`crate::framework::cors_vary`] 按 Java 口径仅在预检或实际返回
/// `Access-Control-Allow-Origin` 时写出。
pub fn cors_layer_from(allowed: Option<Vec<String>>) -> OptionsAwareCorsLayer {
    use tower_http::cors::{AllowOrigin, CorsLayer, Vary};

    let origins = parse_allowed_origins(&allowed);
    let cors_configured = !origins.is_empty();
    let base = CorsLayer::new()
        .allow_methods([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::PUT,
            axum::http::Method::DELETE,
            axum::http::Method::OPTIONS,
        ])
        .allow_headers([
            axum::http::header::AUTHORIZATION,
            axum::http::header::CONTENT_TYPE,
        ])
        .vary(Vary::list(std::iter::empty()));

    let cors = if cors_configured {
        base.allow_origin(AllowOrigin::list(origins))
    } else {
        // 未配置白名单：不发送任何 CORS 头，浏览器默认阻止跨域读取。
        base
    };
    OptionsAwareCorsLayer {
        cors,
        cors_configured,
    }
}

/// CORS 分流层：占据 `router()` 中 CORS 层的位置（`cors_vary` 之外、框架拒绝
/// 改写之内），按请求把流量分给两份内层服务（取舍对齐 Java 实测）：
///
/// - **非 `OPTIONS` 请求**与**已配置白名单时的真预检** → tower-http `Cors`：
///   `CORS_ALLOW_ORIGIN` 的放行语义完全不变（真预检仍由 CORS 层直接应答，
///   `cors_vary` 照常补三条 `Vary`）；
/// - **未配置白名单时的真预检** → [`framework::gateway_preflight_rejection`]。
///   生产路径上 [`service`] 已在整棵路由之外先行拦截（覆盖 `/ws` 上下文层），
///   这里是 [`cors_layer_from`] 被单独使用时的兜底；
/// - **bare `OPTIONS`**（其余一切 `OPTIONS`，含只带 `Origin` 或只带
///   `Access-Control-Request-Method` 之一的）→ 绕过 `Cors` 直入路由。Java 从不
///   短路非 CORS 的 `OPTIONS`（照常鉴权、路由、404、405），而 tower-http 0.7
///   把所有 `OPTIONS` 一律当预检 200 放行且无法豁免，只能旁路；响应头层
///   （安全头 / 禁缓存 / `Date` / 访问日志）都在本层之外，对 bare `OPTIONS`
///   照常生效。
///
/// 公开类型：[`cors_layer_from`]（本 crate 的公开 API，HTTP 层测试直接挂载
/// toy 路由用）返回本层。
#[derive(Clone)]
pub struct OptionsAwareCorsLayer {
    cors: tower_http::cors::CorsLayer,
    cors_configured: bool,
}

impl<S> Layer<S> for OptionsAwareCorsLayer
where
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
{
    type Service = OptionsAwareCors<S>;

    fn layer(&self, inner: S) -> Self::Service {
        OptionsAwareCors {
            // `Cors` 包一份内层克隆；bare `OPTIONS` 走另一份未包 CORS 的直通。
            cors: self.cors.layer(inner.clone()),
            bare: inner,
            cors_configured: self.cors_configured,
        }
    }
}

/// [`OptionsAwareCorsLayer`] 产生的服务；分流规则见该层文档。公开类型
/// （公开层的关联 `Service`），字段不外泄。
#[derive(Clone)]
pub struct OptionsAwareCors<S> {
    cors: Cors<S>,
    bare: S,
    cors_configured: bool,
}

/// 两个分支的 future 类型不同（`Cors` 的预检应答是它自己的包装类型），统一
/// 装箱——每个请求一次小分配，换零 unsafe / 零手写 pin 投影（与
/// `socketio::SocketIoContextService` 同一取舍）。
type BoxOptionsFuture = Pin<Box<dyn Future<Output = Result<Response, Infallible>> + Send>>;

impl<S> Service<Request> for OptionsAwareCors<S>
where
    S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
{
    type Response = Response;
    type Error = Infallible;
    type Future = BoxOptionsFuture;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        ready!(self.cors.poll_ready(cx))?;
        self.bare.poll_ready(cx)
    }

    fn call(&mut self, req: Request) -> Self::Future {
        if req.method() != Method::OPTIONS {
            return Box::pin(self.cors.call(req));
        }
        if framework::is_cors_preflight(req.method(), req.headers()) {
            if self.cors_configured {
                // 已配置白名单：真预检仍由 tower-http 应答（放行语义不变）。
                return Box::pin(self.cors.call(req));
            }
            let path = req.uri().path().to_owned();
            return Box::pin(async move { Ok(framework::gateway_preflight_rejection(&path)) });
        }
        // bare OPTIONS：绕过 CORS 层直入路由（鉴权 / 路由 / 兜底照常判定）。
        // 405 → Spring 自动 OPTIONS 的改写不在路由内完成：axum 在所有
        // `Router::layer` 之外才附着 `Allow`，故由服务边界的 [`service`]
        //（[`framework::spring_auto_options_response`]）执行。
        Box::pin(self.bare.call(req))
    }
}

/// JWKS 公钥分发端点（`GET /.well-known/jwks.json`），无鉴权。
async fn jwks() -> axum::response::Response {
    match _functions::functions::system::oauth::do_jwks().await {
        Ok(v) => axum::Json(v).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("JWKS generation failed: {e}"),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 解包 RouteError，便于对状态码与 R 包装体分别断言。
    fn unwrap(resp: RouteError) -> (StatusCode, CommonResponse<()>) {
        let (status, Json(body)) = resp;
        (status, body)
    }

    /// 未配置、空列表、空白项与非法项一律丢弃，首尾空白裁掉：`cors_layer_from` 与
    /// `service` 据此得出同一份「是否配置了 CORS 白名单」，只写了逗号或全是
    /// 非法值时两处口径一致。
    #[test]
    fn parse_allowed_origins_drops_unset_empty_and_invalid_entries() {
        assert!(parse_allowed_origins(&None).is_empty());
        assert!(parse_allowed_origins(&Some(vec![])).is_empty());
        assert!(parse_allowed_origins(&Some(vec![String::new()])).is_empty());
        assert!(parse_allowed_origins(&Some(vec!["   \t ".into()])).is_empty());
        // 含控制字符的值进不了响应头
        assert!(parse_allowed_origins(&Some(vec!["https://example.test/\u{0}".into()])).is_empty());

        let parsed = parse_allowed_origins(&Some(vec![
            "https://example.test".into(),
            "https://example.test/\u{0}".into(),
            "http://192.0.2.10:5173".into(),
            // AllowOrigin 按字节精确比对：带首尾空白的项必须裁掉才可能命中
            "  https://admin.example.test\t".into(),
            "  ".into(),
        ]));
        assert_eq!(
            parsed,
            vec![
                HeaderValue::from_static("https://example.test"),
                HeaderValue::from_static("http://192.0.2.10:5173"),
                HeaderValue::from_static("https://admin.example.test"),
            ]
        );
    }

    /// 第 1 层（Business）：HTTP 200 + errorStatus 500 + 原文案 —— Java
    /// `RestException` 契约，前端 axios 从 2xx 响应体读取业务文案。
    #[test]
    fn business_error_maps_to_200_with_original_message() {
        let (status, body) = unwrap(internal_error(DomainError::Business(
            "该点位已更新，请重新提交".into(),
        )));
        assert_eq!(status, StatusCode::OK);
        assert!(body.error);
        assert_eq!(body.error_status, 500);
        assert_eq!(body.message, "该点位已更新，请重新提交");
    }

    /// 第 1 层必须沿 chain 逐层 downcast：`context(...)` 包裹后领域类型在
    /// 链的内层，且响应须用领域文案而非外层 context 文案（anyhow 的
    /// `downcast_ref` 只查最外层，这正是要逐层遍历的原因）。
    #[test]
    fn business_error_downcasts_through_context() {
        let err = anyhow::Error::new(DomainError::Business("username exists".into()))
            .context("register failed");
        let (status, body) = unwrap(internal_error(err));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.error_status, 500);
        assert_eq!(body.message, "username exists");
    }

    /// 第 1 层（BadRequest）：真实 400 + R 包装（如旧密码错误）。
    #[test]
    fn bad_request_error_maps_to_real_400() {
        let (status, body) = unwrap(internal_error(DomainError::BadRequest(
            "Old password is incorrect".into(),
        )));
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.error);
        assert_eq!(body.error_status, 400);
        assert_eq!(body.message, "Old password is incorrect");
    }

    /// 第 1 层（Forbidden）：真实 403 + R 包装。
    #[test]
    fn forbidden_error_maps_to_real_403() {
        let (status, body) = unwrap(internal_error(DomainError::Forbidden(
            "Forbidden: only admins can update other users".into(),
        )));
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.error);
        assert_eq!(body.error_status, 403);
        assert_eq!(
            body.message,
            "Forbidden: only admins can update other users"
        );
    }

    /// 第 2 层（内部类型）：`DbErr`（连接故障）即使被 context 包裹也要命中
    /// —— 只记日志（此处不断言日志），向客户端返回通用「请求失败」，
    /// 不泄露 SQL / 连接细节。选 `Conn(RuntimeErr::Internal)` 而非
    /// `RecordNotFound`：后者语义偏业务（找不到记录），前者是真正的
    /// 基础设施故障。
    #[test]
    fn db_err_is_masked_as_generic_failure() {
        let err = anyhow::Error::new(sea_orm::DbErr::Conn(sea_orm::RuntimeErr::Internal(
            "connection refused".into(),
        )))
        .context("query users");
        let (status, body) = unwrap(internal_error(err));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.error_status, 500);
        assert_eq!(body.message, "请求失败");
    }

    /// 第 3 层（兜底）：未迁移的 `anyhow!("文案")` 保持旧行为 ——
    /// HTTP 200 + errorStatus 500 + 原文返回，避免未迁移角落行为回归。
    #[test]
    fn plain_anyhow_error_falls_back_to_original_text() {
        let (status, body) = unwrap(internal_error(anyhow::anyhow!("未迁移的角落文案")));
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.error_status, 500);
        assert_eq!(body.message, "未迁移的角落文案");
    }

    /// 403 统一形状（role_extrator::authorize / admin_extrator 的 403 分支
    /// 即本构造）：真实 403 + JSON R 包装，与 auth_extrator 的 401 形状
    /// 对齐。router 级 oneshot 无法覆盖该分支——合法签名 token 会在
    /// `oauth_parse_token` 的会话校验处阻塞等待 DB（无库测试环境挂起），
    /// 故以本单测锁定形状契约。
    #[test]
    fn forbidden_403_shape_is_json_r_wrapped() {
        let (status, body) = unwrap(status_error(StatusCode::FORBIDDEN.as_u16(), "Forbidden"));
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.error);
        assert_eq!(body.error_status, 403);
        assert_eq!(body.message, "Forbidden");
    }

    /// 未知路径分类器（Java 网关路由表）：受保护前缀与 `/v3` / `/swagger-ui`
    /// 按路径段切分；`/login`、`/oauth/token` 等四条是 EXACT 精确路由——只认
    /// 路径本身或恰好一个尾斜杠，更深子路径（`/login/callback`、
    /// `/oauth/token/extra`）网关未配置路由，回网关 404。`/login` 不在
    /// pass-filter 内，归受保护（无 token 回 403）。边界段名不串味。
    #[test]
    fn classify_unmatched_path_matches_java_gateway_route_table() {
        for path in [
            "/api",
            "/api/",
            "/api/does-not-exist",
            "/api/__parity_not_exists__",
            "/system",
            "/system/",
            "/system/does-not-exist/x",
            "/system/role/list/",
            // 受网关过滤器保护的 EXACT 精确路由：路径本身 + 恰好多一个尾斜杠。
            "/login",
            "/login/",
        ] {
            assert_eq!(
                classify_unmatched_path(path),
                UnmatchedPath::RoutedProtected,
                "{path}"
            );
        }

        for path in [
            "/v3",
            "/v3/",
            "/v3/does-not-exist",
            "/v3/api-docs",
            "/swagger-ui",
            "/swagger-ui/",
            "/swagger-ui/does-not-exist",
            // pass-filter `/oauth/**` 内的 EXACT 精确路由。
            "/oauth/token",
            "/oauth/token/",
            "/oauth/authorize",
            "/oauth/check_token",
        ] {
            assert_eq!(
                classify_unmatched_path(path),
                UnmatchedPath::RoutedPublic,
                "{path}"
            );
        }

        for path in [
            "/",
            "/does-not-exist",
            "/foo/bar",
            "/oauth",
            "/oauth/does-not-exist",
            "/oauth/token2",
            "/api-does-not-exist",
            "/apifoo",
            "/system2",
            "/v30",
            "/swagger-ui2",
            "/login-extra",
            // 精确路由的更深子路径 / 双尾斜杠：网关未配置路由。
            "/login/callback",
            "/login//",
            "/oauth/token/extra",
            "/favicon.ico",
            "/webjars/x",
            "/actuator/health",
            "/cdn/x",
        ] {
            assert_eq!(
                classify_unmatched_path(path),
                UnmatchedPath::Unrouted,
                "{path}"
            );
        }
    }
}
