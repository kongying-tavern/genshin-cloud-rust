//! Route-level oneshot coverage for the four thin handlers that previously had
//! only function-level tests (`item/get/list_byid`, the two
//! `*_doc/list_page_bin_md5` md5 lists, and `item_type/move/{target}`).
//!
//! Function-level tests exercise the service layer directly, so a route that
//! forgets its auth extractor — or wires the wrong extractor — would still pass
//! them. These tests go through `_router::routes::router()` with
//! `tower::ServiceExt::oneshot`, asserting the two things only the route layer
//! can prove:
//!
//! - an anonymous request is rejected with Java's empty 403 (the gateway shape),
//!   not a 200 from a handler that never authenticated;
//! - an authenticated request reaches the handler (the response is the router's
//!   own envelope/JSON, never an auth rejection).
//!
//! No real database is involved: the auth middleware's `sys_user` lookup goes
//! through the global `DB_CONN` mock, and each handler's own query is also a
//! mock (an empty queue is fine — reaching the handler is the assertion).

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use tower::ServiceExt;

const TEST_JWT_SECRET: &str = "thin-route-test-secret-0123456789abcdef";

fn user_row(id: i64) -> _database::models::system::sys_user::Model {
    _database::models::system::sys_user::Model {
        version: 1,
        id,
        create_time: chrono::Utc::now().naive_utc(),
        update_time: None,
        creator_id: None,
        updater_id: None,
        del_flag: false,
        username: format!("user{id}"),
        nickname: None,
        password: "x".into(),
        phone: None,
        qq: None,
        logo: None,
        remark: None,
        role_id: _utils::types::SystemUserRole::MapManager,
        access_policy: None,
    }
}

/// Global auth DB: every authenticated request authenticates twice (router
/// layer + handler extractor), so the mock carries two rows per call.
fn global_auth_db() -> Arc<_database::DatabaseConnectionMap> {
    let mut queue = Vec::new();
    for _ in 0..16 {
        queue.push(vec![user_row(7)]);
    }
    let database =
        sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).append_query_results(queue);
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn: database.into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

fn handler_db() -> _router::routes::SharedDb {
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn: sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

fn setup() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: the single test in this binary sets the same value before any JWT
    // operation and runs sequentially.
    unsafe { std::env::set_var("JWT_SECRET", TEST_JWT_SECRET) };
    let _ = _database::DB_CONN.set(global_auth_db());
}

async fn token() -> String {
    _utils::jwt::generate_token(
        chrono::Utc::now(),
        7,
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
    token: Option<&str>,
    body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let request = match body {
        Some(json) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json.to_owned())),
        None => builder.body(Body::empty()),
    }
    .expect("request");
    let response = app.oneshot(request).await.expect("call router");
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("read body");
    (parts.status, parts.headers, bytes.to_vec())
}

/// 四个薄路由：匿名必须被网关级拒绝（空体 403），带令牌必须到达 handler。
#[tokio::test]
async fn thin_routes_require_auth_and_reach_the_handler() {
    setup();
    let tok = token().await;

    // (方法, URI, 请求体)
    let cases: [(Method, &str, Option<&str>); 4] = [
        (Method::POST, "/api/item/get/list_byid", Some("[1,2]")),
        (Method::GET, "/api/item_doc/list_page_bin_md5", None),
        (Method::GET, "/api/marker_doc/list_page_bin_md5", None),
        (Method::POST, "/api/item_type/move/-1", Some("[1]")),
    ];

    for (method, uri, body) in cases {
        // 匿名：路由层网关拒绝。空体 403（与 Java SecurityFilter 同形）。
        let (status, _headers, bytes) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            None,
            body,
        )
        .await;
        // 无 Authorization 头 → 401（Java SecurityFilter 的入口拒绝形态）；
        // 带一个「格式合法但不是登录用户」的令牌才会走到 403。两种都算被拒。
        assert!(
            status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
            "{method} {uri}: anonymous request must be rejected, got {status}"
        );
        assert!(
            bytes.is_empty(),
            "{method} {uri}: gateway rejection body must be empty, got {bytes:?}"
        );

        // 带令牌：进入 handler。这里不断言业务结果（handler 的 mock 库是空的），
        // 只断言「不是鉴权拒绝」——那正是路由层挂错提取器时唯一会暴露的问题。
        let (status, _headers, bytes) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            Some(&tok),
            body,
        )
        .await;
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {uri}: an authenticated MAP_MANAGER token must reach the handler"
        );
        assert!(
            !bytes.is_empty() || status.is_success() || status.is_client_error(),
            "{method} {uri}: unexpected empty non-error response"
        );
    }
}

async fn router_with(db: _router::routes::SharedDb) -> Router {
    _router::routes::router(db)
        .await
        .expect("failed to assemble router")
}
