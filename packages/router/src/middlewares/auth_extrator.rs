use axum::{
    body::Body,
    extract::FromRequestParts,
    http::{HeaderValue, StatusCode, header, request::Parts},
    response::Response,
};
use axum_extra::{
    TypedHeader,
    headers::{Authorization, authorization::Bearer},
};

use _database::DB_CONN;
use _functions::functions::system::oauth::oauth_parse_token;
use _utils::jwt::AuthInfo;

pub struct ExtractAuthInfo(pub AuthInfo);

/// 由 Spring Security 资源服务器直接保护的路径前缀：Java 网关
/// `WebFluxSecurityConfiguration` 的 `pathMatchers("/api/**").authenticated()`。
/// Spring `PathPattern` 下 `/api/**` 同时匹配 `/api` 本身与其子路径，不匹配
/// `/apifoo` 或 `/api-does-not-exist`。资源服务器（WebFilter）在网关全局过滤器
/// 之前执行，所以无凭据的 `/api`、`/api/**` 请求在这里就被入口点拒绝，走不到
/// `TokenConvertFilter`。
const RESOURCE_SERVER_PREFIX: &str = "/api";

/// 按路径段判定 `path` 是否落在 `prefix` 之下（`path == prefix` 或紧跟 `/`）。
fn matches_segment_prefix(path: &str, prefix: &str) -> bool {
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 令牌无效 / 过期 / 已吊销时的固定 Bearer challenge（Spring Security 5.3
/// `BearerTokenServerAuthenticationEntryPoint` 的输出格式）。文案固定：不回显
/// `oauth_parse_token` 的内部错误（算法 / 签名 / 会话键等细节）。
const INVALID_TOKEN_CHALLENGE: &str = "Bearer error=\"invalid_token\", \
     error_description=\"Invalid or expired token\", \
     error_uri=\"https://tools.ietf.org/html/rfc6750#section-3.1\"";

/// 空 body、无 `Content-Type` 的纯状态码响应——Java `response.setComplete()`
/// 的形态（网关 `TokenConvertFilter` / `SecurityFilter` 与资源服务器入口点都
/// 只设状态码和个别头，不写 body）。显式构造而不复用 `StatusCode` 的
/// `IntoResponse`，是为了把「无 Content-Type」钉成契约而非框架默认值。
pub(crate) fn empty_response(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    // 网关侧安全过滤器直接生成的 401/403 不带 Date 头，也不改写分帧
    // （由 framework::date_header / framework::chunked_json 识别）。
    response
        .extensions_mut()
        .insert(crate::framework::GatewayGenerated);
    response
}

/// 请求在客户端发出的**原始**路径。嵌套挂载（`nest("/api", …)`）下提取器看到的
/// URI 已被剥掉前缀（`/area/add`），原始 URI 由 axum 放在 `OriginalUri` 扩展里；
/// 未嵌套的路由没有该扩展，直接取请求 URI。
fn original_path(parts: &Parts) -> &str {
    parts
        .extensions
        .get::<axum::extract::OriginalUri>()
        .map(|uri| uri.path())
        .unwrap_or_else(|| parts.uri.path())
}

/// 请求**没有** `Authorization` 头时的拒绝响应，按 Java 网关的两套口径分流：
///
/// - `/api` 及 `/api/**`：资源服务器的 `ExceptionTranslationWebFilter` 发现请求
///   没有主体，调用 `BearerTokenServerAuthenticationEntryPoint`，传入的是非 OAuth2
///   异常（`AuthenticationCredentialsNotFoundException`）→ **401** 空体 +
///   `WWW-Authenticate: Bearer`（无 `error` 参数）；
/// - 其余受保护路径（`/system`、`/system/**` 等，不在 pass-filter 内）：
///   `anyExchange().permitAll()` 放行后落到网关 `TokenConvertFilter` 的
///   `token == null || "".equals(token)` 分支 → **403** 空体（无
///   `WWW-Authenticate`）。
///
/// 注意这是 Java 的两个不同组件在不同层给出的结果，并非同一入口点的两种
/// 输出——对齐的是前端可观测行为（状态码 + 响应头键集合）。
pub(crate) fn missing_authorization_response(path: &str) -> Response {
    if matches_segment_prefix(path, RESOURCE_SERVER_PREFIX) {
        let mut response = empty_response(StatusCode::UNAUTHORIZED);
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        response
    } else {
        empty_response(StatusCode::FORBIDDEN)
    }
}

/// `Authorization` 头**存在但无效**（无法按 Bearer 解析、验签失败、过期、
/// 会话已吊销）时的拒绝响应：401 空体 + 固定 `invalid_token` challenge。
/// 对 `/api/**` 与其余路径一致——带凭据的请求总是先在资源服务器的
/// `BearerTokenAuthenticationWebFilter` 被拒，与路径无关。
pub(crate) fn invalid_token_response() -> Response {
    let mut response = empty_response(StatusCode::UNAUTHORIZED);
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(INVALID_TOKEN_CHALLENGE),
    );
    response
}

/// 从请求头认证调用方身份：供 [`ExtractAuthInfo`] 与未知路由兜底
/// （`routes::not_found` 对未映射 `/api` / `/system` 路径的先鉴权后 404）复用，
/// 保证两处对缺失 / 空值 / 非 Bearer / 无效令牌的拒绝口径完全一致。
pub(crate) async fn authenticate_request_parts(
    parts: &mut Parts,
) -> Result<AuthInfo, Box<Response>> {
    // 缺失 / 无效两种口径以「头是否存在且非空」划界（Java TokenConvertFilter
    // 的 `token == null || "".equals(token)` 即视为缺失）。TypedHeader 的
    // 拒绝原因只分「缺失」与「解析失败」，空值头会被归入后者，所以这里
    // 直接读原始头。
    let authorization_present = parts
        .headers
        .get(header::AUTHORIZATION)
        .is_some_and(|value| !value.as_bytes().is_empty());

    let token = match TypedHeader::<Authorization<Bearer>>::from_request_parts(parts, &()).await {
        Ok(bearer) => bearer.token().to_string(),
        // 头存在但不是合法 Bearer（Basic / 畸形 / 空 token）：按无效令牌处理。
        // Java 网关对 `/system/**` 上的 Basic 头存在放行缺口
        // （TokenConvertFilter 的 `token.contains("Basic")` 直通）；本仓库
        // 不复刻该缺口——受保护路径上一律要求有效 Bearer。
        Err(_) if authorization_present => return Err(Box::new(invalid_token_response())),
        Err(_) => {
            return Err(Box::new(missing_authorization_response(original_path(
                parts,
            ))));
        },
    };

    // 组合根取全局连接用 get() 而非 wait()：wait() 在全局未初始化时
    // 永久阻塞，且参数在进入 oauth_parse_token 前就求值——无 DB 的
    // HTTP 层测试（只到中间件层）会当场卡死。未初始化 = 无法认证，
    // 与无效令牌同口径 401；生产环境 main.rs 启动即 init_db_conn，
    // 正常流量不会走到该分支。
    let Some(db) = DB_CONN.get().map(|m| m.as_ref()) else {
        return Err(Box::new(invalid_token_response()));
    };
    let (info, claims) = oauth_parse_token(db, token)
        .await
        .map_err(|_| Box::new(invalid_token_response()))?;

    Ok(AuthInfo {
        info,
        created_at: claims.iat,
        expires_at: claims.exp,
    })
}

impl<S> FromRequestParts<S> for ExtractAuthInfo
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        authenticate_request_parts(parts)
            .await
            .map(Self)
            .map_err(|boxed| *boxed)
    }
}

#[cfg(test)]
mod tests {
    use axum::body::HttpBody;

    use super::*;

    /// 空体响应不带 Content-Type：Java 的 `setComplete()` 响应没有 body，
    /// 因此也没有媒体类型（报告 `frontend.bodyWasJson` Java = false）。
    #[test]
    fn empty_response_has_no_body_and_no_content_type() {
        let response = empty_response(StatusCode::FORBIDDEN);
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(response.headers().get(header::CONTENT_TYPE).is_none());
        assert_eq!(response.body().size_hint().exact(), Some(0));
    }

    /// 无 Authorization 头：`/api/**` 由资源服务器拒绝（401 + 裸 Bearer），
    /// 其余受保护路径由 TokenConvertFilter 拒绝（403，无 challenge）。
    #[test]
    fn missing_authorization_splits_by_resource_server_prefix() {
        let api = missing_authorization_response("/api/marker/single");
        assert_eq!(api.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            api.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static("Bearer"))
        );
        assert!(api.headers().get(header::CONTENT_TYPE).is_none());

        let system = missing_authorization_response("/system/role/list");
        assert_eq!(system.status(), StatusCode::FORBIDDEN);
        assert!(system.headers().get(header::WWW_AUTHENTICATE).is_none());
        assert!(system.headers().get(header::CONTENT_TYPE).is_none());
        assert_eq!(system.body().size_hint().exact(), Some(0));
    }

    /// 前缀判定按路径段切分：`/api`、`/api/` 与 `/api/**` 均归资源服务器（401），
    /// `/apifoo`、`/api-does-not-exist`、`/area/get/list`（Vite dev 代理改写后）
    /// 与 `/system/**` 均不是资源服务器路径，走 403。
    #[test]
    fn missing_authorization_prefix_requires_path_segment() {
        for path in [
            "/apifoo",
            "/api-does-not-exist",
            "/area/get/list",
            "/system",
            "/system/user/info/1",
        ] {
            assert_eq!(
                missing_authorization_response(path).status(),
                StatusCode::FORBIDDEN,
                "{path}"
            );
        }
        for path in ["/api", "/api/", "/api/does-not-exist"] {
            assert_eq!(
                missing_authorization_response(path).status(),
                StatusCode::UNAUTHORIZED,
                "{path}"
            );
        }
    }

    /// 空值 `Authorization: ""` 与缺失头同口径（Java `"".equals(token)`）：
    /// `/system/**` 给 403 空体，`/api/**` 给 401 + 裸 `Bearer`。
    #[tokio::test]
    async fn empty_authorization_header_counts_as_missing() {
        let (mut parts, _) = axum::http::Request::builder()
            .uri("/system/does-not-exist")
            .header(header::AUTHORIZATION, "")
            .body(Body::empty())
            .unwrap()
            .into_parts();
        let resp = authenticate_request_parts(&mut parts)
            .await
            .expect_err("empty Authorization must reject");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(resp.headers().get(header::WWW_AUTHENTICATE).is_none());

        let (mut parts, _) = axum::http::Request::builder()
            .uri("/api/does-not-exist")
            .header(header::AUTHORIZATION, "")
            .body(Body::empty())
            .unwrap()
            .into_parts();
        let resp = authenticate_request_parts(&mut parts)
            .await
            .expect_err("empty Authorization must reject");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static("Bearer"))
        );
    }

    /// 无效令牌：401 空体 + 固定 challenge，与路径无关，且不含内部解码细节。
    #[test]
    fn invalid_token_challenge_is_fixed_and_path_independent() {
        let response = invalid_token_response();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response.headers().get(header::WWW_AUTHENTICATE),
            Some(&HeaderValue::from_static(
                "Bearer error=\"invalid_token\", error_description=\"Invalid or expired token\", \
                 error_uri=\"https://tools.ietf.org/html/rfc6750#section-3.1\""
            ))
        );
        assert!(response.headers().get(header::CONTENT_TYPE).is_none());
        assert_eq!(response.body().size_hint().exact(), Some(0));
    }
}
