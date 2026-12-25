//! Tag / tag_type / icon_tag-cache domain tests (wave 2, T4).
//!
//! The tag domain is Rust-only (no Java routes), so the consistency standard
//! is the sibling domains (`icon.rs` / `icon_type.rs` / `item_type.rs`) plus
//! the BinaryMD5 archive contract of `tag_doc.rs`. Two layers:
//!
//! - Mock-database function tests (always run): the five wave-2 findings —
//!   the `/api/tag/add` bare-`{"id"}` response (missing the common `R`
//!   envelope), the tag list's always-empty `typeIdList` / `url`, the
//!   tag_type list's self-contradictory parent condition (`parentId = X AND
//!   parentId = -1`), the ignored optimistic-lock `version`, and the model
//!   shapes that make partial updates impossible.
//! - Real-DB tests (gated on `GCS_TEST_DB`, serialized by one mutex): the
//!   write round trip (add / updateType / update with and without version /
//!   delete) and the `DELETE /api/cache/icon_tag` purge actually dropping the
//!   in-process tag_doc blob.

use std::sync::Arc;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, Schema,
};
use serde_json::json;

use _database::{
    DatabaseConnectionMap,
    models::{
        icon::icon as icon_model,
        tag::{tag as tag_model, tag_type as tag_type_model, tag_type_link as ttl_model},
    },
};
use _functions::functions::api::{
    cache as cache_fns, tag as tag_fns, tag_doc, tag_type as tag_type_fns,
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        Pagination, SysUserVO, TagAddRequest, TagListRequest, TagTypeBaseRequest,
        TagTypeListRequest, TagTypeUpdateRequest, TagUpdateRequest, TagUpdateTypeRequest,
    },
    types::SystemUserRole,
};

// ─────────────────────────────────────────────────────────────────────────────
// mock harness
// ─────────────────────────────────────────────────────────────────────────────

fn ts(minute: u32) -> chrono::NaiveDateTime {
    chrono::NaiveDateTime::parse_from_str(
        &format!("2026-01-01 00:{minute:02}:00"),
        "%Y-%m-%d %H:%M:%S",
    )
    .expect("valid timestamp")
}

fn auth(id: i64, role: SystemUserRole) -> AuthInfo {
    AuthInfo {
        info: SysUserVO {
            id,
            username: format!("user{id}"),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: role,
            access_policy: Default::default(),
            remark: None,
        },
        created_at: chrono::Utc::now(),
        expires_at: chrono::Utc::now() + chrono::Duration::days(1),
    }
}

fn db_map(mock: sea_orm::MockDatabase) -> DatabaseConnectionMap {
    DatabaseConnectionMap {
        pg_conn: mock.into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    }
}

fn count_row(total: i64) -> std::collections::BTreeMap<String, sea_orm::Value> {
    std::collections::BTreeMap::from([("num_items".to_string(), total.into())])
}

/// 取回本次执行过的全部 SQL（参数已内联），用于断言父级条件 / SET 列集。
fn sql_log(db: DatabaseConnectionMap) -> Vec<String> {
    db.pg_conn
        .into_transaction_log()
        .into_iter()
        .flat_map(|txn| {
            txn.statements()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

fn business_message(err: anyhow::Error) -> String {
    match err.downcast_ref::<DomainError>() {
        Some(DomainError::Business(message)) => message.clone(),
        _ => panic!("expected a business error, got {err:?}"),
    }
}

fn assert_success_envelope(wire: &serde_json::Value) {
    assert_eq!(wire["error"], false, "envelope error flag: {wire}");
    assert_eq!(wire["errorStatus"], 200, "envelope errorStatus: {wire}");
    assert_eq!(wire["message"], "成功", "envelope message: {wire}");
    assert_eq!(wire["users"], json!({}), "envelope users: {wire}");
}

fn tag_row(id: i64, tag: &str, icon_id: i64, version: i64) -> tag_model::Model {
    tag_model::Model {
        version,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id: Some(1),
        updater_id: Some(7),
        del_flag: false,
        tag: tag.to_string(),
        icon_id,
        hidden_flag: Some(0),
        sort_index: Some(0),
    }
}

fn ttl_row(id: i64, type_id: i64, tag_name: &str) -> ttl_model::Model {
    ttl_model::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: None,
        creator_id: Some(1),
        updater_id: None,
        del_flag: false,
        type_id,
        tag_name: tag_name.to_string(),
    }
}

fn tag_type_row(
    id: i64,
    name: &str,
    parent_id: i64,
    is_final: bool,
    version: i64,
) -> tag_type_model::Model {
    tag_type_model::Model {
        version,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id: Some(1),
        updater_id: Some(7),
        del_flag: false,
        name: name.to_string(),
        parent_id,
        is_final,
        sort_index: Some(0),
    }
}

fn icon_row(id: i64, url: &str) -> icon_model::Model {
    icon_model::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: None,
        creator_id: None,
        updater_id: None,
        del_flag: false,
        tag: format!("icon-{id}"),
        description: String::new(),
        url: url.to_string(),
        url_variants: None,
    }
}

fn tag_list_request() -> TagListRequest {
    TagListRequest {
        tag: None,
        icon_id: None,
        tag_list: None,
        type_id_list: None,
        page: Pagination {
            current: None,
            size: None,
        },
    }
}

fn tag_type_list_request(
    parent_id: Option<i64>,
    type_id_list: Option<Vec<i64>>,
) -> TagTypeListRequest {
    TagTypeListRequest {
        name: None,
        parent_id,
        type_id_list,
        is_traverse: None,
        page: Pagination {
            current: None,
            size: None,
        },
    }
}

/// 跑一次 tag_type 列表（空页），返回执行过的 SQL。
async fn run_tag_type_list(req: TagTypeListRequest) -> Vec<String> {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<tag_type_model::Model>::new()]);
    let db = db_map(mock);
    tag_type_fns::do_list(&db, auth(7, SystemUserRole::MapUser), req)
        .await
        .expect("tag_type list");
    sql_log(db)
}

// ─────────────────────────────────────────────────────────────────────────────
// lead 1: /api/tag/add must answer with the common envelope
// ─────────────────────────────────────────────────────────────────────────────

/// 新增标签的响应必须带统一信封（`R<Long>`，与 tag_type/add 一致）——
/// 此前是裸 `{"id": …}`，前端 axios 读不到 `error` / `message` 字段。
/// Postgres 的 insert 走 `INSERT … RETURNING`（mock 里是一条查询结果行，
/// 主键列 `id`），不是 exec 结果。
#[tokio::test]
async fn tag_add_returns_the_common_response_envelope() {
    // 查询顺序：查重 count（0）→ 图标存在性（该图标行）→ INSERT RETURNING。
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([[icon_row(30, "https://example.com/arrow.png")]])
        .append_query_results([[std::collections::BTreeMap::from([(
            "id".to_string(),
            sea_orm::Value::from(42i64),
        )])]]);
    let db = db_map(mock);
    let resp = tag_fns::do_add(
        &db,
        auth(7, SystemUserRole::MapManager),
        TagAddRequest {
            tag: "arrow".into(),
            icon_id: 30,
        },
    )
    .await
    .expect("tag add");
    let wire = serde_json::to_value(&resp).expect("serialize response");
    assert_success_envelope(&wire);
    assert_eq!(wire["data"], json!(42), "envelope data carries the new id");
}

/// 标签名不得与未软删的标签重名，图标必须存在——该域 Java 侧不存在，
/// 此前两条校验都没有，重名会破坏「按 tag 解析图标」的链路。
#[tokio::test]
async fn tag_add_rejects_duplicate_name_and_missing_icon() {
    // 重名：查重 count 命中 1。
    let db = db_map(
        sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_results([[count_row(1)]]),
    );
    let err = tag_fns::do_add(
        &db,
        auth(7, SystemUserRole::MapManager),
        TagAddRequest {
            tag: "arrow".into(),
            icon_id: 30,
        },
    )
    .await
    .expect_err("duplicate tag name must be rejected");
    assert!(
        err.to_string().contains("已存在"),
        "duplicate name message: {err}"
    );

    // 空白标签同样拒绝（此前只有非空校验缺失）。
    let db = db_map(sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres));
    let err = tag_fns::do_add(
        &db,
        auth(7, SystemUserRole::MapManager),
        TagAddRequest {
            tag: "   ".into(),
            icon_id: 0,
        },
    )
    .await
    .expect_err("blank tag name must be rejected");
    assert!(
        err.to_string().contains("不能为空"),
        "blank name message: {err}"
    );

    // 图标不存在：查重 0，但图标查询空。
    let db = db_map(
        sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_results([[count_row(0)]])
            .append_query_results([
                Vec::<std::collections::BTreeMap<String, sea_orm::Value>>::new(),
            ]),
    );
    let err = tag_fns::do_add(
        &db,
        auth(7, SystemUserRole::MapManager),
        TagAddRequest {
            tag: "arrow".into(),
            icon_id: 999,
        },
    )
    .await
    .expect_err("missing icon must be rejected");
    assert!(
        err.to_string().contains("图标不存在"),
        "missing icon message: {err}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// lead 2: tag list must fill typeIdList / url
// ─────────────────────────────────────────────────────────────────────────────

/// 列表 VO 与 get/single、tag_doc 档案同契约：`typeIdList`（tag_type_link 按
/// tag_name 反查）与图标 `url` 恒有值。查询顺序：count → 页行 → 关联 → 图标。
#[tokio::test]
async fn tag_list_fills_type_id_list_and_url() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(2)]])
        .append_query_results([[tag_row(1, "arrow", 30, 1), tag_row(2, "boss", 31, 1)]])
        .append_query_results([[ttl_row(100, 10, "arrow"), ttl_row(101, 11, "arrow")]])
        .append_query_results([[
            icon_row(30, "https://example.com/arrow.png"),
            icon_row(31, "https://example.com/boss.png"),
        ]]);
    let db = db_map(mock);
    let resp = tag_fns::do_list(&db, auth(7, SystemUserRole::MapUser), tag_list_request())
        .await
        .expect("tag list");
    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    let record = wire["data"]["record"].as_array().expect("record array");
    assert_eq!(record.len(), 2, "both rows returned: {wire}");
    assert_eq!(
        record[0]["typeIdList"],
        json!([10, 11]),
        "typeIdList follows tag_type_link (link id order)"
    );
    assert_eq!(
        record[0]["url"], "https://example.com/arrow.png",
        "url resolves the bound icon"
    );
    assert_eq!(
        record[1]["typeIdList"],
        json!([]),
        "a tag without links still serializes an array"
    );
    assert_eq!(record[1]["url"], "https://example.com/boss.png");
}

// ─────────────────────────────────────────────────────────────────────────────
// lead 3: tag_type list parent condition
// ─────────────────────────────────────────────────────────────────────────────

/// 只传 `parentId` 时按直接子级过滤——此前会拼出
/// `parent_id = 5 AND parent_id = -1` 的恒空条件（自相矛盾）。
#[tokio::test]
async fn tag_type_list_parent_id_alone_selects_children_without_contradiction() {
    let sql = run_tag_type_list(tag_type_list_request(Some(5), None)).await;
    let select = sql
        .iter()
        .find(|s| s.contains("parent_id"))
        .expect("a filtered select");
    assert!(
        select.contains(r#""parent_id" IN (5)"#),
        "parentId alone must filter the node's children: {select}"
    );
    assert!(
        !select.contains("= -1"),
        "no contradictory root condition next to parentId: {select}"
    );
}

/// `typeIdList: [-1]` → 根分类，与 icon_type 列表同契约：数组原样进
/// `parent_id IN (...)`，所以这里是 `IN (-1)`。
#[tokio::test]
async fn tag_type_list_type_id_list_minus_one_selects_root() {
    let sql = run_tag_type_list(tag_type_list_request(None, Some(vec![-1]))).await;
    let select = sql
        .iter()
        .find(|s| s.contains("parent_id"))
        .expect("a filtered select");
    assert!(
        select.contains(r#""parent_id" IN (-1)"#),
        "[-1] selects the root layer: {select}"
    );
}

/// `typeIdList: [7, 8]` → 这两个节点的直接子级。
#[tokio::test]
async fn tag_type_list_type_id_list_selects_children() {
    let sql = run_tag_type_list(tag_type_list_request(None, Some(vec![7, 8]))).await;
    let select = sql
        .iter()
        .find(|s| s.contains("parent_id"))
        .expect("a filtered select");
    assert!(
        select.contains(r#""parent_id" IN (7, 8)"#),
        "positive ids select their children: {select}"
    );
    assert!(!select.contains("= -1"), "no root condition: {select}");
}

/// `typeIdList: [-1, 5]` → 根分类与 5 的子级一起返回（原样过滤；此前先滤掉
/// 非正数再查，`[-1, 5]` 丢掉根分类只剩 5 的子级）。
#[tokio::test]
async fn tag_type_list_type_id_list_mixing_minus_one_keeps_roots() {
    let sql = run_tag_type_list(tag_type_list_request(None, Some(vec![-1, 5]))).await;
    let select = sql
        .iter()
        .find(|s| s.contains("parent_id"))
        .expect("a filtered select");
    assert!(
        select.contains(r#""parent_id" IN (-1, 5)"#),
        "the list filters verbatim: {select}"
    );
}

/// `typeIdList: [0]` 原样过滤（`IN (0)`，不命中任何行——此前回退成根分类，
/// 多返回整组根分类）；`[]` → 空页且完全不发查询（Java 的 `IN ()` 是 SQL
/// 错误，Rust 不复刻崩溃）。
#[tokio::test]
async fn tag_type_list_non_positive_and_empty_type_id_lists() {
    let sql = run_tag_type_list(tag_type_list_request(None, Some(vec![0]))).await;
    let select = sql
        .iter()
        .find(|s| s.contains("parent_id"))
        .expect("a filtered select");
    assert!(
        select.contains(r#""parent_id" IN (0)"#),
        "a non-positive id filters verbatim instead of falling back to roots: {select}"
    );

    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres);
    let db = db_map(mock);
    let resp = tag_type_fns::do_list(
        &db,
        auth(7, SystemUserRole::MapUser),
        tag_type_list_request(None, Some(vec![])),
    )
    .await
    .expect("an empty typeIdList answers an empty page, not a crash");
    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(wire["data"], json!({"total": 0, "size": 10, "record": []}));
    assert!(
        sql_log(db).is_empty(),
        "an empty typeIdList answers without touching the database"
    );
}

/// 两个父级参数都缺省 → 根分类（对齐 icon_type：null → IN (-1)，不回退全量）。
#[tokio::test]
async fn tag_type_list_defaults_to_root_without_parent_params() {
    let sql = run_tag_type_list(tag_type_list_request(None, None)).await;
    let select = sql
        .iter()
        .find(|s| s.contains("parent_id"))
        .expect("a filtered select");
    assert!(
        select.contains(r#""parent_id" = -1"#),
        "body-less request stays on the root layer: {select}"
    );
}

/// `typeIdList` 与 `parentId` 同时出现时 `typeIdList` 优先（前端
/// pageTypeManager 契约）：单一父级条件，不再互相矛盾。
#[tokio::test]
async fn tag_type_list_type_id_list_wins_over_parent_id() {
    let sql = run_tag_type_list(tag_type_list_request(Some(5), Some(vec![-1]))).await;
    let select = sql
        .iter()
        .find(|s| s.contains("parent_id"))
        .expect("a filtered select");
    assert!(
        select.contains(r#""parent_id" IN (-1)"#),
        "typeIdList drives the filter: {select}"
    );
    assert!(
        !select.contains("5"),
        "parentId must not leak a second condition: {select}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// lead 4: the optimistic-lock version must be honored
// ─────────────────────────────────────────────────────────────────────────────

/// 携带过期 `version` 的标签更新必须按乐观锁拒绝——此前请求里的 version
/// 被完全忽略，行内当前版本无条件覆盖（丢失更新）。
#[tokio::test]
async fn tag_update_rejects_a_stale_version() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[tag_row(1, "arrow", 30, 1)]]);
    let db = db_map(mock);
    let payload: TagUpdateRequest = serde_json::from_value(json!({
        "id": 1,
        "version": 99,
        "tag": "arrow2",
        "iconId": 30
    }))
    .expect("deserialize TagUpdateRequest");
    let err = tag_fns::do_update(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect_err("a stale version must conflict");
    assert_eq!(business_message(err), "数据已更新，请刷新后重试");
}

/// 携带当前 `version` 的更新照常落库：SET 出新版本（version + 1）、审计列
/// updater_id，WHERE 按 id + version + del_flag 限定（update_safety 契约）。
#[tokio::test]
async fn tag_update_with_the_current_version_writes_and_increments() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[tag_row(1, "arrow", 30, 4)]])
        .append_query_results([[count_row(0)]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);
    let db = db_map(mock);
    let payload: TagUpdateRequest = serde_json::from_value(json!({
        "id": 1,
        "version": 4,
        "tag": "arrow",
        "iconId": 31
    }))
    .expect("deserialize TagUpdateRequest");
    let resp = tag_fns::do_update(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("matching version updates");
    assert_eq!(resp.data, Some(true));
    let sql = sql_log(db);
    let update = sql
        .iter()
        .find(|s| s.starts_with("UPDATE"))
        .expect("an update statement");
    assert!(
        update.contains(r#""version" = 5"#),
        "version increments: {update}"
    );
    assert!(
        update.contains(r#""icon_id" = 31"#),
        "iconId written: {update}"
    );
    assert!(
        update.contains(r#""updater_id" = 7"#),
        "audit column: {update}"
    );
    assert!(
        update.contains(r#""tag"."version" = 4"#),
        "optimistic lock where clause: {update}"
    );
    assert!(
        update.contains(r#""tag"."del_flag" = FALSE"#),
        "live rows only: {update}"
    );
}

/// 改名时 tag_type_link（按 tag_name 关联）在同一事务里同步重写。
#[tokio::test]
async fn tag_update_rename_syncs_tag_type_link() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[tag_row(1, "arrow", 30, 4)]])
        .append_query_results([[count_row(0)]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 2,
        }]);
    let db = db_map(mock);
    let payload: TagUpdateRequest = serde_json::from_value(json!({
        "id": 1,
        "version": 4,
        "tag": "arrow2",
        "iconId": 30
    }))
    .expect("deserialize TagUpdateRequest");
    let resp = tag_fns::do_update(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("renaming update");
    assert_eq!(resp.data, Some(true));
    let sql = sql_log(db);
    let link_update = sql
        .iter()
        .find(|s| s.contains(r#"UPDATE "tag_type_link""#))
        .expect("the link rename runs in the same transaction");
    assert!(
        link_update.contains("'arrow2'"),
        "links follow the new name: {link_update}"
    );
}

/// 部分更新：请求里没出现的字段（tag）保持库中原值——此前 tag / iconId 是
/// 必填字段，缺一个整个请求就 400，无法做部分更新。
#[tokio::test]
async fn tag_update_partial_writes_only_present_fields() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[tag_row(1, "arrow", 30, 4)]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);
    let db = db_map(mock);
    let payload: TagUpdateRequest = serde_json::from_value(json!({"id": 1, "iconId": 7}))
        .expect("a partial update body must deserialize");
    let resp = tag_fns::do_update(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("partial update");
    assert_eq!(resp.data, Some(true));
    let sql = sql_log(db);
    let update = sql
        .iter()
        .find(|s| s.starts_with("UPDATE"))
        .expect("an update statement");
    let set_clause = update
        .split(" SET ")
        .nth(1)
        .and_then(|s| s.split(" WHERE ").next())
        .expect("a SET clause");
    assert!(
        set_clause.contains(r#""icon_id""#),
        "iconId is written: {set_clause}"
    );
    assert!(
        !set_clause.contains(r#""tag""#),
        "absent tag keeps its stored value: {set_clause}"
    );
    assert_eq!(
        sql.iter().filter(|s| s.contains("UPDATE")).count(),
        1,
        "no tag rename, no link rewrite: {sql:?}"
    );
}

/// 携带过期 `version` 的标签类型更新同样按乐观锁拒绝（此前同样被忽略）。
#[tokio::test]
async fn tag_type_update_rejects_a_stale_version() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[tag_type_row(5, "怪物", -1, true, 2)]]);
    let db = db_map(mock);
    let payload: TagTypeUpdateRequest = serde_json::from_value(json!({
        "id": 5,
        "version": 99,
        "name": "怪物2",
        "parentId": -1
    }))
    .expect("deserialize TagTypeUpdateRequest");
    let err = tag_type_fns::do_update(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect_err("a stale version must conflict");
    assert_eq!(business_message(err), "数据已更新，请刷新后重试");
}

/// 携带当前 `version` 的标签类型更新照常落库，且 `isFinal` 按子级数重算。
#[tokio::test]
async fn tag_type_update_with_the_current_version_writes_and_recomputes_is_final() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[tag_type_row(5, "怪物", -1, false, 2)]])
        .append_query_results([[count_row(0)]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);
    let db = db_map(mock);
    let payload: TagTypeUpdateRequest = serde_json::from_value(json!({
        "id": 5,
        "version": 2,
        "name": "怪物2",
        "parentId": -1
    }))
    .expect("deserialize TagTypeUpdateRequest");
    let resp = tag_type_fns::do_update(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("matching version updates");
    assert_eq!(resp.data, Some(true));
    let sql = sql_log(db);
    let update = sql
        .iter()
        .find(|s| s.starts_with("UPDATE"))
        .expect("an update statement");
    assert!(
        update.contains(r#""version" = 3"#),
        "version increments: {update}"
    );
    assert!(
        update.contains(r#""is_final" = TRUE"#),
        "isFinal recomputed from the child count: {update}"
    );
    assert!(
        update.contains(r#""name" = '怪物2'"#),
        "name written: {update}"
    );
    assert!(
        update.contains(r#""tag_type"."version" = 2"#),
        "optimistic lock where clause: {update}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// request-model shapes (Jackson compatibility)
// ─────────────────────────────────────────────────────────────────────────────

/// `version` 缺省 / null / 数字字符串都要能解析（Java `Long` 语义）；
/// 业务字段缺省 → None（部分更新）。断言走 JSON wire 形态。
#[test]
fn tag_update_request_accepts_missing_and_null_version_and_partial_fields() {
    let missing: TagUpdateRequest =
        serde_json::from_value(json!({"id": 1, "tag": "x", "iconId": 2}))
            .expect("version is optional");
    let wire = serde_json::to_value(&missing).expect("serialize request");
    assert_eq!(wire["version"], serde_json::Value::Null, "absent version");
    let nulled: TagUpdateRequest =
        serde_json::from_value(json!({"id": 1, "version": null, "iconId": 2}))
            .expect("null version equals absent");
    let wire = serde_json::to_value(&nulled).expect("serialize request");
    assert_eq!(
        (wire["version"].clone(), wire["tag"].clone()),
        (serde_json::Value::Null, serde_json::Value::Null),
        "null version and absent tag: {wire}"
    );
    let string_version: TagUpdateRequest =
        serde_json::from_value(json!({"id": 1, "version": "5", "tag": "x", "iconId": 2}))
            .expect("numeric strings coerce like Jackson");
    let wire = serde_json::to_value(&string_version).expect("serialize request");
    assert_eq!(wire["version"], json!(5), "coerced version: {wire}");
}

#[test]
fn tag_type_update_request_accepts_missing_and_null_version_and_partial_fields() {
    let missing: TagTypeUpdateRequest =
        serde_json::from_value(json!({"id": 1, "name": "x", "parentId": -1}))
            .expect("version is optional");
    let wire = serde_json::to_value(&missing).expect("serialize request");
    assert_eq!(wire["version"], serde_json::Value::Null, "absent version");
    let nulled: TagTypeUpdateRequest =
        serde_json::from_value(json!({"id": 1, "version": null, "name": "x", "parentId": -1}))
            .expect("null version equals absent");
    let wire = serde_json::to_value(&nulled).expect("serialize request");
    assert_eq!(wire["version"], serde_json::Value::Null, "null version");
    assert_eq!(wire["parentId"], json!(-1), "present parentId kept: {wire}");
    let partial: TagTypeUpdateRequest = serde_json::from_value(json!({"id": 1, "name": "x"}))
        .expect("parentId is optional on update");
    let wire = serde_json::to_value(&partial).expect("serialize request");
    assert_eq!(
        (wire["name"].clone(), wire["parentId"].clone()),
        (json!("x"), serde_json::Value::Null),
        "partial fields stay optional: {wire}"
    );
}

/// 新增请求保持必填：缺 tag / 缺 iconId 仍被拒绝（不静默造空名标签）。
#[test]
fn tag_add_request_still_requires_tag_and_icon_id() {
    assert!(serde_json::from_value::<TagAddRequest>(json!({"iconId": 2})).is_err());
    assert!(serde_json::from_value::<TagAddRequest>(json!({"tag": "x"})).is_err());
    let ok: TagAddRequest =
        serde_json::from_value(json!({"tag": "x", "iconId": 2})).expect("full body");
    assert_eq!((ok.tag.as_str(), ok.icon_id), ("x", 2));
}

// ─────────────────────────────────────────────────────────────────────────────
// real-DB tests (GCS_TEST_DB gated, serialized by one mutex)
// ─────────────────────────────────────────────────────────────────────────────

static DB_TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `GCS_TEST_DB` 未设置时跳过；已设置时连库失败直接 panic（fail-closed）。
async fn test_db_map() -> Option<Arc<DatabaseConnectionMap>> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!("skipped: set GCS_TEST_DB=1 with a reachable Postgres to run");
        return None;
    }
    Some(Arc::new(
        _database::connect_db_map()
            .await
            .expect("GCS_TEST_DB is set, but connect_db_map failed"),
    ))
}

/// 与 api_db_test 相同的外键剥离建表语句，但带 `IF NOT EXISTS`。
fn create_table_if_not_exists<E>(entity: E) -> String
where
    E: EntityTrait,
{
    let schema = Schema::new(sea_orm::DbBackend::Postgres);
    let mut stmt = schema.create_table_from_entity(entity);
    stmt.if_not_exists();
    let sql = stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder);
    regex_lite::Regex::new(
        r#",(?:\s)*CONSTRAINT "fk-[^"]+" FOREIGN KEY \([^)]+\) REFERENCES (?:"[^"]+"\.)?"[^"]+" \([^)]+\)"#,
    )
    .expect("static regex")
    .replace_all(&sql, "")
    .into_owned()
}

async fn ensure_tables(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    let schema = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await?;
    for ddl in [
        create_table_if_not_exists(tag_model::Entity),
        create_table_if_not_exists(tag_type_model::Entity),
        create_table_if_not_exists(ttl_model::Entity),
        create_table_if_not_exists(icon_model::Entity),
    ] {
        db.execute_unprepared(&ddl).await?;
    }
    Ok(())
}

/// 清掉本套件的 `w2tag*` / `w2ttype*` 行（硬删除，含软删行）。
async fn cleanup(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    tag_model::Entity::delete_many()
        .filter(tag_model::Column::Tag.starts_with("w2tag"))
        .exec(db)
        .await?;
    ttl_model::Entity::delete_many()
        .filter(ttl_model::Column::TagName.starts_with("w2tag"))
        .exec(db)
        .await?;
    tag_type_model::Entity::delete_many()
        .filter(tag_type_model::Column::Name.starts_with("w2ttype"))
        .exec(db)
        .await?;
    icon_model::Entity::delete_many()
        .filter(icon_model::Column::Tag.starts_with("w2tag"))
        .exec(db)
        .await?;
    Ok(())
}

async fn seed_icon(
    db: &sea_orm::DatabaseConnection,
    now: chrono::NaiveDateTime,
    id: i64,
    url: &str,
) -> anyhow::Result<()> {
    icon_model::Entity::insert(icon_model::ActiveModel {
        version: Set(1),
        id: Set(id),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        tag: Set(format!("w2tag-icon-{id}")),
        description: Set(String::new()),
        url: Set(url.to_string()),
        url_variants: Set(None),
    })
    .exec(db)
    .await?;
    Ok(())
}

/// 写路径全流程：add（信封）→ tag_type add（父级末端标志联动）→ updateType
/// 建关联 → 列表 typeIdList/url → get_single url → 乐观锁冲突与成功更新
/// （改名联动 tag_type_link）→ 部分更新 → 按名删除（关联跟随软删 +
/// 审计列）→ tag_type 级联软删。
#[tokio::test]
async fn tag_domain_write_roundtrip_on_real_db() {
    let _serial = DB_TEST_SERIAL.lock().await;
    let Some(map) = test_db_map().await else {
        return;
    };
    let db = &map.pg_conn;
    ensure_tables(db).await.expect("ensure tables");
    cleanup(db).await.expect("cleanup");

    let main_auth = auth(7, SystemUserRole::MapManager);
    let now = chrono::Utc::now().naive_utc();

    // (a) do_add 带统一信封（裸 {"id"} 形态没有 data 槽位）
    let added = tag_fns::do_add(
        &map,
        main_auth.clone(),
        TagAddRequest {
            tag: "w2tag_roundtrip".into(),
            icon_id: 0,
        },
    )
    .await
    .expect("tag add");
    let added_wire = serde_json::to_value(&added).expect("serialize add response");
    assert_eq!(
        added_wire["error"],
        json!(false),
        "add envelope: {added_wire}"
    );
    let tag_id = added_wire["data"]
        .as_i64()
        .unwrap_or_else(|| panic!("add envelope carries the new id in data: {added_wire}"));
    assert!(tag_id > 0);

    // (b) tag_type 新增：父级（根哨兵 -1）之外无联动
    let tt_added = tag_type_fns::do_add(
        &map,
        main_auth.clone(),
        TagTypeBaseRequest {
            name: "w2ttype_rt".into(),
            parent_id: -1,
            is_final: true,
        },
    )
    .await
    .expect("tag_type add");
    let tt_id = tt_added.data.expect("tag_type add returns the new id");

    // (c) 建关联（用另一个操作者建链：删除时的 updater_id 变化才可断言）
    tag_fns::do_update_type(
        &map,
        auth(8, SystemUserRole::MapManager),
        TagUpdateTypeRequest {
            tag: "w2tag_roundtrip".into(),
            type_id_list: vec![tt_id],
        },
    )
    .await
    .expect("updateType");

    // (d) 列表按 typeIdList 过滤能命中，且 VO 带上 typeIdList
    let list = tag_fns::do_list(
        &map,
        main_auth.clone(),
        TagListRequest {
            type_id_list: Some(vec![tt_id]),
            ..tag_list_request()
        },
    )
    .await
    .expect("tag list");
    let wire = serde_json::to_value(&list).expect("serialize list envelope");
    let record = wire["data"]["record"].as_array().expect("record array");
    assert_eq!(
        record.len(),
        1,
        "typeIdList filter hits the linked tag: {wire}"
    );
    assert_eq!(record[0]["id"], json!(tag_id));
    assert_eq!(record[0]["typeIdList"], json!([tt_id]));
    assert_eq!(
        record[0]["url"], "",
        "icon 0 has no row: url falls back to empty"
    );

    // (e) 绑定图标后列表与 get/single 都带出 url
    seed_icon(db, now, 987_001, "https://example.com/w2tag-icon.png")
        .await
        .expect("seed icon");
    tag_fns::do_update_by_name(&map, main_auth.clone(), "w2tag_roundtrip".into(), 987_001)
        .await
        .expect("update by name");
    let single = tag_fns::do_get_single(&map, main_auth.clone(), "w2tag_roundtrip".into())
        .await
        .expect("get single");
    let single = single.data.expect("single VO");
    assert_eq!(single.url, "https://example.com/w2tag-icon.png");
    assert_eq!(single.type_id_list, vec![tt_id]);

    // (f) 乐观锁：过期版本拒绝（业务错误文案），当前版本成功并 +1
    let stale: TagUpdateRequest = serde_json::from_value(json!({
        "id": tag_id,
        "version": single.version + 3,
        "tag": "w2tag_roundtrip",
        "iconId": 987_001
    }))
    .expect("deserialize stale update");
    let err = tag_fns::do_update(&map, main_auth.clone(), stale)
        .await
        .expect_err("stale version conflicts");
    assert_eq!(business_message(err), "数据已更新，请刷新后重试");

    let fresh: TagUpdateRequest = serde_json::from_value(json!({
        "id": tag_id,
        "version": single.version,
        "tag": "w2tag_roundtrip2",
        "iconId": 987_001
    }))
    .expect("deserialize fresh update");
    let updated = tag_fns::do_update(&map, main_auth.clone(), fresh)
        .await
        .expect("matching version updates");
    assert_eq!(updated.data, Some(true));
    // 改名后 tag_type_link 跟随新名字
    let links = ttl_model::Entity::find_safety()
        .filter(ttl_model::Column::TypeId.eq(tt_id))
        .all(db)
        .await
        .expect("links after rename");
    assert_eq!(
        links
            .iter()
            .map(|l| l.tag_name.as_str())
            .collect::<Vec<_>>(),
        vec!["w2tag_roundtrip2"],
        "links follow the rename"
    );
    let row = tag_model::Entity::find_safety_by_id(tag_id)
        .one(db)
        .await
        .expect("tag row")
        .expect("live tag");
    assert_eq!(row.version, single.version + 1, "version increments");
    assert_eq!(row.updater_id, Some(7), "updater_id stamped");

    // (g) 部分更新：只带 iconId → tag 保持
    let partial: TagUpdateRequest =
        serde_json::from_value(json!({"id": tag_id, "iconId": 0})).expect("partial body");
    tag_fns::do_update(&map, main_auth.clone(), partial)
        .await
        .expect("partial update");
    let row = tag_model::Entity::find_safety_by_id(tag_id)
        .one(db)
        .await
        .expect("tag row")
        .expect("live tag");
    assert_eq!(row.tag, "w2tag_roundtrip2", "absent tag keeps its value");
    assert_eq!(row.icon_id, 0, "present iconId written");

    // (h) 按名删除：关联行跟随软删，且审计列刷新（updater_id 换成本次
    // 操作者、update_time 前进——此前只翻 del_flag）
    let links_before = ttl_model::Entity::find()
        .filter(ttl_model::Column::TypeId.eq(tt_id))
        .all(db)
        .await
        .expect("links before delete");
    assert!(!links_before.is_empty());
    assert!(
        links_before.iter().all(|l| l.updater_id == Some(8)),
        "links created by user 8: {:?}",
        links_before
            .iter()
            .map(|l| l.updater_id)
            .collect::<Vec<_>>()
    );
    tag_fns::do_delete_by_name(&map, main_auth.clone(), "w2tag_roundtrip2".into())
        .await
        .expect("delete by name");
    assert!(
        tag_model::Entity::find_safety_by_id(tag_id)
            .one(db)
            .await
            .expect("tag lookup")
            .is_none(),
        "tag soft-deleted"
    );
    let links_after = ttl_model::Entity::find()
        .filter(ttl_model::Column::TypeId.eq(tt_id))
        .all(db)
        .await
        .expect("links after delete");
    assert!(
        links_after.iter().all(|l| l.del_flag),
        "links follow the tag into soft delete"
    );
    assert!(
        links_after.iter().all(|l| l.updater_id == Some(7)),
        "link deletion stamps the deleting user: {:?}",
        links_after.iter().map(|l| l.updater_id).collect::<Vec<_>>()
    );
    assert!(
        links_after.iter().all(|l| l.update_time
            > links_before
                .iter()
                .find(|b| b.id == l.id)
                .and_then(|b| b.update_time)),
        "link deletion advances update_time"
    );

    // (i) tag_type 删除 → 行软删
    tag_type_fns::do_delete(&map, main_auth.clone(), tt_id)
        .await
        .expect("tag_type delete");
    assert!(
        tag_type_model::Entity::find_safety_by_id(tt_id)
            .one(db)
            .await
            .expect("tag_type lookup")
            .is_none(),
        "tag_type soft-deleted"
    );

    cleanup(db).await.expect("cleanup");
}

/// `DELETE /api/cache/icon_tag` 必须真的清掉进程内（与 Redis）的 tag_doc
/// 档案缓存：预热 blob → 直插一行新标签（绕过域函数，不触发失效）→ 调清除
/// 端点 → 重新读 md5 必须变化。此前清除端点只广播 WS、不失效缓存，同 TTL
/// 窗口内客户端拿到旧 md5。
#[tokio::test]
async fn icon_tag_cache_purge_invalidates_tag_doc_blob() {
    let _serial = DB_TEST_SERIAL.lock().await;
    let Some(map) = test_db_map().await else {
        return;
    };
    let db = &map.pg_conn;
    ensure_tables(db).await.expect("ensure tables");
    cleanup(db).await.expect("cleanup");

    // 缓存清除端点是 Admin-only（路由层 `ExtractAdmin` + 函数层断言）：这里用
    // Admin 身份调用，与线上契约一致（round-9 P2 起函数层也会拒绝非管理员）。
    let auth = auth(7, SystemUserRole::Admin);

    // 预热：blob 计算并写入进程内 moka（+ Redis 结果缓存）
    let first = tag_doc::do_all_bin_md5(&map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("warm tag blob");
    let md5_before = first.data.expect("md5 vo").md5;

    // 绕过域函数直插一行：不触发任何缓存失效
    tag_model::Entity::insert(tag_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(chrono::Utc::now().naive_utc()),
        update_time: Set(Some(chrono::Utc::now().naive_utc())),
        creator_id: Set(Some(7)),
        updater_id: Set(Some(7)),
        del_flag: Set(false),
        tag: Set("w2tagcache_probe".into()),
        icon_id: Set(0),
        hidden_flag: Set(Some(0)),
        sort_index: Set(Some(0)),
    })
    .exec(db)
    .await
    .expect("raw tag insert");

    // 被测端点：清「图标标签缓存」
    cache_fns::do_delete_icon_tag_cache(&map, auth.clone(), vec![])
        .await
        .expect("icon_tag cache purge");

    let second = tag_doc::do_all_bin_md5(&map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("tag blob after purge");
    let md5_after = second.data.expect("md5 vo").md5;

    assert_ne!(
        md5_before, md5_after,
        "the purge must drop the in-process tag_doc blob (fresh md5 reflects the new tag)"
    );

    // 收尾：清数据 + 再失效一次，避免脏 blob 泄漏给其它用例
    cleanup(db).await.expect("cleanup");
    _functions::functions::api::binary_doc::invalidate_all(&map).await;
}
