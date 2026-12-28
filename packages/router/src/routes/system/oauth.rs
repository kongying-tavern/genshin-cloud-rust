//! `/oauth/token`（Java：Spring Security OAuth2 的 `TokenEndpoint`）的线协议层：
//! 参数来源、客户端鉴权、grant / scope 校验的顺序与文案、各类应答的状态码 / 头 /
//! 分帧，全部按 Java 实测口径（2026-12-02 逐项并排比对）编写。
//!
//! 请求处理顺序（Java 过滤器链 → 端点）：
//! 1. `Authorization` 是 Bearer 时先过资源服务器（令牌无效 → 网关式 401 空体）；
//!    令牌有效也不当作客户端凭据，继续走下一步；
//! 2. 客户端鉴权——请求参数带 `client_id` 时走参数通道（优先于 Basic 头），否则
//!    解析 Basic 头；都没有 → 401 + Spring Boot 错误体 + Basic challenge，Basic
//!    头存在但解不出 / 凭据无效 → 302 跳转 `/login`（表单登录的 failure handler）；
//! 3. 方法校验（非 GET / POST / HEAD → 405 + `Allow: GET, POST`）；
//! 4. `grant_type` 缺省 → `Missing grant type`，不支持 → `Unsupported grant type: <值>`；
//! 5. scope 校验（早于各 grant 自己的凭据校验）；
//! 6. 各 grant：password / client_credentials / refresh_token。
//!
//! 分帧：端点自己写出的 JSON（令牌、OAuth2 错误体）在 Java 的 POST 应答上以
//! `Content-Length` 定长，GET 应答与 Spring Boot 默认错误体（401 / 405）仍是
//! chunked——由 [`framework::FixedLengthJson`] 标记表达。

use base64::Engine as _;
use std::{collections::HashMap, net::SocketAddr};

use axum::{
    extract::{ConnectInfo, Json, Multipart, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::framework;
use crate::middlewares::{ExtractIP, ExtractUserAgent, authenticate_request_parts};
use _functions::functions::system::oauth::{
    AuthenticatedClient, ClientCredentials, ClientCredentialsChannel, OauthClientAuthError,
    authenticate_oauth_client, oauth_client_credentials, oauth_password_login, oauth_refresh,
};
use _utils::errors::DomainError;

/// 本端点支持的 grant（Java 注册了 password / client_credentials / refresh_token
/// 三个 TokenGranter）。
const SUPPORTED_GRANTS: [&str; 3] = ["password", "client_credentials", "refresh_token"];

/// 令牌端点客户端鉴权的 realm（Spring `AuthorizationServerSecurityConfigurer`
/// 的默认值 `oauth2/client`）。
const REALM: &str = "oauth2/client";

/// `WWW-Authenticate: Basic realm="oauth2/client"`——`BasicAuthenticationEntryPoint`
/// 的输出（未携带客户端凭据，或凭据无效时随 302 一并出现）。
const BASIC_CHALLENGE: &str = "Basic realm=\"oauth2/client\"";

/// `/oauth/token` 方法不匹配时的 `Allow`（Java 实测 `GET, POST`：405 的 Allow 不列
/// 隐式的 HEAD）。
const TOKEN_ALLOW_HEADER: &str = "GET, POST";

/// 令牌端点的错误响应：Spring OAuth2 错误体
/// （`{"error": …, "error_description": …}`）或 Spring Boot 默认错误体，外加该
/// 响应在 Java 侧附带的头。
///
/// OAuth2 错误体的 Content-Type 一律 `application/json`：Spring 的
/// `DefaultOAuth2ExceptionRenderer` 按内容协商选 Jackson 转换器的默认媒体类型（不带
/// charset），与成功响应显式写的 `application/json;charset=UTF-8` 不同——这是 Java
/// 的实测行为，不是笔误。
pub struct OAuthError {
    status: StatusCode,
    /// 已序列化的 JSON 文本：Spring Boot 默认错误体经
    /// [`framework::spring_error_body`] 构造以保持 Java 键序
    /// （`timestamp`, `status`, `error`, `message`, `path`）；OAuth2 错误体本身已是
    /// Java 键序（`error`, `error_description`, `scope`）。
    body: String,
    /// OAuth2 错误体带 `Cache-Control: no-store` / `Pragma: no-cache`（Spring
    /// `handleOAuth2Exception` 对每个响应都设）。Spring Boot 默认错误体不带：
    /// Java 上它由 Spring Security 响应头层补齐禁缓存三件套，本仓库由全局响应头层
    /// 负责。
    no_store: bool,
    www_authenticate: Option<HeaderValue>,
    allow: Option<HeaderValue>,
    /// 端点自己写出的 JSON：Java 的 POST 应答以 `Content-Length` 定长分帧。
    fixed_length: bool,
}

impl IntoResponse for OAuthError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )],
            self.body,
        )
            .into_response();
        let headers = response.headers_mut();
        if self.no_store {
            headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
        }
        if let Some(value) = self.www_authenticate {
            headers.insert(header::WWW_AUTHENTICATE, value);
        }
        if let Some(value) = self.allow {
            headers.insert(header::ALLOW, value);
        }
        if self.fixed_length {
            response.extensions_mut().insert(framework::FixedLengthJson);
        }
        response
    }
}

/// OAuth2 错误体：JSON 体 `{"error": "...", "error_description": "..."}`
/// （Spring OAuth2 契约；前端 axios 按 `error_description` 提取文案）。
fn oauth_error(code: StatusCode, error: &str, description: &str) -> OAuthError {
    OAuthError {
        status: code,
        body: serde_json::json!({
            "error": error,
            "error_description": description,
        })
        .to_string(),
        no_store: true,
        www_authenticate: None,
        allow: None,
        fixed_length: true,
    }
}

/// 401 的 OAuth2 错误体：除 JSON 体外，`WWW-Authenticate` 也带上同一份错误摘要
/// （Java `OAuth2AuthenticationEntryPoint`：`Bearer error="…", error_description="…"`，
/// 不带 `error_uri`）。
fn oauth_error_with_challenge(code: StatusCode, error: &str, description: &str) -> OAuthError {
    let mut error_response = oauth_error(code, error, description);
    if let Ok(value) = HeaderValue::from_str(&format!(
        "Bearer error=\"{error}\", error_description=\"{description}\""
    )) {
        error_response.www_authenticate = Some(value);
    }
    error_response
}

/// scope 含客户端未登记的项：`invalid_scope`，文案列出未登记项，响应体另带客户端
/// 登记的 scope 原串（无 challenge）。
fn invalid_scope(client: &AuthenticatedClient, unknown: &[&str]) -> OAuthError {
    invalid_scope_error(unknown, client.registered_scope())
}

fn invalid_scope_error(unknown: &[&str], registered_scope: &str) -> OAuthError {
    let description = format!("Invalid scope: {}", unknown.join(","));
    let mut error_response = oauth_error(StatusCode::BAD_REQUEST, "invalid_scope", &description);
    error_response.body = serde_json::json!({
        "error": "invalid_scope",
        "error_description": description,
        "scope": registered_scope,
    })
    .to_string();
    error_response
}

/// 未携带客户端凭据（或只带了一个有效 Bearer 令牌）：401 + Spring Boot 默认错误体
/// + Basic challenge（`BasicAuthenticationEntryPoint` → `sendError(401)`）。
fn client_auth_required(path: &str) -> OAuthError {
    OAuthError {
        status: StatusCode::UNAUTHORIZED,
        body: framework::spring_error_body(StatusCode::UNAUTHORIZED, path),
        no_store: false,
        www_authenticate: Some(HeaderValue::from_static(BASIC_CHALLENGE)),
        allow: None,
        fixed_length: false,
    }
}

/// 参数通道的 challenge 前缀：`OAuth2AuthenticationEntryPoint`（`typeName = "Form"`）
/// 把 `Form realm=…` 与错误摘要并排写进 `WWW-Authenticate`。
fn form_challenge(error: &str, description: &str) -> Option<HeaderValue> {
    HeaderValue::from_bytes(
        format!("Form realm=\"{REALM}\", error=\"{error}\", error_description=\"{description}\"")
            .as_bytes(),
    )
    .ok()
}

/// 参数通道：`client_id` 在客户端表里不存在（或已逻辑删除）。Java 在该通道以
/// `{"error":"unauthorized","error_description":"客户端不存在"}` 作答——文案是中文，
/// challenge 头里同样原样写出（非 ASCII 字节）。
fn client_unknown() -> OAuthError {
    let mut error_response = oauth_error(StatusCode::UNAUTHORIZED, "unauthorized", "客户端不存在");
    error_response.www_authenticate = form_challenge("unauthorized", "客户端不存在");
    error_response
}

/// 参数通道：客户端存在但密钥错误 / 缺省（Java 的 `Bad client credentials`）。
fn client_auth_invalid_form() -> OAuthError {
    let mut error_response = oauth_error(
        StatusCode::UNAUTHORIZED,
        "invalid_client",
        "Bad client credentials",
    );
    error_response.www_authenticate = form_challenge("invalid_client", "Bad client credentials");
    error_response
}

/// 客户端鉴权通过后的方法不匹配：405 + Spring Boot 默认错误体 + 规整后的 `Allow`。
fn method_not_allowed(path: &str) -> OAuthError {
    OAuthError {
        status: StatusCode::METHOD_NOT_ALLOWED,
        body: framework::spring_error_body(StatusCode::METHOD_NOT_ALLOWED, path),
        no_store: false,
        www_authenticate: None,
        allow: Some(HeaderValue::from_static(TOKEN_ALLOW_HEADER)),
        fixed_length: false,
    }
}

/// 令牌端点的成功响应。Java `TokenEndpoint.getResponse` 显式写
/// `Cache-Control: no-store` / `Pragma: no-cache` / `Content-Type:
/// application/json;charset=UTF-8`，且**不带** `Expires`。
fn token_response(body: impl IntoResponse) -> Response {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json;charset=UTF-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response.extensions_mut().insert(framework::FixedLengthJson);
    response
}

/// Basic 通道的凭据无效（含头解不出）：Spring Security 表单登录的 failure handler
/// 把请求 302 跳转到 `/login`——空体（线上 `Content-Length: 0`、无 `Content-Type`），
/// `WWW-Authenticate: Basic realm=…` 已在失败前写上、随响应一并下发。跳转地址由
/// 请求的 `Host` 头拼出（`http://<Host>/login`，Java 取 `request.getScheme()` +
/// `getServerName()` + 端口）。不带 [`framework::GatewayGenerated`]：它由 api-core
/// 产生，带 `Date`。
fn login_redirect(host: Option<&HeaderValue>) -> Response {
    // Host 头是客户端可写输入（round-13 P3：`Host: evil.example` 会把
    // 302 的 Location 指到外部）。只接受合法的 host[:port] 形态：字母数字、
    // 连字符、点、冒号（IPv6 的 [] 也要放行），其余（含 `/`、`@`、空白、
    // 控制字符）一律回退 localhost。与 Java 的 `getServerName()` 取值语义
    // 一致（取 Host 的 authority 段），但不反射畸形输入。
    let authority = host
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| valid_host_authority(value))
        .unwrap_or("localhost");
    let location = HeaderValue::from_str(&format!("http://{authority}/login"))
        .unwrap_or_else(|_| HeaderValue::from_static("http://localhost/login"));
    Response::builder()
        .status(StatusCode::FOUND)
        .header(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static(BASIC_CHALLENGE),
        )
        .header(header::LOCATION, location)
        .body(axum::body::Body::empty())
        .expect("status and header values are valid")
}

/// 解码 `Authorization: Basic` 的 base64 载荷。Spring `BasicAuthenticationConverter`
/// 用 `Base64.getDecoder()`（标准字母表、不强制补位）；解析失败被当作「未携带
/// 凭据」，这里同样返回 `None`。
/// Host 头的合法形态：host[:port]（含 `[IPv6]`）。拒绝空串、userinfo（`@`）、
/// 路径（`/`）、空白与控制字符。
fn valid_host_authority(value: &str) -> bool {
    if value.is_empty() || value.len() > 255 {
        return false;
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']' | '_'))
}

fn decode_basic_payload(encoded: &str) -> Option<String> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};

    let bytes = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded.trim_end_matches('=')))
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// `Authorization` 头的三种形态。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Credentials {
    /// scheme 是 Basic（大小写不敏感）；值是去空白后的 base64 载荷。
    Basic(String),
    /// scheme 是 Bearer（大小写不敏感）且带非空令牌。
    Bearer,
    /// 没有头、空值，或 scheme 不是 Basic / Bearer，或 Bearer 后面没有令牌。
    None,
}

fn classify_authorization(authorization: Option<&HeaderValue>) -> Credentials {
    let Some(value) = authorization
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Credentials::None;
    };
    let Some((scheme, rest)) = value.split_once(' ') else {
        return Credentials::None;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "basic" => Credentials::Basic(rest.trim().to_owned()),
        "bearer" if !rest.trim().is_empty() => Credentials::Bearer,
        _ => Credentials::None,
    }
}

/// 令牌端点的请求参数视图（servlet `getParameter` 语义）。
///
/// 参数有三个到达通道：query string、`application/x-www-form-urlencoded` 体、
/// `multipart/form-data` 体（前端 FormData 登录）。query 先于表单，同名参数多次
/// 出现取**第一个**（Tomcat `getParameter` 的取值顺序）——实测 `grant_type` 同时
/// 出现在 query 与表单时 Java 取 query 的那个。JSON 体不解析（Java 的
/// `request.getParameter` 同样只认 query 与表单）。
#[derive(Debug, Default)]
struct TokenParams {
    query: HashMap<String, String>,
    form: HashMap<String, String>,
}

impl TokenParams {
    fn get(&self, name: &str) -> Option<String> {
        self.query
            .get(name)
            .or_else(|| self.form.get(name))
            .cloned()
    }
}

/// `+` 视为空格、百分号转义解码；解码失败的片段原样保留。
fn decode_form_component(raw: &str) -> String {
    urlencoding::decode(&raw.replace('+', " "))
        .map(|decoded| decoded.into_owned())
        .unwrap_or_else(|_| raw.to_owned())
}

/// 解析 query string 或 `application/x-www-form-urlencoded` 体：`&` 分隔，`=` 切
/// 键值（没有 `=` 的片段值视为空串），同名键第一次出现生效。空键忽略。
fn parse_urlencoded(input: &str, out: &mut HashMap<String, String>) {
    for pair in input.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode_form_component(key);
        if key.is_empty() {
            continue;
        }
        out.entry(key)
            .or_insert_with(|| decode_form_component(value));
    }
}

/// multipart 体：每个文本字段取一次，同名取第一个。其余通道与解析失败的详情见
/// [`oauth_error`] 的 `invalid_request` 文案。
async fn multipart_fields(
    req: axum::extract::Request,
) -> Result<HashMap<String, String>, OAuthError> {
    use axum::extract::FromRequest;

    let mut fields = HashMap::new();
    let Ok(mut form) = Multipart::from_request(req, &()).await else {
        return Ok(fields);
    };
    while let Some(field) = form.next_field().await.map_err(|err| {
        oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            &format!("Failed to read form field: {err}"),
        )
    })? {
        let name = field
            .name()
            .ok_or_else(|| {
                oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "Field name is required",
                )
            })?
            .to_string();
        let value = field.text().await.map_err(|err| {
            oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("Failed to read form field {name}: {err}"),
            )
        })?;
        fields.entry(name).or_insert(value);
    }
    Ok(fields)
}

/// Basic 通道的凭据：`base64(client_id:client_secret)`，载荷按**第一个** `:` 切分
/// （没有 `:` 时密钥视为空串）。空载荷解出空串（Spring 把它当作一个空 client_id，
/// 查表失败 → 302）；非 base64 / 非 UTF-8 载荷 → `None`——Spring 的
/// `BasicAuthenticationConverter` 解不出时直接放弃该头，请求按「未携带客户端凭据」
/// 处理（401），不是 302。
fn basic_credentials(payload: &str) -> Option<ClientCredentials> {
    let decoded = if payload.is_empty() {
        String::new()
    } else {
        decode_basic_payload(payload)?
    };
    let (client_id, client_secret) = decoded.split_once(':').unwrap_or((decoded.as_str(), ""));
    Some(ClientCredentials {
        client_id: client_id.to_string(),
        client_secret: client_secret.to_string(),
        channel: ClientCredentialsChannel::Basic,
    })
}

/// 参数通道的凭据：`client_id` 去空白（Java `clientId.trim()`），`client_secret`
/// 缺省为空串。
fn param_credentials(client_id: &str, client_secret: Option<String>) -> ClientCredentials {
    ClientCredentials {
        client_id: client_id.trim().to_string(),
        client_secret: client_secret.unwrap_or_default(),
        channel: ClientCredentialsChannel::RequestParameter,
    }
}

/// Basic 通道的客户端鉴权：凭据无效 → 302 跳转（Spring Security 表单登录失败
/// 处理器）。客户端表查询失败同样按无效处理（fail-closed：表缺失 / 连接故障时
/// 绝不能放行），错误链只进服务端日志。
async fn authenticate_basic(
    db: &_database::DatabaseConnectionMap,
    credentials: ClientCredentials,
    host: Option<&HeaderValue>,
) -> Result<AuthenticatedClient, Box<Response>> {
    match authenticate_oauth_client(db, &credentials).await {
        Ok(client) => Ok(client),
        Err(OauthClientAuthError::Lookup(err)) => {
            tracing::error!(
                error = %format!("{err:#}"),
                "oauth client lookup failed; refusing to issue a token"
            );
            Err(Box::new(login_redirect(host)))
        },
        Err(OauthClientAuthError::UnknownClient | OauthClientAuthError::InvalidCredentials) => {
            // 不回显 client_id：它来自不受信的请求，写进日志等于给日志注入入口。
            tracing::warn!(channel = ?credentials.channel, "oauth client authentication failed");
            Err(Box::new(login_redirect(host)))
        },
    }
}

/// 参数通道的客户端鉴权失败 → 与 Java 该通道一致的 401 OAuth2 错误体（见
/// [`client_unknown`] / [`client_auth_invalid_form`]）。客户端表查询失败并入
/// 「未携带凭据」的 401：fail-closed，且不向调用方透露「这个 client_id 存在但
/// 后端出错」。
fn param_channel_rejected(error: OauthClientAuthError, path: &str) -> OAuthError {
    match error {
        OauthClientAuthError::Lookup(err) => {
            tracing::error!(
                error = %format!("{err:#}"),
                "oauth client lookup failed; refusing to issue a token"
            );
            client_auth_required(path)
        },
        OauthClientAuthError::UnknownClient => client_unknown(),
        OauthClientAuthError::InvalidCredentials => client_auth_invalid_form(),
    }
}

#[tracing::instrument(skip(db, req))]
pub async fn oauth(
    State(db): State<crate::routes::SharedDb>,
    ConnectInfo(native_ip): ConnectInfo<SocketAddr>,
    ExtractIP(ip): ExtractIP,
    ExtractUserAgent(user_agent): ExtractUserAgent,
    req: axum::extract::Request,
) -> Response {
    let method = req.method().clone();
    let mut response = match token_endpoint(db.as_ref(), native_ip, ip, user_agent, req).await {
        Ok(response) => response,
        Err(error) => error.into_response(),
    };
    // Java 上只有 POST 的令牌 / 错误 JSON 以 `Content-Length` 定长；GET（含 HEAD）
    // 应答仍是 chunked。
    if method != Method::POST {
        response
            .extensions_mut()
            .remove::<framework::FixedLengthJson>();
    }
    response
}

async fn token_endpoint(
    db: &_database::DatabaseConnectionMap,
    native_ip: SocketAddr,
    extracted_ip: Option<SocketAddr>,
    user_agent: String,
    req: axum::extract::Request,
) -> Result<Response, OAuthError> {
    let ip = extracted_ip.unwrap_or(native_ip);

    let (mut parts, body) = req.into_parts();
    let method = parts.method.clone();
    let host = parts.headers.get(header::HOST).cloned();
    let authorization = parts.headers.get(header::AUTHORIZATION).cloned();
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let path = parts.uri.path().to_string();

    // ① 资源服务器：Bearer 凭据先验令牌。无效（无法解析 / 验签失败 / 过期 / 已
    // 吊销）→ 网关式 401 空体 + `invalid_token` challenge，与受保护路径完全同源；
    // 有效也不当作客户端凭据（Java 上随后仍要求 Basic 或参数通道的客户端鉴权）。
    let credentials = classify_authorization(authorization.as_ref());
    if credentials == Credentials::Bearer
        && let Err(rejection) = authenticate_request_parts(&mut parts).await
    {
        return Ok(*rejection);
    }

    // ② 请求参数：query 先于表单，同名取第一个（见 [`TokenParams`]）。
    let mut params = TokenParams::default();
    if let Some(query) = parts.uri.query() {
        parse_urlencoded(query, &mut params.query);
    }
    let bytes = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .map_err(|err| {
            oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("Failed to read body: {err}"),
            )
        })?;
    if content_type.starts_with("multipart/form-data") {
        let req = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
        params.form = multipart_fields(req).await?;
    } else if content_type.starts_with("application/x-www-form-urlencoded") {
        parse_urlencoded(&String::from_utf8_lossy(&bytes), &mut params.form);
    }
    let param = |name: &str| params.get(name);

    // ②′ 客户端鉴权失败限流（round-7 A-2）：客户端鉴权（尤其对已知
    // client_id 的 bcrypt 校验）是重 CPU 操作且凭据公开，先原子占位。超限
    // 按各通道原本的失败形态响应——Basic 通道 302 /login、参数通道 401——
    // 与坏凭据不可区分，攻击者拿不到限流存在的信号。鉴权成功后全额退还
    // （仅失败消耗配额）。
    //
    // 只有**真正尝试鉴权**的请求计数：不带凭据的请求（无 Authorization、
    // 或只有 Bearer）在 ③/④ 直接 401、根本不碰 bcrypt，让它们占配额等于
    // 给攻击者一条零成本打满他人额度的路径（廉价自伤）。
    let attempts_client_auth =
        param("client_id").is_some() || matches!(credentials, Credentials::Basic(_));
    if attempts_client_auth {
        let attempts = _functions::functions::system::oauth::reserve_client_auth_attempt(ip);
        if attempts > _functions::functions::system::oauth::CLIENT_AUTH_FAIL_LIMIT_PER_MINUTE {
            if param("client_id").is_some() {
                return Err(param_channel_rejected(
                    OauthClientAuthError::InvalidCredentials,
                    &path,
                ));
            }
            return Ok(login_redirect(host.as_ref()));
        }
    }

    // ③ 客户端鉴权。请求参数带 `client_id` → 参数通道（优先于 Basic 头，Java 先跑
    // `ClientCredentialsTokenEndpointFilter`；参数鉴权一旦失败即 401，不会回退到
    // Basic）。
    let client = if let Some(client_id) = param("client_id") {
        let credentials = param_credentials(&client_id, param("client_secret"));
        authenticate_oauth_client(db, &credentials)
            .await
            .map_err(|error| param_channel_rejected(error, &path))?
    } else {
        match credentials {
            Credentials::Basic(payload) => {
                // Basic 头带 scheme 但载荷解不出（非 base64 / 非 UTF-8）→ 与凭据
                // 无效同一出口：302 跳 /login。实测 Java：`Basic !!!not-base64!!!`
                // 是 302；只有裸 `Basic`（没有载荷、split_once(' ') 失败）才算
                // 「未携带凭据」的 401。
                let Some(credentials) = basic_credentials(&payload) else {
                    return Ok(login_redirect(host.as_ref()));
                };
                match authenticate_basic(db, credentials, host.as_ref()).await {
                    Ok(client) => client,
                    Err(redirect) => return Ok(*redirect),
                }
            },
            Credentials::Bearer | Credentials::None => return Err(client_auth_required(&path)),
        }
    };

    // 客户端鉴权成功：退还 ②′ 的占位（仅失败消耗配额）。
    if attempts_client_auth {
        _functions::functions::system::oauth::refund_client_auth_attempt(ip);
    }

    // ④ 方法校验：Java 先在过滤器层完成客户端鉴权，再在 `TokenEndpoint` 拒绝
    // 非允许方法——无凭据的 `DELETE /oauth/token` 因此返回 401 而非 405。
    if !matches!(method, Method::POST | Method::GET | Method::HEAD) {
        return Err(method_not_allowed(&path));
    }

    // ⑤ grant 校验，顺序同 `TokenEndpoint.postAccessToken` → 各 TokenGranter：
    //    缺 grant_type（含空串）→ 不支持的 grant → 该客户端未获授权使用此 grant。
    let grant_type = param("grant_type")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Missing grant type",
            )
        })?;
    if !SUPPORTED_GRANTS.contains(&grant_type.as_str()) {
        return Err(oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            &format!("Unsupported grant type: {grant_type}"),
        ));
    }
    client
        .authorize_grant(&grant_type)
        .map_err(|message| oauth_error(StatusCode::BAD_REQUEST, "unauthorized_client", &message))?;

    // ⑥ scope 校验先于各 grant 自己的凭据校验（实测：密码错误 + 未知 scope 报的是
    // invalid_scope）。
    let scope = param("scope");
    let unknown = client.unknown_scopes(scope.as_deref());
    if !unknown.is_empty() {
        return Err(invalid_scope(&client, &unknown));
    }

    match grant_type.as_str() {
        "password" => {
            // Java `ResourceOwnerPasswordGranter`：`username` 缺省或为空 → 认证器拿到
            // null 主体 → 401 `unauthorized`（"Source bean must be not null."）。
            let Some(username) = param("username").filter(|value| !value.is_empty()) else {
                return Err(oauth_error_with_challenge(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "Source bean must be not null.",
                ));
            };
            // 用户存在而口令错误 / 缺省 → 400 invalid_grant "Bad credentials"（前端据此
            // 映射「账号或密码错误」）。Java 上「用户不存在」是上面那条 401；本仓库
            // 刻意并入 Bad credentials——不区分用户名是否存在，避免用户名枚举。
            let password = param("password").unwrap_or_default();
            let token = oauth_password_login(db, username, password, ip, user_agent.clone())
                .await
                .map_err(|err| {
                    let business =
                        err.chain()
                            .find_map(|cause| match cause.downcast_ref::<DomainError>() {
                                Some(DomainError::Business(message)) => Some(message.clone()),
                                _ => None,
                            });
                    match business {
                        Some(message) if message.contains("Too many failed login attempts") => {
                            tracing::warn!("password grant rate limited");
                            oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", &message)
                        },
                        Some(_) => {
                            tracing::warn!("password grant failed: {err}");
                            oauth_error(StatusCode::BAD_REQUEST, "invalid_grant", "Bad credentials")
                        },
                        None => {
                            tracing::error!("password grant internal error: {err:#}");
                            oauth_error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "server_error",
                                "Internal server error",
                            )
                        },
                    }
                })?;
            // DSP 凭证随登录成功一并下发（Java DspTokenCookieFilter）；客户端模式
            // 没有用户，下方分支不挂钩。先把签发要用的字段取出来，再移进响应体。
            let (token_user_id, token_user_roles) = (token.user_id, token.user_roles.clone());
            let response = token_response(Json(token).into_response());
            Ok(crate::routes::dsp::attach_issue_cookies(
                db,
                ip,
                &user_agent,
                token_user_id,
                &token_user_roles,
                response,
            )
            .await)
        },
        "client_credentials" => {
            // scope 缺省取客户端登记的默认 scope（Java 实测：不带 scope 也签发）。
            let token = oauth_client_credentials(db, ip, scope.clone().unwrap_or_default())
                .await
                .map_err(|err| {
                    let business =
                        err.chain()
                            .find_map(|cause| match cause.downcast_ref::<DomainError>() {
                                Some(DomainError::Business(message)) => Some(message.clone()),
                                _ => None,
                            });
                    match business {
                        Some(message) => {
                            tracing::warn!("client_credentials grant failed: {message}");
                            oauth_error(StatusCode::BAD_REQUEST, "invalid_scope", &message)
                        },
                        None => {
                            tracing::error!("client_credentials grant internal error: {err:#}");
                            oauth_error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "server_error",
                                "Internal server error",
                            )
                        },
                    }
                })?;
            Ok(token_response(Json(token).into_response()))
        },
        "refresh_token" => {
            // Java：refresh_token 缺省 / 空串 / 无法解析，一律 401 invalid_token
            // "Cannot convert access token to JSON"。
            let Some(refresh_token) = param("refresh_token").filter(|value| !value.is_empty())
            else {
                return Err(oauth_error_with_challenge(
                    StatusCode::UNAUTHORIZED,
                    "invalid_token",
                    "Cannot convert access token to JSON",
                ));
            };
            let token = oauth_refresh(db, refresh_token, ip, user_agent.clone())
                .await
                .map_err(|err| {
                    tracing::warn!("refresh grant failed: {err}");
                    oauth_error_with_challenge(
                        StatusCode::UNAUTHORIZED,
                        "invalid_token",
                        "Cannot convert access token to JSON",
                    )
                })?;
            // 刷新 token 同样下发 DSP 凭证（Java：刷新响应带 userRoles，过滤器同一条判断）。
            let (token_user_id, token_user_roles) = (token.user_id, token.user_roles.clone());
            let response = token_response(Json(token).into_response());
            Ok(crate::routes::dsp::attach_issue_cookies(
                db,
                ip,
                &user_agent,
                token_user_id,
                &token_user_roles,
                response,
            )
            .await)
        },
        // 已在上方按 `SUPPORTED_GRANTS` 拦截；此处只为穷尽匹配。
        _ => Err(oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            &format!("Unsupported grant type: {grant_type}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BASIC_CHALLENGE, ClientCredentialsChannel, Credentials, TokenParams, basic_credentials,
        classify_authorization, client_auth_invalid_form, client_auth_required, client_unknown,
        decode_basic_payload, invalid_scope_error, login_redirect, method_not_allowed, oauth_error,
        oauth_error_with_challenge, param_credentials, parse_urlencoded, token_response,
    };
    use axum::{http::HeaderValue, response::IntoResponse};
    use base64::Engine as _;

    fn basic(client_id: &str, client_secret: &str) -> HeaderValue {
        let payload = base64::engine::general_purpose::STANDARD
            .encode(format!("{client_id}:{client_secret}"));
        HeaderValue::from_str(&format!("Basic {payload}")).expect("valid header value")
    }

    fn basic_raw(value: &str) -> HeaderValue {
        HeaderValue::from_str(value).expect("valid header value")
    }

    async fn text_of(response: axum::response::Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// 参数视图：query 先于表单、同名取第一个；`+` 是空格、百分号转义解码；
    /// 没有赋值的片段值视为空串；空键忽略。
    #[test]
    fn token_params_follow_servlet_get_parameter_order() {
        let mut params = TokenParams::default();
        parse_urlencoded(
            "grant_type=password&username=__u__&password=p+w%21&grant_type=refresh_token&flag&=",
            &mut params.query,
        );
        parse_urlencoded(
            "grant_type=client_credentials&username=form",
            &mut params.form,
        );
        assert_eq!(params.get("grant_type").as_deref(), Some("password"));
        assert_eq!(params.get("username").as_deref(), Some("__u__"));
        assert_eq!(params.get("password").as_deref(), Some("p w!"));
        assert_eq!(params.get("flag").as_deref(), Some(""));
        assert_eq!(params.get("missing"), None);
        // 只有表单时取表单。
        assert_eq!(params.form.get("grant_type").unwrap(), "client_credentials");

        // 前端 refresh 的真实 query：`URLSearchParams` 序列化的客户端参数。
        let mut params = TokenParams::default();
        parse_urlencoded(
            "grant_type=refresh_token&refresh_token=abc.def&client_id=web&client_secret=test-secret",
            &mut params.query,
        );
        assert_eq!(params.get("refresh_token").as_deref(), Some("abc.def"));
        assert_eq!(params.get("client_id").as_deref(), Some("web"));
        assert_eq!(params.get("client_secret").as_deref(), Some("test-secret"));

        // 百分号转义损坏的片段原样保留（不因一个坏片段丢掉整串）。
        let mut params = TokenParams::default();
        parse_urlencoded("a=%E4%BD%A0%E5%A5%BD&b=%ZZ", &mut params.query);
        assert_eq!(params.get("a").as_deref(), Some("你好"));
        assert_eq!(params.get("b").as_deref(), Some("%ZZ"));
    }

    /// scheme 名大小写不敏感；头值前后空白不影响解析；Bearer 后面没有令牌、空值
    /// 或别的 scheme 都当作「没带凭据」。
    #[test]
    fn classify_authorization_splits_the_three_shapes() {
        assert_eq!(
            classify_authorization(Some(&basic("web", "test-secret"))),
            Credentials::Basic(base64::engine::general_purpose::STANDARD.encode("web:test-secret"))
        );
        assert_eq!(
            classify_authorization(Some(&basic_raw("bAsIc  d2Vi"))),
            Credentials::Basic("d2Vi".into())
        );
        assert_eq!(
            classify_authorization(Some(&basic_raw("  Bearer abc.def.ghi  "))),
            Credentials::Bearer
        );
        for none in [
            "", "Bearer", "Bearer ", "Digest x",
            "Basic", // 没有 scheme 后的分隔空格：Spring 同样不认
        ] {
            assert_eq!(
                classify_authorization(Some(&basic_raw(none))),
                Credentials::None,
                "{none:?}"
            );
        }
        assert_eq!(classify_authorization(None), Credentials::None);
    }

    /// Basic 通道：按第一个 `:` 切分——密钥里的 `:` 不丢；载荷没有 `:` → 密钥为
    /// 空串；base64 不补位也能解（Java `Base64.getDecoder()` 不强制 padding）；
    /// 非 base64 / 非 UTF-8 载荷解不出（随后落到 302）。
    #[test]
    fn basic_credentials_are_decoded_and_split_on_first_colon() {
        let creds = basic_credentials(&basic("web", "s3:cr:et").to_str().unwrap()[6..])
            .expect("basic credentials");
        assert_eq!(creds.client_id, "web");
        assert_eq!(creds.client_secret, "s3:cr:et");
        assert_eq!(creds.channel, ClientCredentialsChannel::Basic);

        let no_colon = basic_credentials("d2Vi").expect("payload without colon");
        assert_eq!(no_colon.client_id, "web");
        assert_eq!(no_colon.client_secret, "");

        assert!(basic_credentials("!!!not-base64!!!").is_none());
        // 空载荷 = 空 client_id（Spring 同样把它交给客户端鉴权，查表失败后 302）。
        assert_eq!(basic_credentials("").unwrap().client_id, "");
        assert!(
            decode_basic_payload(
                &base64::engine::general_purpose::STANDARD.encode([0xff, 0xfe, 0xfd])
            )
            .is_none()
        );
    }

    /// 参数通道：`client_id` 去空白，`client_secret` 缺省为空串。
    #[test]
    fn param_credentials_trim_the_id_and_default_the_secret() {
        let creds = param_credentials("  web ", None);
        assert_eq!(creds.client_id, "web");
        assert_eq!(creds.client_secret, "");
        assert_eq!(creds.channel, ClientCredentialsChannel::RequestParameter);
        assert_eq!(
            param_credentials("web", Some(" s ".into())).client_secret,
            " s "
        );
    }

    /// OAuth2 错误体：JSON 体 + 禁缓存两件 + Bearer challenge（同一份错误摘要、
    /// 无 `error_uri`），并标记 POST 定长分帧。
    #[tokio::test]
    async fn oauth_errors_carry_matching_challenge_and_fixed_length_marker() {
        use axum::http::header;

        let unauthorized = oauth_error_with_challenge(
            axum::http::StatusCode::UNAUTHORIZED,
            "unauthorized",
            "Source bean must be not null.",
        );
        assert!(unauthorized.fixed_length);
        let response = unauthorized.into_response();
        assert_eq!(response.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static(
                "Bearer error=\"unauthorized\", error_description=\"Source bean must be not null.\""
            ))
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert!(!response.headers().contains_key(header::EXPIRES));
        assert!(
            response
                .extensions()
                .get::<crate::framework::FixedLengthJson>()
                .is_some()
        );
        assert_eq!(
            text_of(response).await,
            "{\"error\":\"unauthorized\",\"error_description\":\"Source bean must be not null.\"}"
        );

        // 普通的 400（无 challenge）。
        let bad = oauth_error(
            axum::http::StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Unsupported grant type: bogus",
        )
        .into_response();
        assert!(bad.headers().get(header::WWW_AUTHENTICATE).is_none());
        assert_eq!(
            text_of(bad).await,
            "{\"error\":\"unsupported_grant_type\",\"error_description\":\"Unsupported grant type: bogus\"}"
        );
    }

    /// `invalid_scope`：文案列未登记项，响应体另带客户端登记的 scope 原串，无 challenge。
    #[tokio::test]
    async fn invalid_scope_lists_unknown_scopes_and_the_registered_scope() {
        use axum::http::header;

        let response = invalid_scope_error(&["nope", "read"], "all").into_response();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
        assert_eq!(
            text_of(response).await,
            "{\"error\":\"invalid_scope\",\"error_description\":\"Invalid scope: nope,read\",\"scope\":\"all\"}"
        );
    }

    /// Spring Boot 默认错误体的两种（401 / 405）：键序保持 Java 的
    /// `timestamp, status, error, message, path`（不按字母序重排）；405 附带
    /// `Allow: GET, POST`；都不标记定长分帧（Java 上是 chunked）。
    #[tokio::test]
    async fn spring_boot_oauth_errors_preserve_java_key_order_and_headers() {
        use axum::http::header;

        let unauth = client_auth_required("/oauth/token");
        assert!(!unauth.fixed_length);
        let unauth = unauth.into_response();
        assert_eq!(unauth.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauth.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static(BASIC_CHALLENGE))
        );
        assert!(unauth.headers().get(header::ALLOW).is_none());
        assert!(
            unauth
                .extensions()
                .get::<crate::framework::FixedLengthJson>()
                .is_none()
        );
        let text = text_of(unauth).await;
        assert!(text.starts_with("{\"timestamp\":\""), "body = {text}");
        let tail = text.find(",\"status\":").expect("status follows timestamp");
        assert_eq!(
            &text[tail..],
            ",\"status\":401,\"error\":\"Unauthorized\",\"message\":\"\",\"path\":\"/oauth/token\"}"
        );

        let mna = method_not_allowed("/oauth/token").into_response();
        assert_eq!(mna.status(), axum::http::StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            mna.headers().get(header::ALLOW),
            Some(&HeaderValue::from_static("GET, POST"))
        );
        assert!(mna.headers().get(header::WWW_AUTHENTICATE).is_none());
        let text = text_of(mna).await;
        assert!(text.starts_with("{\"timestamp\":\""), "body = {text}");
        let tail = text.find(",\"status\":").expect("status follows timestamp");
        assert_eq!(
            &text[tail..],
            ",\"status\":405,\"error\":\"Method Not Allowed\",\"message\":\"\",\"path\":\"/oauth/token\"}"
        );
    }

    /// 参数通道的两种 401：challenge 以 `Form realm=…` 起头、后跟错误摘要，没有
    /// `Bearer ` 前缀；未知客户端的文案是中文，头里按 UTF-8 原样写出。
    #[tokio::test]
    async fn param_channel_errors_use_java_bodies_and_form_challenges() {
        use axum::http::header;

        let unknown = client_unknown().into_response();
        assert_eq!(
            unknown.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_bytes(
                "Form realm=\"oauth2/client\", error=\"unauthorized\", error_description=\"客户端不存在\""
                    .as_bytes()
            )
            .unwrap())
        );
        assert_eq!(
            text_of(unknown).await,
            "{\"error\":\"unauthorized\",\"error_description\":\"客户端不存在\"}"
        );

        let invalid = client_auth_invalid_form().into_response();
        assert_eq!(
            invalid.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static(
                "Form realm=\"oauth2/client\", error=\"invalid_client\", error_description=\"Bad client credentials\""
            ))
        );
        assert_eq!(
            text_of(invalid).await,
            "{\"error\":\"invalid_client\",\"error_description\":\"Bad client credentials\"}"
        );
    }

    /// Basic 凭据无效的 302：`Location: http://<Host>/login`（取请求的 Host 头，缺省
    /// localhost）、空体、无 `Content-Type`、保留 Basic challenge、不标网关自产
    /// （Java 上带 `Date`）。
    #[tokio::test]
    async fn login_redirect_points_at_the_request_host() {
        use axum::http::header;

        let redirect = login_redirect(Some(&HeaderValue::from_static("example.test:13080")));
        assert_eq!(redirect.status(), axum::http::StatusCode::FOUND);
        assert_eq!(
            redirect.headers().get(header::LOCATION),
            Some(&HeaderValue::from_static("http://example.test:13080/login"))
        );
        assert_eq!(
            redirect.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static(BASIC_CHALLENGE))
        );
        assert!(redirect.headers().get(header::CONTENT_TYPE).is_none());
        assert!(
            redirect
                .extensions()
                .get::<crate::framework::GatewayGenerated>()
                .is_none()
        );
        assert_eq!(text_of(redirect).await, "");

        let fallback = login_redirect(None);
        assert_eq!(
            fallback.headers().get(header::LOCATION),
            Some(&HeaderValue::from_static("http://localhost/login"))
        );
    }

    /// 成功响应：Java `TokenEndpoint.getResponse` 的三件头 + 定长分帧标记。
    #[tokio::test]
    async fn token_response_sets_java_headers_and_fixed_length_marker() {
        use axum::http::header;

        let response = token_response(axum::Json(serde_json::json!({"access_token": "t"})));
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&HeaderValue::from_static("application/json;charset=UTF-8"))
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert!(response.headers().get(header::EXPIRES).is_none());
        assert!(
            response
                .extensions()
                .get::<crate::framework::FixedLengthJson>()
                .is_some()
        );
        assert_eq!(text_of(response).await, "{\"access_token\":\"t\"}");
    }
}
