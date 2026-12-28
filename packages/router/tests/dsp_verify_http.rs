//! `POST /dsp/verify` 的校验段测试：直接驱动 [`verify_body`]（判定 + HTTP 包装）。
//! 进程里只装一份启用的 DSP 配置（`OnceLock` 只能装一次，lib 测试进程里
//! `router()` 已按环境装了 None）。
//!
//! handler 的 HTTP 层（限流 + State 注入 + 吊销判定）由其他测试覆盖；这里只测
//! DSP 校验段的纯逻辑与 HTTP 包装（状态码 / no-store / 应答体）。

use axum::http::StatusCode;
use axum::response::Response;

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

fn signed_body(config: &_functions::functions::dsp::DspConfig, kid: i64, now: i64) -> String {
    let payload = format!("uid=7&exp={}&ver=0", now + 600);
    let signature = protocol::sign(
        config.edge_token(kid as usize % config.edge_slot_count()),
        &protocol::edge_sign_message(&payload, &now.to_string()),
    );
    serde_json::json!({ "payload": payload, "timestamp": now.to_string(), "signature": signature, "kid": kid })
        .to_string()
}

async fn call(
    app: &_functions::functions::dsp::DspConfig,
    content_type: Option<&str>,
    body: String,
) -> Response {
    let now = _functions::functions::dsp::verify::now_epoch_seconds();
    dsp::verify_body(
        app,
        content_type.unwrap_or("application/json"),
        body.as_bytes(),
        now,
        None,
    )
}

async fn text(response: Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("body");
    String::from_utf8_lossy(&bytes).into_owned()
}

fn app() -> _functions::functions::dsp::DspConfig {
    assert!(install_state(Some(std::sync::Arc::new(config()))).is_some());
    config()
}

#[tokio::test]
async fn signed_callback_passes_with_200_no_store_and_empty_body() {
    let app = app();
    let now = _functions::functions::dsp::verify::now_epoch_seconds();
    for kid in [0, 1, 2, 9] {
        let response = call(
            &app,
            Some("application/json; charset=utf-8"),
            signed_body(&app, kid, now),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "kid={kid}");
        assert_eq!(
            response.headers()[axum::http::header::CACHE_CONTROL],
            "no-store"
        );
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
    assert_eq!(
        response.headers()[axum::http::header::CACHE_CONTROL],
        "no-store"
    );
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
    let response = call(&app, Some(""), signed).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = call(&app, Some("application/json"), "{not json".to_owned()).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(text(response).await.contains("JSON"));
}
