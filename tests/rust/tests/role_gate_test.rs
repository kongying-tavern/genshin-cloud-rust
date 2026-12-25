//! Route-level reverse authorization matrix (round-9 P2).
//!
//! `auth_gate_test` covers VISITOR/MAP_USER gates on the MAP_USER group and the
//! `/api/res/**` punctuate gate. This binary adds the two missing groups:
//!
//! - every `ExtractAdmin` route must reject MAP_MANAGER / MAP_USER / VISITOR
//!   with the gateway's empty 403 (previously zero reverse coverage — relaxing
//!   `ExtractAdmin` to `ExtractManager` would not fail any test);
//! - `ExtractManager` and `ExtractPunctuate` routes must reject the roles below
//!   them the same way;
//! - the unprefixed copies that `routes::router()` merges at the root (the Vite
//!   dev-proxy entry points) must enforce the same gates as their `/api/*`
//!   twins.
//!
//! The global `DB_CONN` mock carries two `sys_user` rows per named-token
//! request (router-level `ExtractAuthInfo` + the handler's role extractor).

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode, header},
};
use tower::ServiceExt;

const TEST_JWT_SECRET: &str = "role-gate-test-secret-0123456789abcdef";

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

fn handler_db() -> _router::routes::SharedDb {
    Arc::new(_database::DatabaseConnectionMap {
        pg_conn: sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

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

/// Issue `count` requests that all authenticate as `role`, preloading two rows
/// per request into the global auth mock.
fn auth_queue(
    role: _utils::types::SystemUserRole,
    id: i64,
    count: usize,
) -> Vec<Vec<_database::models::system::sys_user::Model>> {
    let mut queue = Vec::with_capacity(count * 2);
    for _ in 0..count * 2 {
        queue.push(vec![user_row(id, role)]);
    }
    queue
}

async fn call(
    app: Router,
    method: Method,
    uri: &str,
    token: &str,
    json_body: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let request = match json_body {
        Some(json) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(json.to_owned()))
            .expect("request"),
        None => builder.body(Body::empty()).expect("request"),
    };
    let response = app.oneshot(request).await.expect("call router");
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.expect("read body");
    (parts.status, parts.headers, bytes.to_vec())
}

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

fn setup() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: same value on every call, single test in this binary.
    unsafe { std::env::set_var("JWT_SECRET", TEST_JWT_SECRET) };
}

/// 一组「非 Admin 角色访问 Admin-only 路由」的反向断言。
/// 请求顺序必须与预加载的 mock 队列顺序一致（每个请求 2 行）。
#[tokio::test]
async fn manager_user_and_visitor_cannot_reach_admin_only_routes() {
    use _utils::types::SystemUserRole as Role;
    setup();

    let manager = token_for(329).await;
    let mapuser = token_for(4).await;
    let visitor = token_for(5).await;

    // ── Admin-only 路由（ExtractAdmin）对 MAP_MANAGER / MAP_USER / VISITOR 一律空体 403
    // 全部 22 条 `ExtractAdmin` 路由条目（round-10 复检 N-09：此前只覆盖 9 条，
    // 漏掉的 13 条即使把 `ExtractAdmin` 放宽成 `ExtractManager` 也不会变红）。
    let admin_routes: &[(Method, &str, Option<&str>)] = &[
        // /api/cache/* —— 10 条（camelCase 与 snake 别名各算一条路由）
        (Method::DELETE, "/api/cache/marker", None),
        (Method::DELETE, "/api/cache/iconTag", None),
        (Method::DELETE, "/api/cache/icon_tag", None),
        (Method::DELETE, "/api/cache/icon", None),
        (Method::DELETE, "/api/cache/area", None),
        (Method::DELETE, "/api/cache/item", None),
        (Method::DELETE, "/api/cache/commonItem", None),
        (Method::DELETE, "/api/cache/common_item", None),
        (Method::DELETE, "/api/cache/marker_link", None),
        (Method::DELETE, "/api/cache/notice", None),
        // /api/app、/api/score —— 3 条
        (
            Method::POST,
            "/api/app/trigger/update",
            Some("{\"channel\":\"all\"}"),
        ),
        (Method::POST, "/api/score/generate", Some("{}")),
        (Method::POST, "/api/score/data", Some("{}")),
        // /system/* —— 9 条
        (Method::POST, "/system/action_log/list", Some("{}")),
        (Method::POST, "/system/device/list", Some("{}")),
        (Method::POST, "/system/device/update", Some("{}")),
        (Method::POST, "/system/invitation/list", Some("{}")),
        (Method::POST, "/system/invitation/update", Some("{}")),
        (Method::DELETE, "/system/invitation/999", None),
        (Method::DELETE, "/system/user/999", None),
        (Method::DELETE, "/system/user/kick_out/999", None),
        (
            Method::POST,
            "/system/user/update_password_by_admin",
            Some("{\"userId\":999,\"password\":\"newpassword1\"}"),
        ),
    ];
    // 每个角色尝试一遍全部 admin 路由（三个角色各 22 次）。
    let mut queue = Vec::new();
    queue.extend(auth_queue(Role::MapManager, 329, admin_routes.len()));
    queue.extend(auth_queue(Role::MapUser, 4, admin_routes.len()));
    queue.extend(auth_queue(Role::Visitor, 5, admin_routes.len()));
    // ── Manager 组（ExtractManager）：MAP_USER / VISITOR 空体 403
    let manager_routes: &[(Method, &str, Option<&str>)] = &[
        (Method::PUT, "/api/icon/add", Some("{}")),
        (Method::PUT, "/api/item/add", Some("{}")),
        (Method::PUT, "/api/tag/add", Some("{}")),
        (Method::PUT, "/api/icon_type/add", Some("{}")),
        (Method::PUT, "/api/item_type/add", Some("{}")),
        (Method::PUT, "/api/area/add", Some("{}")),
    ];
    queue.extend(auth_queue(Role::MapUser, 4, manager_routes.len()));
    queue.extend(auth_queue(Role::Visitor, 5, manager_routes.len()));
    // ── Punctuate 组（ExtractPunctuate）：MAP_USER / VISITOR 空体 403
    let punctuate_routes: &[(Method, &str, Option<&str>)] = &[
        (Method::PUT, "/api/marker/single", Some("{}")),
        (Method::POST, "/api/marker/single", Some("{}")),
        (Method::POST, "/api/marker/tweak", Some("[]")),
        (Method::DELETE, "/api/marker/999", None),
        (Method::POST, "/api/marker_link/link", Some("[]")),
        (Method::DELETE, "/api/marker_link/delete", Some("[]")),
    ];
    queue.extend(auth_queue(Role::MapUser, 4, punctuate_routes.len()));
    queue.extend(auth_queue(Role::Visitor, 5, punctuate_routes.len()));
    // ── 无前缀合并副本（Vite dev proxy 入口）必须与 /api/* 同门槛：
    //    visitor → /history/get/list 403；manager → /cache/marker 403。
    queue.extend(auth_queue(Role::Visitor, 5, 1));
    queue.extend(auth_queue(Role::MapManager, 329, 1));
    let database =
        sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).append_query_results(queue);
    let _ = _database::DB_CONN.set(Arc::new(_database::DatabaseConnectionMap {
        pg_conn: database.into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    }));

    for (method, uri, body) in admin_routes {
        let (status, headers, resp) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &manager,
            *body,
        )
        .await;
        assert_empty_403(status, &headers, &resp, &format!("manager {method} {uri}"));
    }
    for (method, uri, body) in admin_routes {
        let (status, headers, resp) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &mapuser,
            *body,
        )
        .await;
        assert_empty_403(status, &headers, &resp, &format!("mapuser {method} {uri}"));
    }
    for (method, uri, body) in admin_routes {
        let (status, headers, resp) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &visitor,
            *body,
        )
        .await;
        assert_empty_403(status, &headers, &resp, &format!("visitor {method} {uri}"));
    }
    for (method, uri, body) in manager_routes {
        let (status, headers, resp) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &mapuser,
            *body,
        )
        .await;
        assert_empty_403(status, &headers, &resp, &format!("mapuser {method} {uri}"));
    }
    for (method, uri, body) in manager_routes {
        let (status, headers, resp) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &visitor,
            *body,
        )
        .await;
        assert_empty_403(status, &headers, &resp, &format!("visitor {method} {uri}"));
    }
    for (method, uri, body) in punctuate_routes {
        let (status, headers, resp) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &mapuser,
            *body,
        )
        .await;
        assert_empty_403(status, &headers, &resp, &format!("mapuser {method} {uri}"));
    }
    for (method, uri, body) in punctuate_routes {
        let (status, headers, resp) = call(
            router_with(handler_db()).await,
            method.clone(),
            uri,
            &visitor,
            *body,
        )
        .await;
        assert_empty_403(status, &headers, &resp, &format!("visitor {method} {uri}"));
    }
    // 无前缀副本：visitor 访问 /history/get/list、manager 访问 /cache/marker 都被拒。
    let (status, headers, resp) = call(
        router_with(handler_db()).await,
        Method::POST,
        "/history/get/list",
        &visitor,
        Some("{}"),
    )
    .await;
    assert_empty_403(
        status,
        &headers,
        &resp,
        "visitor POST /history/get/list (unprefixed)",
    );
    let (status, headers, resp) = call(
        router_with(handler_db()).await,
        Method::DELETE,
        "/cache/marker",
        &manager,
        None,
    )
    .await;
    assert_empty_403(
        status,
        &headers,
        &resp,
        "manager DELETE /cache/marker (unprefixed)",
    );
}

async fn router_with(db: _router::routes::SharedDb) -> Router {
    _router::routes::router(db)
        .await
        .expect("failed to assemble router")
}
