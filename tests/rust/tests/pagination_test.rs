//! Pagination & list-filter parity tests (wave 2, stream T2).
//!
//! Locks the wire contract decided for the list endpoints against a scripted
//! sea-orm mock database (no live DB needed):
//!
//! 1. pagination coercion (Java `PageSearchDto` + `PaginationInnerInterceptor`
//!    3.5.3.1, plus the registered `MAX_PAGE_SIZE` guard deviation):
//!    `size=-1` full fetch (capped), `size=0` empty page, `size=250` honoured
//!    (was clamped to 200), oversize clamped at the cap, numeric strings
//!    accepted, floats truncated the way Jackson does, other non-numeric
//!    scalars rejected with a real 400,
//!    `current<=1` offset 0, wire `size` echoes the request;
//! 2. category-list `typeIdList` (Java `IconTypeService.listIconType` /
//!    `ItemTypeService.listItemType`): non-null lists filter verbatim — no
//!    positive-only filtering, no root fallback;
//! 3. list sorts (Java `PgsqlUtils.toSortConfigurations`): unknown keys and
//!    suffix-less strings are ignored, numeric scalars coerce to text.
//!
//! Every behavioural test asserts the executed SQL (LIMIT/OFFSET/ORDER BY/IN
//! lists are inlined in the mock transaction log), which distinguishes the
//! fixed behaviour from the pre-fix one (a 200 cap, a 400, or a fallback).

use std::collections::BTreeMap;

use chrono::{Duration, Utc};
use sea_orm::Value;
use serde_json::json;

use _database::{
    DatabaseConnectionMap,
    models::{
        common::history as history_model,
        icon::{icon as icon_model, icon_type as icon_type_model, icon_type_link as itl_model},
        item::item_type as item_type_model,
        system::{sys_action_log, sys_user},
    },
};
use _functions::functions::{
    api::{history, icon, icon_type, item_type},
    system::{action_log, user},
};
use _utils::{
    jwt::AuthInfo,
    models::{
        HistoryListRequest, IconListRequest, IconTypeListRequest, ItemTypeListRequest, Pagination,
    },
    types::{HiddenFlag, HistoryOperationType, SystemUserRole},
};

// ─────────────────────────────────────────────────────────────────────────────
// harness (mirrors response_envelope_test)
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
        info: _utils::models::SysUserVO {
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
        created_at: Utc::now(),
        expires_at: Utc::now() + Duration::days(1),
    }
}

fn db_map(mock: sea_orm::MockDatabase) -> DatabaseConnectionMap {
    DatabaseConnectionMap {
        pg_conn: mock.into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    }
}

/// `SELECT COUNT(*) AS "num_items"` 的结果行。
fn count_row(total: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([("num_items".to_string(), total.into())])
}

/// 取回本次执行过的全部 SQL（参数已内联），用于断言分页 / 排序 / IN 列表。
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

// ─────────────────────────────────────────────────────────────────────────────
// fixtures
// ─────────────────────────────────────────────────────────────────────────────

fn icon_type_row(
    id: i64,
    parent_id: i64,
    creator_id: Option<i64>,
    updater_id: Option<i64>,
) -> icon_type_model::Model {
    icon_type_model::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        name: format!("type-{id}"),
        parent_id,
        is_final: true,
    }
}

fn item_type_row(id: i64, parent_id: i64) -> item_type_model::Model {
    item_type_model::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id: None,
        updater_id: None,
        del_flag: false,
        icon_id: 9,
        name: format!("type-{id}"),
        content: None,
        parent_id,
        is_final: true,
        hidden_flag: HiddenFlag::Visible,
        sort_index: 5,
    }
}

/// 跑一次图标列表（请求体走 JSON 解析，等价路由层的入参形态），返回
/// (信封 wire, page 查询的 SQL)。
async fn run_icon_list(body: serde_json::Value) -> (serde_json::Value, Vec<String>) {
    let payload: IconListRequest =
        serde_json::from_value(body).expect("icon list request must deserialize");
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(3_500)]])
        .append_query_results([Vec::<icon_model::Model>::new()])
        .append_query_results([Vec::<itl_model::Model>::new()]);
    let db = db_map(mock);
    let resp = icon::do_list(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("icon list");
    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    let sql = sql_log(db);
    assert_eq!(sql.len(), 3, "count + page + type map: {sql:?}");
    (wire, sql)
}

// ─────────────────────────────────────────────────────────────────────────────
// wire parsing: Jackson Long semantics on current / size
// ─────────────────────────────────────────────────────────────────────────────

/// 数字字符串（`"50"` / `"-1"`）与整数都收（Jackson 强转），浮点按
/// `ACCEPT_FLOAT_AS_INT` 截断取整（与其它请求模型的整数字段同一个解析器），
/// 其余形态保持反序列化失败 —— 路由层因此返回真实 400（修复前：u32 把负数 /
/// 字符串一律拒为 400）。
#[test]
fn icon_list_request_coercion_matches_jackson_long() {
    let ok: IconListRequest = serde_json::from_value(json!({"current": "2", "size": "50"}))
        .expect("numeric strings must coerce");
    assert_eq!(ok.page.current, Some(2));
    assert_eq!(ok.page.size, Some(50));

    let neg: IconListRequest =
        serde_json::from_value(json!({"size": -1})).expect("negative size parses");
    assert_eq!(neg.page.size, Some(-1));

    let neg_str: IconListRequest =
        serde_json::from_value(json!({"size": "-1"})).expect("negative numeric string parses");
    assert_eq!(neg_str.page.size, Some(-1));

    let float: IconListRequest =
        serde_json::from_value(json!({"current": 2.9, "size": 50.5})).expect("floats truncate");
    assert_eq!(float.page.current, Some(2));
    assert_eq!(float.page.size, Some(50));

    for bad in [
        json!({"size": "1.5"}),
        json!({"size": true}),
        json!({"size": [10]}),
        json!({"size": {"n": 1}}),
        json!({"current": "abc"}),
        json!({"size": 18446744073709551615u64}),
    ] {
        assert!(
            serde_json::from_value::<IconListRequest>(bad.clone()).is_err(),
            "must be rejected with a real 400: {bad}"
        );
    }
}

/// 缺省 / null 等价（Jackson 语义），回落到 `PageSearchDto` 的 current=0 /
/// size=10。
#[test]
fn pagination_defaults_follow_page_search_dto() {
    for body in [json!({}), json!({"current": null, "size": null})] {
        let req: IconListRequest = serde_json::from_value(body.clone())
            .unwrap_or_else(|e| panic!("{body} must deserialize: {e}"));
        let win = req.page.resolve();
        assert_eq!((win.limit, win.offset, win.size), (10, 0, 10));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// pagination window behaviour (icon list as the representative SQL emitter)
// ─────────────────────────────────────────────────────────────────────────────

/// `size=-1` = 全量：不再 400，而是按防护上限取（`LIMIT 10000`），`total`
/// 保持真实总数（Java 在 size<0 时跳过 count、total 恒 0 —— 登记偏离），
/// `size` 原样回显 -1。
#[tokio::test]
async fn icon_list_negative_size_fetches_everything_capped_at_the_guard() {
    let (w, sql) = run_icon_list(json!({"size": -1})).await;
    assert_eq!(w["data"]["total"], 3_500, "total stays the real count");
    assert_eq!(w["data"]["size"], -1, "wire size echoes the request");
    assert_eq!(w["data"]["record"].as_array().unwrap().len(), 0);
    assert!(sql[1].contains("LIMIT 10000 OFFSET 0"), "{}", sql[1]);
}

/// `size=250`：修复前被截到 200（`LIMIT 200`），修复后原样取 250 行。
#[tokio::test]
async fn icon_list_size_250_is_no_longer_clamped_to_200() {
    let (w, sql) = run_icon_list(json!({"current": 1, "size": 250})).await;
    assert_eq!(w["data"]["size"], 250);
    assert!(sql[1].contains("LIMIT 250 OFFSET 0"), "{}", sql[1]);
}

/// 正数超过 `MAX_PAGE_SIZE`（10000）夹紧到上限；wire `size` 仍回显请求值
///（Java 无上限、回显原值 —— 行数差异登记为偏离）。
#[tokio::test]
async fn icon_list_oversize_clamps_at_max_page_size() {
    let (w, sql) = run_icon_list(json!({"size": 25000})).await;
    assert_eq!(w["data"]["size"], 25000, "echo keeps the raw request");
    assert!(sql[1].contains("LIMIT 10000 OFFSET 0"), "{}", sql[1]);
}

/// 数字字符串分页（`"2"` / `"50"`）等价于整数：第 2 页 50 条。
#[tokio::test]
async fn icon_list_accepts_numeric_string_pagination() {
    let (w, sql) = run_icon_list(json!({"current": "2", "size": "50"})).await;
    assert_eq!(w["data"]["size"], 50);
    assert!(sql[1].contains("LIMIT 50 OFFSET 50"), "{}", sql[1]);
}

/// `size=0`：空页（MyBatis-Plus `LIMIT 0`，修复前 0 会取到前 200 行）。
#[tokio::test]
async fn icon_list_size_zero_is_an_empty_page() {
    let (w, sql) = run_icon_list(json!({"size": 0})).await;
    assert_eq!(w["data"]["size"], 0);
    assert_eq!(w["data"]["total"], 3_500, "count still runs on size 0");
    assert!(sql[1].contains("LIMIT 0 OFFSET 0"), "{}", sql[1]);
}

/// `current<=1`（含 0 与负数）offset 0（Java `IPage.offset()`）。
#[tokio::test]
async fn icon_list_current_zero_or_negative_stays_on_page_one() {
    for cur in [0i64, -3] {
        let (_, sql) = run_icon_list(json!({"current": cur, "size": 10})).await;
        assert!(
            sql[1].contains("LIMIT 10 OFFSET 0"),
            "current = {cur} must stay on page 1: {}",
            sql[1]
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// sorts: unknown keys ignored (Java PgsqlUtils.toSortConfigurations)
// ─────────────────────────────────────────────────────────────────────────────

/// `userList` 排序（Java SysUserDao.searchPage 只注册 id / nickname /
/// createTime / updateTime）：未知键（`qq+`）、无 +/- 后缀的串（`nickname`）、
/// 数字标量强转（`7` → `"7"`）都不再 400，且不产生 ORDER BY；已知键仍生效。
#[tokio::test]
async fn user_list_ignores_unknown_sort_keys_like_java() {
    let run = |sort: Option<Vec<String>>| async move {
        let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_results([[count_row(0)]])
            .append_query_results([Vec::<sys_user::Model>::new()]);
        let db = db_map(mock);
        user::do_list(
            &db,
            auth(1, SystemUserRole::Admin),
            Pagination::default(),
            None,
            None,
            sort,
            None,
        )
        .await
        .expect("user list must not fail on lenient sort keys");
        let sql = sql_log(db);
        assert_eq!(sql.len(), 2, "count + page: {sql:?}");
        sql[1].clone()
    };

    let sql = run(Some(vec!["qq+".into(), "nickname".into(), "7".into()])).await;
    assert!(
        !sql.contains("ORDER BY"),
        "unknown keys must be skipped: {sql}"
    );

    let sql = run(Some(vec!["nickname-".into()])).await;
    assert!(
        sql.contains(r#"ORDER BY "sys_user"."nickname" DESC"#),
        "registered keys still apply: {sql}"
    );

    // 修复前：未知排序串在 Vec<UserSort> 反序列化期直接 400；修复后 wire 层
    // 按 Java List<String> 解析（数字标量强转为文本）。
    #[derive(serde::Deserialize)]
    struct SortProbe(
        #[serde(deserialize_with = "_utils::models::wrapper::optional_string_list")]
        Option<Vec<String>>,
    );
    let probe: SortProbe =
        serde_json::from_str(r#"["qq+", 7]"#).expect("sort array accepts scalars");
    assert_eq!(probe.0, Some(vec!["qq+".to_string(), "7".to_string()]));
}

/// action_log 排序（Java SysActionLogService.listPage 未注册 createTime）：
/// `"createTime+"` 被静默忽略（修复前 Rust 会按 create_time 排序）；
/// `"updateTime+"` 仍生效。
#[tokio::test]
async fn action_log_list_ignores_createtime_which_java_never_registered() {
    let run = |sort: Option<Vec<String>>| async move {
        let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_results([[count_row(0)]])
            .append_query_results([Vec::<sys_action_log::Model>::new()]);
        let db = db_map(mock);
        action_log::do_list(
            &db,
            auth(1, SystemUserRole::Admin),
            None,
            None,
            None,
            None,
            None,
            sort,
            Pagination::default().resolve(),
        )
        .await
        .expect("action log list must not fail on lenient sort keys");
        let sql = sql_log(db);
        assert_eq!(sql.len(), 2, "count + page: {sql:?}");
        sql[1].clone()
    };

    let sql = run(Some(vec!["createTime+".into(), "qq+".into()])).await;
    assert!(
        !sql.contains("ORDER BY"),
        "createTime is not a Java-registered key: {sql}"
    );

    let sql = run(Some(vec!["updateTime+".into()])).await;
    assert!(
        sql.contains(r#"ORDER BY "sys_action_log"."update_time" ASC"#),
        "updateTime still applies: {sql}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// typeIdList: verbatim IN lists (Java listIconType / listItemType)
// ─────────────────────────────────────────────────────────────────────────────

/// `icon_type` 的 `typeIdList: [-1, 5]`：Java 原样 `parent_id IN (-1, 5)` ——
/// 根分类与 5 的子级同时返回。修复前 Rust 滤掉非正数后只剩 `IN (5)`，丢了
/// 根分类。
#[tokio::test]
async fn icon_type_type_id_list_mixing_minus_one_keeps_roots() {
    let payload: IconTypeListRequest = serde_json::from_value(json!({
        "typeIdList": [-1, 5],
        "current": 1,
        "size": 10,
    }))
    .expect("icon type list request");
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(2)]])
        .append_query_results([vec![
            icon_type_row(1, -1, None, None),
            icon_type_row(7, 5, None, None),
        ]])
        .append_query_results([Vec::<sys_user::Model>::new()]);
    let db = db_map(mock);
    let resp = icon_type::do_list(&db, auth(7, SystemUserRole::MapUser), payload)
        .await
        .expect("icon type list");
    let w = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(w["data"]["total"], 2);
    assert_eq!(
        w["data"]["record"]
            .as_array()
            .expect("record")
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [1, 7],
        "roots and children of 5 both come back"
    );
    let sql = sql_log(db);
    assert!(
        sql[1].contains(r#""icon_type"."parent_id" IN (-1, 5)"#),
        "typeIdList must filter verbatim: {}",
        sql[1]
    );
}

/// `icon_type` 的非正数单值同样原样过滤：`[0]` → `IN (0)`（修复前回退成根
/// 分类，多返回整组根分类）；`[]` → 空页（Java 的 `IN ()` 是 SQL 错误 500，
/// Rust 不复刻崩溃 —— 登记偏离）。
#[tokio::test]
async fn icon_type_non_positive_and_empty_type_id_lists() {
    // [0] → IN (0)，不回退根分类
    let payload: IconTypeListRequest =
        serde_json::from_value(json!({"typeIdList": [0]})).expect("request");
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<icon_type_model::Model>::new()])
        .append_query_results([Vec::<sys_user::Model>::new()]);
    let db = db_map(mock);
    icon_type::do_list(&db, auth(7, SystemUserRole::MapUser), payload)
        .await
        .expect("icon type list");
    let sql = sql_log(db);
    assert!(
        sql[1].contains(r#""icon_type"."parent_id" IN (0)"#),
        "non-positive ids filter verbatim instead of falling back to roots: {}",
        sql[1]
    );

    // [] → 空页且完全不发查询（Java 会因非法 SQL 500 —— 不复刻）
    let payload: IconTypeListRequest =
        serde_json::from_value(json!({"typeIdList": []})).expect("request");
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres);
    let db = db_map(mock);
    let resp = icon_type::do_list(&db, auth(7, SystemUserRole::MapUser), payload)
        .await
        .expect("empty typeIdList must answer an empty page, not a crash");
    let w = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(w["data"], json!({"total": 0, "size": 10, "record": []}));
    assert!(
        sql_log(db).is_empty(),
        "empty typeIdList answers without touching the database"
    );
}

/// `item_type` self=0（查自身）：`typeIdList: [-1]` 按 Java 原样 `id IN (-1)`
/// → 空页。修复前含 -1 时直接跳过滤，把整张表返回（评测「多返回全部」）。
#[tokio::test]
async fn item_type_self_zero_filters_by_id_verbatim_including_minus_one() {
    for (list, marker) in [
        (json!([-1]), r#""item_type"."id" IN (-1)"#),
        (json!([5]), r#""item_type"."id" IN (5)"#),
    ] {
        let payload: ItemTypeListRequest =
            serde_json::from_value(json!({"typeIdList": list})).expect("request");
        let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_results([[count_row(0)]])
            .append_query_results([Vec::<item_type_model::Model>::new()])
            .append_query_results([Vec::<sys_user::Model>::new()]);
        let db = db_map(mock);
        let resp = item_type::do_get_list(&db, auth(7, SystemUserRole::MapManager), 0, payload)
            .await
            .expect("item type list");
        let w = serde_json::to_value(&resp).expect("serialize envelope");
        assert_eq!(w["data"]["total"], 0, "no type has id -1");
        let sql = sql_log(db);
        assert!(
            sql[1].contains(marker),
            "self=0 must filter id IN {list} verbatim: {}",
            sql[1]
        );
    }
}

/// `item_type` self=1（查子级）：`typeIdList: [-1, 5]` 原样进
/// `parent_id IN (-1, 5)` 并保留自指顶层扩展 —— 修复前只剩根条件，丢了 5 的
/// 子级。
#[tokio::test]
async fn item_type_self_one_mixed_list_keeps_children() {
    let payload: ItemTypeListRequest =
        serde_json::from_value(json!({"typeIdList": [-1, 5]})).expect("request");
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(2)]])
        .append_query_results([vec![item_type_row(1, -1), item_type_row(7, 5)]])
        .append_query_results([Vec::<sys_user::Model>::new()]);
    let db = db_map(mock);
    let resp = item_type::do_get_list(&db, auth(7, SystemUserRole::MapManager), 1, payload)
        .await
        .expect("item type list");
    let w = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(
        w["data"]["record"]
            .as_array()
            .expect("record")
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [1, 7],
        "children of 5 and the root both come back; equal sort_index keeps the \
         query order (Java List.sort is stable)"
    );
    let sql = sql_log(db);
    assert!(
        sql[1].contains(r#""item_type"."parent_id" IN (-1, 5)"#),
        "self=1 must keep the verbatim IN list: {}",
        sql[1]
    );
    // The self-reference is rendered without a table qualifier (single-table
    // query), unlike the column literals sea-orm qualifies.
    assert!(
        sql[1].contains(r#"OR "parent_id" = "id")"#),
        "self-referencing roots stay part of the root contract: {}",
        sql[1]
    );
}

/// `item_type` self=0 且缺省 typeIdList：Java `itemTypePage.setTotal(0)` 的
/// 空页 —— 完全不发查询（修复前后一致，锁行为）。
#[tokio::test]
async fn item_type_self_zero_without_type_id_list_is_an_empty_page() {
    let payload: ItemTypeListRequest = serde_json::from_value(json!({})).expect("request");
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres);
    let db = db_map(mock);
    let resp = item_type::do_get_list(&db, auth(7, SystemUserRole::MapManager), 0, payload)
        .await
        .expect("empty page");
    let w = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(w["data"], json!({"total": 0, "size": 10, "record": []}));
    assert!(sql_log(db).is_empty(), "no query runs for the empty page");
}

/// `item_type` 的 `self` 只认 Java 的 0 / 1：其它值（如路径 `/get/list/2`）
/// 在 Java 里两个分支都不进，`new Page<>()` 原样返回 total 0、size 10、空页。
/// 修复前路由把 `self != 0` 一律当 1，会返回根分类的子级。
#[tokio::test]
async fn item_type_unknown_self_returns_the_java_empty_page() {
    let payload: ItemTypeListRequest =
        serde_json::from_value(json!({"typeIdList": [5]})).expect("request");
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres);
    let db = db_map(mock);
    let resp = item_type::do_get_list(&db, auth(7, SystemUserRole::MapManager), 2, payload)
        .await
        .expect("unknown self answers an empty page");
    let w = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(w["data"], json!({"total": 0, "size": 10, "record": []}));
    assert!(
        sql_log(db).is_empty(),
        "neither the self=0 nor the self=1 branch runs"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// history: the real-total deviation on a full fetch
// ─────────────────────────────────────────────────────────────────────────────

/// `history` 列表 `size=-1`（该表几十万行，是防护上限的主要动机）：
/// `LIMIT 10000`、`total` 真实、`size` 回显 -1。
#[tokio::test]
async fn history_list_negative_size_fetches_everything_capped() {
    let payload: HistoryListRequest =
        serde_json::from_value(json!({"size": -1})).expect("history list request");
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(420_000)]])
        .append_query_results([Vec::<history_model::Model>::new()])
        .append_query_results([Vec::<sys_user::Model>::new()]);
    let db = db_map(mock);
    let resp = history::do_get_list(&db, auth(7, SystemUserRole::MapUser), payload)
        .await
        .expect("history list");
    let w = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(w["data"]["total"], 420_000, "total stays the real count");
    assert_eq!(w["data"]["size"], -1);
    let sql = sql_log(db);
    // sql[0]=count、sql[1]=历史页（该页没有点位类可见候选行，不触发生效可见性查询）。
    assert!(sql[1].contains("LIMIT 10000 OFFSET 0"), "{}", sql[1]);
}

// 辅助函数的夹紧矩阵（正数上限内 / 超上限 / 负数 / 零 / 巨大 current）在
// wrapper 单测已覆盖，这里锁 wire 层组合：`current` 巨大值不 panic、偏移
// 按 bigint 夹紧。

// `history` 行夹具：`hiddenFlag` 给定时写进 content（点位 / 物品快照形态），
// `None` 表示内容不带可见性标记（旧数据 / 其它域）。
fn history_row(id: i64, hidden_flag: Option<i64>) -> history_model::Model {
    history_model::Model {
        version: 1,
        id,
        create_time: ts(1),
        update_time: None,
        creator_id: Some(7),
        updater_id: None,
        del_flag: false,
        content: match hidden_flag {
            Some(flag) => json!({"id": id, "hiddenFlag": flag, "title": "regress"}).to_string(),
            None => json!({"id": id, "title": "regress"}).to_string(),
        },
        md5: None,
        t_id: id,
        // round-12 F12-02：`history.type` 为 NULL 的存量行现在按点位类
        // fail-closed 处理；这些夹具要表达的是「物品类历史」，显式给 Item。
        history_type: Some(HistoryOperationType::Item),
        ipv4: None,
        edit_type: Default::default(),
    }
}

/// history 的小结果集（round-8 P3-03）：匹配行不超过 500 时把候选全部取出、
/// 按可见性过滤后再对可见序列分页——`total` 是**可见**行数（修复前是过滤前的
/// 匹配数，低权角色看到 total=8 / rows=2），且不发 LIMIT/OFFSET（一次取全）。
#[tokio::test]
async fn history_list_small_result_set_reports_the_visible_total() {
    let payload: HistoryListRequest =
        serde_json::from_value(json!({"creatorId": 7})).expect("history list request");
    // 8 行匹配：6 行 hiddenFlag=1（MAP_USER 不可见）、2 行可见（0）。这里的目的
    // 是锁「可见序列」的分页与 total，让可见行是物品类历史（不走生效可见性）。
    let rows: Vec<history_model::Model> = (1..=8)
        .map(|id| {
            let flag = match id {
                3 | 6 => None,
                _ => Some(1),
            };
            history_row(id, flag)
        })
        .collect();
    // 这些是物品类历史（`history_type` 为空 → 只走内容 flag 判定，不触发生效
    // 可见性查询），被测的是「可见序列的分页与 total」。
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(8)]])
        .append_query_results([rows])
        .append_query_results([Vec::<sys_user::Model>::new()]);
    let db = db_map(mock);
    let resp = history::do_get_list(&db, auth(7, SystemUserRole::MapUser), payload)
        .await
        .expect("history list");
    let w = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(w["data"]["total"], 2, "total counts visible rows only");
    assert_eq!(
        w["data"]["record"].as_array().map(|r| r.len()),
        Some(2),
        "the page carries the visible rows"
    );
    let sql = sql_log(db);
    assert!(
        !sql[1].contains("LIMIT") && !sql[1].contains("OFFSET"),
        "small result sets are fetched whole: {}",
        sql[1]
    );
}

/// 小结果集的分页落在**可见序列**上：第 2 页（size=2）取到可见行 3、4，不与
/// 第 1 页重复、不漏行；`current` 超出可见页数时是空页但 total 仍是可见数。
#[tokio::test]
async fn history_list_small_result_set_pages_the_visible_sequence() {
    // 9 行匹配，奇数 id 可见（hiddenFlag=0）、偶数 id 隐藏（hiddenFlag=1）。
    let rows: Vec<history_model::Model> = (1..=9)
        .map(|id| history_row(id, Some((id + 1) % 2)))
        .collect();
    let run = |current: i64| {
        let rows = rows.clone();
        let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_results([[count_row(9)]])
            .append_query_results([rows])
            .append_query_results([Vec::<sys_user::Model>::new()]);
        let payload: HistoryListRequest =
            serde_json::from_value(json!({"current": current, "size": 2})).expect("request");
        async move {
            let resp =
                history::do_get_list(&db_map(mock), auth(7, SystemUserRole::MapUser), payload)
                    .await
                    .expect("history list");
            serde_json::to_value(&resp).expect("serialize envelope")
        }
    };
    let ids = |w: &serde_json::Value| -> Vec<i64> {
        w["data"]["record"]
            .as_array()
            .map(|r| {
                r.iter()
                    .map(|it| it["id"].as_i64().expect("row id"))
                    .collect()
            })
            .unwrap_or_default()
    };
    let page1 = run(1).await;
    assert_eq!(page1["data"]["total"], 5);
    assert_eq!(ids(&page1), vec![1, 3], "page 1 = visible rows 1..=2");
    let page2 = run(2).await;
    assert_eq!(page2["data"]["total"], 5);
    assert_eq!(
        ids(&page2),
        vec![5, 7],
        "page 2 = visible rows 3..=4, no overlap"
    );
    let page3 = run(3).await;
    assert_eq!(ids(&page3), vec![9]);
    let page4 = run(4).await;
    assert_eq!(
        ids(&page4),
        Vec::<i64>::new(),
        "past the end is an empty page"
    );
    assert_eq!(page4["data"]["total"], 5);
}

#[test]
fn resolve_matrix_covers_the_guard_rules() {
    let cases = [
        (None, None, (10u64, 0u64, 10i64)),
        (Some(0), Some(-1), (10_000, 0, -1)),
        (Some(1), Some(9_999), (9_999, 0, 9_999)),
        (Some(2), Some(10_000), (10_000, 10_000, 10_000)),
        (Some(1), Some(10_001), (10_000, 0, 10_001)),
        (Some(-5), Some(0), (0, 0, 0)),
        (Some(i64::MAX), Some(10), (10, i64::MAX as u64, 10)),
    ];
    for (current, size, expect) in cases {
        let win = Pagination { current, size }.resolve();
        assert_eq!(
            (win.limit, win.offset, win.size),
            expect,
            "current={current:?} size={size:?}"
        );
    }
}
