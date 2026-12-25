//! `POST /dsp/verify` 的 HTTP 层集成测试：独立测试二进制，进程里只装一份启用的
//! DSP 配置（`OnceLock` 只能装一次，lib 测试进程里 `router()` 已按环境装了 None）。
//! 用最小 `Router<()>` 直接挂 handler——handler 只取 `Request`，不需要 State 与数据库。

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
};
use tower::ServiceExt;

use _functions::functions::dsp::{config::EnvLookup, protocol};
use _router::routes::dsp::{self, install_state};

const SIGNING_KEY: &str = "dsp-http-test-signing-key-0123456789abcdef";
const EDGE_KEYS: [&str; 2] = [
    "dsp-http-test-edge-key-one-0123456789abcdef",
    "dsp-http-test-edge-key-two-fedcba9876543210",
];

fn config() -> _functions::functions::dsp::DspConfig {
    let edge_tokens = EDGE_KEYS.join(",");
    let vars: std::collections::HashMap<&str, &str> = [
        ("DSP_SIGNING_SECRET_KEY", SIGNING_KEY),
        ("DSP_COOKIE_PREFIX", "DSP-"),
        ("DSP_COOKIE_DOMAIN", ""),
        ("DSP_COOKIE_PATH", "/"),
        ("DSP_COOKIE_SAME_SITE", "Lax"),
        ("DSP_SIGNING_EXPIRY_SECONDS", "3600"),
        ("DSP_ISSUE_ALLOWED_ROLES", "ADMIN"),
        ("DSP_EDGE_TOKENS", edge_tokens.as_str()),
        ("DSP_EDGE_CALLBACK_WINDOW_SECONDS", "300"),
        ("DSP_EDGE_TICKET_TOLERANCE_SECONDS", "30"),
    ]
    .into();
    let lookup: EnvLookup<'_> = &|name: &str| Ok(vars.get(name).map(|value| (*value).to_owned()));
    _functions::functions::dsp::DspConfig::from_lookup(lookup)
        .expect("valid config")
        .expect("enabled")
}

fn app() -> Router {
    let config = config();
    assert!(install_state(Some(std::sync::Arc::new(config))).is_some());
    Router::new().route("/dsp/verify", axum::routing::post(dsp::verify_handler))
}

fn signed_body(config: &_functions::functions::dsp::DspConfig, kid: i64, now: i64) -> String {
    let payload = format!("uid=7&exp={}", now + 600);
    let signature = protocol::sign(
        config.edge_token(kid as usize % config.edge_slot_count()),
        &protocol::edge_sign_message(&payload, &now.to_string()),
    );
    serde_json::json!({ "payload": payload, "timestamp": now.to_string(), "signature": signature, "kid": kid })
        .to_string()
}

async fn call(app: &Router, content_type: Option<&str>, body: String) -> Response {
    let mut request = Request::builder().method("POST").uri("/dsp/verify");
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    app.clone()
        .oneshot(request.body(Body::from(body)).expect("request"))
        .await
        .expect("response")
}

async fn text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
async fn signed_callback_passes_with_200_no_store_and_empty_body() {
    let app = app();
    let now = _functions::functions::dsp::verify::now_epoch_seconds();
    for kid in [0, 1, 2, 9] {
        let response = call(
            &app,
            Some("application/json; charset=utf-8"),
            signed_body(dsp::current().expect("installed").as_ref(), kid, now),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "kid={kid}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(text(response).await, "");
    }
}

#[tokio::test]
async fn tampered_signature_is_rejected_with_403_and_message() {
    let app = app();
    let config = dsp::current().expect("installed");
    let now = _functions::functions::dsp::verify::now_epoch_seconds();
    let mut body: serde_json::Value =
        serde_json::from_str(&signed_body(&config, 1, now)).expect("json");
    body["signature"] = serde_json::Value::String("0".repeat(64));
    let response = call(&app, Some("application/json"), body.to_string()).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let message =
        serde_json::from_str::<serde_json::Value>(&text(response).await).expect("json")["message"]
            .as_str()
            .unwrap()
            .to_owned();
    assert_eq!(
        message,
        _functions::functions::dsp::verify::deny::SIGNATURE_MISMATCH
    );
}

#[tokio::test]
async fn wrong_content_type_and_unparsable_body_are_403() {
    let app = app();
    let config = dsp::current().expect("installed");
    let now = _functions::functions::dsp::verify::now_epoch_seconds();
    let signed = signed_body(&config, 0, now);
    let response = call(&app, Some("text/plain"), signed.clone()).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(text(response).await.contains("Content-Type"));
    let response = call(&app, None, signed).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = call(&app, Some("application/json"), "{not json".to_owned()).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(text(response).await.contains("JSON"));
}

#[tokio::test]
async fn get_method_is_not_routed() {
    let app = app();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/dsp/verify")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}
