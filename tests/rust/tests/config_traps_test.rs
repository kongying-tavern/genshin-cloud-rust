//! 配置陷阱回归测试（wave 2 · S6）：
//! - `TRUST_PROXY_HEADERS` 显式布尔解析（`false`/`0`/空串/未设置一律不信任；
//!   `1`/`true`/`yes`/`on` 大小写不敏感才信任）；
//! - 代理头取值非法（如 `X-Real-IP: not-an-ip`）时忽略并回退，不返回 HTTP 500；
//! - 会话存储 `required` 且不可达时 `oauth_parse_token` fail-closed 拒绝而非降级
//!   （与后端无关：用测试用的不可达存储锁定端口契约）；真库下走真实会话存储。
//!
//! 本测试文件作为独立测试进程运行，进程内环境变量由全局锁串行并经 RAII
//! 守卫恢复，互不干扰。

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use axum::{
    body::Body,
    extract::FromRequestParts,
    http::{Request, StatusCode},
};
use sea_orm::{DatabaseBackend, MockDatabase};
use tower::ServiceExt;

use _functions::functions::system::oauth::oauth_parse_token;
use _router::middlewares::ExtractIP;
use _utils::{jwt::generate_token, types::SystemUserRole};

const TEST_JWT_SECRET: &str = "config-traps-test-secret-0123456789abcdef";

static TRUST_PROXY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static SESSION_STORE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// RAII 环境变量守卫：构造时设置/移除指定变量，Drop 时恢复原值（即使断言 panic）。
struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, val: Option<&str>) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: 对应变量的读写均由专属全局锁串行。
        unsafe {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: 持有对应全局锁期间恢复原值。
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn parts_with_headers(headers: &[(&str, &str)]) -> axum::http::request::Parts {
    let mut builder = Request::builder().uri("/test");
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    builder.body(()).expect("build request").into_parts().0
}

#[tokio::test]
async fn trust_proxy_headers_boolean_parsing() {
    let _lock = TRUST_PROXY_LOCK.lock().await;
    let expected = SocketAddr::new("203.0.113.10".parse::<IpAddr>().unwrap(), 0);

    // 未设置 / 空串 / false / 0 / 其它非真值：一律不信任代理头，返回 None
    for falsy in [
        None,
        Some(""),
        Some("   "),
        Some("0"),
        Some("false"),
        Some("FALSE"),
        Some("False"),
        Some("no"),
        Some("off"),
        Some("invalid"),
    ] {
        let _guard = EnvGuard::set("TRUST_PROXY_HEADERS", falsy);
        let mut parts = parts_with_headers(&[("X-Real-IP", "203.0.113.10")]);
        let extracted = ExtractIP::from_request_parts(&mut parts, &())
            .await
            .expect("ExtractIP must not reject");
        assert_eq!(
            extracted.0, None,
            "TRUST_PROXY_HEADERS={falsy:?} must NOT trust proxy headers"
        );
    }

    // 显式真值：1 / true / yes / on（大小写不敏感，允许首尾空白）
    for truthy in [
        "1", "true", "TRUE", "True", " true ", "yes", "YES", "on", "ON",
    ] {
        let _guard = EnvGuard::set("TRUST_PROXY_HEADERS", Some(truthy));
        let mut parts = parts_with_headers(&[("X-Real-IP", "203.0.113.10")]);
        let extracted = ExtractIP::from_request_parts(&mut parts, &())
            .await
            .expect("ExtractIP must not reject");
        assert_eq!(
            extracted.0,
            Some(expected),
            "TRUST_PROXY_HEADERS={truthy:?} must trust proxy headers"
        );
    }
}

#[tokio::test]
async fn invalid_proxy_ip_header_falls_back_instead_of_500() {
    let _lock = TRUST_PROXY_LOCK.lock().await;
    let _guard = EnvGuard::set("TRUST_PROXY_HEADERS", Some("true"));

    // 仅传非法 X-Real-IP → 忽略并返回 None（回退 socket 地址），不抛 500
    let mut parts = parts_with_headers(&[("X-Real-IP", "not-an-ip")]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("invalid X-Real-IP must not return 500");
    assert_eq!(extracted.0, None);

    // 非法 X-Real-IP + 合法 X-Forwarded-For → 跳过非法头、继续尝试 X-Forwarded-For
    let mut parts = parts_with_headers(&[
        ("X-Real-IP", "not-an-ip"),
        ("X-Forwarded-For", "203.0.113.20, 198.51.100.1"),
    ]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("invalid X-Real-IP should fall through to X-Forwarded-For");
    assert_eq!(
        extracted.0,
        Some(SocketAddr::new("203.0.113.20".parse().unwrap(), 0))
    );

    // 两个代理头都非法 → 全部忽略、返回 None
    let mut parts = parts_with_headers(&[
        ("X-Real-IP", "not-an-ip"),
        ("X-Forwarded-For", "also-bad, 203.0.113.20"),
    ]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("all-invalid proxy headers must fall back to None");
    assert_eq!(extracted.0, None);

    // 仅传合法 X-Forwarded-For → 取首个客户端地址
    let mut parts = parts_with_headers(&[("X-Forwarded-For", "203.0.113.30, 198.51.100.2")]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("valid X-Forwarded-For");
    assert_eq!(
        extracted.0,
        Some(SocketAddr::new("203.0.113.30".parse().unwrap(), 0))
    );

    // IPv6 代理头同样合法
    let mut parts = parts_with_headers(&[("X-Real-IP", "2001:db8::1")]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("valid IPv6 X-Real-IP");
    assert_eq!(
        extracted.0,
        Some(SocketAddr::new("2001:db8::1".parse().unwrap(), 0))
    );

    // 无任何代理头 → None
    let mut parts = parts_with_headers(&[]);
    let extracted = ExtractIP::from_request_parts(&mut parts, &())
        .await
        .expect("absent proxy headers");
    assert_eq!(extracted.0, None);
}

#[tokio::test]
async fn router_ignores_invalid_proxy_ip_header_end_to_end() {
    let _lock = TRUST_PROXY_LOCK.lock().await;
    let _guard = EnvGuard::set("TRUST_PROXY_HEADERS", Some("true"));

    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: 单二进制测试，仅设置一次固定测试密钥（不并发修改）。
    unsafe {
        std::env::set_var("JWT_SECRET", TEST_JWT_SECRET);
    }

    let db = Arc::new(_database::DatabaseConnectionMap {
        pg_conn: MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    });
    let app = _router::routes::router(db).await.expect("build router");

    // 路由全局挂载了 ExtractIP 层：未修复前非法 X-Real-IP 会直接让公开端点也 500
    let req = Request::builder()
        .uri("/.well-known/jwks.json")
        .header("X-Real-IP", "not-an-ip")
        .body(Body::empty())
        .expect("build request");
    let resp = app.oneshot(req).await.expect("oneshot");
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "invalid X-Real-IP must not trigger HTTP 500 from global ExtractIP layer"
    );
}

fn mock_user(id: i64) -> _database::models::system::sys_user::Model {
    _database::models::system::sys_user::Model {
        version: 1,
        id,
        create_time: chrono::Utc::now().naive_utc(),
        update_time: None,
        creator_id: None,
        updater_id: None,
        del_flag: false,
        username: "session-store-tester".into(),
        password: String::new(),
        nickname: None,
        qq: None,
        phone: None,
        logo: None,
        role_id: SystemUserRole::MapUser,
        access_policy: None,
        remark: None,
    }
}

/// 测试用「不可达」会话存储：所有操作返回 `Err`（无法判定存在性），`required`
/// 可配。用来锁定端口契约：required → 调用方 fail-closed；非 required → 降级
/// 查库。替代了重构前「`redis_conn: None` + `REDIS_REQUIRED`」的组合。
#[derive(Debug, Clone)]
struct UnavailableStore {
    required: bool,
}

#[async_trait::async_trait]
impl _database::TokenStore for UnavailableStore {
    fn required(&self) -> bool {
        self.required
    }

    fn kind(&self) -> &'static str {
        "test-unavailable"
    }

    async fn ping(&self) -> anyhow::Result<()> {
        anyhow::bail!("unavailable")
    }

    async fn put_access(
        &self,
        _subject_id: i64,
        _jti: uuid::Uuid,
        _payload: &serde_json::Value,
        _ttl: std::time::Duration,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("unavailable")
    }

    async fn put_refresh(
        &self,
        _subject_id: i64,
        _jti: uuid::Uuid,
        _access_jti: uuid::Uuid,
        _ttl: std::time::Duration,
    ) -> anyhow::Result<bool> {
        anyhow::bail!("unavailable")
    }

    async fn get_access(
        &self,
        _subject_id: i64,
        _jti: uuid::Uuid,
    ) -> anyhow::Result<Option<serde_json::Value>> {
        anyhow::bail!("unavailable")
    }

    async fn claim_refresh(
        &self,
        _subject_id: i64,
        _jti: uuid::Uuid,
    ) -> anyhow::Result<Option<uuid::Uuid>> {
        anyhow::bail!("unavailable")
    }

    async fn delete_access(&self, _subject_id: i64, _jti: uuid::Uuid) -> anyhow::Result<()> {
        anyhow::bail!("unavailable")
    }

    async fn revoke_all(&self, _subject_id: i64) -> anyhow::Result<()> {
        anyhow::bail!("unavailable")
    }

    async fn subject_version(&self, _subject_id: i64) -> anyhow::Result<u64> {
        anyhow::bail!("unavailable")
    }
}

fn store_db(required: bool, pg: sea_orm::DatabaseConnection) -> _database::DatabaseConnectionMap {
    _database::DatabaseConnectionMap {
        pg_conn: pg,
        minio_conn: None,
        token_store: std::sync::Arc::new(UnavailableStore { required }),
    }
}

/// 会话存储 `required` 且不可达时 `oauth_parse_token` fail-closed 拒绝而非降级；
/// 非 required 时降级（匿名放行、普通用户查库）。与具体后端无关。
#[tokio::test]
async fn oauth_parse_token_fails_closed_when_the_session_store_is_required_and_unavailable() {
    let _lock = SESSION_STORE_LOCK.lock().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: 单二进制测试，仅设置固定测试密钥（与其它用例同值）。
    unsafe {
        std::env::set_var("JWT_SECRET", TEST_JWT_SECRET);
    }

    let now = chrono::Utc::now();
    let anon_token = generate_token(
        now,
        0,
        uuid::Uuid::now_v7(),
        "access",
        chrono::Duration::hours(1),
    )
    .await
    .expect("generate anon token");
    let user_token = generate_token(
        now,
        42,
        uuid::Uuid::now_v7(),
        "access",
        chrono::Duration::hours(1),
    )
    .await
    .expect("generate user token");

    // 1) required + 不可达：匿名令牌也必须 fail-closed，不能直接放行
    let db = store_db(
        true,
        MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
    );
    let err = oauth_parse_token(&db, anon_token.clone())
        .await
        .expect_err("required store that is unavailable must reject anonymous token");
    assert!(
        err.to_string()
            .contains("Session store unavailable (test-unavailable: required)"),
        "unexpected error: {err:#}"
    );

    // 2) required + 不可达：普通用户令牌必须 fail-closed，不能降级查库
    let db = store_db(
        true,
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[mock_user(42)]])
            .into_connection(),
    );
    let err = oauth_parse_token(&db, user_token.clone())
        .await
        .expect_err("required store that is unavailable must reject user token");
    assert!(
        err.to_string()
            .contains("Session store unavailable (test-unavailable: required)"),
        "unexpected error: {err:#}"
    );

    // 3) 非 required + 不可达：允许降级，匿名令牌放行
    let db = store_db(
        false,
        MockDatabase::new(DatabaseBackend::Postgres).into_connection(),
    );
    let (vo, claims) = oauth_parse_token(&db, anon_token)
        .await
        .expect("non-required store that is unavailable should degrade for anonymous token");
    assert_eq!(vo.id, 0);
    assert_eq!(claims.sub, 0);

    // 4) 非 required + 不可达：允许降级查库返回用户 VO
    let db = store_db(
        false,
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[mock_user(42)]])
            .into_connection(),
    );
    let (vo, claims) = oauth_parse_token(&db, user_token)
        .await
        .expect("non-required store that is unavailable should degrade to DB lookup");
    assert_eq!(vo.id, 42);
    assert_eq!(claims.sub, 42);
}

/// 真库端到端校验（由 `GCS_TEST_DB=1` 门控；不建表、不删表，只操作单个唯一
/// UUIDv7 的会话条目并在结束时清理）——走 `connect_db_map()` 的真实会话存储
/// （`SESSION_STORE`，CI 为 PostgreSQL）：
/// 1) 条目不存在 → `Token revoked`；
/// 2) 写入会话后 → 解析成功（缓存的 VO 生效）；
/// 3) 删除会话后 → 再次拒绝。
#[tokio::test]
async fn oauth_parse_token_live_session_store_db() {
    if std::env::var("GCS_TEST_DB").is_err() {
        return;
    }
    let _lock = SESSION_STORE_LOCK.lock().await;
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: 单二进制测试，仅设置固定测试密钥（与其它用例同值）。
    unsafe {
        std::env::set_var("JWT_SECRET", TEST_JWT_SECRET);
    }

    let db = _database::connect_db_map()
        .await
        .expect("GCS_TEST_DB=1: connect_db_map must succeed (use DB_HOST=127.0.0.1 on Windows)");
    db.token_store
        .ping()
        .await
        .expect("live session store ping");

    let jti = uuid::Uuid::now_v7();
    let token = generate_token(
        chrono::Utc::now(),
        0,
        jti,
        "access",
        chrono::Duration::hours(1),
    )
    .await
    .expect("generate access token");

    // 1) 条目不存在 → Token revoked
    let err = oauth_parse_token(&db, token.clone())
        .await
        .expect_err("absent session entry must be rejected as revoked");
    assert!(
        err.to_string().contains("Token revoked"),
        "unexpected error: {err:#}"
    );

    // 2) 写入会话 → 命中缓存，放行
    assert!(
        db.token_store
            .put_access(
                0,
                jti,
                &serde_json::json!({"anon": true}),
                std::time::Duration::from_secs(60)
            )
            .await
            .expect("seed session entry"),
    );
    let (vo, claims) = oauth_parse_token(&db, token.clone())
        .await
        .expect("present session entry must parse");
    assert_eq!(vo.id, 0);
    assert_eq!(claims.jti, jti);

    // 3) 删除会话 → 立即吊销
    db.token_store
        .delete_access(0, jti)
        .await
        .expect("delete session entry");
    let err = oauth_parse_token(&db, token)
        .await
        .expect_err("deleted session entry must be rejected as revoked");
    assert!(
        err.to_string().contains("Token revoked"),
        "unexpected error: {err:#}"
    );
}
