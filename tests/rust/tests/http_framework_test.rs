//! HTTP framework-layer oneshot test — wire parity with the Java stack's
//! framework defaults (Spring Boot 2.3.12 + Spring Security 5.3.9 + Spring
//! Cloud Gateway), for the behaviour that is shared by every route rather than
//! owned by a domain.
//!
//! Like `http_layer_test.rs` this drives the Router assembled by
//! `_router::routes::router()` (and the service-level wrapper
//! `_router::routes::service()`) through `tower::ServiceExt::oneshot` (no port,
//! no DB), so every case has to short-circuit before any business path that
//! needs the database. Covered contract (`packages/router/src/framework.rs`):
//!
//! - the Spring Security 5.3 default response headers on every response
//!   (fixed security headers + the no-cache trio);
//! - unmatched-path classification: auth-before-404 on `/api` and `/system`,
//!   Spring MVC 404 (with three `Vary` lines + `Date` + chunked JSON) on routed
//!   prefixes, and Spring Cloud Gateway WebFlux 404 (`message: null`, no
//!   `Date`, no `Vary`, `Content-Length`) on unrouted prefixes;
//! - Spring MVC error bodies for axum's framework-level rejections (400 / 405 /
//!   415, with 422 normalised to 400);
//! - service-level `Allow` normalisation (stripped on non-405, Java alphabetical
//!   `", "` format on 405);
//! - chunked (unsized stream, no `Content-Length`) framing for router-produced
//!   JSON vs `Content-Length` for gateway-generated and non-JSON responses;
//! - `Vary` only on configured-mode CORS preflights (three lines), non-preflight
//!   responses that actually carry `Access-Control-Allow-Origin`, and api-core
//!   404s;
//! - the three-way `OPTIONS` behaviour: bare `OPTIONS` is routed like any other
//!   method (auth, 404, Spring's automatic `OPTIONS` on mapped routes), and a
//!   real preflight is rejected like the Java gateway when no origins are
//!   configured (see `options_requests_follow_java_three_way_behaviour`).
//!
//! Auth-related cases (401 / 403 on mapped routes) stay in `http_layer_test.rs`.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    Router,
    body::{Body, HttpBody, to_bytes},
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
    middleware::from_fn,
    response::Response,
    routing::get,
};
use serde_json::{Value, json};
use tower::ServiceExt;

/// Test JWT secret: set at the start of every test (same value everywhere).
/// ≥32 chars so it would also satisfy the startup strength check.
const TEST_JWT_SECRET: &str = "http-layer-test-secret-0123456789abcdef";

/// The Spring Security `HeadersConfigurer` default set as observed on the Java
/// side for responses produced by api-core (business handlers, Spring MVC
/// error bodies): three no-cache headers plus four security headers. The
/// gateway writes a different `X-XSS-Protection` literal for the responses it
/// generates itself (see `GATEWAY_XSS_PROTECTION`).
const SPRING_SECURITY_HEADERS: [(&str, &str); 7] = [
    (
        "cache-control",
        "no-cache, no-store, max-age=0, must-revalidate",
    ),
    ("pragma", "no-cache"),
    ("expires", "0"),
    ("referrer-policy", "no-referrer"),
    ("x-content-type-options", "nosniff"),
    ("x-frame-options", "DENY"),
    ("x-xss-protection", "1; mode=block"),
];

/// The gateway's own `X-XSS-Protection` literal (space before the semicolon),
/// measured on Java's security-filter rejections, unrouted 404s and `/ws` 400s.
const GATEWAY_XSS_PROTECTION: &str = "1 ; mode=block";

/// Common setup for every test in this binary: install the process-level
/// rustls CryptoProvider (`router()` builds reqwest clients at assembly time)
/// and the JWT secret the lazy key material needs, and make "unconfigured
/// CORS" deterministic even when the ambient environment carries the variable.
fn setup() {
    // Idempotent at the process level: install_default() errs when a provider
    // is already installed (a parallel test may have won the race) — that's
    // success for our purposes.
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: every test in this binary sets the SAME value before any JWT
    // operation, so whichever test initializes the process-wide lazy keys
    // first, the captured value is deterministic (edition 2024 marks set_var
    // unsafe because concurrent readers could race).
    unsafe { std::env::set_var("JWT_SECRET", TEST_JWT_SECRET) };
    // SAFETY: no test in this binary ever sets CORS_ALLOW_ORIGIN (the
    // configured branch is covered through the env-free `cors_layer_from` on
    // a toy router below), so removing it only makes "unset" deterministic.
    unsafe { std::env::remove_var("CORS_ALLOW_ORIGIN") };
    // Idempotent: allows anonymous (sub=0) JWTs to pass auth without hitting
    // Postgres, so authenticated unknown `/api/**` / `/system/**` 404 cases can
    // be exercised in oneshot mode (same pattern as `http_layer_test.rs`).
    let _ = _database::DB_CONN.set(mock_db());
}

/// Valid anonymous (`client_credentials`, sub=0) access token signed with the
/// test secret.
async fn anonymous_token() -> String {
    _utils::jwt::generate_token(
        chrono::Utc::now(),
        0,
        uuid::Uuid::now_v7(),
        "access",
        chrono::Duration::hours(1),
    )
    .await
    .expect("sign anonymous token")
}

/// Mock connection so the router can be assembled without a live database
/// (same shape as `http_layer_test.rs`); no case here reaches it.
fn mock_db() -> _router::routes::SharedDb {
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn: sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

async fn router() -> Router {
    _router::routes::router(mock_db())
        .await
        .expect("failed to assemble router")
}

/// Inject the `ConnectInfo` extension a real listener would provide: handlers
/// whose first extractor is `ConnectInfo<SocketAddr>` (register_qq) need it
/// before their `Json` extractor can reject anything.
fn with_connect_info(req: Request<Body>) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts
        .extensions
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 38000))));
    Request::from_parts(parts, body)
}

/// Body-less GET request.
fn plain_get(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("build request")
}

/// Header value of `resp` as `&str` (None when absent or non-UTF-8).
fn header_of<'r>(resp: &'r Response, name: &str) -> Option<&'r str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

fn assert_no_vary(resp: &Response, context: &str) {
    assert!(
        !resp.headers().contains_key(header::VARY),
        "{context}: `Vary` must be absent, got {:?}",
        resp.headers().get(header::VARY)
    );
}

fn assert_spring_vary(resp: &Response, context: &str) {
    let vary: Vec<&str> = resp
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
        "{context}: expected the three Spring Vary lines"
    );
}

fn assert_imf_date(resp: &Response, context: &str) {
    let dates: Vec<_> = resp.headers().get_all(header::DATE).iter().collect();
    assert_eq!(
        dates.len(),
        1,
        "{context}: expected exactly one Date header"
    );
    let date = dates[0].to_str().expect("Date is ASCII");
    assert!(
        date.ends_with(" GMT"),
        "{context}: IMF-fixdate expected: {date}"
    );
    assert!(
        chrono::DateTime::parse_from_rfc2822(date).is_ok(),
        "{context}: Date must be valid IMF-fixdate: {date}"
    );
}

/// Every response carries the full Spring Security default set, each header
/// exactly once (no duplicated values from stacked layers).
fn assert_security_headers(resp: &Response, context: &str) {
    assert_security_headers_with(resp, context, "1; mode=block");
}

/// Same set for responses the gateway generates itself: only the
/// `X-XSS-Protection` literal differs (measured on Java).
fn assert_gateway_security_headers(resp: &Response, context: &str) {
    assert_security_headers_with(resp, context, GATEWAY_XSS_PROTECTION);
}

fn assert_security_headers_with(resp: &Response, context: &str, xss: &str) {
    for (name, value) in SPRING_SECURITY_HEADERS {
        let value = if name == "x-xss-protection" {
            xss
        } else {
            value
        };
        let values: Vec<&str> = resp
            .headers()
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        assert_eq!(values, [value], "{context}: header `{name}`");
    }
}

/// Asserts the Spring Boot `BasicErrorController` body contract and returns
/// the parsed JSON:
///
/// ```text
/// {"timestamp":"<ISO-8601 UTC, ms, +00:00>","status":<n>,"error":"<reason>",
///  "message":"","path":"<request path>"}
/// ```
///
/// — five keys in that order, `content-type: application/json`, a `Date`
/// header, and chunked framing (no `Content-Length` + unsized stream body,
/// matching Java api-core).
async fn assert_spring_error(resp: Response, status: u16, reason: &str, path: &str) -> Value {
    let context = format!("{status} {path}");
    assert_security_headers(&resp, &context);
    assert_imf_date(&resp, &context);
    assert_eq!(resp.status().as_u16(), status, "{context}: status");
    assert_eq!(
        header_of(&resp, "content-type"),
        Some("application/json"),
        "{context}: content-type"
    );
    assert!(
        !resp.headers().contains_key(header::CONTENT_LENGTH),
        "{context}: router-produced JSON must omit Content-Length for chunked framing"
    );
    assert!(
        resp.body().size_hint().exact().is_none(),
        "{context}: router-produced JSON body must be an unsized stream"
    );

    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");

    // Key order is part of the Jackson contract — check it on the wire.
    let text = String::from_utf8(body.to_vec()).expect("spring error body is UTF-8");
    let tail = text
        .find(",\"status\":")
        .expect("status key follows timestamp");
    assert_eq!(
        &text[tail..],
        format!(
            ",\"status\":{status},\"error\":\"{reason}\",\"message\":\"\",\"path\":\"{path}\"}}"
        ),
        "{context}: body = {text}"
    );
    assert!(
        text.starts_with("{\"timestamp\":\""),
        "{context}: body = {text}"
    );

    let v: Value = serde_json::from_str(&text).expect("spring error body is JSON");
    assert_eq!(v.as_object().map(|o| o.len()), Some(5), "{context}: {v}");
    assert_eq!(v["status"], json!(status), "{context}: {v}");
    assert_eq!(v["error"], reason, "{context}: {v}");
    assert_eq!(v["message"], "", "{context}: {v}");
    assert_eq!(v["path"], path, "{context}: {v}");

    // Jackson's default Date format: ISO-8601, exactly 3 fractional digits,
    // UTC written as `+00:00`.
    let timestamp = v["timestamp"].as_str().expect("timestamp is a string");
    assert_eq!(timestamp.len(), 29, "{context}: timestamp {timestamp}");
    assert!(
        timestamp.ends_with("+00:00"),
        "{context}: timestamp {timestamp}"
    );
    chrono::DateTime::parse_from_str(timestamp, "%Y-%m-%dT%H:%M:%S%.3f%:z")
        .unwrap_or_else(|e| panic!("{context}: timestamp is not ISO-8601: {e}"));
    v
}

/// Asserts the Spring Cloud Gateway (WebFlux) 404 response for unrouted paths:
/// `{"timestamp":…,"path":"<path>","status":404,"error":"Not Found",
/// "message":null,"requestId":"xxxxxxxx-xx"}`, `Content-Type: application/json`,
/// `Content-Length` preserved (sized body, NOT chunked), Spring Security
/// headers, no `Date`, no `Vary`, no `Allow`.
async fn assert_gateway_not_found(resp: Response, path: &str) {
    let context = format!("gateway 404 {path}");
    assert_gateway_security_headers(&resp, &context);
    assert_eq!(resp.status(), StatusCode::NOT_FOUND, "{context}: status");
    assert_eq!(
        header_of(&resp, "content-type"),
        Some("application/json"),
        "{context}: content-type"
    );
    assert!(
        !resp.headers().contains_key(header::DATE),
        "{context}: gateway 404 must carry no Date"
    );
    assert_no_vary(&resp, &context);
    assert!(
        !resp.headers().contains_key(header::ALLOW),
        "{context}: gateway 404 must carry no Allow"
    );
    let content_length = header_of(&resp, "content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or_else(|| panic!("{context}: gateway 404 must carry Content-Length"));
    let exact = resp.body().size_hint().exact();
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(content_length, body.len(), "{context}: Content-Length");
    assert_eq!(exact, Some(body.len() as u64), "{context}: sized body");

    let text = String::from_utf8(body.to_vec()).expect("gateway 404 body is UTF-8");
    let rest = text
        .strip_prefix("{\"timestamp\":\"")
        .unwrap_or_else(|| panic!("{context}: body = {text}"));
    let (timestamp, tail) = rest.split_once('"').expect("timestamp is quoted");
    assert_eq!(timestamp.len(), 29, "{context}: timestamp {timestamp}");
    assert!(timestamp.ends_with("+00:00"));
    let mid = format!(
        ",\"path\":\"{path}\",\"status\":404,\"error\":\"Not Found\",\"message\":null,\"requestId\":\""
    );
    let rest = tail
        .strip_prefix(&mid)
        .unwrap_or_else(|| panic!("{context}: key order/values mismatch: {tail}"));
    let req_id = rest
        .strip_suffix("\"}")
        .unwrap_or_else(|| panic!("{context}: suffix mismatch: {rest}"));
    assert_eq!(req_id.len(), 11, "{context}: requestId = {req_id}");
    assert_eq!(&req_id[8..9], "-");
}

/// 1. Normal response: the full Spring Security default header set is present
/// and correct, and no `Vary` is sent to a client that sends no `Origin`.
#[tokio::test]
async fn normal_response_carries_spring_security_headers_and_no_vary() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(plain_get("/.well-known/jwks.json"))
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::OK);
    assert_security_headers(&resp, "200 jwks");
    assert_no_vary(&resp, "200 jwks (no Origin)");
}

/// 2. Unmatched paths mirror the Java gateway route table and auth order:
/// - Unrouted prefixes → gateway WebFlux 404 (`message: null`, `Content-Length`,
///   no `Date`, no `Vary`);
/// - Routed public prefixes (`/v3/**`, `/swagger-ui/**`, `/login`,
///   `/oauth/authorize`, `/oauth/check_token`) → api-core MVC 404 (chunked,
///   `Date`, three `Vary` lines);
/// - Unauthenticated `/api` / `/api/**` (any method, or empty `Authorization`)
///   → 401 empty + `WWW-Authenticate: Bearer`, no `Date`, no `Vary`, no `Allow`;
/// - Unauthenticated `/system` / `/system/**` (including trailing slash on a
///   real route, or empty `Authorization`) → 403 empty, no `Date`, no `Vary`;
/// - Invalid bearer on `/api/**` or `/system/**` → 401 empty + `invalid_token`;
/// - Authenticated `/api/**` / `/system/**` (including deliberately unprovided
///   domains `/api/route/**`, `/api/punctuate/**`, `/api/punctuate_audit/**`)
///   → api-core MVC 404 (chunked, `Date`, three `Vary` lines).
#[tokio::test]
async fn unknown_routes_split_by_gateway_table_and_auth() {
    setup();
    let app = router().await;

    // (a) Unrouted prefixes -> gateway WebFlux 404 (message: null). The exact
    // gateway routes do not expand to sub-paths.
    for path in [
        "/",
        "/does-not-exist",
        "/nonexistent",
        "/foo/bar",
        "/oauth/does-not-exist",
        "/api-does-not-exist",
        "/favicon.ico",
        "/webjars/x",
        "/actuator/health",
        "/does%20not%20exist",
        "/login/callback",
        "/login//",
        "/oauth/token/extra",
        "/oauth/check_token/x",
    ] {
        let resp = app
            .clone()
            .oneshot(plain_get(path))
            .await
            .expect("call router");
        assert_gateway_not_found(resp, path).await;
    }

    // (b) Routed public prefixes and the public exact routes -> api-core MVC
    // 404 with three Vary lines.
    for path in [
        "/v3",
        "/v3/does-not-exist",
        "/v3/api-docs",
        "/swagger-ui",
        "/swagger-ui/does-not-exist",
        "/oauth/authorize",
        "/oauth/check_token",
    ] {
        let resp = app
            .clone()
            .oneshot(plain_get(path))
            .await
            .expect("call router");
        assert_spring_vary(&resp, path);
        assert_spring_error(resp, 404, "Not Found", path).await;
    }

    // (c) Unauthenticated `/api` and `/api/**` (various methods) -> 401 empty + Bearer.
    // `OPTIONS` is included: a bare `OPTIONS` is authenticated and routed like
    // any other method (see `options_requests_follow_java_three_way_behaviour`).
    for (method, path) in [
        ("GET", "/api"),
        ("POST", "/api"),
        ("GET", "/api/does-not-exist"),
        ("POST", "/api/does-not-exist"),
        ("PUT", "/api/does-not-exist"),
        ("DELETE", "/api/does-not-exist"),
        ("HEAD", "/api/does-not-exist"),
        ("OPTIONS", "/api/does-not-exist"),
        ("TRACE", "/api/does-not-exist"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("build request");
        let resp = app.clone().oneshot(req).await.expect("call router");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_eq!(header_of(&resp, "www-authenticate"), Some("Bearer"));
        assert!(!resp.headers().contains_key(header::DATE));
        assert!(!resp.headers().contains_key(header::ALLOW));
        assert_no_vary(&resp, &format!("{method} {path}"));
        // Gateway-generated: the gateway's own X-XSS-Protection literal.
        assert_eq!(
            header_of(&resp, "x-xss-protection"),
            Some(GATEWAY_XSS_PROTECTION),
            "{method} {path}"
        );
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty(), "{method} {path}: body must be empty");
    }

    // (d) Unauthenticated `/system` and `/system/**` (incl. trailing slash & empty Auth),
    // plus the gateway-protected exact route `/login` -> 403 empty.
    for (path, empty_auth) in [
        ("/system", false),
        ("/system/does-not-exist/x", false),
        ("/system/role/list/", false),
        ("/system/does-not-exist", true),
        ("/login", false),
        ("/login/", false),
    ] {
        let mut builder = Request::builder().uri(path);
        if empty_auth {
            builder = builder.header(header::AUTHORIZATION, "");
        }
        let resp = app
            .clone()
            .oneshot(builder.body(Body::empty()).expect("build request"))
            .await
            .expect("call router");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
        assert!(!resp.headers().contains_key(header::WWW_AUTHENTICATE));
        assert!(!resp.headers().contains_key(header::DATE));
        assert!(!resp.headers().contains_key(header::ALLOW));
        assert_no_vary(&resp, path);
        assert_gateway_security_headers(&resp, path);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty(), "{path}: body must be empty");
    }

    // (e) Invalid bearer on unknown `/api/**` and `/system/**` -> 401 invalid_token.
    for path in ["/api/does-not-exist", "/system/does-not-exist/x"] {
        let req = Request::builder()
            .uri(path)
            .header(header::AUTHORIZATION, "Bearer invalid-parity-token")
            .body(Body::empty())
            .expect("build request");
        let resp = app.clone().oneshot(req).await.expect("call router");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
        assert!(
            header_of(&resp, "www-authenticate")
                .is_some_and(|v| v.contains("error=\"invalid_token\"")),
            "{path}: expected invalid_token challenge"
        );
        assert!(!resp.headers().contains_key(header::DATE));
        assert_no_vary(&resp, path);
        let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty(), "{path}: body must be empty");
    }

    // (f) Valid token on unknown `/api/**` and `/system/**` -> api-core 404 + three Vary lines.
    let token = anonymous_token().await;
    for (method, path) in [
        ("GET", "/api/__parity_not_exists__"),
        ("POST", "/api/punctuate/get/page"),
        ("POST", "/api/punctuate_audit/get/page/all"),
        ("POST", "/api/route/get/page"),
        ("GET", "/api/%E4%B8%AD%E6%96%87"),
        ("GET", "/system/__parity_not_exists__"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .expect("build request");
        let resp = app.clone().oneshot(req).await.expect("call router");
        assert_spring_vary(&resp, &format!("{method} {path}"));
        assert_spring_error(resp, 404, "Not Found", path).await;
    }
}

/// 3. Existing path, wrong method → 405 with the Spring body; axum's `Allow`
/// header survives the rewrite and the security headers are present.
#[tokio::test]
async fn method_not_allowed_is_spring_405_json() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/health")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    // axum's `Allow` is an endpoint-independent response header and survives
    // the body rewrite.
    let allow = header_of(&resp, "allow").map(str::to_owned);
    assert_no_vary(&resp, "405 /health");
    assert_spring_error(resp, 405, "Method Not Allowed", "/health").await;
    assert_eq!(allow.as_deref(), Some("GET,HEAD"));
}

/// 4. JSON that does not deserialize into the target type — axum answers 422
/// (`JsonDataError`, text/plain) while Jackson's
/// `HttpMessageNotReadableException` is 400 on the Java side; the rewrite turns
/// it into the Spring 400 body.
#[tokio::test]
async fn json_shape_mismatch_is_rewritten_to_spring_400() {
    setup();

    // Wrong field type (array/object where scalar string is expected; numbers
    // and booleans are coerced like Jackson 2.12).
    assert_register_rejection(
        post_json(
            Some("application/json"),
            r#"{"username": [1, 2], "password": {"a": 1}}"#,
        ),
        400,
        "Bad Request",
    )
    .await;
    // Wrong top-level shape (JSON array where object is expected).
    assert_register_rejection(
        post_json(Some("application/json"), "[]"),
        400,
        "Bad Request",
    )
    .await;
    // A JSON `null` body (report case `scenario.boundary.item-null-body`).
    assert_register_rejection(
        post_json(Some("application/json"), "null"),
        400,
        "Bad Request",
    )
    .await;
}

/// 5. Syntactically broken JSON: 400 on both sides, body now Spring-shaped.
#[tokio::test]
async fn malformed_json_is_spring_400_json() {
    setup();

    assert_register_rejection(
        post_json(Some("application/json"), r#"{"username": "#),
        400,
        "Bad Request",
    )
    .await;
    assert_register_rejection(
        post_json(Some("application/json"), "not json"),
        400,
        "Bad Request",
    )
    .await;
}

/// 6. `Json` without a JSON content-type → 415 (same status as Spring's
/// `HttpMediaTypeNotSupportedException`), body now Spring-shaped.
#[tokio::test]
async fn missing_json_content_type_is_spring_415_json() {
    setup();

    let body = r#"{"username": "a"}"#;
    assert_register_rejection(post_json(None, body), 415, "Unsupported Media Type").await;
    assert_register_rejection(
        post_json(Some("text/plain"), body),
        415,
        "Unsupported Media Type",
    )
    .await;
}

/// 7. A non-upgrade probe of the WebSocket route: axum's `WebSocketUpgrade`
/// rejection (400 text/plain) becomes the Spring body — Java's WebSocket
/// service answers a plain probe with 400 JSON as well.
#[tokio::test]
async fn ws_probe_without_upgrade_headers_is_spring_400_json() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(plain_get("/ws/123"))
        .await
        .expect("call router");

    assert_no_vary(&resp, "400 /ws/123");
    assert_spring_error(resp, 400, "Bad Request", "/ws/123").await;
}

/// 7b. A WebSocket-handshake-shaped request: valid upgrade headers but no real
/// connection upgrade (oneshot has none), so axum's `WebSocketUpgrade` answers
/// 426 Upgrade Required — a status outside the rewrite table. The handshake
/// path is left alone: status and text body survive byte-for-byte and only the
/// header layers add to the response. (A successful 101 cannot be produced
/// without a real connection; it is outside the table as well.)
#[tokio::test]
async fn ws_handshake_shaped_request_is_not_rewritten() {
    setup();
    let app = router().await;

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/ws/123")
                .header(header::CONNECTION, "upgrade")
                .header(header::UPGRADE, "websocket")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");

    assert_eq!(resp.status(), StatusCode::UPGRADE_REQUIRED);
    assert_security_headers(&resp, "426 /ws/123");
    assert_eq!(
        header_of(&resp, "content-type"),
        Some("text/plain; charset=utf-8")
    );
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(
        &body[..],
        b"WebSocket request couldn't be upgraded since no upgrade state was present"
    );
}

/// One framework rejection of `POST /system/user/register/qq` — a public route
/// whose `Json` extractor rejects before any business logic runs.
async fn assert_register_rejection(req: Request<Body>, status: u16, reason: &str) {
    let app = router().await;
    let resp = app
        .oneshot(with_connect_info(req))
        .await
        .expect("call router");

    assert_no_vary(&resp, "register/qq rejection");
    assert_spring_error(resp, status, reason, "/system/user/register/qq").await;
}

fn post_json(content_type: Option<&str>, body: &'static str) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/system/user/register/qq");
    if let Some(mime) = content_type {
        builder = builder.header(header::CONTENT_TYPE, mime);
    }
    builder.body(Body::from(body)).expect("build request")
}

/// 8. Regression guard for the rewrite and chunked-JSON framing: normal
/// responses pass through byte-for-byte with their own content type — router
/// JSON drops `Content-Length` into an unsized stream (chunked on HTTP/1),
/// while binary `/cdn` and plain-text `/metrics` responses stay sized.
#[tokio::test]
async fn normal_json_and_binary_responses_are_untouched() {
    setup();
    let app = router().await;

    // JSON: HS256 mode publishes an empty key set — the exact `Json` output,
    // streamed without `Content-Length` for HTTP/1 chunked framing.
    let resp = app
        .clone()
        .oneshot(plain_get("/.well-known/jwks.json"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_of(&resp, "content-type"), Some("application/json"));
    assert!(
        !resp.headers().contains_key(header::CONTENT_LENGTH),
        "router JSON must omit Content-Length"
    );
    assert!(
        resp.body().size_hint().exact().is_none(),
        "router JSON body must be an unsized stream"
    );
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(&body[..], br#"{"keys":[]}"#);

    // Binary: the local dadian config is served as bzip2 (no upstream call).
    // `/cdn` is mounted after the rewrite layer, inside the header layers, and
    // is NOT JSON so its `Content-Length` / sized body stays untouched.
    let resp = app
        .clone()
        .oneshot(plain_get("/cdn/dadian-preview.json.bz2"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header_of(&resp, "content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(header_of(&resp, "access-control-allow-origin"), Some("*"));
    assert_no_vary(&resp, "200 /cdn (no Origin)");
    assert_security_headers(&resp, "200 /cdn/dadian-preview.json.bz2");
    let exact = resp.body().size_hint().exact();
    let content_length = header_of(&resp, "content-length").and_then(|v| v.parse::<usize>().ok());
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(content_length, Some(body.len()));
    assert_eq!(exact, Some(body.len() as u64));
    assert!(
        body.starts_with(b"BZh"),
        "expected a bzip2 payload, got {} bytes starting with {:?}",
        body.len(),
        &body[..body.len().min(4)]
    );

    // Prometheus metrics (`text/plain; ...`): not JSON, keeps Content-Length.
    let resp = app
        .oneshot(plain_get("/metrics"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        header_of(&resp, "content-type").is_some_and(|v| v.starts_with("text/plain")),
        "expected text/plain on /metrics"
    );
    let exact = resp.body().size_hint().exact();
    let content_length = header_of(&resp, "content-length").and_then(|v| v.parse::<usize>().ok());
    let body = to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    assert_eq!(content_length, Some(body.len()));
    assert_eq!(exact, Some(body.len() as u64));
}

/// 9. `Vary` matches Java's rules:
/// - a mere `Origin` header on a mapped endpoint, auth rejection (401/403), or
///   unrouted gateway 404 adds NO `Vary` when no CORS allowance header is sent;
/// - a real preflight with no origins configured is rejected by the gateway
///   security layer before routing (401 + bare `Bearer` under `/api`) with NO
///   `Vary`; the three-`Vary`-lines preflight shape only exists in the
///   configured `CORS_ALLOW_ORIGIN` mode (covered by
///   `configured_cors_allows_listed_origins_and_varies_only_when_allowed` and
///   `options_requests_follow_java_three_way_behaviour`);
/// - a non-preflight response carrying `Access-Control-Allow-Origin` (e.g.
///   `/cdn` or configured `CORS_ALLOW_ORIGIN`) gets `Vary: origin` when the
///   request carried `Origin`;
/// - a bare `OPTIONS` without `Origin` gets no `Vary`.
#[tokio::test]
async fn vary_follows_java_cors_and_preflight_rules() {
    setup();
    let app = router().await;

    let resp = app
        .clone()
        .oneshot(plain_get("/.well-known/jwks.json"))
        .await
        .expect("call router");
    assert_no_vary(&resp, "GET without Origin");

    // Mere Origin with unconfigured CORS -> no ACAO, no Vary.
    for (uri, expected_status) in [
        ("/.well-known/jwks.json", StatusCode::OK),
        ("/system/role/list", StatusCode::FORBIDDEN),
        ("/api/area/get/list", StatusCode::UNAUTHORIZED),
        ("/does-not-exist", StatusCode::NOT_FOUND),
    ] {
        let req = Request::builder()
            .uri(uri)
            .header(header::ORIGIN, "https://example.com")
            .body(Body::empty())
            .expect("build request");
        let resp = app.clone().oneshot(req).await.expect("call router");
        assert_eq!(resp.status(), expected_status, "{uri}");
        assert!(
            resp.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none(),
            "{uri}: unconfigured CORS must not grant ACAO"
        );
        assert_no_vary(&resp, &format!("{uri} with Origin (unconfigured CORS)"));
    }

    // `/cdn` emits `Access-Control-Allow-Origin: *`: with Origin it carries `Vary: origin`.
    let cdn_cross_origin = Request::builder()
        .uri("/cdn/dadian-preview.json.bz2")
        .header(header::ORIGIN, "https://example.com")
        .body(Body::empty())
        .expect("build request");
    let resp = app
        .clone()
        .oneshot(cdn_cross_origin)
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_of(&resp, "vary"), Some("origin"));

    // A real preflight with unconfigured CORS is rejected like the Java gateway
    // security layer BEFORE routing: 401 + bare `Bearer` under `/api`, no
    // `Vary`, no `Date` (the 403 + three-`Vary` shape applies off `/api`).
    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/api/area/get/list")
        .header(header::ORIGIN, "https://example.com")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
        .body(Body::empty())
        .expect("build request");
    let resp = app.clone().oneshot(preflight).await.expect("call router");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(header_of(&resp, "www-authenticate"), Some("Bearer"));
    assert_no_vary(&resp, "OPTIONS preflight (unconfigured CORS)");
    assert!(!resp.headers().contains_key(header::DATE));

    // A bare OPTIONS (no Origin) is not a CORS request: it is routed like any
    // other method. This call drives the raw Router (no `routes::service`
    // wrapper), so `/health` being GET-only yields the plain 405 + axum's
    // `Allow: GET,HEAD` — through `routes::service` the same request is
    // converted into Spring's automatic `OPTIONS` answer (200 +
    // `Allow: GET,HEAD,OPTIONS`), see
    // `options_requests_follow_java_three_way_behaviour`. No `Vary` either way.
    let resp = app
        .oneshot(
            Request::builder()
                .method("OPTIONS")
                .uri("/health")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(header_of(&resp, "allow"), Some("GET,HEAD"));
    assert_no_vary(&resp, "OPTIONS without Origin");
}

/// 10. The env-free form of the configured CORS layer, paired with the same
/// `Vary` middleware the real router mounts: only the allowed origin gets
/// `Access-Control-Allow-Origin` and `Vary: origin`; a disallowed origin or a
/// request without `Origin` gets neither; a preflight gets Java's three `Vary`
/// lines.
#[tokio::test]
async fn configured_cors_allows_listed_origins_and_varies_only_when_allowed() {
    let app = Router::new()
        .route("/", get(|| async { "ok" }))
        .layer(_router::routes::cors_layer_from(Some(vec![
            "https://app.example".to_string(),
        ])))
        .layer(from_fn(_router::framework::cors_vary));

    let with_origin = |origin: &str| {
        Request::builder()
            .uri("/")
            .header(header::ORIGIN, origin)
            .body(Body::empty())
            .expect("build request")
    };

    let resp = app
        .clone()
        .oneshot(with_origin("https://app.example"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header_of(&resp, "access-control-allow-origin"),
        Some("https://app.example")
    );
    assert_eq!(header_of(&resp, "vary"), Some("origin"));

    let resp = app
        .clone()
        .oneshot(with_origin("https://other.example"))
        .await
        .expect("call router");
    assert!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    assert_no_vary(&resp, "configured CORS, disallowed Origin");

    let preflight = Request::builder()
        .method("OPTIONS")
        .uri("/")
        .header(header::ORIGIN, "https://app.example")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .body(Body::empty())
        .expect("build request");
    let resp = app.clone().oneshot(preflight).await.expect("call router");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_spring_vary(&resp, "configured CORS preflight");

    let resp = app.oneshot(plain_get("/")).await.expect("call router");
    assert!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
    assert_no_vary(&resp, "configured CORS, request without Origin");
}

/// 11. Endpoint-declared cache directives win: an endpoint that sets its own
/// `Cache-Control` (+ `Pragma`) gets no `Expires` appended — the contract
/// `/oauth/token` relies on (Java: `Cache-Control: no-store`,
/// `Pragma: no-cache`, no `Expires`).
#[tokio::test]
async fn endpoint_cache_directives_are_not_overridden() {
    let app = Router::new()
        .route(
            "/token",
            get(|| async {
                (
                    [
                        (header::CACHE_CONTROL, "no-store"),
                        (header::PRAGMA, "no-cache"),
                    ],
                    "{}",
                )
            }),
        )
        .layer(from_fn(_router::framework::cache_headers));

    let resp = app.oneshot(plain_get("/token")).await.expect("call router");

    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_of(&resp, "cache-control"), Some("no-store"));
    assert_eq!(header_of(&resp, "pragma"), Some("no-cache"));
    assert!(
        !resp.headers().contains_key(header::EXPIRES),
        "`Expires` must not be appended to an endpoint-declared cache policy"
    );
}

/// 12. Selective `Date` header parity: gateway-generated responses (auth-layer
/// 401/403 rejections and unrouted gateway 404s) carry NO `Date` header, while
/// api-core / router responses (e.g. routed 404 `/v3/__missing_date_check__`)
/// carry exactly one `Date` header in IMF-fixdate form.
#[tokio::test]
async fn date_header_is_absent_on_auth_rejections_and_present_on_router_responses() {
    setup();
    let app = router().await;

    // (a) GET /system/role/list without token -> 403, no Date
    let resp = app
        .clone()
        .oneshot(plain_get("/system/role/list"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(
        !resp.headers().contains_key(header::DATE),
        "GET /system/role/list (no token) must carry no Date"
    );

    // (b) GET /system/role/list with invalid Bearer -> 401, no Date
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/system/role/list")
                .header(header::AUTHORIZATION, "Bearer invalid-parity-token")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        !resp.headers().contains_key(header::DATE),
        "GET /system/role/list (invalid bearer) must carry no Date"
    );

    // (c) GET /api/area/get/list without token -> 401, no Date
    let resp = app
        .clone()
        .oneshot(plain_get("/api/area/get/list"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        !resp.headers().contains_key(header::DATE),
        "GET /api/area/get/list (no token) must carry no Date"
    );

    // (d) Unrouted path -> gateway 404, no Date, Content-Length kept.
    let resp = app
        .clone()
        .oneshot(plain_get("/__missing_date_check__"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(
        !resp.headers().contains_key(header::DATE),
        "unrouted gateway 404 must carry no Date"
    );
    assert!(resp.headers().contains_key(header::CONTENT_LENGTH));

    // (e) Routed public unknown path -> api-core 404, exactly one IMF-fixdate Date.
    let resp = app
        .oneshot(plain_get("/v3/__missing_date_check__"))
        .await
        .expect("call router");
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_imf_date(&resp, "GET /v3/__missing_date_check__");
}

/// 13. Service-level `Allow` normalisation (`_router::routes::service`):
/// - wrong method on a protected route without a token (`PUT /system/role/list`
///   -> 403, `GET /api/area/get/list` -> 401) carries NO `Allow` header (axum's
///   `MethodRouter` attaches `Allow` outside per-route layers; `routes::service`
///   strips it on every non-405);
/// - real 405 responses carry `Allow` formatted alphabetically with `", "`
///   (`POST /health` -> `GET, HEAD`, `GET /system/user/register/qq` -> `POST`).
#[tokio::test]
async fn service_wrapper_strips_allow_on_non_405_and_normalizes_405() {
    setup();
    let app = _router::routes::service(router().await);

    // (a) PUT /system/role/list without token -> 403, NO Allow.
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/system/role/list")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call service");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(
        !resp.headers().contains_key(header::ALLOW),
        "403 must not carry Allow, got {:?}",
        resp.headers().get(header::ALLOW)
    );
    assert!(!resp.headers().contains_key(header::DATE));
    assert_no_vary(&resp, "PUT /system/role/list (403)");

    // (b) GET /api/area/get/list without token -> 401, NO Allow.
    let resp = app
        .clone()
        .oneshot(plain_get("/api/area/get/list"))
        .await
        .expect("call service");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(header_of(&resp, "www-authenticate"), Some("Bearer"));
    assert!(
        !resp.headers().contains_key(header::ALLOW),
        "401 must not carry Allow, got {:?}",
        resp.headers().get(header::ALLOW)
    );
    assert!(!resp.headers().contains_key(header::DATE));
    assert_no_vary(&resp, "GET /api/area/get/list (401)");

    // (c) Real 405 on `/health` -> `Allow: GET`（Java 实测：405 的 Allow 不列
    // axum 为 GET 路由隐式附带的 HEAD；自动 OPTIONS 应答才列）。
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/health")
                .body(Body::empty())
                .expect("build request"),
        )
        .await
        .expect("call service");
    assert_eq!(header_of(&resp, "allow"), Some("GET"));
    assert_no_vary(&resp, "405 /health via service");
    assert_spring_error(resp, 405, "Method Not Allowed", "/health").await;

    // (d) Real 405 on `/system/user/register/qq` -> normalised `Allow: POST`.
    let resp = app
        .oneshot(plain_get("/system/user/register/qq"))
        .await
        .expect("call service");
    assert_eq!(header_of(&resp, "allow"), Some("POST"));
    assert_no_vary(&resp, "405 /system/user/register/qq via service");
    assert_spring_error(resp, 405, "Method Not Allowed", "/system/user/register/qq").await;
}

/// 14. `OPTIONS` follows Java's three-way behaviour instead of a blanket 200
/// (driven through `routes::service`, the composition-root entry point):
/// - a bare `OPTIONS` (missing either `Origin` or `Access-Control-Request-Method`)
///   is authenticated and routed like any other method: 403 on a protected path
///   without a token, 401 + `Bearer` under `/api`, the gateway 404 unrouted, and
///   Spring's automatic `OPTIONS` (200, empty `Content-Length: 0` body,
///   `Allow: POST,OPTIONS`, `Date` present) on a mapped POST-only route;
/// - a real preflight with no origins configured is rejected by the gateway
///   security layer before routing: 403 + the three separate `Vary` lines (no
///   `Date`) off `/api`, 401 + `Bearer` (no `Vary`) under `/api`;
/// - `OPTIONS` with only one of the two CORS headers behaves like bare.
#[tokio::test]
async fn options_requests_follow_java_three_way_behaviour() {
    setup();
    let app = _router::routes::service(router().await);

    let options = |uri: &str, origin: Option<&str>, acrm: Option<&str>| {
        let mut builder = Request::builder().method("OPTIONS").uri(uri);
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        if let Some(acrm) = acrm {
            builder = builder.header(header::ACCESS_CONTROL_REQUEST_METHOD, acrm);
        }
        builder.body(Body::empty()).expect("build request")
    };

    // (a) bare OPTIONS on a protected path without a token -> 403, no Allow.
    let resp = app
        .clone()
        .oneshot(options("/system/role/list", None, None))
        .await
        .expect("call service");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "(a)");
    assert!(
        !resp.headers().contains_key(header::ALLOW),
        "(a): bare OPTIONS 403 must carry no Allow"
    );
    assert!(!resp.headers().contains_key(header::DATE), "(a)");
    assert_no_vary(&resp, "(a) bare OPTIONS /system/role/list");
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert!(body.is_empty(), "(a): body must be empty");

    // (b) bare OPTIONS on an unknown `/api` path -> 401 + bare `Bearer`.
    let resp = app
        .clone()
        .oneshot(options("/api/does-not-exist", None, None))
        .await
        .expect("call service");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "(b)");
    assert_eq!(header_of(&resp, "www-authenticate"), Some("Bearer"), "(b)");
    assert!(
        !resp.headers().contains_key(header::ALLOW),
        "(b): bare OPTIONS 401 must carry no Allow"
    );
    assert!(!resp.headers().contains_key(header::DATE), "(b)");
    assert_no_vary(&resp, "(b) bare OPTIONS /api/does-not-exist");

    // (c) bare OPTIONS on an unrouted path -> the gateway-shaped 404.
    let resp = app
        .clone()
        .oneshot(options("/does-not-exist", None, None))
        .await
        .expect("call service");
    assert_gateway_not_found(resp, "/does-not-exist").await;

    // (d) real preflight on a protected path -> 403 + three `Vary` lines, no Date.
    let resp = app
        .clone()
        .oneshot(options(
            "/system/role/list",
            Some("https://example.com"),
            Some("POST"),
        ))
        .await
        .expect("call service");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "(d)");
    assert_spring_vary(&resp, "(d) preflight /system/role/list");
    assert!(
        !resp.headers().contains_key(header::DATE),
        "(d): preflight rejection must carry no Date"
    );
    assert!(
        resp.headers().get(header::WWW_AUTHENTICATE).is_none(),
        "(d)"
    );
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert!(body.is_empty(), "(d): body must be empty");

    // (e) real preflight on an unrouted path -> same 403 + three `Vary` lines
    // (the rejection happens before the route table).
    let resp = app
        .clone()
        .oneshot(options(
            "/does-not-exist",
            Some("https://example.com"),
            Some("POST"),
        ))
        .await
        .expect("call service");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "(e)");
    assert_spring_vary(&resp, "(e) preflight /does-not-exist");
    assert!(!resp.headers().contains_key(header::DATE), "(e)");

    // (f) real preflight under `/api` -> 401 + `Bearer`, NO `Vary`, no Date.
    let resp = app
        .clone()
        .oneshot(options(
            "/api/does-not-exist",
            Some("https://example.com"),
            Some("POST"),
        ))
        .await
        .expect("call service");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "(f)");
    assert_eq!(header_of(&resp, "www-authenticate"), Some("Bearer"), "(f)");
    assert_no_vary(&resp, "(f) preflight /api/does-not-exist");
    assert!(!resp.headers().contains_key(header::DATE), "(f)");

    // (g) `Origin` without `Access-Control-Request-Method` is a bare OPTIONS:
    // same 403 as (a), no `Vary` (only-Origin is not a preflight for Java).
    let resp = app
        .clone()
        .oneshot(options(
            "/system/role/list",
            Some("https://example.com"),
            None,
        ))
        .await
        .expect("call service");
    assert_eq!(resp.status(), StatusCode::FORBIDDEN, "(g)");
    assert_no_vary(&resp, "(g) Origin-only OPTIONS /system/role/list");
    assert!(
        !resp.headers().contains_key(header::ALLOW),
        "(g): bare OPTIONS 403 must carry no Allow"
    );

    // (h) bare OPTIONS on a mapped POST-only public route -> Spring's automatic
    // OPTIONS: 200, empty body (`Content-Length: 0`, no content type),
    // `Allow: POST,OPTIONS` (axum's declaration-order value + OPTIONS), `Date`
    // present, full Spring Security header set.
    let resp = app
        .clone()
        .oneshot(options("/system/user/register/qq", None, None))
        .await
        .expect("call service");
    let context = "(h) bare OPTIONS /system/user/register/qq";
    assert_eq!(resp.status(), StatusCode::OK, "{context}");
    assert_security_headers(&resp, context);
    assert_imf_date(&resp, context);
    assert_eq!(header_of(&resp, "allow"), Some("POST,OPTIONS"), "{context}");
    assert!(
        resp.headers().get(header::CONTENT_TYPE).is_none(),
        "{context}: automatic OPTIONS carries no content type"
    );
    assert_eq!(header_of(&resp, "content-length"), Some("0"), "{context}");
    assert_no_vary(&resp, context);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert!(body.is_empty(), "{context}: body must be empty");

    // (i) bare OPTIONS on a mapped GET-only public route -> `Allow` keeps
    // axum's declaration-order `GET,HEAD` with `,OPTIONS` appended:
    // `GET,HEAD,OPTIONS`, exactly Java's automatic OPTIONS for GET mappings
    // (HEAD listed, no spaces), with `Date` present.
    let resp = app
        .clone()
        .oneshot(options("/.well-known/jwks.json", None, None))
        .await
        .expect("call service");
    let context = "(i) bare OPTIONS /.well-known/jwks.json";
    assert_eq!(resp.status(), StatusCode::OK, "{context}");
    assert_imf_date(&resp, context);
    assert_eq!(
        header_of(&resp, "allow"),
        Some("GET,HEAD,OPTIONS"),
        "{context}"
    );
    assert_eq!(header_of(&resp, "content-length"), Some("0"), "{context}");
    assert_no_vary(&resp, context);
    let body = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert!(body.is_empty(), "{context}: body must be empty");
}
