//! Route-level role-gate oneshot test — the wave-1 authz/system fixes (S2).
//!
//! Drives the Router assembled by `_router::routes::router()` via
//! `tower::ServiceExt::oneshot`, with **named-user tokens** for three roles
//! (MAP_MANAGER / MAP_USER / VISITOR) plus the anonymous client-credentials
//! identity, asserting the Java gateway matrix (`bootstrap.yml`
//! authorities-filter + `SecurityFilter` sort comparison) at the route layer:
//!
//! - VISITOR（角色 5）与匿名令牌（`anonymous_vo` 的 `role_id` 同为 VISITOR）
//!   访问 MAP_USER 组路径（`/system/role/list`、`/system/user/info/**`、
//!   `/system/user/update`、`/system/user/update_password`、
//!   `/system/archive/**`、`/api/history/get/**`）一律空体 403 —— 修复前
//!   这些路由只挂 `ExtractAuthInfo`，VISITOR 拿到的是 200。
//! - MAP_MANAGER 访问公告增删改（线上 Nacos 配置放行 MAP_MANAGER，修复前是
//!   `ExtractAdmin` → 403 空体，前端会直接登出）现在能进入业务校验。
//! - `/api/res/**`（Java 网关 MAP_PUNCTUATE 组，不分方法）：MAP_MANAGER 通过
//!   门槛进入 handler（MinIO 未配置的业务文案即到达证据），VISITOR 与
//!   MAP_USER 空体 403 —— 修复前 `GET /api/res/get` 只挂 `ExtractAuthInfo`。
//! - MAP_USER 是 MAP_USER 组的正向对照（门槛放行到 handler）。
//!
//! The only database involved is the auth middleware's `sys_user` lookup: the
//! global `DB_CONN` mock is preloaded with one row per **authentication** —
//! every protected request authenticates twice (router-level
//! `from_extractor::<ExtractAuthInfo>()` layer + the handler's role extractor),
//! so each named-token request consumes two identical rows, in the exact call
//! order of the single sequential test below (anonymous tokens, sub=0, never
//! query). Handler queries go through each router's own `SharedDb` mock and
//! stay empty except where a handler must find a row.

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use tower::ServiceExt;

/// Test JWT secret: set before any JWT operation (same value every call).
const TEST_JWT_SECRET: &str = "auth-gate-test-secret-0123456789abcdef";

/// Build a fresh Router over the given handler-side connection map. Route
/// assembly is pure table building (no DB, no network); oneshot consumes it.
async fn router_with(db: _router::routes::SharedDb) -> Router {
    _router::routes::router(db)
        .await
        .expect("failed to assemble router")
}

/// One `sys_user` row for the auth middleware lookup, with a chosen role.
fn user_row(
    id: i64,
    role: _utils::types::SystemUserRole,
) -> _database::models::system::sys_user::Model {
    _database::models::system::sys_user::Model {
        version: 1,
        id,
        create_time: chrono::Utc::now().naive_utc(),
        update_time: None,
        creator_id: None,
        updater_id: None,
        del_flag: false,
        username: format!("gate-user-{id}"),
        password: "{noop}not-a-real-password".into(),
        nickname: None,
        qq: None,
        phone: None,
        logo: None,
        role_id: role,
        access_policy: None,
        remark: None,
    }
}

/// The global auth-lookup mock: one preloaded `sys_user` row **per
/// authentication**. Every protected request authenticates twice — once at the
/// router-level `from_extractor::<ExtractAuthInfo>()` layer (`/api` and the
/// protected `/system` subtree each mount one) and once at the handler's role
/// extractor — so each named-token request consumes two identical rows.
/// Anonymous tokens (sub=0) never reach the database. The single test below
/// issues exactly: manager ×2, visitor ×10, mapuser ×3 requests (in this order).
fn global_auth_db() -> _router::routes::SharedDb {
    use _utils::types::SystemUserRole as Role;
    let mut queue: Vec<Vec<_database::models::system::sys_user::Model>> = Vec::new();
    for _ in 0..4 {
        queue.push(vec![user_row(329, Role::MapManager)]);
    }
    for _ in 0..20 {
        queue.push(vec![user_row(5, Role::Visitor)]);
    }
    for _ in 0..6 {
        queue.push(vec![user_row(4, Role::MapUser)]);
    }
    let database =
        sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).append_query_results(queue);
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn: database.into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

/// Handler-side mock with no canned rows (gate rejections short-circuit before
/// any handler query; the positive self-info case gets its own canned row).
fn handler_db() -> _router::routes::SharedDb {
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn: sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

/// Handler-side mock carrying one `sys_user` row (id 4) for the self-info read.
fn handler_db_with_mapuser() -> _router::routes::SharedDb {
    use _utils::types::SystemUserRole as Role;
    let database = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([vec![user_row(4, Role::MapUser)]]);
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn: database.into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

fn setup() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: every call sets the SAME value before any JWT operation, and the
    // single test in this binary runs sequentially.
    unsafe { std::env::set_var("JWT_SECRET", TEST_JWT_SECRET) };
    // 幂等：OnceCell 只认第一次；后续调用拿到 Err 直接忽略。
    let _ = _database::DB_CONN.set(global_auth_db());
}

/// Sign an access token for the given subject (named user or 0 = anonymous).
async fn token_for(sub: i64) -> String {
    _utils::jwt::generate_token(
        chrono::Utc::now(),
        sub,
        uuid::Uuid::now_v7(),
        "access",
        chrono::Duration::hours(1),
    )
    .await
    .expect("sign token")
}

async fn call(
    app: Router,
    method: Method,
    uri: &str,
    token: &str,
    json_body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method.clone())
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if let Some(json) = json_body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        let request = builder.body(Body::from(json.to_owned())).expect("request");
        let response = app.oneshot(request).await.expect("call router");
        let (parts, body) = response.into_parts();
        let bytes = to_bytes(body, usize::MAX).await.expect("read body");
        return (parts.status, parts.headers, bytes.to_vec());
    }
    let request = builder.body(Body::empty()).expect("request");
    let response = app.oneshot(request).await.expect("call router");
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.expect("read body");
    (parts.status, parts.headers, bytes.to_vec())
}

/// Java `SecurityFilter` / `response.setComplete()` 的空体 403：无 body、无
/// Content-Type。
fn assert_empty_403(status: StatusCode, headers: &HeaderMap, body: &[u8], scenario: &str) {
    assert_eq!(status, StatusCode::FORBIDDEN, "{scenario}");
    assert!(
        body.is_empty(),
        "{scenario}: body must be empty, got {body:?}"
    );
    assert!(
        headers.get(header::CONTENT_TYPE).is_none(),
        "{scenario}: must not carry a content type"
    );
}

/// The whole matrix in one sequential `#[tokio::test]`: the global auth-mock
/// queue is order-sensitive, so the named-token requests must stay in the
/// exact order the queue was preloaded with (manager → visitor → mapuser × 2).
#[tokio::test]
async fn visitor_gates_and_notice_manager_gate_follow_the_java_matrix() {
    setup();

    let manager = token_for(329).await; // global mock query #1
    let visitor = token_for(5).await; // global mock query #2
    let mapuser = token_for(4).await; // global mock query #3

    // ── B6: 公告增删改放行 MAP_MANAGER（线上 Nacos 配置）────────────────────
    // 修复前 `ExtractAdmin` 把地图管理员挡在 403 空体（前端会直接登出）；
    // 修复后进入业务校验 —— Java 同请求的实测是「公告频道不能为空」。
    let (status, _, body) = call(
        router_with(handler_db()).await,
        Method::PUT,
        "/api/notice/add",
        &manager,
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "manager reaches the notice handler");
    let wire: serde_json::Value = serde_json::from_slice(&body).expect("JSON envelope");
    assert_eq!(wire["error"], true, "{wire}");
    assert_eq!(wire["errorStatus"], 500, "{wire}");
    assert_eq!(wire["message"], "公告频道不能为空", "{wire}");

    // ── /api/res/** 角色门槛（Java 网关 MAP_PUNCTUATE 组，不分方法）────────
    // MAP_MANAGER（角色 1 ≤ 3）通过门槛进入 handler：MinIO 未配置的业务文案
    // 说明请求已经到达业务层（修复前该端点只挂 ExtractAuthInfo，任何已认证
    // 角色都能读取；这是把 Java 矩阵补齐到 res 读路径）。
    let (status, _, body) = call(
        router_with(handler_db()).await,
        Method::GET,
        "/api/res/get?filePath=2026-01-01/a.png",
        &manager,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "manager passes the res gate");
    let wire: serde_json::Value = serde_json::from_slice(&body).expect("JSON envelope");
    assert_eq!(wire["error"], true, "{wire}");
    assert_eq!(wire["message"], "存储空间不存在，无法读取文件", "{wire}");

    // ── 访客门槛：VISITOR 账号访问 MAP_USER 组路径一律空体 403 ─────────────
    for scenario in [
        (Method::GET, "/system/role/list", None),
        (Method::POST, "/api/history/get/list", Some("{}")),
        (Method::GET, "/system/user/info/1", None),
        (Method::POST, "/system/user/update", Some(r#"{"userId":1}"#)),
        (
            Method::POST,
            "/system/user/update_password",
            Some(r#"{"userId":1,"oldPassword":"whatever","newPassword":"newpassword1"}"#),
        ),
        (Method::GET, "/system/archive/last/0", None),
        (Method::GET, "/system/archive/history/0", None),
        (Method::GET, "/system/archive/all_history", None),
        (Method::DELETE, "/system/archive/slot/0", None),
        // res 读路径同样挡访客（Java `/api/res/**` ∈ MAP_PUNCTUATE 组）。
        (Method::GET, "/api/res/get?filePath=2026-01-01/a.png", None),
    ] {
        let (method, uri, body) = scenario;
        let (status, headers, body) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &visitor,
            body,
        )
        .await;
        assert_empty_403(status, &headers, &body, &format!("visitor {method} {uri}"));
    }

    // ── 匿名（client_credentials）令牌：role_id = VISITOR → 同样空体 403 ──
    // Java 实测匿名访问这些路径同为 403；`ExtractMapUser` 不得放行匿名。
    let anonymous = token_for(0).await;
    for (method, uri, body) in [
        (Method::GET, "/system/role/list", None),
        (Method::POST, "/api/history/get/list", Some("{}")),
        (Method::GET, "/system/user/info/1", None),
    ] {
        let (status, headers, body) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &anonymous,
            body,
        )
        .await;
        assert_empty_403(
            status,
            &headers,
            &body,
            &format!("anonymous {method} {uri}"),
        );
    }

    // ── MAP_USER 反向对照：res 读路径对 MAP_USER（角色 4 > 3）空体 403 ────
    let (status, headers, body) = call(
        router_with(handler_db()).await,
        Method::GET,
        "/api/res/get?filePath=2026-01-01/a.png",
        &mapuser,
        None,
    )
    .await;
    assert_empty_403(status, &headers, &body, "mapuser res/get");

    // ── MAP_USER 正向对照：门槛放行到 handler ─────────────────────────────
    let (status, _, body) = call(
        router_with(handler_db()).await,
        Method::GET,
        "/system/role/list",
        &mapuser,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "mapuser passes the MAP_USER gate");
    let wire: serde_json::Value = serde_json::from_slice(&body).expect("JSON envelope");
    assert_eq!(wire["error"], false, "{wire}");
    assert_eq!(wire["data"].as_array().expect("role list").len(), 6);

    // MAP_USER 读本人：走完整 do_get_info（Java `SysUserController.getUserInfo`
    // 的「本人」分支）—— 12 字段完整 VO。
    let (status, _, body) = call(
        router_with(handler_db_with_mapuser()).await,
        Method::GET,
        "/system/user/info/4",
        &mapuser, // global mock query #4
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let wire: serde_json::Value = serde_json::from_slice(&body).expect("JSON envelope");
    assert_eq!(wire["error"], false, "{wire}");
    let mut keys: Vec<&str> = wire["data"]
        .as_object()
        .expect("data object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "accessPolicy",
            "id",
            "logo",
            "nickname",
            "phone",
            "qq",
            "remark",
            "roleId",
            "updateTime",
            "updaterId",
            "username",
            "version",
        ],
        "self-info returns the full 12-field Java SysUserVo: {wire}"
    );
}
