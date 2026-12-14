//! HTTP 框架层行为对齐（Java 基线 = Spring Boot 2.3.12 + Spring Security 5.3.9）。
//!
//! Java 侧与业务无关的「框架级」线上行为全部来自 Spring / Spring Cloud Gateway
//! 默认配置。本模块在 axum 上复刻其中前端与线上契约可观测、又无法直接用现成层
//! 表达的部分，均由 [`crate::routes::router`] 或 [`crate::routes::service`] 挂载：
//!
//! - [`cache_headers`]：Spring Security 禁缓存三件套（`Cache-Control` /
//!   `Pragma` / `Expires`）的整组判定；
//! - [`xss_protection_header`]：`X-XSS-Protection` 按组件归属取值（网关自产
//!   `1 ; mode=block`，api-core 产出 `1; mode=block`）；其余固定安全头由
//!   `SetResponseHeaderLayer` 负责，见 router；
//! - [`rewrite_framework_rejection`]：axum 提取器 / 方法路由的纯文本拒绝改写为
//!   Spring Boot `BasicErrorController` 错误体（400 / 405 / 415，422 归并为 400）；
//! - [`spring_error_response`] / [`spring_not_found_response`] /
//!   [`gateway_error_response`] / [`gateway_not_found_response`]：api-core（Spring
//!   MVC）与网关（Spring Cloud Gateway / WebFlux）两套错误体构造器；
//! - [`date_header`]：按组件归属补齐 IMF-fixdate `Date`（跳过带
//!   [`GatewayGenerated`] 标记的网关自产响应）；
//! - [`chunked_json`]：将非网关产出的非空 JSON 响应体转为无定长流，使 hyper 在
//!   HTTP/1 上以 `Transfer-Encoding: chunked` 分帧（对齐 Java api-core）；带
//!   [`FixedLengthJson`] 标记的响应例外（`/oauth/token` 的 POST 应答在 Java 上
//!   以 `Content-Length` 定长分帧）；
//! - [`cors_vary`]：仅对 CORS 预检（三条独立 `Vary`）或实际带
//!   `Access-Control-Allow-Origin` 的跨域响应写 `Vary`；
//! - [`is_cors_preflight`] / [`gateway_preflight_rejection`]：未配置 CORS 白名单
//!   时，真预检（`OPTIONS` + `Origin` + `Access-Control-Request-Method`）在一切
//!   路由与组件之前按网关安全口径拒绝（`/api` 401 + 裸 `Bearer`，其余 403 +
//!   三条独立 `Vary`）；
//! - [`spring_auto_options_response`]：bare `OPTIONS` 撞上已映射路由的方法
//!   不匹配 405（带 `Allow`）时，在服务边界改写为 Spring MVC 的自动 `OPTIONS`
//!   应答（200 空体 + `Allow` 追加 `,OPTIONS`，带 [`SpringAutoOptions`] 标记）；
//!   必须在服务边界执行——axum 在所有 `Router::layer` 之外才附着 `Allow`；
//! - [`normalize_allow_header`]：服务边界规整 `Allow`——非 405 一律剥离（带
//!   [`SpringAutoOptions`] 标记的自动 `OPTIONS` 应答除外），405 按 Java 口径
//!   去掉 axum 为 GET 路由隐式附带的 `HEAD`、大写排序去重并以 `", "` 拼接。
//!
//! 业务层契约不在本模块范围：`RouteError` 的 R 包装（HTTP 200 + `errorStatus`）
//! 见 [`crate::routes::internal_error`]，鉴权的 401/403 保持各自形状。

use axum::{
    body::{Body, HttpBody},
    extract::Request,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde::Serialize;

/// Spring Boot 2.3 `BasicErrorController` 的错误体；字段顺序即 JSON 键序。
///
/// `message` 恒为空串：Boot 2.3 起 `server.error.include-message=never` 为
/// 默认值，异常文案不出网（Rust 侧同理——axum 的拒绝文案只进服务端日志）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpringError<'a> {
    pub timestamp: String,
    pub status: u16,
    pub error: &'static str,
    pub message: &'static str,
    pub path: &'a str,
}

/// Spring Cloud Gateway（WebFlux `DefaultErrorAttributes`）的错误体；字段顺序
/// 即 JSON 键序（`timestamp`, `path`, `status`, `error`, `message`, `requestId`）。
///
/// 适用两类网关自产响应：
/// - `/ws/**` 非 WebSocket 升级请求：`status = 400`，`message = Some("")`（JSON `""`）；
/// - 网关未配置路由前缀的未知路径：`status = 404`，`message = None`（JSON `null`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GatewayError<'a> {
    pub timestamp: String,
    pub path: &'a str,
    pub status: u16,
    pub error: &'static str,
    pub message: Option<&'static str>,
    pub request_id: String,
}

/// 生成类似 reactor-netty 日志前缀的 `requestId`（8 位小写十六进制 + `-` +
/// 2 位小写十六进制，如 `5381f3bb-13`）。
fn next_gateway_request_id() -> String {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]
    )
}

/// 构造指定状态码与 `message`（`Some("")` 序列化为空串，`None` 序列化为 `null`）
/// 的 Spring Cloud Gateway（WebFlux）错误体。
pub fn gateway_error_with_message<'a>(
    status: StatusCode,
    path: &'a str,
    message: Option<&'static str>,
) -> GatewayError<'a> {
    GatewayError {
        timestamp: chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3f+00:00")
            .to_string(),
        path,
        status: status.as_u16(),
        error: status.canonical_reason().unwrap_or(""),
        message,
        request_id: next_gateway_request_id(),
    }
}

/// 构造指定状态码的 Spring Cloud Gateway（WebFlux）错误体（`message` 为空串，
/// 用于 `/ws` 非升级 400）。
pub fn gateway_error(status: StatusCode, path: &str) -> GatewayError<'_> {
    gateway_error_with_message(status, path, Some(""))
}

/// [`gateway_error_with_message`] 的 JSON 文本。
pub fn gateway_error_body_with_message(
    status: StatusCode,
    path: &str,
    message: Option<&'static str>,
) -> String {
    serde_json::to_string(&gateway_error_with_message(status, path, message))
        .expect("gateway error body serializes")
}

/// [`gateway_error`] 的 JSON 文本（`message: ""`）。
pub fn gateway_error_body(status: StatusCode, path: &str) -> String {
    gateway_error_body_with_message(status, path, Some(""))
}

/// 以 Spring Cloud Gateway 错误体响应：状态码原样，`content-type: application/json`，
/// 显式附带 Spring Security 5.3 安全响应头与禁缓存三件套，并标记
/// [`GatewayGenerated`]（不补 `Date`、保留 `Content-Length` 而非 chunked、不带 `Vary`）。
pub fn gateway_error_response_with_message(
    status: StatusCode,
    path: &str,
    message: Option<&'static str>,
) -> Response {
    let mut response = (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        gateway_error_body_with_message(status, path, message),
    )
        .into_response();
    let headers = response.headers_mut();
    for (name, value) in SECURITY_HEADERS {
        headers.insert(name, value);
    }
    apply_cache_headers(status, headers);
    response.extensions_mut().insert(GatewayGenerated);
    response
}

/// `/ws` 非 WebSocket 升级请求的网关错误响应（`message: ""`）。
pub fn gateway_error_response(status: StatusCode, path: &str) -> Response {
    gateway_error_response_with_message(status, path, Some(""))
}

/// 未配置网关路由前缀的路径兜底 404（Spring Cloud Gateway WebFlux 404，
/// `message: null`，无 `Date` / 无 `Vary` / 保留 `Content-Length`）。
pub fn gateway_not_found_response(path: &str) -> Response {
    gateway_error_response_with_message(StatusCode::NOT_FOUND, path, None)
}

/// Spring Security `HeadersConfigurer` 默认安全响应头。`X-XSS-Protection` 的
/// 字面量随生成组件而异（双端实测）：网关自产响应写 `1 ; mode=block`（分号前有
/// 空格），api-core 产出的响应（业务信封、Spring MVC 错误体、`/oauth/token`、
/// 自动 OPTIONS）写 `1; mode=block`。其余三个头两端同值。
pub(crate) const X_CONTENT_TYPE_OPTIONS_VALUE: HeaderValue = HeaderValue::from_static("nosniff");
pub(crate) const X_FRAME_OPTIONS_VALUE: HeaderValue = HeaderValue::from_static("DENY");
/// 网关自产响应的取值（鉴权 401/403、未路由 404、`/ws` 400、预检拒绝）。
pub(crate) const X_XSS_PROTECTION_VALUE: HeaderValue = HeaderValue::from_static("1 ; mode=block");
/// api-core 产出响应的取值（路由 handler、框架拒绝、api-core 404 等）。
pub(crate) const X_XSS_PROTECTION_API_CORE_VALUE: HeaderValue =
    HeaderValue::from_static("1; mode=block");
pub(crate) const REFERRER_POLICY_VALUE: HeaderValue = HeaderValue::from_static("no-referrer");

const SECURITY_HEADERS: [(header::HeaderName, HeaderValue); 4] = [
    (header::X_CONTENT_TYPE_OPTIONS, X_CONTENT_TYPE_OPTIONS_VALUE),
    (header::X_FRAME_OPTIONS, X_FRAME_OPTIONS_VALUE),
    (header::X_XSS_PROTECTION, X_XSS_PROTECTION_VALUE),
    (header::REFERRER_POLICY, REFERRER_POLICY_VALUE),
];

/// 构造指定状态码的 Spring 错误体。
///
/// - `timestamp`：Jackson 对 `java.util.Date` 的默认输出——ISO-8601、毫秒精度、
///   UTC 偏移写作 `+00:00`；
/// - `error`：Spring `HttpStatus.getReasonPhrase()`，与 HTTP 规范的 reason
///   phrase 同文（"Not Found" / "Bad Request" / "Method Not Allowed" …）。
pub fn spring_error(status: StatusCode, path: &str) -> SpringError<'_> {
    SpringError {
        timestamp: chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.3f+00:00")
            .to_string(),
        status: status.as_u16(),
        error: status.canonical_reason().unwrap_or(""),
        message: "",
        path,
    }
}

/// [`spring_error`] 的 JSON 文本。
pub fn spring_error_body(status: StatusCode, path: &str) -> String {
    // 结构体字段均为字符串 / 整数，序列化不可能失败。
    serde_json::to_string(&spring_error(status, path)).expect("spring error body serializes")
}

/// 以 Spring 错误体响应：状态码原样，`content-type: application/json`。
pub fn spring_error_response(status: StatusCode, path: &str) -> Response {
    (
        status,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        spring_error_body(status, path),
    )
        .into_response()
}

/// Java api-core（Spring MVC / Spring CORS）对未映射路由 404 与 CORS 预检
/// 写出的三条独立 `Vary` 头值（保留 Spring 大小写拼写，逐行追加）。
pub(crate) const SPRING_CORS_VARY_VALUES: [HeaderValue; 3] = [
    HeaderValue::from_static("Origin"),
    HeaderValue::from_static("Access-Control-Request-Method"),
    HeaderValue::from_static("Access-Control-Request-Headers"),
];

/// 为响应逐行追加 Java Spring 的三条 `Vary` 头，已覆盖的条目不重复追加。
pub(crate) fn append_spring_cors_vary(headers: &mut HeaderMap) {
    for value in SPRING_CORS_VARY_VALUES {
        let name = value.to_str().expect("static ASCII vary token");
        if !vary_contains(headers, name) {
            headers.append(header::VARY, value);
        }
    }
}

/// api-core 侧的 404 响应（已路由的公开前缀、以及通过鉴权的 `/api` / `/system`
/// 未知路径）：Spring MVC `BasicErrorController` 错误体 + 三条独立 `Vary`
/// （无论请求是否携带 `Origin`），不标 [`GatewayGenerated`]（因此照常获 `Date`
/// 并走 chunked 分帧）。
pub fn spring_not_found_response(path: &str) -> Response {
    let mut response = spring_error_response(StatusCode::NOT_FOUND, path);
    append_spring_cors_vary(response.headers_mut());
    response
}

/// 响应若属于「框架级拒绝」，返回它应改写成的 Spring 状态码。
///
/// axum 的提取器以纯文本回应请求错误，状态码与 Spring MVC 不尽相同：
///
/// | 情形 | axum | Spring MVC |
/// | --- | --- | --- |
/// | JSON 合法但字段类型不符 / 缺字段 | 422 | 400 |
/// | JSON 语法错误、`Path`/`Query` 反序列化失败 | 400 | 400 |
/// | 路径存在但方法不匹配 | 405（空体） | 405 |
/// | `Json` 缺少 JSON content-type | 415 | 415 |
///
/// 只认「无 content-type 或 `text/plain`」的响应——即 axum 拒绝或临时纯文本
/// 错误；已带 JSON 等类型的响应（`RouteError`、OAuth 错误体）不在此列。
/// 401/403 与 408 超时不改写。
fn spring_status(response: &Response) -> Option<StatusCode> {
    let status = match response.status().as_u16() {
        400 | 405 | 415 => response.status(),
        422 => StatusCode::BAD_REQUEST,
        _ => return None,
    };
    let plain = match content_type(response.headers()) {
        None => true,
        Some(mime) => mime.eq_ignore_ascii_case("text/plain"),
    };
    plain.then_some(status)
}

/// `content-type` 的 media type 部分（去掉 `; charset=...` 等参数）。
fn content_type(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    Some(value.split(';').next().unwrap_or("").trim())
}

/// 读取被丢弃的 axum 拒绝文案的上限：只为写日志，超限即放弃读取。
const REJECTION_LOG_LIMIT: usize = 8 * 1024;

/// 框架级拒绝 → Spring 错误体（判定见 [`spring_status`]）。
///
/// 改写只动状态码、`content-type` 与响应体，其余响应头（如 405 的 `Allow`、
/// CORS 头）原样保留。**仅当判定命中时才读取原始响应体**（有上限），正常
/// 响应与流式响应（二进制文档端点等）不会被缓冲；读到的拒绝文案只写服务端
/// 日志（WARN，与 Spring 的 `DefaultHandlerExceptionResolver` 同级），不上行
/// 给客户端。`/cdn` 代理不挂本层——它的响应体属于上游，见 `routes::router`。
pub async fn rewrite_framework_rejection(request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let response = next.run(request).await;
    rewrite_rejection(response, &method, &path).await
}

/// [`rewrite_framework_rejection`] 的核心；`method` 与 `path` 只进日志。
///
/// bare `OPTIONS` 请求整体跳过改写：方法路由兜底对 `OPTIONS` 只会产生 405
/// （兜底不跑提取器，400/415/422 不可达），而 axum 由 `MethodRouter` 的最外层
/// future 在所有 `Router::layer` **之外**附着 `Allow`——本层看到的 405 还没有
/// `Allow` 可追加，Spring 自动 `OPTIONS` 应答的转换只能放在服务边界
/// （`routes::service`）执行，见 [`spring_auto_options_response`]。在这里先
/// 改写成 405 错误体只会换来一条随即被覆盖的 WARN 与一次无谓的响应体读取。
async fn rewrite_rejection(
    mut response: Response,
    method: &axum::http::Method,
    path: &str,
) -> Response {
    if *method == Method::OPTIONS {
        return response;
    }

    let Some(status) = spring_status(&response) else {
        return response;
    };

    let rejection = axum::body::to_bytes(
        std::mem::replace(response.body_mut(), Body::empty()),
        REJECTION_LOG_LIMIT,
    )
    .await;
    let rejection = match rejection {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => "<unreadable>".to_string(),
    };
    // `{:?}` 转义控制字符：文案含请求体片段，不能让换行伪造日志行。
    log::warn!(
        target: "genshin_cloud::framework",
        "framework rejection rewritten: {method} {path} -> {}: {:?}",
        status.as_u16(),
        rejection
    );

    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    // 响应体已整体替换，旧的分帧头作废（随后由 `chunked_json` 转为流式无定长体）。
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::TRANSFER_ENCODING);
    *response.body_mut() = Body::from(spring_error_body(status, path));
    response
}

/// 标记 Spring MVC 的自动 `OPTIONS` 应答（[`spring_auto_options_response`] 产出）：
/// 服务级 [`normalize_allow_header`] 对非 405 响应一律剥离 `Allow`，见到本标记
/// 则整头保留（应答里的 `Allow` 已按 Java 线上格式写好：无空格、声明序 + 追加
/// `OPTIONS`）。仅存在于响应 `Extensions` 内存态，不会出现在任何响应头上。
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpringAutoOptions;

/// 把 bare `OPTIONS` 撞出的 405（带 `Allow`）改写为 Spring MVC 的自动
/// `OPTIONS` 应答（对齐 Java 实测）：状态码 200，空体（`Content-Length: 0`，
/// 无 `Content-Type`——Spring 的应答不带类型），`Allow` = 原值原样追加
/// `,OPTIONS`（axum 已按声明序、无空格输出 `POST` / `GET,HEAD`，追加后即
/// `POST,OPTIONS` / `GET,HEAD,OPTIONS`，与 Java 同形）。
///
/// 执行位置是服务边界（`routes::service` 的响应出口）：axum 由 `MethodRouter`
/// 的最外层 future 在所有 `Router::layer` **之外**附着 `Allow`，只有服务边界
/// 能看到带 `Allow` 的 405。此时 Spring Security 集、禁缓存三件套与 `Date`
/// 已由内层响应头层补齐（`Date` 来自 `date_header`——这是 api-core 侧的应答，
/// 不标 [`GatewayGenerated`]），全部原样保留。已知的可观测性偏差：access_log
/// 与 HTTP 指标位于服务边界之内，记下的是改写前的 405（bare `OPTIONS` 打在
/// 已映射路由上仅来自探测流量，影响可忽略）。
pub(crate) fn spring_auto_options_response(mut response: Response) -> Response {
    // axum 的 `Allow` 是单行、无空格、声明序（"POST" / "GET,HEAD"）；防御性地
    // 合并多行后原样追加 OPTIONS——不排序、不加 `", "` 重排空格，保持 Spring
    // 的声明序输出。
    let mut methods: Vec<String> = response
        .headers()
        .get_all(header::ALLOW)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|token| token.trim())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect();
    // Spring 不重复列出：`Allow` 已含 OPTIONS（防御性场景）时不再追加。
    if !methods
        .iter()
        .any(|method| method.eq_ignore_ascii_case("OPTIONS"))
    {
        methods.push("OPTIONS".to_owned());
    }

    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    // 405 改写前的类型 / 分帧头全部作废：自动 OPTIONS 是无类型的空体应答。
    headers.remove(header::CONTENT_TYPE);
    headers.remove(header::TRANSFER_ENCODING);
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
    if let Ok(value) = HeaderValue::from_str(&methods.join(",")) {
        headers.insert(header::ALLOW, value);
    }
    *response.body_mut() = Body::empty();
    response.extensions_mut().insert(SpringAutoOptions);
    response
}

/// 请求是否为 CORS 真预检：`OPTIONS` 且同时携带 `Origin` 与
/// `Access-Control-Request-Method`。Java 的网关安全层按「两头齐备」识别预检
/// ——只带其一的 `OPTIONS` 按普通请求走鉴权与路由（实测同 bare `OPTIONS`）。
pub(crate) fn is_cors_preflight(method: &Method, headers: &HeaderMap) -> bool {
    *method == Method::OPTIONS
        && headers.contains_key(header::ORIGIN)
        && headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
}

/// 未配置 CORS 白名单（`CORS_ALLOW_ORIGIN`）时的真预检拒绝，在一切路由与
/// 组件之前按网关安全口径直接应答（对齐 Java 实测——Java 从不放行跨域预检）：
///
/// - `/api` / `/api/**`：资源服务器入口点 **401** 空体 + 裸 `Bearer` challenge，
///   无 `Vary`；
/// - 其余任何路径（含未路由路径、公开路径与 `/ws` 上下文）：网关
///   `TokenConvertFilter` **403** 空体 + 三条独立 `Vary`（`Origin` /
///   `Access-Control-Request-Method` / `Access-Control-Request-Headers`）。
///
/// 两者都是网关自产响应：空体（线上 `Content-Length: 0`）、Spring Security
/// 安全头 + 禁缓存三件套、无 `Date`（[`GatewayGenerated`] 标记）。拒绝构造复用
/// [`crate::middlewares::missing_authorization_response`]，与普通鉴权拒绝的
/// 401/403 分流完全同源。
///
/// 已知取舍：预检请求一律按「无凭据」口径分流，不解析它可能携带的
/// `Authorization` 头——浏览器按 Fetch 规范不会在预检上带凭据，该差别只影响
/// 合成探测（Java 对带无效令牌的预检回 `invalid_token`、带有效令牌的预检回
/// 403 + `Vary`）。
pub(crate) fn gateway_preflight_rejection(path: &str) -> Response {
    let mut response = crate::middlewares::missing_authorization_response(path);
    let status = response.status();
    let headers = response.headers_mut();
    for (name, value) in SECURITY_HEADERS {
        headers.insert(name, value);
    }
    apply_cache_headers(status, headers);
    if status == StatusCode::FORBIDDEN {
        // 实测分流：401（资源服务器，WebFlux 入口点）不带 `Vary`；
        // 403（网关过滤器）带三条独立 `Vary`。
        append_spring_cors_vary(headers);
    }
    response
}

/// 标记由网关侧直接生成的响应（鉴权 401/403、未路由网关 404、`/ws` 非升级 400、
/// 未配置白名单时的预检拒绝）：这类响应在 Java（Spring Cloud Gateway / Netty）
/// 上不带 `Date` 头、且以 `Content-Length` 而非 `Transfer-Encoding: chunked`
/// 分帧。[`date_header`] 与 [`chunked_json`] 见到本标记后跳过处理。仅存在于
/// 响应 `Extensions` 内存态，不会出现在任何响应头上。
#[derive(Clone, Copy, Debug)]
pub(crate) struct GatewayGenerated;

/// 标记由路由产出、但 Java 上以 `Content-Length` 定长分帧的 JSON 响应。目前
/// 只有 `/oauth/token` 的 POST 应答（令牌 JSON 与 OAuth2 错误体）：Java 上这些
/// 响应写出前长度已知，线上是 `content-length` 而非 `Transfer-Encoding:
/// chunked`。[`chunked_json`] 见到本标记后不转流；其余头处理（`Date`、安全头、
/// 禁缓存三件套）与一般 api-core 响应相同。仅存在于响应 `Extensions` 内存态。
#[derive(Clone, Copy, Debug)]
pub(crate) struct FixedLengthJson;

/// 按组件归属补齐 HTTP/1 `Date` 头（IMF-fixdate，如 `Tue, 01 Dec 2026 10:55:00 GMT`）。
///
/// `main.rs` 关闭了 hyper 的 `auto_date_header`，使网关侧响应（鉴权层 401/403、
/// 未路由网关 404、`/ws` 非升级 400、101 升级）与 Java 网关一样不带 `Date`；其余
/// 经由路由产生的响应（业务 handler、框架拒绝、api-core 404、`/oauth/token`、
/// `/health`、`/metrics`、`/cdn`）由本中间件统一补齐标准 `Date` 头（若已存在则
/// 不重复写入）。
pub async fn date_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    apply_date_header(&mut response);
    response
}

fn apply_date_header(response: &mut Response) {
    if response.extensions().get::<GatewayGenerated>().is_some()
        // RFC 9110 §6.6.1：1xx 响应不得携带 `Date`（裸 WS 端点 `/ws/{userId}`
        // 的 101 升级在 router() 之内，会经过本层）。
        || response.status().is_informational()
        || response.headers().contains_key(header::DATE)
    {
        return;
    }
    let formatted = chrono::Utc::now()
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    if let Ok(value) = HeaderValue::from_str(&formatted) {
        response.headers_mut().insert(header::DATE, value);
    }
}

/// 路由响应的 `X-XSS-Protection`（overriding）：按组件归属取 Java 侧的字面量——
/// 带 [`GatewayGenerated`] 标记的响应用网关值 [`X_XSS_PROTECTION_VALUE`]，其余
/// （api-core 产出）用 [`X_XSS_PROTECTION_API_CORE_VALUE`]。挂在路由内的其余
/// 安全头层同一位置；`/ws` 上下文层与服务级预检拒绝在 router() 之外，自行写
/// 网关值。
pub async fn xss_protection_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    apply_xss_protection_header(&mut response);
    response
}

fn apply_xss_protection_header(response: &mut Response) {
    let value = if response.extensions().get::<GatewayGenerated>().is_some() {
        X_XSS_PROTECTION_VALUE
    } else {
        X_XSS_PROTECTION_API_CORE_VALUE
    };
    response
        .headers_mut()
        .insert(header::X_XSS_PROTECTION, value);
}

/// 判断状态码在 HTTP 语义下是否允许携带响应体（排除 1xx / 204 / 304）。
fn status_allows_body(status: StatusCode) -> bool {
    !status.is_informational()
        && status != StatusCode::NO_CONTENT
        && status != StatusCode::NOT_MODIFIED
}

/// 路由产出的 JSON 响应改用无定长流分帧（HTTP/1 上由 hyper 写出
/// `Transfer-Encoding: chunked` 且不写 `Content-Length`），对齐 Java api-core
/// （Tomcat）对业务信封、Spring MVC 错误体与 `/oauth/token` 上非 POST 应答的
/// 输出；该端点 POST 的令牌 / 错误 JSON 以 `Content-Length` 定长分帧，由
/// [`FixedLengthJson`] 标记后从这里放行。
///
/// 仅在同时满足以下条件时生效，其余响应（`GatewayGenerated` 网关自产响应、
/// `FixedLengthJson` 定长 JSON、`*_doc` 二进制、`/cdn` 代理、`/metrics` 纯文本、
/// 1xx/204/304 与空体）原样放行：
/// - 未标记 [`GatewayGenerated`] / [`FixedLengthJson`]；
/// - 状态码允许携带响应体（非 1xx / 204 / 304）；
/// - `Content-Type` 的 media type 为 `application/json`（含带 `;charset=UTF-8`
///   等参数的情况）；
/// - 响应体非空（`size_hint().exact() != Some(0)`）。
pub async fn chunked_json(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    apply_chunked_json(&mut response);
    response
}

fn apply_chunked_json(response: &mut Response) {
    if response.extensions().get::<GatewayGenerated>().is_some()
        || response.extensions().get::<FixedLengthJson>().is_some()
    {
        return;
    }
    if !status_allows_body(response.status()) {
        return;
    }
    let is_json = content_type(response.headers())
        .is_some_and(|mime| mime.eq_ignore_ascii_case("application/json"));
    if !is_json {
        return;
    }
    if response.body().size_hint().exact() == Some(0) {
        return;
    }
    response.headers_mut().remove(header::CONTENT_LENGTH);
    if response.body().size_hint().exact().is_some() {
        let body = std::mem::replace(response.body_mut(), Body::empty());
        *response.body_mut() = Body::from_stream(body.into_data_stream());
    }
}

/// 禁缓存三件套（Spring `CacheControlHeadersWriter` 的取值）。
const CACHE_HEADERS: [(header::HeaderName, HeaderValue); 3] = [
    (
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, max-age=0, must-revalidate"),
    ),
    (header::PRAGMA, HeaderValue::from_static("no-cache")),
    (header::EXPIRES, HeaderValue::from_static("0")),
];

/// 逐响应补齐 Spring Security 5.3 的禁缓存三件套。
///
/// 只改响应头，不碰响应体——WebSocket 的 101 升级与流式响应不受影响。
pub async fn cache_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    apply_cache_headers(response.status(), response.headers_mut());
    response
}

/// [`cache_headers`] 的纯函数形态。
///
/// 三件套是**整组**判定（Spring `CacheControlHeadersWriter` 的语义）：响应
/// 已声明 `Cache-Control` / `Pragma` / `Expires` 任一则三件全不写，304 Not
/// Modified 也不写。因此端点自己给出的缓存指令原样保留——例如 `/oauth/token`
/// 的 `Cache-Control: no-store` + `Pragma: no-cache` 不会被补上 `Expires`，
/// 与 Java 一致。
fn apply_cache_headers(status: StatusCode, headers: &mut HeaderMap) {
    let declares_cache = CACHE_HEADERS
        .iter()
        .any(|(name, _)| headers.contains_key(name));
    if status == StatusCode::NOT_MODIFIED || declares_cache {
        return;
    }
    for (name, value) in CACHE_HEADERS {
        headers.insert(name, value);
    }
}

/// CORS 的 `Vary` 头策略（对齐 Java 实测行为）：
///
/// tower-http 0.7 的 `CorsLayer` 默认对每个响应无条件追加 `Vary: origin`；这里把
/// CORS 层自身的 `Vary` 钉死为空（见 [`crate::routes::cors_layer_from`]），仅在
/// 必要场景由本中间件补写：
///
/// - CORS 预检响应（请求带 `Origin` 且 CORS 层写出了
///   `Access-Control-Allow-Methods`）：逐行追加 Java Spring 的三条独立 `Vary`
///   （`Origin` / `Access-Control-Request-Method` /
///   `Access-Control-Request-Headers`），已存在条目不重复；
/// - 非预检的跨域响应（请求带 `Origin` 且响应实际携带
///   `Access-Control-Allow-Origin`，如开启 `CORS_ALLOW_ORIGIN` 白名单或 `/cdn`）：
///   补 `Vary: origin`（缓存必须按 Origin 分键），若已有 `Vary` 覆盖 `origin`
///   （例如 api-core 404 自带的三条 `Vary`）则不重复；
/// - 其余情况（仅请求携带 `Origin` 但响应不放行跨域的业务端点、鉴权 401/403、
///   未路由网关 404，以及无 `Origin` 的普通请求）：不额外添加 `Vary`，并原样
///   保留下游 handler 自行设置的 `Vary`（如 api-core 404 的三条 `Vary`）。
///
/// 必须挂在 CORS 层**外层**：预检（OPTIONS）响应由 CORS 层直接短路返回，
/// 不再经过内层中间件。
pub async fn cors_vary(request: Request, next: Next) -> Response {
    let has_origin = request.headers().contains_key(header::ORIGIN);
    let mut response = next.run(request).await;
    apply_cors_vary(has_origin, response.headers_mut());
    response
}

fn apply_cors_vary(has_origin: bool, headers: &mut HeaderMap) {
    if !has_origin {
        return;
    }
    if headers.contains_key(header::ACCESS_CONTROL_ALLOW_METHODS) {
        append_spring_cors_vary(headers);
    } else if headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        && !vary_contains(headers, "origin")
    {
        headers.append(header::VARY, HeaderValue::from_static("origin"));
    }
}

/// 现有 `Vary` 是否已覆盖指定头名（大小写不敏感、支持多个头行、逗号分隔与 `*` 通配）。
fn vary_contains(headers: &HeaderMap, target: &str) -> bool {
    headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|name| {
            let name = name.trim();
            name == "*" || name.eq_ignore_ascii_case(target)
        })
}

/// 在服务边界规整 `Allow` 响应头，对齐 Java（Spring MVC）：
///
/// - 非 405 响应一律移除 `Allow`（axum `MethodRouter` 在方法不匹配的 fallback
///   上运行鉴权层后，即使鉴权层已返回 401/403 仍会把 `Allow` 塞回响应头；
///   Java 仅在 405 响应上发送 `Allow`）。唯一例外是带 [`SpringAutoOptions`]
///   标记的 Spring 自动 `OPTIONS` 应答（200 + `Allow: …,OPTIONS`）——`Allow`
///   已按 Java 线上格式写好，整头保留；
/// - 405 响应将所有 `Allow` 头行按逗号拆分，去空白、转大写、丢弃空项与 `HEAD`
///   （axum 为 GET 路由隐式附带的 `HEAD`；Spring MVC 的 405 `Allow` 只列显式声明的
///   映射方法，实测 `PUT /system/role/list` → `Allow: GET`，自动 `OPTIONS` 应答则
///   仍带 `HEAD`），再按字典序排序并去重，以 `", "` 拼成单行写回；若没有有效
///   方法 token 则移除该头。
///
/// axum 在所有 `Router::layer` 之外才由 `MethodRouter` 附着 `Allow`，因此本函数
/// 必须经 [`crate::routes::service`] 包在整棵 `Router` 外侧作为服务响应映射执行。
pub(crate) fn normalize_allow_header(mut response: Response) -> Response {
    // Spring 自动 OPTIONS 应答的 `Allow`（`POST,OPTIONS` 等）是线上契约本身，
    // 不得按 405 的字母序 `", "` 口径重排，更不能按「非 405 剥离」移除。
    if response.extensions().get::<SpringAutoOptions>().is_some() {
        return response;
    }
    normalize_allow_headers(response.status(), response.headers_mut());
    response
}

fn normalize_allow_headers(status: StatusCode, headers: &mut HeaderMap) {
    if status != StatusCode::METHOD_NOT_ALLOWED {
        headers.remove(header::ALLOW);
        return;
    }
    if !headers.contains_key(header::ALLOW) {
        return;
    }
    let mut methods: Vec<String> = headers
        .get_all(header::ALLOW)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|token| token.trim().to_ascii_uppercase())
        .filter(|token| !token.is_empty() && token != "HEAD")
        .collect();
    methods.sort();
    methods.dedup();
    headers.remove(header::ALLOW);
    if !methods.is_empty()
        && let Ok(value) = HeaderValue::from_str(&methods.join(", "))
    {
        headers.insert(header::ALLOW, value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 辅助：某个响应头有且仅有一个值时返回它。
    fn only_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
        let mut values = headers.get_all(name).iter();
        let value = values.next()?.to_str().ok()?;
        if values.next().is_some() {
            return None;
        }
        Some(value)
    }

    /// 辅助：构造指定状态码与 content-type 的空体响应。
    fn plain(status: StatusCode, content_type: Option<&str>) -> Response {
        let mut response = Response::builder()
            .status(status)
            .body(Body::empty())
            .unwrap();
        if let Some(mime) = content_type {
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_str(mime).unwrap());
        }
        response
    }

    /// 错误体的键序与取值对齐 Spring Boot 2.3 `BasicErrorController`。
    #[test]
    fn spring_error_body_matches_basic_error_controller_shape() {
        let body = spring_error_body(StatusCode::NOT_FOUND, "/api/__missing__");
        let prefix = "{\"timestamp\":\"";
        let Some(rest) = body.strip_prefix(prefix) else {
            panic!("body must start with the timestamp key: {body}");
        };
        let (timestamp, tail) = rest.split_once('"').expect("timestamp is quoted");
        assert_eq!(
            tail,
            ",\"status\":404,\"error\":\"Not Found\",\"message\":\"\",\"path\":\"/api/__missing__\"}"
        );

        // Jackson 默认格式：ISO-8601、恰好 3 位毫秒、UTC 偏移 `+00:00`。
        assert_eq!(timestamp.len(), 29, "unexpected timestamp: {timestamp}");
        assert!(
            timestamp.ends_with("+00:00"),
            "unexpected timestamp: {timestamp}"
        );
        chrono::DateTime::parse_from_str(timestamp, "%Y-%m-%dT%H:%M:%S%.3f%:z")
            .unwrap_or_else(|e| panic!("timestamp is not ISO-8601: {e}"));
    }

    /// `error` 取 Spring 的 reason phrase，`status` / `message` / `path` 原样。
    #[test]
    fn spring_error_reason_phrase_follows_status() {
        let cases = [
            (StatusCode::BAD_REQUEST, "Bad Request"),
            (StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed"),
            (StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported Media Type"),
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        ];
        for (status, reason) in cases {
            let error = spring_error(status, "/x");
            assert_eq!(error.error, reason);
            assert_eq!(error.status, status.as_u16());
            assert_eq!(error.message, "");
            assert_eq!(error.path, "/x");
        }
    }

    /// 端点未声明缓存指令 → 写入 Spring 的禁缓存三件套（取值逐一对齐
    /// `CacheControlHeadersWriter`）。
    #[test]
    fn cache_headers_insert_the_trio_when_nothing_is_declared() {
        let mut headers = HeaderMap::new();
        apply_cache_headers(StatusCode::OK, &mut headers);

        assert_eq!(headers.len(), 3);
        assert_eq!(
            only_header(&headers, "cache-control"),
            Some("no-cache, no-store, max-age=0, must-revalidate")
        );
        assert_eq!(only_header(&headers, "pragma"), Some("no-cache"));
        assert_eq!(only_header(&headers, "expires"), Some("0"));
    }

    /// 整组判定：端点已声明三者任一，三件全不写（/oauth/token 的
    /// `Cache-Control: no-store` + `Pragma: no-cache` 因此不会被补 `Expires`）。
    #[test]
    fn cache_trio_is_skipped_as_a_group_once_any_is_declared() {
        for (name, value) in [
            (header::CACHE_CONTROL, "no-store"),
            (header::PRAGMA, "no-cache"),
            (header::EXPIRES, "0"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
            headers.insert(&name, HeaderValue::from_static(value));
            apply_cache_headers(StatusCode::OK, &mut headers);

            assert_eq!(only_header(&headers, name.as_str()), Some(value));
            for (other, _) in CACHE_HEADERS {
                if other != name {
                    assert!(
                        !headers.contains_key(&other),
                        "{other} must not be added when {name} is declared"
                    );
                }
            }
            // 其它响应头原样保留。
            assert_eq!(only_header(&headers, "x-frame-options"), Some("DENY"));
        }
    }

    /// 304 Not Modified 不写禁缓存三件套（Spring 同款例外）。
    #[test]
    fn cache_trio_is_skipped_on_not_modified() {
        let mut headers = HeaderMap::new();
        apply_cache_headers(StatusCode::NOT_MODIFIED, &mut headers);

        assert!(headers.is_empty());
    }

    /// 框架拒绝判定表：axum 的纯文本 400/405/415/422 命中（422 → 400），
    /// 其它状态码或带类型的响应不命中。
    #[test]
    fn spring_status_only_matches_plain_framework_rejections() {
        // (axum 状态码, content-type, 改写后的 Spring 状态码)
        let cases: &[(u16, Option<&str>, Option<u16>)] = &[
            (422, None, Some(400)),
            (422, Some("text/plain; charset=utf-8"), Some(400)),
            (400, Some("text/plain; charset=utf-8"), Some(400)),
            (405, None, Some(405)),
            (415, Some("text/plain; charset=utf-8"), Some(415)),
            // 不命中：已带类型（业务 JSON 错误体、OAuth 错误体）。
            (400, Some("application/json"), None),
            (400, Some("application/json; charset=utf-8"), None),
            (405, Some("text/html"), None),
            (422, Some("application/problem+json"), None),
            // 不命中：其它状态码一律原样放行（含 401/403/408）。
            (401, None, None),
            (401, Some("text/plain; charset=utf-8"), None),
            (403, None, None),
            (408, None, None),
            (413, Some("text/plain; charset=utf-8"), None),
            (404, Some("text/plain; charset=utf-8"), None),
            (500, Some("text/plain; charset=utf-8"), None),
            (200, Some("text/plain; charset=utf-8"), None),
            (101, None, None),
        ];
        for &(status, content_type, expected) in cases {
            let status = StatusCode::from_u16(status).unwrap();
            let expected = expected.map(|code| StatusCode::from_u16(code).unwrap());
            assert_eq!(
                spring_status(&plain(status, content_type)),
                expected,
                "unexpected decision for {status} / {content_type:?}"
            );
        }
    }

    /// 辅助：读出响应体文本。
    async fn text_of(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// 改写命中（422 纯文本 → Spring 400）：content-type 换成 JSON，旧分帧头
    /// 作废，其余响应头保留，响应体是 Spring 错误体。
    #[tokio::test]
    async fn rewrite_rejection_turns_plain_422_into_spring_400() {
        let response = Response::builder()
            .status(StatusCode::UNPROCESSABLE_ENTITY)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(header::CONTENT_LENGTH, "5")
            .header("x-trace", "abc")
            .body(Body::from("nope!"))
            .unwrap();

        let response = rewrite_rejection(response, &axum::http::Method::POST, "/api/x").await;

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let headers = response.headers();
        assert_eq!(content_type(headers), Some("application/json"));
        assert!(!headers.contains_key(header::CONTENT_LENGTH));
        assert!(!headers.contains_key(header::TRANSFER_ENCODING));
        assert_eq!(only_header(headers, "x-trace"), Some("abc"));

        // The body carries the current time, so compare it field by field
        // instead of against a freshly generated string: two calls may land in
        // different milliseconds (and do on some platforms).
        let body: serde_json::Value =
            serde_json::from_str(&text_of(response).await).expect("spring error body is JSON");
        assert_eq!(body["status"], serde_json::json!(400));
        assert_eq!(body["error"], "Bad Request");
        assert_eq!(body["message"], "");
        assert_eq!(body["path"], "/api/x");
        let timestamp = body["timestamp"].as_str().expect("timestamp is a string");
        assert!(
            chrono::DateTime::parse_from_rfc3339(timestamp).is_ok(),
            "timestamp is ISO-8601: {timestamp}"
        );
    }

    /// 改写命中（405）：状态码与 `Allow` 保留，空体换成 Spring 错误体。
    #[tokio::test]
    async fn rewrite_rejection_keeps_405_status_and_allow_header() {
        let response = Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET")
            .body(Body::empty())
            .unwrap();

        let response = rewrite_rejection(response, &axum::http::Method::POST, "/health").await;

        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(only_header(response.headers(), "allow"), Some("GET"));
        let body = text_of(response).await;
        let tail = body
            .find(",\"status\":")
            .expect("status key follows timestamp");
        assert_eq!(
            &body[tail..],
            ",\"status\":405,\"error\":\"Method Not Allowed\",\"message\":\"\",\"path\":\"/health\"}"
        );
    }

    /// 未命中：响应原样返回——状态码、全部响应头（含 content-length）与
    /// 响应体逐字节不变，响应体不会被读取后重组。
    #[tokio::test]
    async fn rewrite_rejection_leaves_non_rejections_untouched() {
        let cases = [
            (StatusCode::OK, "application/json", "{\"ok\":true}"),
            (
                StatusCode::BAD_REQUEST,
                "application/json",
                "{\"error\":\"invalid_request\"}",
            ),
            (
                StatusCode::UNAUTHORIZED,
                "text/plain; charset=utf-8",
                "no token",
            ),
            (StatusCode::REQUEST_TIMEOUT, "", ""),
        ];
        for (status, content_type_value, text) in cases {
            let mut builder = Response::builder()
                .status(status)
                .header(header::CONTENT_LENGTH, text.len());
            if !content_type_value.is_empty() {
                builder = builder.header(header::CONTENT_TYPE, content_type_value);
            }
            let response = builder.body(Body::from(text)).unwrap();

            let response = rewrite_rejection(response, &axum::http::Method::GET, "/x").await;

            assert_eq!(response.status(), status);
            let length = text.len().to_string();
            assert_eq!(
                only_header(response.headers(), "content-length"),
                Some(length.as_str())
            );
            let expected_mime = content_type_value
                .split(';')
                .next()
                .filter(|mime| !mime.is_empty());
            assert_eq!(content_type(response.headers()), expected_mime);
            assert_eq!(text_of(response).await, text);
        }
    }

    /// `Vary` 覆盖判定：大小写、逗号列表、多值与 `*` 通配。
    #[test]
    fn vary_contains_handles_lists_case_and_wildcard() {
        let mut headers = HeaderMap::new();
        assert!(!vary_contains(&headers, "origin"));

        for vary in ["Origin", "origin", "accept-encoding, ORIGIN", "*"] {
            let mut headers = HeaderMap::new();
            headers.insert(header::VARY, HeaderValue::from_str(vary).unwrap());
            assert!(
                vary_contains(&headers, "origin"),
                "{vary} must cover origin"
            );
        }

        headers = HeaderMap::new();
        headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
        headers.append(header::VARY, HeaderValue::from_static("origin"));
        assert!(vary_contains(&headers, "origin"));

        headers = HeaderMap::new();
        headers.insert(
            header::VARY,
            HeaderValue::from_static("accept-encoding, accept-language"),
        );
        assert!(!vary_contains(&headers, "origin"));
    }

    /// 网关错误体键序与取值对齐 Spring Cloud Gateway（WebFlux）：
    /// `timestamp`, `path`, `status`, `error`, `message`, `requestId`。
    #[test]
    fn gateway_error_body_matches_webflux_shape() {
        let body = gateway_error_body(StatusCode::BAD_REQUEST, "/ws/");
        let prefix = "{\"timestamp\":\"";
        let rest = body
            .strip_prefix(prefix)
            .unwrap_or_else(|| panic!("body must start with timestamp: {body}"));
        let (timestamp, tail) = rest.split_once('"').expect("timestamp is quoted");
        assert_eq!(timestamp.len(), 29, "unexpected timestamp: {timestamp}");
        assert!(timestamp.ends_with("+00:00"));

        let mid = ",\"path\":\"/ws/\",\"status\":400,\"error\":\"Bad Request\",\"message\":\"\",\"requestId\":\"";
        let rest = tail
            .strip_prefix(mid)
            .unwrap_or_else(|| panic!("unexpected middle keys/values: {tail}"));
        let req_id = rest
            .strip_suffix("\"}")
            .unwrap_or_else(|| panic!("unexpected suffix: {rest}"));
        assert_eq!(req_id.len(), 11, "requestId must be 8-2 hex: {req_id}");
        assert_eq!(&req_id[8..9], "-");
        assert!(
            req_id[..8]
                .bytes()
                .chain(req_id[9..].bytes())
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "requestId must be lowercase hex: {req_id}"
        );
    }

    /// 未路由路径的网关 404：`message` 序列化为 JSON `null`（而非空串），带
    /// `GatewayGenerated` 标记，保留定长 body，带 Spring 安全头，无 `Date` / `Vary`。
    #[tokio::test]
    async fn gateway_not_found_response_has_null_message_and_gateway_marker() {
        let res = gateway_not_found_response("/does%20not%20exist");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(res.extensions().get::<GatewayGenerated>().is_some());
        assert!(res.body().size_hint().exact().is_some());
        assert!(!res.headers().contains_key(header::DATE));
        assert!(!res.headers().contains_key(header::VARY));
        assert_eq!(
            only_header(res.headers(), "content-type"),
            Some("application/json")
        );

        let body = text_of(res).await;
        let rest = body
            .strip_prefix("{\"timestamp\":\"")
            .unwrap_or_else(|| panic!("body must start with timestamp: {body}"));
        let (_timestamp, tail) = rest.split_once('"').expect("timestamp is quoted");
        let mid = ",\"path\":\"/does%20not%20exist\",\"status\":404,\"error\":\"Not Found\",\"message\":null,\"requestId\":\"";
        let rest = tail
            .strip_prefix(mid)
            .unwrap_or_else(|| panic!("unexpected middle keys/values: {tail}"));
        let req_id = rest
            .strip_suffix("\"}")
            .unwrap_or_else(|| panic!("unexpected suffix: {rest}"));
        assert_eq!(req_id.len(), 11, "requestId must be 8-2 hex: {req_id}");
        assert_eq!(&req_id[8..9], "-");
    }

    /// `spring_not_found_response`：api-core 侧 404 带三条独立 `Vary` 头且不标
    /// `GatewayGenerated`（由外层补 `Date` 与 chunked 分帧）。
    #[test]
    fn spring_not_found_response_sets_three_vary_lines_without_gateway_marker() {
        let res = spring_not_found_response("/v3/does-not-exist");
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(res.extensions().get::<GatewayGenerated>().is_none());
        let vary: Vec<&str> = res
            .headers()
            .get_all(header::VARY)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(
            vary,
            [
                "Origin",
                "Access-Control-Request-Method",
                "Access-Control-Request-Headers",
            ]
        );
    }

    /// `gateway_error_response` 显式携带 Spring Security 5.3 安全头与禁缓存三件套，
    /// 不带 `Vary`，并标 `GatewayGenerated`。
    #[test]
    fn gateway_error_response_sets_spring_headers_without_vary() {
        let res = gateway_error_response(StatusCode::BAD_REQUEST, "/ws/");
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert!(res.extensions().get::<GatewayGenerated>().is_some());
        let headers = res.headers();
        assert_eq!(
            only_header(headers, "content-type"),
            Some("application/json")
        );
        assert_eq!(
            only_header(headers, "cache-control"),
            Some("no-cache, no-store, max-age=0, must-revalidate")
        );
        assert_eq!(only_header(headers, "pragma"), Some("no-cache"));
        assert_eq!(only_header(headers, "expires"), Some("0"));
        assert_eq!(
            only_header(headers, "x-content-type-options"),
            Some("nosniff")
        );
        assert_eq!(only_header(headers, "x-frame-options"), Some("DENY"));
        assert_eq!(
            only_header(headers, "x-xss-protection"),
            Some("1 ; mode=block")
        );
        assert_eq!(only_header(headers, "referrer-policy"), Some("no-referrer"));
        assert!(!headers.contains_key(header::VARY));
        assert!(!headers.contains_key(header::DATE));
    }

    /// `apply_date_header`：普通响应补 IMF-fixdate；带 `GatewayGenerated` 标记的
    /// 响应跳过；已有 `Date` 的响应不重复写。
    #[test]
    fn date_header_respects_gateway_marker_and_existing_header() {
        let mut resp = plain(StatusCode::OK, Some("application/json"));
        apply_date_header(&mut resp);
        let date = only_header(resp.headers(), "date").expect("date header added");
        assert!(date.ends_with(" GMT"), "IMF-fixdate expected: {date}");
        assert!(
            chrono::DateTime::parse_from_rfc2822(date).is_ok(),
            "date is valid RFC 2822 / IMF-fixdate: {date}"
        );

        let mut gateway = plain(StatusCode::UNAUTHORIZED, None);
        gateway.extensions_mut().insert(GatewayGenerated);
        apply_date_header(&mut gateway);
        assert!(!gateway.headers().contains_key(header::DATE));

        let mut preset = plain(StatusCode::OK, None);
        preset.headers_mut().insert(
            header::DATE,
            HeaderValue::from_static("Tue, 01 Dec 2026 10:55:00 GMT"),
        );
        apply_date_header(&mut preset);
        assert_eq!(
            only_header(preset.headers(), "date"),
            Some("Tue, 01 Dec 2026 10:55:00 GMT")
        );
    }

    /// `apply_date_header`：1xx 响应（裸 WS 端点 `/ws/{userId}` 的 101 升级在
    /// router() 之内、会经过本层）不得补 `Date`（RFC 9110 §6.6.1，也与 Java 网关
    /// 的 101 实测一致）。
    #[test]
    fn date_header_skips_informational_responses() {
        let mut switching_protocols = plain(StatusCode::SWITCHING_PROTOCOLS, None);
        apply_date_header(&mut switching_protocols);
        assert!(
            !switching_protocols.headers().contains_key(header::DATE),
            "101 must carry no Date"
        );

        let mut early_hints = plain(StatusCode::from_u16(103).unwrap(), None);
        apply_date_header(&mut early_hints);
        assert!(!early_hints.headers().contains_key(header::DATE));
    }

    /// `apply_xss_protection_header`：按组件归属取 Java 侧的字面量——带
    /// `GatewayGenerated` 标记的网关自产响应写 `1 ; mode=block`，其余（api-core
    /// 产出）写 `1; mode=block`，且覆盖 handler 自带的值。
    #[test]
    fn xss_protection_literal_follows_the_generating_component() {
        let mut api_core = plain(StatusCode::OK, Some("application/json"));
        api_core.headers_mut().insert(
            header::X_XSS_PROTECTION,
            HeaderValue::from_static("handler value"),
        );
        apply_xss_protection_header(&mut api_core);
        assert_eq!(
            only_header(api_core.headers(), "x-xss-protection"),
            Some("1; mode=block")
        );

        let mut gateway = plain(StatusCode::FORBIDDEN, None);
        gateway.extensions_mut().insert(GatewayGenerated);
        apply_xss_protection_header(&mut gateway);
        assert_eq!(
            only_header(gateway.headers(), "x-xss-protection"),
            Some("1 ; mode=block")
        );
    }

    /// `normalize_allow_headers`：非 405 一律剥离 `Allow`；405 将全部头行拆分、
    /// 去空白、大写、去空、去掉 axum 为 GET 路由隐式附带的 `HEAD`、排序、去重并以
    /// `", "` 拼回单行（对已规整头幂等）。
    #[test]
    fn normalize_allow_headers_strips_non_405_and_normalizes_405() {
        for status in [
            StatusCode::OK,
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ALLOW, HeaderValue::from_static("GET,HEAD"));
            normalize_allow_headers(status, &mut headers);
            assert!(
                !headers.contains_key(header::ALLOW),
                "{status}: Allow must be stripped"
            );
        }

        // axum 默认格式 -> 去掉隐式 HEAD、排序且 ", " 分隔（Java 实测：405 的 Allow
        // 不列 HEAD，`PUT /system/role/list` -> `Allow: GET`）。
        for (raw, expected) in [
            ("GET,HEAD", Some("GET")),
            ("POST,GET,HEAD", Some("GET, POST")),
            ("POST", Some("POST")),
            ("GET, HEAD, POST", Some("GET, POST")),
            (" post , , delete , POST ", Some("DELETE, POST")),
            ("HEAD", None),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ALLOW, HeaderValue::from_str(raw).unwrap());
            normalize_allow_headers(StatusCode::METHOD_NOT_ALLOWED, &mut headers);
            assert_eq!(
                only_header(&headers, "allow"),
                expected,
                "raw Allow = {raw:?}"
            );
        }

        // 多行 Allow 合并去重为单行。
        let mut multi = HeaderMap::new();
        multi.append(header::ALLOW, HeaderValue::from_static("post, get"));
        multi.append(header::ALLOW, HeaderValue::from_static("HEAD, GET, "));
        normalize_allow_headers(StatusCode::METHOD_NOT_ALLOWED, &mut multi);
        assert_eq!(only_header(&multi, "allow"), Some("GET, POST"));

        // 全空 token -> 移除头；原本无 Allow -> 保持无头。
        let mut empty_tokens = HeaderMap::new();
        empty_tokens.insert(header::ALLOW, HeaderValue::from_static(" , , "));
        normalize_allow_headers(StatusCode::METHOD_NOT_ALLOWED, &mut empty_tokens);
        assert!(!empty_tokens.contains_key(header::ALLOW));

        let mut missing = HeaderMap::new();
        normalize_allow_headers(StatusCode::METHOD_NOT_ALLOWED, &mut missing);
        assert!(!missing.contains_key(header::ALLOW));
    }

    /// `apply_chunked_json`：非网关产出的非空 JSON（含 `;charset=UTF-8`）剥离
    /// `Content-Length` 并转为无定长流且字节不变；网关自产 JSON、非 JSON、空体
    /// 与 1xx/204/304 均原样保留。
    #[tokio::test]
    async fn apply_chunked_json_streams_router_json_and_skips_others() {
        for mime in ["application/json", "application/json;charset=UTF-8"] {
            let payload = "{\"ok\":true}";
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::CONTENT_LENGTH, payload.len())
                .body(Body::from(payload))
                .unwrap();

            apply_chunked_json(&mut resp);

            assert!(
                !resp.headers().contains_key(header::CONTENT_LENGTH),
                "{mime}: Content-Length must be removed"
            );
            assert!(
                resp.body().size_hint().exact().is_none(),
                "{mime}: body must be unsized stream for chunked framing"
            );
            assert_eq!(text_of(resp).await, payload);
        }

        // 网关自产 JSON（GatewayGenerated）：保留 Content-Length 与定长 body。
        let payload = "{\"status\":404}";
        let mut gateway_json = Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, payload.len())
            .body(Body::from(payload))
            .unwrap();
        gateway_json.extensions_mut().insert(GatewayGenerated);
        apply_chunked_json(&mut gateway_json);
        assert_eq!(
            only_header(gateway_json.headers(), "content-length"),
            Some("14")
        );
        assert_eq!(gateway_json.body().size_hint().exact(), Some(14));

        // 路由产出但 Java 上定长分帧的 JSON（FixedLengthJson，/oauth/token 的 POST
        // 应答）：保留 Content-Length 与定长 body。
        let mut fixed_json = Response::builder()
            .status(StatusCode::BAD_REQUEST)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, payload.len())
            .body(Body::from(payload))
            .unwrap();
        fixed_json.extensions_mut().insert(FixedLengthJson);
        apply_chunked_json(&mut fixed_json);
        assert_eq!(
            only_header(fixed_json.headers(), "content-length"),
            Some("14")
        );
        assert_eq!(fixed_json.body().size_hint().exact(), Some(14));

        // 非 JSON（二进制 / 图片 / Prometheus 文本）：不动。
        for mime in [
            "application/octet-stream",
            "image/png",
            "text/plain; version=0.0.4; charset=utf-8",
        ] {
            let mut resp = Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::CONTENT_LENGTH, "4")
                .body(Body::from("data"))
                .unwrap();
            apply_chunked_json(&mut resp);
            assert_eq!(
                only_header(resp.headers(), "content-length"),
                Some("4"),
                "{mime}"
            );
            assert_eq!(resp.body().size_hint().exact(), Some(4), "{mime}");
        }

        // 无响应体状态码（204 / 304 / 101）与空体 JSON：不动。
        for status in [
            StatusCode::SWITCHING_PROTOCOLS,
            StatusCode::NO_CONTENT,
            StatusCode::NOT_MODIFIED,
        ] {
            let mut resp = Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, "2")
                .body(Body::from("{}"))
                .unwrap();
            apply_chunked_json(&mut resp);
            assert_eq!(
                only_header(resp.headers(), "content-length"),
                Some("2"),
                "{status}"
            );
            assert_eq!(resp.body().size_hint().exact(), Some(2), "{status}");
        }

        let mut empty_json = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::empty())
            .unwrap();
        apply_chunked_json(&mut empty_json);
        assert_eq!(
            only_header(empty_json.headers(), "content-length"),
            Some("0")
        );
        assert_eq!(empty_json.body().size_hint().exact(), Some(0));
    }

    /// `apply_cors_vary`：仅带 `Origin` 不再写 `Vary`；预检（含
    /// `Access-Control-Allow-Methods`）写三条独立 `Vary`（不重复）；非预检仅当
    /// 响应实际带 `Access-Control-Allow-Origin` 且请求带 `Origin` 时写
    /// `Vary: origin`；handler 预置的 `Vary` 原样保留不重复。
    #[test]
    fn apply_cors_vary_matches_java_vary_rules() {
        let vary_lines = |headers: &HeaderMap| -> Vec<String> {
            headers
                .get_all(header::VARY)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .map(str::to_owned)
                .collect()
        };

        // 仅请求带 Origin、响应无 CORS 头 -> 不加 Vary。
        let mut plain_with_origin = HeaderMap::new();
        apply_cors_vary(true, &mut plain_with_origin);
        assert!(vary_lines(&plain_with_origin).is_empty());

        // 预检（Origin + Access-Control-Allow-Methods）-> 三条独立 Vary。
        let mut preflight = HeaderMap::new();
        preflight.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET,POST"),
        );
        apply_cors_vary(true, &mut preflight);
        assert_eq!(
            vary_lines(&preflight),
            [
                "Origin",
                "Access-Control-Request-Method",
                "Access-Control-Request-Headers",
            ]
        );

        // 预检响应已有部分 Vary -> 仅补缺失项，不重复。
        let mut preflight_preset = HeaderMap::new();
        preflight_preset.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST"),
        );
        preflight_preset.append(header::VARY, HeaderValue::from_static("Origin"));
        apply_cors_vary(true, &mut preflight_preset);
        assert_eq!(
            vary_lines(&preflight_preset),
            [
                "Origin",
                "Access-Control-Request-Method",
                "Access-Control-Request-Headers",
            ]
        );

        // 预检响应已带全部三条 Vary 或通配 `*` -> 不重复追加。
        let mut preflight_full = HeaderMap::new();
        preflight_full.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST"),
        );
        append_spring_cors_vary(&mut preflight_full);
        apply_cors_vary(true, &mut preflight_full);
        assert_eq!(
            vary_lines(&preflight_full),
            [
                "Origin",
                "Access-Control-Request-Method",
                "Access-Control-Request-Headers",
            ]
        );

        let mut preflight_star = HeaderMap::new();
        preflight_star.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST"),
        );
        preflight_star.insert(header::VARY, HeaderValue::from_static("*"));
        apply_cors_vary(true, &mut preflight_star);
        assert_eq!(vary_lines(&preflight_star), ["*"]);

        // 非预检 + Origin + Access-Control-Allow-Origin -> Vary: origin。
        let mut allowed = HeaderMap::new();
        allowed.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("https://app.example"),
        );
        apply_cors_vary(true, &mut allowed);
        assert_eq!(vary_lines(&allowed), ["origin"]);

        // 无 Origin 请求即使响应带 ACAO（如 /cdn 静态 *）-> 不加 Vary。
        let mut no_origin_acao = HeaderMap::new();
        no_origin_acao.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        apply_cors_vary(false, &mut no_origin_acao);
        assert!(vary_lines(&no_origin_acao).is_empty());

        // handler 已设三条 Vary（如 api-core 404）+ Origin + ACAO -> 不重复追加。
        let mut handler_vary = HeaderMap::new();
        append_spring_cors_vary(&mut handler_vary);
        handler_vary.insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("https://app.example"),
        );
        apply_cors_vary(true, &mut handler_vary);
        assert_eq!(
            vary_lines(&handler_vary),
            [
                "Origin",
                "Access-Control-Request-Method",
                "Access-Control-Request-Headers",
            ]
        );
    }

    /// 真预检判定：`OPTIONS` 且 `Origin` 与 `Access-Control-Request-Method`
    /// 两头齐备；缺任一头、方法不是 OPTIONS、或两头齐备但方法非 OPTIONS 均否。
    #[test]
    fn preflight_detection_requires_options_and_both_cors_headers() {
        let headers = |origin: bool, acrm: bool| {
            let mut h = HeaderMap::new();
            if origin {
                h.insert(
                    header::ORIGIN,
                    HeaderValue::from_static("https://app.example"),
                );
            }
            if acrm {
                h.insert(
                    header::ACCESS_CONTROL_REQUEST_METHOD,
                    HeaderValue::from_static("POST"),
                );
            }
            h
        };

        assert!(is_cors_preflight(&Method::OPTIONS, &headers(true, true)));
        // 只带其一：按 bare OPTIONS 处理（Java 同口径）。
        assert!(!is_cors_preflight(&Method::OPTIONS, &headers(true, false)));
        assert!(!is_cors_preflight(&Method::OPTIONS, &headers(false, true)));
        assert!(!is_cors_preflight(&Method::OPTIONS, &HeaderMap::new()));
        // 非 OPTIONS 方法即使两头齐备也不是预检。
        assert!(!is_cors_preflight(&Method::POST, &headers(true, true)));
        // `Access-Control-Request-Method: OPTIONS` 同样按预检处理（按头存在性判定）。
        let mut acrm_options = HeaderMap::new();
        acrm_options.insert(
            header::ORIGIN,
            HeaderValue::from_static("https://app.example"),
        );
        acrm_options.insert(
            header::ACCESS_CONTROL_REQUEST_METHOD,
            HeaderValue::from_static("OPTIONS"),
        );
        assert!(is_cors_preflight(&Method::OPTIONS, &acrm_options));
    }

    /// bare OPTIONS 撞出的 405（带 Allow）在服务边界改写为 Spring 自动 OPTIONS
    /// 应答：200 + `Allow: POST,OPTIONS`、空体、`Content-Length: 0`、无
    /// `Content-Type`，带 `SpringAutoOptions` 标记；`normalize_allow_header`
    /// 见标记保留 `Allow`（`POST,OPTIONS` 是声明序线上契约，不得重排/剥离）。
    /// 已有的 `Date`（内层 `date_header` 在 405 上补的）原样保留。
    #[test]
    fn bare_options_405_is_converted_to_spring_auto_options() {
        let mut response = Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "POST")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::empty())
            .unwrap();
        apply_date_header(&mut response);

        let response = spring_auto_options_response(response);

        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.extensions().get::<SpringAutoOptions>().is_some());
        assert!(
            response.extensions().get::<GatewayGenerated>().is_none(),
            "automatic OPTIONS is api-core-origin: no GatewayGenerated marker"
        );
        let headers = response.headers();
        assert_eq!(only_header(headers, "allow"), Some("POST,OPTIONS"));
        assert_eq!(only_header(headers, "content-length"), Some("0"));
        assert!(!headers.contains_key(header::CONTENT_TYPE));
        assert!(headers.contains_key(header::DATE));
        assert_eq!(response.body().size_hint().exact(), Some(0));

        // 服务级规整不碰带标记的应答；对照组：无标记的 200 带 Allow 会被剥离。
        let normalized = normalize_allow_header(response);
        assert_eq!(
            only_header(normalized.headers(), "allow"),
            Some("POST,OPTIONS")
        );
        let unmarked = Response::builder()
            .status(StatusCode::OK)
            .header(header::ALLOW, "POST,OPTIONS")
            .body(Body::empty())
            .unwrap();
        let unmarked = normalize_allow_header(unmarked);
        assert!(!unmarked.headers().contains_key(header::ALLOW));
    }

    /// GET-only 路由的 axum `Allow` 是 `GET,HEAD`：追加后 `GET,HEAD,OPTIONS`，
    /// 与 Java 自动 OPTIONS 同形（声明序、无空格，不按 405 的字母序重排）。
    #[test]
    fn auto_options_appends_options_in_declaration_order() {
        let get_only = Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET,HEAD")
            .body(Body::empty())
            .unwrap();
        let converted = spring_auto_options_response(get_only);
        assert_eq!(converted.status(), StatusCode::OK);
        assert_eq!(
            only_header(converted.headers(), "allow"),
            Some("GET,HEAD,OPTIONS")
        );

        // 已带 OPTIONS（如 `any(...)` 全方法路由不会再 405，防御性去重不追加）。
        let with_options = Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET,OPTIONS")
            .body(Body::empty())
            .unwrap();
        let converted = spring_auto_options_response(with_options);
        assert_eq!(
            only_header(converted.headers(), "allow"),
            Some("GET,OPTIONS")
        );
    }

    /// 未配置白名单时的预检拒绝：`/api` 401 + 裸 `Bearer`（无 `Vary`），其余
    /// 403 + 三条独立 `Vary`；两者都是网关自产形状（安全头 + 禁缓存三件套、
    /// 空体、`GatewayGenerated` 标记、无 `Date`）。
    #[test]
    fn preflight_rejection_splits_401_api_and_403_with_vary() {
        for path in ["/api", "/api/does-not-exist", "/api/area/get/list"] {
            let res = gateway_preflight_rejection(path);
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(
                only_header(res.headers(), "www-authenticate"),
                Some("Bearer"),
                "{path}"
            );
            assert!(
                !res.headers().contains_key(header::VARY),
                "{path}: 401 preflight carries no Vary"
            );
            assert_gateway_shape(&res, path);
        }

        for path in [
            "/system/role/list",
            "/does-not-exist",
            "/",
            "/ws/",
            "/health",
        ] {
            let res = gateway_preflight_rejection(path);
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{path}");
            assert!(
                res.headers().get(header::WWW_AUTHENTICATE).is_none(),
                "{path}"
            );
            let vary: Vec<&str> = res
                .headers()
                .get_all(header::VARY)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .collect();
            assert_eq!(
                vary,
                [
                    "Origin",
                    "Access-Control-Request-Method",
                    "Access-Control-Request-Headers",
                ],
                "{path}"
            );
            assert_gateway_shape(&res, path);
        }
    }

    /// 预检拒绝的公共形状：空体、Spring Security 安全头 + 禁缓存三件套、
    /// `GatewayGenerated` 标记、无 `Date` / 无 `Content-Type`。
    fn assert_gateway_shape(res: &Response, path: &str) {
        assert!(
            res.extensions().get::<GatewayGenerated>().is_some(),
            "{path}"
        );
        assert!(
            res.headers().get(header::DATE).is_none(),
            "{path}: gateway-generated preflight rejection carries no Date"
        );
        assert!(res.headers().get(header::CONTENT_TYPE).is_none(), "{path}");
        assert_eq!(res.body().size_hint().exact(), Some(0), "{path}");
        for (name, value) in [
            ("x-content-type-options", "nosniff"),
            ("x-frame-options", "DENY"),
            ("x-xss-protection", "1 ; mode=block"),
            ("referrer-policy", "no-referrer"),
            (
                "cache-control",
                "no-cache, no-store, max-age=0, must-revalidate",
            ),
            ("pragma", "no-cache"),
            ("expires", "0"),
        ] {
            assert_eq!(
                only_header(res.headers(), name),
                Some(value),
                "{path}: header {name}"
            );
        }
    }
}
