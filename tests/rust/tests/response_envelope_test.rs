//! Response-envelope wire tests against a scripted sea-orm mock database.
//!
//! No live database and no listener: each list function of the envelope
//! stream's domains is driven with a `MockDatabase` whose queued rows mirror
//! the production schema, then both the serialized envelope and the executed
//! SQL are asserted. Three things are locked here, all taken from the Java
//! reference (`R`, `UserAppenderService`, `PageListVo`):
//!
//! 1. the envelope: every success carries `message: "成功"`, and `users` is
//!    `{}` unless the Java controller calls `appendUser` for that endpoint;
//! 2. the `users` dictionary: it collects creator ∪ updater of the *returned
//!    page*, includes soft-deleted users (`selectUserWithDelete`), and each
//!    value is the six-field `SysUserSmallVo`;
//! 3. list shapes: a body-less request is page 1 of 10 (Java `PageSearchDto`),
//!    the element field sets equal the Java VOs, and ORDER BY matches Java.

use std::collections::BTreeMap;

use chrono::{Duration, Utc};
use sea_orm::Value;
use serde_json::json;

use _database::{
    DatabaseConnectionMap,
    models::{
        area::{area as area_model, item_area_public},
        common::{history as history_model, notice as notice_model},
        icon::{icon as icon_model, icon_type as icon_type_model, icon_type_link},
        item::{item as item_model, item_type as item_type_model, item_type_link},
        marker::{marker as marker_model, marker_item_link, marker_linkage},
        system::{sys_action_log, sys_user, sys_user_device, sys_user_invitation},
    },
};
use _functions::functions::{
    api::{
        area, history::do_get_list as history_list, icon, icon_type, item, item_common, item_type,
        marker, marker_link, notice, res,
    },
    system::{action_log, device, invitation, user},
};
use _utils::{
    jwt::AuthInfo,
    models::{
        AreaListRequest, HistoryListRequest, IconListRequest, IconTypeListRequest,
        ItemFilterRequest, ItemTypeListRequest, MarkerLinkListRequest, Pagination, SysUserVO,
        notice::NoticeListRequest,
    },
    types::{HiddenFlag, HistoryEditType, HistoryOperationType, IconStyleType, SystemUserRole},
};

// ─────────────────────────────────────────────────────────────────────────────
// harness
// ─────────────────────────────────────────────────────────────────────────────

const JAVA_HISTORY_VO: [&str; 12] = [
    "content",
    "createTime",
    "creatorId",
    "editType",
    "id",
    "ipv4",
    "md5",
    "tid",
    "type",
    "updateTime",
    "updaterId",
    "version",
];
const JAVA_ICON_VO: [&str; 11] = [
    "createTime",
    "creatorId",
    "description",
    "id",
    "tag",
    "typeIdList",
    "updateTime",
    "updaterId",
    "url",
    "urlVariants",
    "version",
];
const JAVA_ICON_TYPE_VO: [&str; 9] = [
    "createTime",
    "creatorId",
    "id",
    "isFinal",
    "name",
    "parentId",
    "updateTime",
    "updaterId",
    "version",
];
const JAVA_ITEM_VO: [&str; 19] = [
    "areaId",
    "count",
    "countSplit",
    "createTime",
    "creatorId",
    "defaultContent",
    "defaultCount",
    "defaultRefreshTime",
    "hiddenFlag",
    "iconId",
    "iconStyleType",
    "id",
    "name",
    "sortIndex",
    "specialFlag",
    "typeIdList",
    "updateTime",
    "updaterId",
    "version",
];
const JAVA_ITEM_AREA_PUBLIC_VO: [&str; 18] = [
    "areaId",
    "createTime",
    "creatorId",
    "defaultContent",
    "defaultCount",
    "defaultRefreshTime",
    "hiddenFlag",
    "iconId",
    "iconStyleType",
    "id",
    "itemId",
    "name",
    "sortIndex",
    "specialFlag",
    "typeIdList",
    "updateTime",
    "updaterId",
    "version",
];
const JAVA_SYS_USER_VO: [&str; 12] = [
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
];
const JAVA_SYS_USER_INVITATION_VO: [&str; 11] = [
    "accessPolicy",
    "code",
    "createTime",
    "creatorId",
    "id",
    "remark",
    "roleId",
    "updateTime",
    "updaterId",
    "username",
    "version",
];
const JAVA_AREA_VO: [&str; 15] = [
    "code",
    "content",
    "createTime",
    "creatorId",
    "hiddenFlag",
    "iconId",
    "id",
    "isFinal",
    "name",
    "parentId",
    "sortIndex",
    "specialFlag",
    "updateTime",
    "updaterId",
    "version",
];
const JAVA_ITEM_TYPE_VO: [&str; 13] = [
    "content",
    "createTime",
    "creatorId",
    "hiddenFlag",
    "iconId",
    "id",
    "isFinal",
    "name",
    "parentId",
    "sortIndex",
    "updateTime",
    "updaterId",
    "version",
];
const JAVA_MARKER_VO: [&str; 19] = [
    "content",
    "createTime",
    "creatorId",
    "extra",
    "hiddenFlag",
    "id",
    "itemList",
    "linkageId",
    "markerCreatorId",
    "markerStamp",
    "markerTitle",
    "picture",
    "pictureCreatorId",
    "position",
    "refreshTime",
    "updateTime",
    "updaterId",
    "version",
    "videoPath",
];
const JAVA_MARKER_ITEM_LINK_VO: [&str; 3] = ["count", "iconId", "itemId"];
const JAVA_MARKER_LINKAGE_VO: [&str; 11] = [
    "extra",
    "fromId",
    "groupId",
    "id",
    "linkAction",
    "linkReverse",
    "path",
    "toId",
    "updateTime",
    "updaterId",
    "version",
];
const JAVA_SYS_ACTION_LOG_VO: [&str; 12] = [
    "action",
    "createTime",
    "creatorId",
    "deviceId",
    "extraData",
    "id",
    "ipv4",
    "isError",
    "updateTime",
    "updaterId",
    "userId",
    "version",
];
const JAVA_SYS_USER_DEVICE_VO: [&str; 12] = [
    "createTime",
    "creatorId",
    "deviceId",
    "id",
    "ipRegion",
    "ipv4",
    "lastLoginTime",
    "status",
    "updateTime",
    "updaterId",
    "userId",
    "version",
];
const JAVA_IP_REGION_VO: [&str; 6] = ["city", "country", "isUnknown", "isp", "province", "region"];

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

/// 取回本次执行过的全部 SQL（参数已内联），用于断言分页与排序。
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

fn keys_sorted(value: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .unwrap_or_else(|| panic!("expected a JSON object, got {value}"))
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

fn java_keys<const N: usize>(keys: [&str; N]) -> Vec<String> {
    let mut keys: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
    keys.sort();
    keys
}

/// 信封公共断言：Java `R` 的七字段（键按字典序比较）+ 成功文案。
fn assert_success_envelope(wire: &serde_json::Value) {
    assert_eq!(
        keys_sorted(wire),
        [
            "data",
            "error",
            "errorData",
            "errorStatus",
            "message",
            "time",
            "users"
        ]
    );
    assert_eq!(wire["error"], false);
    assert_eq!(wire["errorStatus"], 200);
    assert_eq!(wire["message"], "成功");
}

// ─────────────────────────────────────────────────────────────────────────────
// fixtures
// ─────────────────────────────────────────────────────────────────────────────

fn user_row(id: i64, nickname: Option<&str>, del_flag: bool) -> sys_user::Model {
    sys_user::Model {
        version: 1,
        id,
        create_time: ts(0),
        update_time: Some(ts(1)),
        creator_id: None,
        updater_id: None,
        del_flag,
        username: format!("user{id}"),
        // A fixture row carries no credential at all.
        password: String::new(),
        nickname: nickname.map(str::to_string),
        qq: None,
        phone: None,
        logo: None,
        role_id: SystemUserRole::MapUser,
        access_policy: None,
        remark: None,
    }
}

fn history_row(id: i64, creator_id: Option<i64>, updater_id: Option<i64>) -> history_model::Model {
    history_model::Model {
        version: 0,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        content: "{}".into(),
        md5: Some("0123456789abcdef0123456789abcdef".into()),
        t_id: 100 + id,
        // 物品类历史：可见性只看内容 flag，不触发生效可见性链路（本用例测的是
        // 分页与信封形状）。
        history_type: Some(HistoryOperationType::Item),
        ipv4: None,
        edit_type: HistoryEditType::Modified,
    }
}

fn icon_row(id: i64, creator_id: Option<i64>, updater_id: Option<i64>) -> icon_model::Model {
    icon_model::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        tag: format!("tag-{id}"),
        description: String::new(),
        url: format!("https://example.com/{id}.png"),
        url_variants: None,
    }
}

fn icon_type_row(
    id: i64,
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
        parent_id: -1,
        is_final: true,
    }
}

fn item_row(
    id: i64,
    sort_index: i32,
    creator_id: Option<i64>,
    updater_id: Option<i64>,
) -> item_model::Model {
    item_model::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        name: format!("item-{id}"),
        area_id: 1,
        default_refresh_time: 0,
        default_content: None,
        default_count: 1,
        icon_id: 0,
        icon_style_type: IconStyleType::Default,
        hidden_flag: HiddenFlag::Visible,
        sort_index,
        special_flag: None,
    }
}

fn link_row(id: i64, item_id: i64, creator_id: Option<i64>) -> item_area_public::Model {
    item_area_public::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id: Some(50),
        del_flag: false,
        item_id,
    }
}

fn notice_row(
    id: i64,
    sort_index: i32,
    creator_id: Option<i64>,
    updater_id: Option<i64>,
) -> notice_model::Model {
    notice_model::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        channel: notice_model::ChannelWrapper(vec!["WEB".into()]),
        title: format!("notice-{id}"),
        content: Some("<p>hello</p>".into()),
        valid_time_start: None,
        valid_time_end: None,
        sort_index,
    }
}

fn invitation_row(
    id: i64,
    creator_id: Option<i64>,
    updater_id: Option<i64>,
) -> sys_user_invitation::Model {
    sys_user_invitation::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        code: format!("CODE{id}"),
        username: format!("invitee{id}"),
        role_id: Some(SystemUserRole::MapUser),
        remark: None,
        access_policy: None,
    }
}

/// `SysUserSmallVo` 的完整值形态（null 原样输出、没有 id）。
fn assert_small_user(wire: &serde_json::Value, id: i64, nickname: Option<&str>) {
    assert_eq!(
        wire["users"][id.to_string()],
        json!({
            "username": format!("user{id}"),
            "nickname": nickname,
            "qq": null,
            "phone": null,
            "logo": null,
            "remark": null,
        }),
        "users[{id}] must be the Java SysUserSmallVo shape"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// history
// ─────────────────────────────────────────────────────────────────────────────

/// 无参请求 = 第 1 页 10 条（`PageListVo.size` = 10）；users 取当前页记录的
/// 创建者 ∪ 最后编辑者，查询不过滤软删用户（Java `selectUserWithDelete`）。
#[tokio::test]
async fn history_list_bodyless_is_page_list_vo_with_creator_and_updater_users() {
    let rows: Vec<history_model::Model> = (1..=10)
        .map(|id| history_row(id, Some(1), if id % 2 == 0 { Some(116) } else { None }))
        .collect();
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(400_000)]])
        .append_query_results([rows])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(116, None, true),
        ]]);
    let db = db_map(mock);

    let resp = history_list(
        &db,
        auth(7, SystemUserRole::MapUser),
        HistoryListRequest {
            create_time_end: None,
            create_time_start: None,
            creator_id: None,
            edit_type: None,
            id: None,
            sort: None,
            request_type: None,
            page: Pagination {
                current: None,
                size: None,
            },
        },
    )
    .await
    .expect("history list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"]["total"], 400_000);
    assert_eq!(
        wire["data"]["size"], 10,
        "default page size is Java's 10, not 20"
    );
    assert_eq!(wire["data"]["record"].as_array().expect("array").len(), 10);
    assert_eq!(
        keys_sorted(&wire["data"]["record"][0]),
        java_keys(JAVA_HISTORY_VO)
    );
    assert_eq!(keys_sorted(&wire["users"]), ["1", "116"]);
    assert_small_user(&wire, 1, Some("创始人"));
    assert_small_user(&wire, 116, None);

    let sql = sql_log(db);
    assert_eq!(sql.len(), 3, "count + page + users: {sql:?}");
    assert!(sql[1].contains("LIMIT 10 OFFSET 0"), "{}", sql[1]);
    assert!(
        !sql[1].contains("ORDER BY"),
        "no implicit ordering: {}",
        sql[1]
    );
    assert!(
        sql[2].contains(r#"FROM "sys_user" WHERE "sys_user"."id" IN"#),
        "{}",
        sql[2]
    );
    // 只有 WHERE 子句不该出现 del_flag（SELECT 列表里本来就有这一列）。
    let where_clause = sql[2]
        .split(" WHERE ")
        .nth(1)
        .expect("users query has a WHERE clause");
    assert!(
        !where_clause.contains("del_flag"),
        "users lookup keeps soft-deleted: {where_clause}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// icon
// ─────────────────────────────────────────────────────────────────────────────

fn icon_list_request() -> IconListRequest {
    IconListRequest {
        creator: None,
        icon_list: None,
        icon_id_list: None,
        type_id_list: None,
        tag: None,
        page: Pagination {
            current: None,
            size: None,
        },
    }
}

/// 无参请求 = 第 1 页 10 条（此前分页参数缺省时返回全量图标），无 ORDER BY，
/// `IconVO` 字段集同 Java，users 为创建者 ∪ 最后编辑者。
#[tokio::test]
async fn icon_list_bodyless_takes_page_one_of_ten() {
    let rows: Vec<icon_model::Model> = (1..=10)
        .map(|id| icon_row(id, Some(1), if id % 2 == 0 { Some(116) } else { None }))
        .collect();
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(3_500)]])
        .append_query_results([rows])
        .append_query_results([Vec::<icon_type_link::Model>::new()])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(116, None, false),
        ]]);
    let db = db_map(mock);

    let resp = icon::do_list(
        &db,
        auth(7, SystemUserRole::MapManager),
        icon_list_request(),
    )
    .await
    .expect("icon list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"]["total"], 3_500);
    assert_eq!(wire["data"]["size"], 10);
    assert_eq!(wire["data"]["record"].as_array().expect("array").len(), 10);
    let first = &wire["data"]["record"][0];
    assert_eq!(keys_sorted(first), java_keys(JAVA_ICON_VO));
    assert_eq!(first["tag"], "tag-1", "Java IconVo.tag, not name");
    assert_eq!(first["typeIdList"], json!([]));
    assert_eq!(keys_sorted(&wire["users"]), ["1", "116"]);
    assert_small_user(&wire, 116, None);

    let sql = sql_log(db);
    assert_eq!(sql.len(), 4, "count + page + type map + users: {sql:?}");
    assert!(sql[1].contains("LIMIT 10 OFFSET 0"), "{}", sql[1]);
    assert!(!sql[1].contains("ORDER BY"), "{}", sql[1]);
}

/// 显式分页按请求翻页（前端的 500 一页全量同步依赖这一点）。
#[tokio::test]
async fn icon_list_honours_explicit_paging() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(1_200)]])
        .append_query_results([Vec::<icon_model::Model>::new()])
        .append_query_results([Vec::<icon_type_link::Model>::new()]);
    let db = db_map(mock);
    let payload = IconListRequest {
        page: Pagination {
            current: Some(3),
            size: Some(200),
        },
        ..icon_list_request()
    };

    let resp = icon::do_list(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("icon list");
    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(wire["data"]["size"], 200);
    assert_eq!(
        wire["users"],
        json!({}),
        "nothing on the page → no users query"
    );
    let sql = sql_log(db);
    assert_eq!(sql.len(), 3, "{sql:?}");
    assert!(sql[1].contains("LIMIT 200 OFFSET 400"), "{}", sql[1]);
}

fn icon_type_link_row(id: i64, type_id: i64, icon_id: i64) -> icon_type_link::Model {
    icon_type_link::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id: None,
        updater_id: None,
        del_flag: false,
        type_id,
        icon_id,
    }
}

/// 跑一次图标列表并返回执行过的 SQL。`matched_links` 是分类过滤查询的命中行
///（只在请求了非空分类列表时才会有这一次查询）。
async fn icon_list_sql(
    type_id_list: Option<Vec<i64>>,
    matched_links: Vec<icon_type_link::Model>,
) -> Vec<String> {
    let mut mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres);
    if type_id_list.as_ref().is_some_and(|list| !list.is_empty()) {
        mock = mock.append_query_results([matched_links]);
    }
    let mock = mock
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<icon_model::Model>::new()])
        .append_query_results([Vec::<icon_type_link::Model>::new()]);
    let db = db_map(mock);
    let payload = IconListRequest {
        type_id_list,
        ..icon_list_request()
    };
    icon::do_list(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("icon list");
    sql_log(db)
}

/// Java `IconMapper.selectPageIcon`：`typeIdList` 为 null 或空列表都不联表、
/// 不过滤（空列表此前被当成空命中集而返回空页）；非空时按分类过滤，且命中集
/// 为空仍是空页。
#[tokio::test]
async fn icon_list_treats_an_empty_type_list_as_no_filter() {
    for type_id_list in [None, Some(vec![])] {
        let sql = icon_list_sql(type_id_list, vec![]).await;
        assert_eq!(sql.len(), 3, "count + page + type map: {sql:?}");
        assert!(
            !sql[0].contains("icon_type_link") && !sql[1].contains("icon_type_link"),
            "no category filter: {sql:?}"
        );
    }

    let sql = icon_list_sql(Some(vec![3]), vec![icon_type_link_row(1, 3, 9)]).await;
    assert_eq!(
        sql.len(),
        4,
        "category matches + count + page + type map: {sql:?}"
    );
    assert!(
        sql[0].contains(r#""icon_type_link"."type_id" IN (3)"#),
        "{}",
        sql[0]
    );
    assert!(sql[2].contains(r#""icon"."id" IN (9)"#), "{}", sql[2]);

    let sql = icon_list_sql(Some(vec![3]), vec![]).await;
    assert!(
        sql[2].contains("1 = 2"),
        "a non-empty list with zero matches must stay an empty page: {}",
        sql[2]
    );
}

/// `POST /api/icon/get/single/{id}` 在 Java 侧同样追加该图标的创建者与编辑者；
/// 图标不存在时 Java 回 `data:null` 的成功信封（`error:false`），不是业务错误。
#[tokio::test]
async fn icon_single_attaches_users() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[icon_row(9, Some(1), Some(16))]])
        .append_query_results([Vec::<icon_type_link::Model>::new()])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(16, None, false),
        ]]);
    let db = db_map(mock);

    let resp = icon::do_get_single(&db, auth(7, SystemUserRole::MapUser), 9)
        .await
        .expect("icon single");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(wire["data"]["id"], 9);
    assert_eq!(keys_sorted(&wire["data"]), java_keys(JAVA_ICON_VO));
    assert_eq!(keys_sorted(&wire["users"]), ["1", "16"]);

    // 图标不存在：成功信封 + data:null，且只发一次查询。
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([Vec::<icon_model::Model>::new()]);
    let db = db_map(mock);
    let resp = icon::do_get_single(&db, auth(7, SystemUserRole::MapUser), 9)
        .await
        .expect("missing icon is not an error");
    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(wire["data"], serde_json::Value::Null);
    assert_eq!(sql_log(db).len(), 1, "a missing icon issues one query");
}

/// 引用守卫（本仓库有意偏离 Java）：图标仍被未删除的物品 / 物品分类 / 地区引用时，
/// `DELETE /api/icon/delete/{id}` 以业务错误拒绝，文案按固定顺序列出各类引用数，
/// 且不做任何写入。
#[tokio::test]
async fn icon_delete_refuses_while_referenced() {
    fn business_message(err: anyhow::Error) -> String {
        match err.downcast_ref::<_utils::errors::DomainError>() {
            Some(_utils::errors::DomainError::Business(message)) => message.clone(),
            _ => panic!("expected a business error, got {err:?}"),
        }
    }

    // 物品 2 处引用：图标行 → 三个计数（物品 / 物品分类 / 地区）后即返回
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[icon_row(9, Some(1), None)]])
        .append_query_results([[count_row(2)]])
        .append_query_results([[count_row(0)]])
        .append_query_results([[count_row(0)]]);
    let db = db_map(mock);
    let err = icon::do_delete(&db, auth(7, SystemUserRole::MapManager), 9)
        .await
        .expect_err("a referenced icon must not be deleted");
    assert_eq!(business_message(err), "该图标已被引用，无法删除（物品 2）");
    let sql = sql_log(db);
    assert_eq!(sql.len(), 4, "icon row + three counts only: {sql:?}");
    assert!(
        sql.iter().all(|s| s.starts_with("SELECT")),
        "a refused delete must not write: {sql:?}"
    );
    for (needle, table) in [
        ("COUNT(*)", "\"item\""),
        ("COUNT(*)", "\"item_type\""),
        ("COUNT(*)", "\"area\""),
    ] {
        assert!(
            sql.iter()
                .any(|s| s.contains(needle) && s.contains(table) && s.contains("del_flag")),
            "reference counts must only look at live {table} rows: {sql:?}"
        );
    }

    // 物品分类 + 地区引用
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[icon_row(9, Some(1), None)]])
        .append_query_results([[count_row(0)]])
        .append_query_results([[count_row(1)]])
        .append_query_results([[count_row(2)]]);
    let db = db_map(mock);
    let err = icon::do_delete(&db, auth(7, SystemUserRole::MapManager), 9)
        .await
        .expect_err("a referenced icon must not be deleted");
    assert_eq!(
        business_message(err),
        "该图标已被引用，无法删除（物品分类 1、地区 2）"
    );

    // 无引用：图标行 → 三个计数 → 软删图标（UPDATE … RETURNING）→ 软删分类关联
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[icon_row(9, Some(1), None)]])
        .append_query_results([[count_row(0)]])
        .append_query_results([[count_row(0)]])
        .append_query_results([[count_row(0)]])
        .append_query_results([[icon_row(9, Some(1), Some(7))]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);
    let db = db_map(mock);
    let resp = icon::do_delete(&db, auth(7, SystemUserRole::MapManager), 9)
        .await
        .expect("an unreferenced icon is deleted");
    assert_eq!(resp.data, Some(true));
    let sql = sql_log(db);
    let updates: Vec<&String> = sql.iter().filter(|s| s.starts_with("UPDATE")).collect();
    assert_eq!(updates.len(), 2, "icon + icon_type_link: {sql:?}");
    assert!(
        updates.iter().any(|s| s.contains("\"icon_type_link\"")),
        "the icon's category links follow it: {sql:?}"
    );

    // 图标不存在：data:false，且不做引用统计
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([Vec::<icon_model::Model>::new()]);
    let db = db_map(mock);
    let resp = icon::do_delete(&db, auth(7, SystemUserRole::MapManager), 9)
        .await
        .expect("missing icon");
    assert_eq!(resp.data, Some(false));
    assert_eq!(sql_log(db).len(), 1);
}

// ─────────────────────────────────────────────────────────────────────────────
// icon_type
// ─────────────────────────────────────────────────────────────────────────────

/// Java `IconTypeVo` 没有 `delFlag`；users 为当前页记录的创建者 ∪ 编辑者。
#[tokio::test]
async fn icon_type_list_attaches_users_without_del_flag() {
    let rows = vec![
        icon_type_row(1, Some(1), Some(16)),
        icon_type_row(2, None, Some(201)),
    ];
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(2)]])
        .append_query_results([rows])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(16, None, false),
            user_row(201, None, false),
        ]]);
    let db = db_map(mock);

    let resp = icon_type::do_list(
        &db,
        auth(7, SystemUserRole::MapUser),
        IconTypeListRequest {
            type_id_list: None,
            page: Pagination {
                current: None,
                size: None,
            },
        },
    )
    .await
    .expect("icon type list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"]["size"], 10);
    assert_eq!(
        keys_sorted(&wire["data"]["record"][0]),
        java_keys(JAVA_ICON_TYPE_VO)
    );
    assert_eq!(keys_sorted(&wire["users"]), ["1", "16", "201"]);
    assert_small_user(&wire, 201, None);

    let sql = sql_log(db);
    assert!(sql[1].contains("LIMIT 10 OFFSET 0"), "{}", sql[1]);
    assert!(!sql[1].contains("ORDER BY"), "{}", sql[1]);
}

// ─────────────────────────────────────────────────────────────────────────────
// item
// ─────────────────────────────────────────────────────────────────────────────

fn item_filter_request() -> ItemFilterRequest {
    ItemFilterRequest {
        area_id_list: None,
        name: None,
        sort: None,
        special_flag: None,
        type_id_list: None,
        page: Pagination {
            current: None,
            size: None,
        },
    }
}

/// Java `ItemMapper.selectPageItem`：未给 sort 即 `ORDER BY id ASC`；`ItemVo`
/// 没有 `iconTag`、`countSplit` 恒为 `{}`、`count` 无关联即 0；users 为当前页
/// 记录的创建者 ∪ 编辑者。
#[tokio::test]
async fn item_list_orders_by_id_and_defaults_count_to_zero() {
    let rows = vec![
        item_row(5, 9, Some(1), None),
        item_row(6, 1, None, Some(16)),
    ];
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(12_000)]])
        .append_query_results([rows])
        .append_query_results([Vec::<item_type_link::Model>::new()])
        .append_query_results([Vec::<marker_item_link::Model>::new()])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(16, None, false),
        ]]);
    let db = db_map(mock);

    let resp = item::do_get_list(
        &db,
        auth(7, SystemUserRole::MapManager),
        item_filter_request(),
    )
    .await
    .expect("item list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"]["size"], 10);
    let first = &wire["data"]["record"][0];
    assert_eq!(keys_sorted(first), java_keys(JAVA_ITEM_VO));
    assert_eq!(
        first["count"], 0,
        "no marker link → Java getOrDefault(id, 0)"
    );
    assert_eq!(
        first["countSplit"],
        json!({}),
        "Java ItemVo.countSplit is an empty map"
    );
    assert_eq!(keys_sorted(&wire["users"]), ["1", "16"]);

    let sql = sql_log(db);
    assert_eq!(
        sql.len(),
        5,
        "count + page + type map + count map + users: {sql:?}"
    );
    assert!(
        sql[1].contains(r#"ORDER BY "item"."id" ASC LIMIT 10 OFFSET 0"#),
        "{}",
        sql[1]
    );
    assert!(
        !sql.iter().any(|s| s.contains(r#""tag""#)),
        "item list no longer scans the tag table for the dropped iconTag field"
    );
}

/// 带排序时排序键在前，恒以 `id ASC` 收尾作稳定键（Java `${ew},id ASC`）。
#[tokio::test]
async fn item_list_with_sort_appends_the_id_tiebreak() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<item_model::Model>::new()])
        .append_query_results([Vec::<item_type_link::Model>::new()])
        .append_query_results([Vec::<marker_item_link::Model>::new()]);
    let db = db_map(mock);
    let payload = ItemFilterRequest {
        sort: Some(vec!["sortIndex-".into()]),
        page: Pagination {
            current: Some(2),
            size: Some(50),
        },
        ..item_filter_request()
    };

    let resp = item::do_get_list(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("item list");
    assert_eq!(
        serde_json::to_value(&resp).expect("serialize")["data"]["size"],
        50
    );
    let sql = sql_log(db);
    assert!(
        sql[1].contains(r#"ORDER BY "item"."sort_index" DESC, "item"."id" ASC LIMIT 50 OFFSET 50"#),
        "{}",
        sql[1]
    );
}

/// 跑一次空页的物品列表并返回执行过的 SQL。类型过滤是子查询，不再预取
/// 命中行；语句序列恒为 count + page + type map + count map。
async fn item_list_sql(type_id_list: Option<Vec<i64>>) -> Vec<String> {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<item_model::Model>::new()])
        .append_query_results([Vec::<item_type_link::Model>::new()])
        .append_query_results([Vec::<BTreeMap<String, Value>>::new()]);
    let db = db_map(mock);
    let payload = ItemFilterRequest {
        type_id_list,
        ..item_filter_request()
    };
    item::do_get_list(&db, auth(7, SystemUserRole::MapManager), payload)
        .await
        .expect("item list");
    sql_log(db)
}

const LIVE_ITEM_TYPE_LINKS: &str =
    r#"IN (SELECT "item_id" FROM "item_type_link" WHERE "item_type_link"."del_flag" = FALSE)"#;

/// Java `ItemMapper.selectPageItem` 的三个分支：`typeIdList` 缺省不过滤；空
/// 列表 = 至少有一条有效类型关联的物品（LEFT JOIN + `itl.del_flag = false`，
/// 此前被当成空命中集而返回空页）；非空按类型过滤——过滤是子查询，命中集为空
/// 时子查询不返回任何行，天然还是空页，不会回落成全量。
#[tokio::test]
async fn item_list_type_filter_follows_the_java_branches() {
    // The page is empty in every branch, so no users query runs:
    // count + page + type map + count map.
    // absent → no join, no filter
    let sql = item_list_sql(None).await;
    assert_eq!(sql.len(), 4, "{sql:?}");
    assert!(
        !sql[0].contains("item_type_link") && !sql[1].contains("item_type_link"),
        "no type filter: {sql:?}"
    );

    // [] → items owning at least one live type link; total honours the same filter
    let sql = item_list_sql(Some(vec![])).await;
    assert_eq!(
        sql.len(),
        4,
        "no id prefetch — the filter is a subquery: {sql:?}"
    );
    assert!(sql[0].contains(LIVE_ITEM_TYPE_LINKS), "count: {}", sql[0]);
    assert!(sql[1].contains(LIVE_ITEM_TYPE_LINKS), "page: {}", sql[1]);

    // [5] → the same subquery, narrowed to the requested types, filters the
    // count and the page alike; no matched ids are prefetched.
    let sql = item_list_sql(Some(vec![5])).await;
    assert_eq!(sql.len(), 4, "count + page + type map + count map: {sql:?}");
    for statement in &sql[..2] {
        assert!(
            statement.contains(
                LIVE_ITEM_TYPE_LINKS
                    .replace("WHERE", "WHERE \"item_type_link\".\"type_id\" IN (5) AND")
                    .as_str()
            ),
            "type filter is a subquery: {statement}"
        );
        assert!(!statement.contains("1 = 2"), "{statement}");
    }
}

/// Java `ItemService.listItem` 的 `count`：调用者可见且未删除的点位里的
/// `MarkerItemLink.count` 合计（一条带 marker 连接与 hidden_flag 可见过滤的
/// 聚合查询），没有可见关联即 0。
#[tokio::test]
async fn item_list_count_sums_link_counts_of_visible_markers() {
    let counts = vec![BTreeMap::from([
        ("item_id".to_string(), 42_i64.into()),
        ("total".to_string(), 6_i64.into()),
    ])];
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(2)]])
        .append_query_results([[item_row(42, 30, None, None), item_row(43, 20, None, None)]])
        .append_query_results([Vec::<item_type_link::Model>::new()])
        .append_query_results([counts]);
    let db = db_map(mock);

    let resp = item::do_get_list(
        &db,
        auth(7, SystemUserRole::MapManager),
        item_filter_request(),
    )
    .await
    .expect("item list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    let record = &wire["data"]["record"];
    assert_eq!(
        record[0]["count"], 6,
        "sum of the link counts of the visible markers"
    );
    assert_eq!(
        record[1]["count"], 0,
        "no visible link → Java getOrDefault(id, 0)"
    );

    let sql = sql_log(db);
    let count_sql = &sql[3];
    for fragment in [
        r#"INNER JOIN "marker""#,
        r#""marker_item_link"."marker_id" = "marker"."id""#,
        r#"SUM("marker_item_link"."count")"#,
        r#""marker_item_link"."del_flag" = FALSE"#,
        r#""marker"."del_flag" = FALSE"#,
        r#""marker"."hidden_flag" IN (0, 1, 3)"#,
        r#"GROUP BY "marker_item_link"."item_id""#,
    ] {
        assert!(
            count_sql.contains(fragment),
            "{fragment} missing: {count_sql}"
        );
    }
}

/// Java `listItemById`：结果按 sortIndex 倒序，`count` 不统计（恒 null）。
#[tokio::test]
async fn item_list_by_id_sorts_by_sort_index_desc_and_leaves_count_null() {
    let rows = vec![
        item_row(1, 1, Some(1), None),
        item_row(2, 30, None, Some(16)),
        item_row(3, 30, Some(201), None),
    ];
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([rows])
        .append_query_results([Vec::<item_type_link::Model>::new()])
        .append_query_results([[
            user_row(1, None, false),
            user_row(16, None, false),
            user_row(201, None, false),
        ]]);
    let db = db_map(mock);

    let resp = item::do_get_list_by_id(&db, auth(7, SystemUserRole::MapManager), vec![1, 2, 3])
        .await
        .expect("item list by id");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    let ids: Vec<i64> = wire["data"]
        .as_array()
        .expect("array")
        .iter()
        .map(|v| v["id"].as_i64().unwrap())
        .collect();
    assert_eq!(
        ids,
        [2, 3, 1],
        "sortIndex DESC, ties keep query order (stable)"
    );
    assert!(
        wire["data"][0]
            .get("count")
            .is_some_and(serde_json::Value::is_null)
    );
    assert_eq!(keys_sorted(&wire["users"]), ["1", "16", "201"]);
    let sql = sql_log(db);
    assert_eq!(
        sql.len(),
        3,
        "items + type map + users (no marker_item_link scan): {sql:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// item_common
// ─────────────────────────────────────────────────────────────────────────────

/// Java `ItemAreaPublicVo`：`id`/`version`/`updaterId`/`updateTime` 取关联行，
/// 业务字段与 `creatorId` 取物品行，没有 count/countSplit/iconTag；页内按
/// id 升序；该端点 Java 不追加 users。
#[tokio::test]
async fn item_common_list_is_the_java_item_area_public_vo() {
    let links = vec![link_row(31, 6, Some(50)), link_row(30, 5, None)];
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(2)]])
        .append_query_results([links])
        .append_query_results([[
            item_row(5, 9, Some(1), None),
            item_row(6, 1, None, Some(16)),
        ]])
        .append_query_results([Vec::<item_type_link::Model>::new()]);
    let db = db_map(mock);

    let resp = item_common::do_get_list(
        &db,
        auth(7, SystemUserRole::MapManager),
        Pagination {
            current: None,
            size: None,
        },
    )
    .await
    .expect("item common list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(
        wire["users"],
        json!({}),
        "Java ItemCommonController does not append users"
    );
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"]["size"], 10);
    let record = wire["data"]["record"].as_array().expect("array");
    assert_eq!(keys_sorted(&record[0]), java_keys(JAVA_ITEM_AREA_PUBLIC_VO));
    assert_eq!(
        record[0]["id"], 30,
        "id is the link row id, not the item id"
    );
    assert_eq!(record[0]["itemId"], 5);
    assert_eq!(
        record[0]["creatorId"], 1,
        "creatorId comes from the item row"
    );
    assert_eq!(
        record[0]["updaterId"], 50,
        "updaterId stays on the link row"
    );
    assert_eq!(
        record[1]["creatorId"], 50,
        "item creatorId null → falls back to the link row"
    );
    assert_eq!(record[1]["updaterId"], 50);

    let sql = sql_log(db);
    assert_eq!(sql.len(), 4, "count + links + items + type map: {sql:?}");
    assert!(sql[1].contains("LIMIT 10 OFFSET 0"), "{}", sql[1]);
    assert!(
        !sql[1].contains("ORDER BY"),
        "page comes unordered, then sorted in memory: {}",
        sql[1]
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// notice
// ─────────────────────────────────────────────────────────────────────────────

fn notice_request() -> NoticeListRequest {
    NoticeListRequest {
        channels: None,
        get_valid: None,
        sort: None,
        title: None,
        transformer: None,
        page: Pagination {
            current: None,
            size: None,
        },
    }
}

/// 无参请求：没有隐式排序（与 Java 的查询同序），`size` 回的是**当前页记录数**，
/// users 只取当前页的编辑者（Java `NoticeVo::getCreatorId` 实测恒为 null——DTO 无
/// 该字段），记录里的 `creatorId` 同样是 null。
#[tokio::test]
async fn notice_list_bodyless_reports_page_length_and_page_users() {
    let rows: Vec<notice_model::Model> = (1..=12)
        .map(|id| notice_row(id, (id % 3) as i32, Some(200 + id), Some(100 + id)))
        .collect();
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([rows])
        .append_query_results([(101..=110)
            .map(|id| user_row(id, None, false))
            .collect::<Vec<_>>()]);
    let db = db_map(mock);

    let resp = notice::do_get_notice_list(&db, auth(7, SystemUserRole::Admin), notice_request())
        .await
        .expect("notice list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"]["total"], 12);
    assert_eq!(wire["data"]["size"], 10);
    assert_eq!(wire["data"]["record"].as_array().expect("array").len(), 10);
    assert!(
        wire["data"]["record"]
            .as_array()
            .expect("array")
            .iter()
            .all(|record| record["creatorId"].is_null()),
        "the notice VO never carries a creatorId (Java DTO has no such field)"
    );
    assert_eq!(
        keys_sorted(&wire["data"]["record"][0]),
        [
            "channel",
            "content",
            "createTime",
            "creatorId",
            "id",
            "sortIndex",
            "title",
            "updateTime",
            "updaterId",
            "validTimeEnd",
            "validTimeStart",
            "version"
        ]
    );
    let user_ids: Vec<String> = (101..=110).map(|id| id.to_string()).collect();
    assert_eq!(
        keys_sorted(&wire["users"]),
        user_ids,
        "only the page, not rows 111–112"
    );

    let sql = sql_log(db);
    assert_eq!(sql.len(), 2, "{sql:?}");
    assert!(
        !sql[0].contains("ORDER BY"),
        "no implicit sortIndex ordering: {}",
        sql[0]
    );
    assert!(
        !sql[1].contains("111") && !sql[1].contains("112"),
        "users query scoped to the page: {}",
        sql[1]
    );
}

/// 过滤与排序同 Java `NoticeDao` / `NoticeService`：`channels: []` 不过滤、
/// `getValid: false` 取**无效**公告、排序键按请求顺序组合。
#[tokio::test]
async fn notice_list_filters_follow_java_semantics() {
    let mut rows: Vec<notice_model::Model> = (1..=4)
        .map(|id| notice_row(id, id as i32, Some(200 + id), Some(100 + id)))
        .collect();
    // 2 已过期，3 尚未生效；1、4 无界（恒有效）。
    let now = chrono::Utc::now().naive_utc();
    rows[1].valid_time_start = Some(now - chrono::Duration::days(10));
    rows[1].valid_time_end = Some(now - chrono::Duration::days(1));
    rows[2].valid_time_start = Some(now + chrono::Duration::days(1));
    rows[2].valid_time_end = Some(now + chrono::Duration::days(10));
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([rows])
        .append_query_results([[user_row(102, None, false), user_row(103, None, false)]]);
    let db = db_map(mock);
    let payload = NoticeListRequest {
        channels: Some(vec![]),
        get_valid: Some(false),
        title: Some("   ".into()),
        page: Pagination {
            current: None,
            size: None,
        },
        ..notice_request()
    };

    let resp = notice::do_get_notice_list(&db, auth(7, SystemUserRole::Admin), payload)
        .await
        .expect("notice list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    let ids: Vec<i64> = wire["data"]["record"]
        .as_array()
        .expect("array")
        .iter()
        .map(|v| v["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [2, 3], "getValid=false keeps the complement only");
    assert_eq!(wire["data"]["size"], 2, "size is the page length");
    assert_eq!(keys_sorted(&wire["users"]), ["102", "103"]);
    let sql = sql_log(db);
    assert_eq!(
        sql[0].matches("LIKE").count(),
        0,
        "blank title is not a filter: {}",
        sql[0]
    );
}

/// 显式排序按请求键组合（前端默认 `["isValid-", "sortIndex-"]`）。
#[tokio::test]
async fn notice_list_applies_requested_sort_keys() {
    let rows = vec![
        notice_row(1, 1, Some(101), None),
        notice_row(2, 9, Some(102), None),
        notice_row(3, 9, Some(103), None),
        notice_row(4, 5, Some(104), None),
    ];
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([rows])
        .append_query_results([(101..=104)
            .map(|id| user_row(id, None, false))
            .collect::<Vec<_>>()]);
    let db = db_map(mock);
    let payload = NoticeListRequest {
        sort: Some(vec!["isValid-".into(), "sortIndex-".into()]),
        ..notice_request()
    };

    let resp = notice::do_get_notice_list(&db, auth(7, SystemUserRole::Admin), payload)
        .await
        .expect("notice list");
    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    let ids: Vec<i64> = wire["data"]["record"]
        .as_array()
        .expect("array")
        .iter()
        .map(|v| v["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [2, 3, 4, 1], "all valid → sortIndex DESC, ties stable");
    assert_eq!(wire["data"]["size"], 4);
}

// ─────────────────────────────────────────────────────────────────────────────
// system: user / invitation
// ─────────────────────────────────────────────────────────────────────────────

/// Java `SysUserVo` 全字段（含 `version` / `updaterId` / `updateTime`）；该端点
/// Java 不追加 users。
#[tokio::test]
async fn user_list_carries_java_audit_fields_and_no_users() {
    let rows = vec![user_row(7, Some("空荧"), false), user_row(8, None, false)];
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(2)]])
        .append_query_results([rows]);
    let db = db_map(mock);

    let resp = user::do_list(
        &db,
        auth(1, SystemUserRole::Admin),
        Pagination {
            current: None,
            size: None,
        },
        None,
        None,
        None,
        None,
    )
    .await
    .expect("user list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(wire["users"], json!({}));
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"]["size"], 10);
    assert_eq!(
        keys_sorted(&wire["data"]["record"][0]),
        java_keys(JAVA_SYS_USER_VO)
    );
    assert_eq!(wire["data"]["record"][0]["version"], 1);
    assert_eq!(
        wire["data"]["record"][0]["updaterId"],
        serde_json::Value::Null
    );
    assert!(
        wire["data"]["record"][0]["updateTime"].is_number(),
        "millis timestamp"
    );

    let sql = sql_log(db);
    assert!(sql[1].contains("LIMIT 10 OFFSET 0"), "{}", sql[1]);
}

/// Java `SysUserInvitationController.listInvitation`：记录为 `SysUserInvitationVo`
/// 全字段（含 `version` / `updaterId`），users 为当前页记录的创建者 ∪ 编辑者。
#[tokio::test]
async fn invitation_list_attaches_creator_and_updater_users() {
    let rows = vec![
        invitation_row(1, Some(1), Some(16)),
        invitation_row(2, None, Some(201)),
    ];
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(2)]])
        .append_query_results([rows])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(16, None, false),
            user_row(201, None, false),
        ]]);
    let db = db_map(mock);

    let window = _utils::models::PageWindow {
        limit: 10,
        offset: 0,
        size: 10,
    };
    let resp = invitation::do_list(
        &db,
        auth(1, SystemUserRole::Admin),
        None,
        None,
        None,
        window,
    )
    .await
    .expect("invitation list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"]["size"], 10);
    assert_eq!(
        keys_sorted(&wire["data"]["record"][0]),
        java_keys(JAVA_SYS_USER_INVITATION_VO)
    );
    assert_eq!(wire["data"]["record"][0]["version"], 1);
    assert_eq!(wire["data"]["record"][0]["updaterId"], 16);
    assert_eq!(keys_sorted(&wire["users"]), ["1", "16", "201"]);
    assert_small_user(&wire, 1, Some("创始人"));
}

/// Java `updateInvitation` 新建邀请时以 `new SysUserInvitation()` 落库，其 code 为
/// null，`createInviteCode` 一律签发 `sign1-sign2-uuid`：请求里自带的 code 不参与，
/// 响应回的是签名码；只有 `(code, username)` 命中既有行时才保留请求里的 code。
#[tokio::test]
async fn invitation_create_ignores_request_code_and_issues_a_signed_one() {
    fn has_java_shape(code: &str) -> bool {
        let mut chunks = code.splitn(3, '-');
        let (Some(sign1), Some(sign2), Some(uuid)) = (chunks.next(), chunks.next(), chunks.next())
        else {
            return false;
        };
        sign1.len() == 6
            && sign2.len() == 8
            && sign1
                .bytes()
                .chain(sign2.bytes())
                .all(|b| b.is_ascii_hexdigit())
            && uuid.len() == 36
            && [8, 13, 18, 23]
                .iter()
                .all(|&at| uuid.as_bytes()[at] == b'-')
    }
    let admin = auth(1, SystemUserRole::Admin);

    // 新建：用户不存在、(code, username) 未命中、同名邀请不存在 → INSERT
    //（Postgres 的 INSERT ... RETURNING 在 mock 库里按查询取结果；主键列是 bigint）
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<sys_user_invitation::Model>::new()])
        .append_query_results([Vec::<sys_user_invitation::Model>::new()])
        .append_query_results([[BTreeMap::from([(
            "id".to_string(),
            sea_orm::Value::BigInt(Some(9)),
        )])]]);
    let db = db_map(mock);
    let resp = invitation::do_update(
        &db,
        admin.clone(),
        Some("WELCOME2026".into()),
        Some("invitee".into()),
        Some(4),
        None,
        vec![],
    )
    .await
    .expect("create invitation");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    let code = wire["data"]["code"].as_str().expect("code is a string");
    assert_ne!(code, "WELCOME2026", "the request code must be ignored");
    assert!(
        has_java_shape(code),
        "{code} must look like sign1-sign2-uuid"
    );
    assert_eq!(wire["data"]["username"], "invitee");
    let sql = sql_log(db);
    let insert = sql
        .iter()
        .find(|s| s.starts_with("INSERT"))
        .expect("one insert");
    assert!(insert.contains(code), "{insert}");
    assert!(!insert.contains("WELCOME2026"), "{insert}");

    // 更新：(code, username) 命中既有行 → 保留请求里的 code（UPDATE ... RETURNING
    // 同样按查询取结果，回的是更新后的那一行）
    let mut existing = invitation_row(5, Some(1), None);
    existing.code = "WELCOME2026".into();
    existing.username = "invitee".into();
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([[existing]])
        .append_exec_results([sea_orm::MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }]);
    let db = db_map(mock);
    let resp = invitation::do_update(
        &db,
        admin,
        Some("WELCOME2026".into()),
        Some("invitee".into()),
        Some(4),
        None,
        vec![],
    )
    .await
    .expect("update invitation");
    let kept = resp.data.expect("small vo").code;
    assert_eq!(kept, "WELCOME2026");
    assert!(
        sql_log(db).iter().all(|s| !s.starts_with("INSERT")),
        "the update path must not insert"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// VO parity: area / item_type / marker / marker_link / action_log / device / res
// ─────────────────────────────────────────────────────────────────────────────

fn area_row(id: i64, creator_id: Option<i64>, updater_id: Option<i64>) -> area_model::Model {
    area_model::Model {
        version: 2,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        name: format!("area-{id}"),
        code: Some(format!("A:{id}")),
        content: Some(String::new()),
        icon_id: 9,
        parent_id: -1,
        is_final: true,
        hidden_flag: HiddenFlag::Visible,
        sort_index: 10,
        special_flag: 0,
    }
}

fn item_type_row(
    id: i64,
    creator_id: Option<i64>,
    updater_id: Option<i64>,
) -> item_type_model::Model {
    item_type_model::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        icon_id: 9,
        name: format!("type-{id}"),
        content: None,
        parent_id: -1,
        is_final: true,
        hidden_flag: HiddenFlag::Visible,
        sort_index: 5,
    }
}

fn marker_row(id: i64, creator_id: Option<i64>, updater_id: Option<i64>) -> marker_model::Model {
    marker_model::Model {
        version: 4,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        marker_stamp: Some(String::new()),
        marker_title: Some(format!("marker-{id}")),
        position: "10.5,-20.25".into(),
        content: Some("note".into()),
        picture: None,
        marker_creator_id: 1,
        picture_creator_id: None,
        video_path: None,
        refresh_time: 0,
        hidden_flag: HiddenFlag::Visible,
        extra: None,
    }
}

fn marker_item_link_row(id: i64, marker_id: i64, item_id: i64) -> marker_item_link::Model {
    marker_item_link::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id: None,
        updater_id: None,
        del_flag: false,
        item_id,
        marker_id,
        count: 3,
    }
}

fn marker_linkage_row(
    id: i64,
    from_id: i64,
    to_id: i64,
    extra: Option<serde_json::Value>,
) -> marker_linkage::Model {
    marker_linkage::Model {
        version: 1,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id: Some(99),
        updater_id: Some(16),
        del_flag: false,
        group_id: "grp-1".into(),
        from_id,
        to_id,
        link_action: Some("TRIGGER".into()),
        link_reverse: false,
        path: Some(json!([])),
        extra,
    }
}

fn action_log_row(
    id: i64,
    creator_id: Option<i64>,
    updater_id: Option<i64>,
) -> sys_action_log::Model {
    sys_action_log::Model {
        version: 3,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        user_id: Some(7),
        ipv4: Some("203.0.113.10".into()),
        device_id: "Mozilla/5.0".into(),
        // 列是自由字符串（Java `String action`）：这里特意用共享库里其它系统
        // 写入的动作名，断言列表不再按枚举解码、整页失败。
        action: "DSP_ISSUE".into(),
        is_error: false,
        extra_data: None,
    }
}

fn device_row(id: i64, creator_id: Option<i64>, updater_id: Option<i64>) -> sys_user_device::Model {
    sys_user_device::Model {
        version: 2,
        id,
        create_time: ts(2),
        update_time: Some(ts(3)),
        creator_id,
        updater_id,
        del_flag: false,
        user_id: Some(7),
        device_id: "Mozilla/5.0".into(),
        ipv4: Some("203.0.113.10".into()),
        status: 1,
        last_login_time: Some(ts(4)),
    }
}

/// Java `AreaVo`：15 个字段（不含 `iconTag`）；列表与单个查询不再扫描 `tag` 表，
/// 且继续填充 `users`。
#[tokio::test]
async fn area_list_and_get_match_java_vo_without_icon_tag() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[area_row(10, Some(1), Some(16))]])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(16, None, false),
        ]]);
    let db = db_map(mock);

    let resp = area::do_list(
        &db,
        auth(7, SystemUserRole::MapManager),
        AreaListRequest {
            is_traverse: None,
            parent_id: None,
            hidden_flag: None,
        },
    )
    .await
    .expect("area list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"][0]), java_keys(JAVA_AREA_VO));
    assert_eq!(keys_sorted(&wire["users"]), ["1", "16"]);
    let sql = sql_log(db);
    assert_eq!(sql.len(), 2, "areas + users (no tag scan): {sql:?}");
    assert!(!sql.iter().any(|s| s.contains(r#""tag""#)), "{sql:?}");

    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[area_row(10, Some(1), None)]])
        .append_query_results([[user_row(1, Some("创始人"), false)]]);
    let db = db_map(mock);
    let resp = area::do_get(&db, auth(7, SystemUserRole::MapManager), 10)
        .await
        .expect("area get");
    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(keys_sorted(&wire["data"]), java_keys(JAVA_AREA_VO));
    assert_eq!(keys_sorted(&wire["users"]), ["1"]);
    let sql = sql_log(db);
    assert_eq!(sql.len(), 2, "area + users (no tag scan): {sql:?}");
}

/// Java `ItemTypeVo`：13 个字段（不含 `iconTag`）；分页与全量列表均不再扫描 `tag`
/// 表，且填充 `users`。
#[tokio::test]
async fn item_type_list_and_all_match_java_vo_without_icon_tag() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(1)]])
        .append_query_results([[item_type_row(1, Some(1), Some(16))]])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(16, None, false),
        ]]);
    let db = db_map(mock);

    let resp = item_type::do_get_list(
        &db,
        auth(7, SystemUserRole::MapManager),
        1,
        ItemTypeListRequest {
            type_id_list: Some(vec![-1]),
            page: Pagination {
                current: None,
                size: None,
            },
        },
    )
    .await
    .expect("item type list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(
        keys_sorted(&wire["data"]["record"][0]),
        java_keys(JAVA_ITEM_TYPE_VO)
    );
    assert_eq!(keys_sorted(&wire["users"]), ["1", "16"]);
    let sql = sql_log(db);
    assert_eq!(sql.len(), 3, "count + page + users (no tag scan): {sql:?}");
    assert!(!sql.iter().any(|s| s.contains(r#""tag""#)), "{sql:?}");

    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[item_type_row(1, Some(1), None)]])
        .append_query_results([[user_row(1, Some("创始人"), false)]]);
    let db = db_map(mock);
    let resp = item_type::do_get_list_all(&db, auth(7, SystemUserRole::MapManager))
        .await
        .expect("item type all");
    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_eq!(keys_sorted(&wire["data"][0]), java_keys(JAVA_ITEM_TYPE_VO));
    assert_eq!(keys_sorted(&wire["users"]), ["1"]);
    let sql = sql_log(db);
    assert_eq!(sql.len(), 2, "items + users (no tag scan): {sql:?}");
}

/// Java `MarkerVo`（19 键，无 `delFlag`）与 `MarkerItemLinkVo`（3 键，无 `iconTag`）；
/// `marker_item_map` 不再扫描 `tag` 表。
#[tokio::test]
async fn marker_page_matches_java_vo_and_item_link_vo() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(1)]])
        .append_query_results([[marker_row(100, Some(1), Some(16))]])
        .append_query_results([[marker_item_link_row(1, 100, 50)]])
        .append_query_results([[item_row(50, 1, None, None)]])
        .append_query_results([Vec::<marker_linkage::Model>::new()])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(16, None, false),
        ]]);
    let db = db_map(mock);

    let resp = marker::do_get_page(
        &db,
        auth(7, SystemUserRole::MapManager),
        Pagination {
            current: Some(1),
            size: Some(10),
        },
    )
    .await
    .expect("marker page");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    let rec = &wire["data"]["record"][0];
    assert_eq!(keys_sorted(rec), java_keys(JAVA_MARKER_VO));
    assert_eq!(
        keys_sorted(&rec["itemList"][0]),
        java_keys(JAVA_MARKER_ITEM_LINK_VO)
    );
    assert_eq!(keys_sorted(&wire["users"]), ["1", "16"]);
    let sql = sql_log(db);
    assert!(
        !sql.iter().any(|s| s.contains(r#""tag""#)),
        "marker_item_map no longer scans tag table: {sql:?}"
    );
    // 分页与计数都带 Java selectPageFilterByHiddenFlag 的 valid_id_list 联表
    //（点位至少关联一条指向未删物品及其未删地区的链接），与 list_byid 同口径。
    let page_sql: Vec<&String> = sql
        .iter()
        .filter(|s| s.contains(r#"FROM "marker" WHERE"#))
        .collect();
    assert_eq!(page_sql.len(), 2, "count + page: {sql:?}");
    for s in page_sql {
        assert!(
            s.contains(r#""marker_item_link""#)
                && s.contains(r#"JOIN "item""#)
                && s.contains(r#"JOIN "area""#)
                && s.contains(r#""hidden_flag" IN"#),
            "page SQL must carry the valid_id_list join: {s}"
        );
    }
}

/// Java `MarkerLinkageVo`：11 键（无 `creatorId`，含可空 `extra` —— 为空时显式输出
/// `"extra": null`，非空时透传对象）。
#[tokio::test]
async fn marker_link_list_matches_java_vo_with_nullable_extra() {
    let marker_id_row =
        |id: i64| BTreeMap::from([("id".to_string(), sea_orm::Value::BigInt(Some(id)))]);
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[
            marker_linkage_row(1, 10, 20, None),
            marker_linkage_row(2, 20, 30, Some(json!({"label": "portal"}))),
        ]])
        // 生效可见性（round-9 P1-03）的查询链：候选点位 → marker_item_link →
        // item（marker_item_map 取 icon）→ item_area_map → area_flag_maps →
        // 点位原始 flag。零值夹具让三个点位都落在「可见」集合里，从而保住
        // grp-1 的关联（本用例测的是 VO 形状）。
        .append_query_results([vec![
            marker_id_row(10),
            marker_id_row(20),
            marker_id_row(30),
        ]])
        .append_query_results([vec![
            marker_item_link_row(1, 10, 1),
            marker_item_link_row(2, 20, 1),
            marker_item_link_row(3, 30, 1),
        ]])
        .append_query_results([vec![item_row(1, 0, Some(1), None)]])
        .append_query_results([vec![item_row(1, 0, Some(1), None)]])
        .append_query_results([vec![area_row(1, Some(1), None)]])
        .append_query_results([vec![
            marker_row(10, Some(1), None),
            marker_row(20, Some(1), None),
            marker_row(30, Some(1), None),
        ]]);
    let db = db_map(mock);

    let resp = marker_link::do_get_list(
        &db,
        auth(7, SystemUserRole::MapManager),
        MarkerLinkListRequest {
            is_traverse: Some(true),
            group_ids: None,
        },
    )
    .await
    .expect("marker link list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    let arr = wire["data"]["grp-1"].as_array().expect("group array");
    assert_eq!(arr.len(), 2);
    assert_eq!(keys_sorted(&arr[0]), java_keys(JAVA_MARKER_LINKAGE_VO));
    assert!(
        arr[0].get("extra").is_some_and(serde_json::Value::is_null),
        "missing extra must serialize as null"
    );
    assert_eq!(arr[1]["extra"], json!({"label": "portal"}));
}

/// Java `SysActionLogController.searchActionLog`：记录为 `SysActionLogVo` 全 12 键
/// （含 `version`/`creatorId`/`updaterId`），`action` 按自由字符串原样输出（夹具
/// 用的是共享库里其它系统写入的 `"DSP_ISSUE"`——按枚举解码会整页失败），且追加
/// `users` 字典（创建者 ∪ 编辑者，含软删用户）。
#[tokio::test]
async fn action_log_list_carries_audit_fields_and_users() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(1)]])
        .append_query_results([[action_log_row(1, Some(1), Some(201))]])
        .append_query_results([[
            user_row(1, Some("创始人"), false),
            user_row(201, None, true),
        ]]);
    let db = db_map(mock);

    let resp = action_log::do_list(
        &db,
        auth(1, SystemUserRole::Admin),
        None,
        Some("LOGIN".into()),
        None,
        None,
        None,
        Some(vec!["updateTime-".into()]),
        Pagination::default().resolve(),
    )
    .await
    .expect("action log list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    let rec = &wire["data"]["record"][0];
    assert_eq!(keys_sorted(rec), java_keys(JAVA_SYS_ACTION_LOG_VO));
    assert_eq!(rec["version"], 3);
    assert_eq!(rec["creatorId"], 1);
    assert_eq!(rec["updaterId"], 201);
    assert_eq!(rec["action"], "DSP_ISSUE");
    assert_eq!(keys_sorted(&wire["users"]), ["1", "201"]);
    assert_small_user(&wire, 1, Some("创始人"));
    assert_small_user(&wire, 201, None);

    let sql = sql_log(db);
    assert!(
        sql[0].contains(r#""sys_action_log"."action" = 'LOGIN'"#),
        "{}",
        sql[0]
    );
    assert!(
        sql[1].contains(r#"ORDER BY "sys_action_log"."update_time" DESC"#),
        "{}",
        sql[1]
    );
}

/// Java `SysActionLogSearchVo.action` 是自由 `String`：未知动作（如 `"5"` / `"UNKNOWN"`）
/// 走正常等值查询并返回标准 `PageListVo`（不含自造的 `note` 字段）；空白串不过滤。
#[tokio::test]
async fn action_log_unknown_and_blank_action_filters_match_java() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<sys_action_log::Model>::new()]);
    let db = db_map(mock);

    let resp = action_log::do_list(
        &db,
        auth(1, SystemUserRole::Admin),
        None,
        Some("5".into()),
        None,
        None,
        None,
        None,
        Pagination::default().resolve(),
    )
    .await
    .expect("unknown action returns empty page");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(keys_sorted(&wire["data"]), ["record", "size", "total"]);
    assert_eq!(wire["data"], json!({"total": 0, "size": 10, "record": []}));
    assert_eq!(wire["users"], json!({}));
    let sql = sql_log(db);
    assert!(
        sql[0].contains(r#""sys_action_log"."action" = '5'"#),
        "{}",
        sql[0]
    );

    // 空白串不附加 action 过滤（Java StrUtil.isNotBlank）
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<sys_action_log::Model>::new()]);
    let db = db_map(mock);
    action_log::do_list(
        &db,
        auth(1, SystemUserRole::Admin),
        None,
        Some("   ".into()),
        None,
        None,
        None,
        None,
        Pagination::default().resolve(),
    )
    .await
    .expect("blank action");
    let sql = sql_log(db);
    assert!(
        !sql[0].contains(r#""sys_action_log"."action" ="#),
        "blank action must not emit filter: {}",
        sql[0]
    );
}

/// Java `SysUserDeviceVo`：全 12 键（含 `version`/`creatorId`/`updaterId`/`ipRegion`），
/// `ipRegion` 为 6 键 `ClientUtils.Region`（未配置 xdb 时为未知回退），不追加 `users`。
#[tokio::test]
async fn device_list_carries_audit_fields_and_ip_region() {
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(1)]])
        .append_query_results([[device_row(5, Some(1), Some(16))]]);
    let db = db_map(mock);

    let resp = device::do_list(
        &db,
        auth(1, SystemUserRole::Admin),
        Some(7),
        None,
        None,
        None,
        None,
        Pagination::default().resolve(),
    )
    .await
    .expect("device list");

    let wire = serde_json::to_value(&resp).expect("serialize envelope");
    assert_success_envelope(&wire);
    assert_eq!(wire["users"], json!({}));
    let rec = &wire["data"]["record"][0];
    assert_eq!(keys_sorted(rec), java_keys(JAVA_SYS_USER_DEVICE_VO));
    assert_eq!(rec["version"], 2);
    assert_eq!(rec["creatorId"], 1);
    assert_eq!(rec["updaterId"], 16);
    assert_eq!(keys_sorted(&rec["ipRegion"]), java_keys(JAVA_IP_REGION_VO));
    assert_eq!(
        rec["ipRegion"],
        json!({
            "isUnknown": true,
            "country": "未知",
            "region": "",
            "province": "",
            "city": "",
            "isp": "",
        })
    );
}

/// Java `SysUserDao.searchPage`：nickname / username 均为子串模糊匹配（转义 `%` / `_`），
/// 空白值不过滤；`roleIds` 为 `None` 或 `[]` 均不过滤，非空时走 `IN`；排序不受影响。
#[tokio::test]
async fn user_list_filters_use_escaped_substring_like_and_ignore_empty_role_ids() {
    // 1. nickname / username 含通配符 + 非空 roleIds + 排序
    let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
        .append_query_results([[count_row(0)]])
        .append_query_results([Vec::<sys_user::Model>::new()]);
    let db = db_map(mock);
    user::do_list(
        &db,
        auth(1, SystemUserRole::Admin),
        Pagination {
            current: Some(1),
            size: Some(10),
        },
        Some("100%_nick".into()),
        Some(vec![SystemUserRole::Admin, SystemUserRole::MapManager]),
        Some(vec!["nickname-".into(), "id+".into()]),
        Some("adm_in%1".into()),
    )
    .await
    .expect("filtered user list");
    let sql = sql_log(db);
    assert!(
        sql[1].contains(r#""sys_user"."nickname" LIKE E'%100\\%\\_nick%'"#),
        "nickname must be escaped substring LIKE: {}",
        sql[1]
    );
    assert!(
        sql[1].contains(r#""sys_user"."username" LIKE E'%adm\\_in\\%1%'"#),
        "username must be escaped substring LIKE: {}",
        sql[1]
    );
    assert!(
        sql[1].contains(r#""sys_user"."role_id" IN (0, 1)"#),
        "non-empty roleIds must emit IN: {}",
        sql[1]
    );
    assert!(
        sql[1].contains(r#"ORDER BY "sys_user"."nickname" DESC, "sys_user"."id" ASC"#),
        "sorting must still apply after filters: {}",
        sql[1]
    );

    // 2. roleIds: [] / None 以及空白 nickname / username 均不产生对应 WHERE 谓词
    for role_ids in [None, Some(vec![])] {
        let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_results([[count_row(0)]])
            .append_query_results([Vec::<sys_user::Model>::new()]);
        let db = db_map(mock);
        user::do_list(
            &db,
            auth(1, SystemUserRole::Admin),
            Pagination {
                current: Some(1),
                size: Some(10),
            },
            Some("   ".into()),
            role_ids,
            Some(vec!["createTime-".into()]),
            Some(String::new()),
        )
        .await
        .expect("unfiltered user list");
        let sql = sql_log(db);
        let where_clause = sql[1].split_once(" WHERE ").expect("WHERE clause").1;
        assert!(
            !where_clause.contains("LIKE") && !where_clause.contains("role_id"),
            "blank name filters and empty/null roleIds must not filter: {}",
            sql[1]
        );
        assert!(
            sql[1].contains(r#"ORDER BY "sys_user"."create_time" DESC"#),
            "{}",
            sql[1]
        );
    }
}

/// Java `ResourceService.getResource`：未命中 / 未提供路径 / 非法路径均返回含两个空串的
/// `ResourceUploadVo`（`{"filePath": "", "fileUrl": ""}`），不再返回空对象 `{}`。
#[tokio::test]
async fn res_get_unresolved_returns_empty_string_resource_upload_vo() {
    let db = db_map(sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres));
    for path in [None, Some(String::new()), Some("../secret.png".into())] {
        let resp = res::do_get(&db, path).await.expect("res do_get");
        let wire = serde_json::to_value(&resp).expect("serialize envelope");
        assert_success_envelope(&wire);
        assert_eq!(wire["data"], json!({"filePath": "", "fileUrl": ""}));
        assert_eq!(keys_sorted(&wire["data"]), ["filePath", "fileUrl"]);
    }
}

/// 邀请列表的分页与排序走全仓统一的窗口与宽松排序（wave 2 收尾补齐）：
/// - `sort` 是 Java `List<String>`——未知键、无 +/- 后缀的串忽略（修复前是
///   `Vec<InvitationSort>` 严格反序列化，未知键直接 400）；注册键仍生效；
/// - 窗口来自 `Pagination::resolve()`，`size < 0` 时回显请求值而不是夹紧后的
///   10000，偏移由窗口给出（修复前业务层自算 `(current-1)*size`，`current = 0`
///   时算出负偏移被 `saturating_sub` 兜成 0 但回显值仍是夹紧值）。
#[tokio::test]
async fn invitation_list_uses_the_shared_window_and_lenient_sorts() {
    let run = |sort: Option<Vec<String>>, window: _utils::models::PageWindow| async move {
        let mock = sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres)
            .append_query_results([[count_row(0)]])
            .append_query_results([Vec::<sys_user_invitation::Model>::new()]);
        let db = db_map(mock);
        let resp = invitation::do_list(
            &db,
            auth(1, SystemUserRole::Admin),
            None,
            None,
            sort,
            window,
        )
        .await
        .expect("invitation list accepts lenient sort keys and the shared window");
        let wire = serde_json::to_value(&resp).expect("serialize envelope");
        let sql = sql_log(db);
        assert_eq!(sql.len(), 2, "count + page: {sql:?}");
        (wire, sql[1].clone())
    };

    let (wire, sql) = run(
        Some(vec!["qq+".into(), "username".into(), "7".into()]),
        _utils::models::PageWindow {
            limit: 10,
            offset: 0,
            size: 10,
        },
    )
    .await;
    assert!(
        !sql.contains("ORDER BY"),
        "unknown keys must be skipped: {sql}"
    );
    assert_eq!(wire["data"]["size"], 10);

    let (_, sql) = run(
        Some(vec!["username-".into()]),
        _utils::models::PageWindow {
            limit: 10,
            offset: 0,
            size: 10,
        },
    )
    .await;
    assert!(
        sql.contains(r#"ORDER BY "sys_user_invitation"."username" DESC"#),
        "registered keys still apply: {sql}"
    );

    // size < 0 的窗口：全量读取上限 10000、真实总数、回显 -1（与其余列表一致）。
    let (wire, sql) = run(
        None,
        _utils::models::PageWindow {
            limit: 10_000,
            offset: 0,
            size: -1,
        },
    )
    .await;
    assert_eq!(wire["data"]["size"], -1, "the wire echoes the request size");
    assert!(
        sql.contains("LIMIT 10000 OFFSET 0"),
        "the negative size fetches a full page under the guard: {sql}"
    );
}
