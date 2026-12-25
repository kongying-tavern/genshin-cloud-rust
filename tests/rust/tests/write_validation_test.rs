//! Write-path validation parity tests — Java `@RequestBody` semantics for the
//! area / marker / marker_link / device / invitation / score domains.
//!
//! Three layers, in order:
//!
//! 1. **Wire shapes** (no DB): the request bodies Java accepts — missing
//!    fields, explicit `null`, numeric strings, unknown fields — parse into the
//!    request models, while the shapes Jackson rejects still fail
//!    deserialization (the router then rejects the request, as Spring does).
//! 2. **Function-level guards** (mock connection with no canned rows): the Java
//!    business validations run *before* any query and surface the exact Chinese
//!    messages through `DomainError::Business`; the HTTP layer turns a body that
//!    used to be a 422 extractor rejection into the Java 200 + envelope.
//! 3. **DB-backed** (gated on `GCS_TEST_DB`, fail-closed when set, like the
//!    other `*_db` suites): the
//!    SQL-level behaviours — Java `listArea` traversal / ordering, the `users`
//!    map, merge-on-update for areas, marker create/update with minimal bodies,
//!    and linkage create / read / delete. Rows are created under the `cstream_`
//!    / `CSTREAM_` prefix and hard-deleted afterwards, so the suite never drops
//!    or truncates existing tables and can run against a shared database.

use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode, header},
};
use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, QuerySelect,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use _database::DatabaseConnectionMap;
use _database::models::{
    area::area as area_model,
    area::item_area_public as iap_model,
    common::history as history_model,
    icon::{icon as icon_model, icon_type as icon_type_model, icon_type_link as itl_model},
    item::{
        item as item_model, item_type as item_type_model, item_type_link as item_type_link_model,
    },
    marker::marker as marker_model,
    marker::marker_item_link as mil_model,
    marker::marker_linkage as linkage_model,
    system::sys_user as sys_user_model,
    tag::tag as tag_model,
};
use _functions::functions::api::{
    area as area_fns, icon as icon_fns, icon_type as icon_type_fns, item as item_fns,
    item_common as item_common_fns, item_type as item_type_fns, marker as marker_fns,
    marker_link as marker_link_fns, score as score_fns,
};
use _functions::functions::system::{
    device as device_fns, invitation as invitation_fns, user as user_fns,
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        AreaListResponse, CommonResponse, MarkerVO, SysUserVO,
        area::{AreaAddRequest, AreaListRequest, AreaUpdateRequest},
        icon::{IconAddRequest, IconUpdateRequest},
        icon_type::IconTypeUpdateRequest,
        item::{ItemAddRequest, ItemUpdateData},
        item_type::ItemTypeUpdateData,
        marker::MarkerUpdateData,
        marker_link::{MarkerLinkDeleteRequest, MarkerLinkListRequest, MarkerLinkage},
    },
    types::{AccessPolicyList, HiddenFlag, IconStyleType, SystemUserRole},
};

const TEST_JWT_SECRET: &str = "write-validation-test-secret-0123456789abcd";

fn stub_auth(id: i64, role: SystemUserRole) -> AuthInfo {
    let now = chrono::Utc::now();
    AuthInfo {
        info: SysUserVO {
            id,
            username: "cstream_stub".into(),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: role,
            access_policy: AccessPolicyList(vec![]),
            remark: None,
        },
        created_at: now,
        expires_at: now + chrono::Duration::days(1),
    }
}

/// 从 `anyhow::Error` 里取出业务文案（非 Business 错误即测试失败）。
fn business_message(err: anyhow::Error) -> String {
    match err.downcast_ref::<DomainError>() {
        Some(DomainError::Business(message)) => message.clone(),
        _ => panic!("expected a business error, got {err:?}"),
    }
}

/// 未预置任何查询结果的 mock 连接：任何 SQL 都会失败——被测的守卫必须在
/// 触库之前返回。
fn mock_map() -> DatabaseConnectionMap {
    DatabaseConnectionMap {
        pg_conn: sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    }
}

fn parse<T: serde::de::DeserializeOwned>(body: Value) -> T {
    serde_json::from_value(body).expect("request body must parse")
}

fn must_be_rejected<T: serde::de::DeserializeOwned>(body: Value) {
    assert!(
        serde_json::from_value::<T>(body.clone()).is_err(),
        "must be rejected: {body}"
    );
}

fn sorted(mut ids: Vec<i64>) -> Vec<i64> {
    ids.sort_unstable();
    ids
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Wire shapes — area
// ─────────────────────────────────────────────────────────────────────────────

/// 地区新增 / 修改共用 Java `AreaVo`：每个字段都可空（缺省与 null 等价），
/// 数字字符串按数值强制转换，未知字段被忽略。
#[test]
fn area_request_bodies_follow_jackson_semantics() {
    // 报告里的 422 场景：新增缺 parentId / 修改缺 version，Jackson 都接受
    let minimal: AreaAddRequest = parse(json!({"name": "n", "code": "c"}));
    assert_eq!(minimal.parent_id, None);
    assert_eq!(minimal.id, None);
    assert_eq!(minimal.version, None);
    assert_eq!(minimal.hidden_flag, None);
    assert_eq!(minimal.sort_index, None);

    let update: AreaUpdateRequest =
        parse(json!({"id": 1, "name": "n", "code": "c", "parentId": -1}));
    assert_eq!(
        update.version, None,
        "update body without version must parse"
    );
    assert_eq!(update.parent_id, Some(-1));

    let nulled: AreaAddRequest =
        parse(json!({"parentId": null, "hiddenFlag": null, "iconId": null}));
    assert_eq!(nulled.parent_id, None);
    assert_eq!(nulled.hidden_flag, None);
    assert_eq!(nulled.icon_id, None);

    let coerced: AreaAddRequest = parse(json!({
        "id": "7", "version": "2", "parentId": " 12 ", "iconId": "3",
        "sortIndex": 40.0, "specialFlag": 1.9, "hiddenFlag": "1",
        "isFinal": true, "iconTag": "tag", "creatorId": 99, "unknownField": [1],
    }));
    assert_eq!(coerced.id, Some(7));
    assert_eq!(coerced.version, Some(2));
    assert_eq!(coerced.parent_id, Some(12));
    assert_eq!(coerced.icon_id, Some(3));
    assert_eq!(coerced.sort_index, Some(40));
    assert_eq!(coerced.special_flag, Some(1));
    assert_eq!(coerced.hidden_flag, Some(HiddenFlag::Hidden));

    // Jackson 同样拒绝的形态（Spring 400）——Rust 只需拒绝，不需要构造响应体
    must_be_rejected::<AreaAddRequest>(json!({"name": "n", "code": "c", "parentId": "abc"}));
    must_be_rejected::<AreaAddRequest>(json!({"parentId": {}}));
    must_be_rejected::<AreaAddRequest>(json!({"parentId": []}));
    must_be_rejected::<AreaAddRequest>(json!({"parentId": true}));
    must_be_rejected::<AreaAddRequest>(json!({"parentId": 1e300}));
    must_be_rejected::<AreaAddRequest>(json!({"sortIndex": 3_000_000_000i64}));
    must_be_rejected::<AreaAddRequest>(json!({"hiddenFlag": 9}));
}

/// 地区列表（Java `AreaSearchVo`）：isTraverse / parentId 都可空。
#[test]
fn area_list_request_follows_jackson_semantics() {
    let empty: AreaListRequest = parse(json!({}));
    assert_eq!(
        (empty.is_traverse, empty.parent_id, empty.hidden_flag),
        (None, None, None)
    );

    let req: AreaListRequest = parse(json!({"isTraverse": null, "parentId": "-1"}));
    assert_eq!((req.is_traverse, req.parent_id), (None, Some(-1)));

    // 前端 area store 的固定形态
    let req: AreaListRequest = parse(json!({"parentId": -1, "isTraverse": true}));
    assert_eq!((req.is_traverse, req.parent_id), (Some(true), Some(-1)));

    must_be_rejected::<AreaListRequest>(json!({"parentId": "root"}));
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Wire shapes — marker link
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn marker_link_request_bodies_follow_jackson_semantics() {
    // 端点缺省 / null：不再 422，而是由函数层按「无效的关联节点ID」返回
    let links: Vec<MarkerLinkage> = parse(json!([{}]));
    assert_eq!((links[0].from_id, links[0].to_id), (None, None));
    let links: Vec<MarkerLinkage> = parse(json!([{"fromId": null, "toId": 5}]));
    assert_eq!((links[0].from_id, links[0].to_id), (None, Some(5)));

    let links: Vec<MarkerLinkage> = parse(json!([{
        "fromId": "12", "toId": 7.0, "linkAction": "TRIGGER", "path": [], "groupId": "g",
    }]));
    assert_eq!((links[0].from_id, links[0].to_id), (Some(12), Some(7)));

    let del: MarkerLinkDeleteRequest = parse(json!({"groupIds": ["g"], "ids": ["1", null, 2]}));
    assert_eq!(del.group_ids, Some(vec!["g".to_string()]));
    assert_eq!(del.ids, Some(vec![1, 2]));
    let del: MarkerLinkDeleteRequest = parse(json!({}));
    assert_eq!((del.group_ids, del.ids), (None, None));

    let list: MarkerLinkListRequest = parse(json!({}));
    assert_eq!((list.is_traverse, list.group_ids), (None, None));

    must_be_rejected::<MarkerLinkage>(json!({"fromId": "abc", "toId": 1}));
    must_be_rejected::<MarkerLinkage>(json!({"fromId": 1, "toId": true}));
}

#[test]
fn icon_request_bodies_follow_jackson_semantics() {
    let empty_add: IconAddRequest = parse(json!({}));
    assert_eq!(empty_add.tag, None);
    assert_eq!(empty_add.url, None);
    assert_eq!(empty_add.description, None);
    assert_eq!(empty_add.type_id_list, None);
    assert_eq!(empty_add.url_variants, None);

    let aliased: IconAddRequest = parse(json!({
        "name": "legacy-tag",
        "typeIdList": ["5", null, 7],
        "unknownField": true,
    }));
    assert_eq!(aliased.tag.as_deref(), Some("legacy-tag"));
    assert_eq!(aliased.type_id_list, Some(vec![5, 7]));

    let partial_upd: IconUpdateRequest = parse(json!({
        "id": "12",
        "tag": "t",
        "url": null,
        "description": null,
    }));
    assert_eq!(partial_upd.id, Some(12));
    assert_eq!(partial_upd.version, None);
    assert_eq!(partial_upd.base.tag.as_deref(), Some("t"));
    assert_eq!(partial_upd.base.url, None);
    assert_eq!(partial_upd.base.description, None);

    must_be_rejected::<IconUpdateRequest>(json!({"id": "abc", "tag": "t"}));
    must_be_rejected::<IconUpdateRequest>(json!({"id": 1, "version": "abc", "tag": "t"}));
    must_be_rejected::<IconAddRequest>(json!({"tag": {}, "url": "x"}));
}

/// Java IconService.createIcon / updateIcon：空白 / 缺省 tag 在触库前即报错。
#[tokio::test]
async fn icon_blank_tag_guard_runs_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);
    for body in [json!({}), json!({"tag": null}), json!({"tag": "   "})] {
        let err = icon_fns::do_add(&map, auth.clone(), parse(body.clone()))
            .await
            .unwrap_err();
        assert_eq!(business_message(err), "图标标签不能为空", "add {body}");
        let err = icon_fns::do_update(&map, auth.clone(), parse(body.clone()))
            .await
            .unwrap_err();
        assert_eq!(business_message(err), "图标标签不能为空", "update {body}");
    }
}

#[test]
fn icon_type_update_request_follows_jackson_semantics() {
    let only_name: IconTypeUpdateRequest = parse(json!({"id": 5, "name": "renamed"}));
    assert_eq!(only_name.id, Some(5));
    assert_eq!(only_name.version, None);
    assert_eq!(only_name.base.name.as_deref(), Some("renamed"));
    assert_eq!(only_name.base.parent_id, None);
    assert_eq!(only_name.base.is_final, None);

    let coerced: IconTypeUpdateRequest = parse(json!({
        "id": "5",
        "version": "2",
        "parentId": "-1",
        "isFinal": "false",
        "unknownField": 1,
    }));
    assert_eq!(coerced.id, Some(5));
    assert_eq!(coerced.version, Some(2));
    assert_eq!(coerced.base.name, None);
    assert_eq!(coerced.base.parent_id, Some(-1));
    assert_eq!(coerced.base.is_final, Some(false));

    let nulled: IconTypeUpdateRequest =
        parse(json!({"id": 5, "version": null, "name": null, "parentId": null, "isFinal": null}));
    assert_eq!(nulled.id, Some(5));
    assert_eq!(nulled.version, None);
    assert_eq!(nulled.base.name, None);
    assert_eq!(nulled.base.parent_id, None);
    assert_eq!(nulled.base.is_final, None);

    must_be_rejected::<IconTypeUpdateRequest>(json!({"id": "abc"}));
    must_be_rejected::<IconTypeUpdateRequest>(json!({"id": 1, "version": "abc"}));
    must_be_rejected::<IconTypeUpdateRequest>(json!({"id": 1, "parentId": {}}));
}

#[tokio::test]
async fn icon_type_update_guards_run_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);
    for body in [json!({"id": 5, "parentId": 5}), json!({})] {
        let err = icon_type_fns::do_update(&map, auth.clone(), parse(body.clone()))
            .await
            .unwrap_err();
        assert_eq!(
            business_message(err),
            "图标类型ID不允许与父ID相同，会造成自身父子",
            "{body}"
        );
    }
    let resp = icon_type_fns::do_update(&map, auth, parse(json!({"parentId": -1})))
        .await
        .expect("missing id returns false without DB lookup");
    assert_eq!(resp.data, Some(false));
}

/// Java `IconTypeService.addIconType:82-85`：新增时 `id` 为 null，`parentId` 缺省
/// （或显式 null）时 `Objects.equals(null, null)` 成立，报自环错误。缺省
/// `parentId` 不能静默建出一个无名根分类（前端恒传 `parentId: parent?.id ?? -1`）。
#[tokio::test]
async fn icon_type_add_without_parent_id_is_rejected_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);
    for body in [
        json!({"name": "orphan"}),
        json!({"name": "orphan", "parentId": null}),
        json!({}),
    ] {
        let err = icon_type_fns::do_add(&map, auth.clone(), parse(body.clone()))
            .await
            .unwrap_err();
        assert_eq!(
            business_message(err),
            "图标类型ID不允许与父ID相同，会造成自身父子",
            "{body}"
        );
    }
}

#[test]
fn item_type_update_request_follows_jackson_semantics() {
    let only_name: ItemTypeUpdateData = parse(json!({"id": 10, "name": "renamed"}));
    assert_eq!(only_name.id, Some(10));
    assert_eq!(only_name.version, None);
    assert_eq!(only_name.hidden_flag, None);
    assert_eq!(only_name.icon_id, None);
    assert_eq!(only_name.content, None);
    assert_eq!(only_name.parent_id, None);
    assert_eq!(only_name.is_final, None);
    assert_eq!(only_name.sort_index, None);

    let coerced: ItemTypeUpdateData = parse(json!({
        "id": "10",
        "version": "3",
        "hiddenFlag": "1",
        "iconId": "289",
        "parentId": "-1",
        "sortIndex": "5",
        "isFinal": "true",
        "unknownField": [1],
    }));
    assert_eq!(coerced.id, Some(10));
    assert_eq!(coerced.version, Some(3));
    assert_eq!(coerced.hidden_flag, Some(HiddenFlag::Hidden));
    assert_eq!(coerced.icon_id, Some(289));
    assert_eq!(coerced.parent_id, Some(-1));
    assert_eq!(coerced.sort_index, Some(5));
    assert_eq!(coerced.is_final, Some(true));

    let nulled: ItemTypeUpdateData = parse(json!({
        "id": 10,
        "version": null,
        "hiddenFlag": null,
        "iconId": null,
        "content": null,
        "parentId": null,
        "isFinal": null,
        "sortIndex": null,
    }));
    assert_eq!(nulled.version, None);
    assert_eq!(nulled.hidden_flag, None);
    assert_eq!(nulled.icon_id, None);
    assert_eq!(nulled.content, None);
    assert_eq!(nulled.parent_id, None);

    must_be_rejected::<ItemTypeUpdateData>(json!({"id": "abc"}));
    must_be_rejected::<ItemTypeUpdateData>(json!({"id": 1, "version": "abc"}));
    must_be_rejected::<ItemTypeUpdateData>(json!({"id": 1, "hiddenFlag": 9}));
}

#[tokio::test]
async fn item_type_update_guards_run_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);
    for body in [json!({"id": 5, "parentId": 5}), json!({})] {
        let err = item_type_fns::do_update(&map, auth.clone(), parse(body.clone()))
            .await
            .unwrap_err();
        assert_eq!(
            business_message(err),
            "物品类型ID不允许与父ID相同，会造成自身父子",
            "{body}"
        );
    }
    let resp = item_type_fns::do_update(&map, auth.clone(), parse(json!({"parentId": -1})))
        .await
        .expect("missing id returns false without DB lookup");
    assert_eq!(resp.data, Some(false));

    let err = item_type_fns::do_move_to_target(&map, auth, 5, vec![5])
        .await
        .unwrap_err();
    assert_eq!(
        business_message(err),
        "物品类型ID不允许与父ID相同，会造成自身父子"
    );
}

#[test]
fn item_update_request_follows_jackson_semantics() {
    let only_name: ItemUpdateData = parse(json!({"id": 10, "name": "only-name"}));
    assert_eq!(only_name.id, Some(10));
    assert_eq!(only_name.name.as_deref(), Some("only-name"));
    assert_eq!(only_name.version, None);
    assert_eq!(only_name.area_id, None);
    assert_eq!(only_name.hidden_flag, None);
    assert_eq!(only_name.icon_id, None);
    assert_eq!(only_name.icon_style_type, None);
    assert_eq!(only_name.default_refresh_time, None);
    assert_eq!(only_name.default_content, None);
    assert_eq!(only_name.default_count, None);
    assert_eq!(only_name.sort_index, None);
    assert_eq!(only_name.special_flag, None);
    assert_eq!(only_name.type_id_list, None);

    let coerced: ItemUpdateData = parse(json!({
        "id": "10",
        "version": "999",
        "areaId": "4",
        "hiddenFlag": "1",
        "iconId": "289",
        "iconStyleType": "3",
        "defaultRefreshTime": "43200000",
        "defaultCount": "2",
        "sortIndex": "8",
        "specialFlag": "3",
        "typeIdList": ["5", null, 6],
        "unknownField": true,
    }));
    assert_eq!(coerced.id, Some(10));
    assert_eq!(coerced.version, Some(999));
    assert_eq!(coerced.area_id, Some(4));
    assert_eq!(coerced.hidden_flag, Some(HiddenFlag::Hidden));
    assert_eq!(coerced.icon_id, Some(289));
    assert_eq!(coerced.icon_style_type, Some(IconStyleType::Oculus));
    assert_eq!(coerced.default_refresh_time, Some(43_200_000));
    assert_eq!(coerced.default_count, Some(2));
    assert_eq!(coerced.sort_index, Some(8));
    assert_eq!(coerced.special_flag, Some(3));
    assert_eq!(coerced.type_id_list, Some(vec![5, 6]));

    let nulled: ItemUpdateData = parse(json!({
        "id": 10,
        "hiddenFlag": null,
        "iconId": null,
        "iconStyleType": null,
        "defaultRefreshTime": null,
        "defaultContent": null,
        "specialFlag": null,
        "typeIdList": null,
    }));
    assert_eq!(nulled.hidden_flag, None);
    assert_eq!(nulled.icon_id, None);
    assert_eq!(nulled.icon_style_type, None);
    assert_eq!(nulled.default_refresh_time, None);
    assert_eq!(nulled.default_content, None);
    assert_eq!(nulled.special_flag, None);
    assert_eq!(nulled.type_id_list, None);

    let empty_types: ItemUpdateData = parse(json!({"id": 10, "typeIdList": []}));
    assert_eq!(empty_types.type_id_list, Some(vec![]));

    must_be_rejected::<ItemUpdateData>(json!({"id": "abc"}));
    must_be_rejected::<ItemUpdateData>(json!({"id": 1, "hiddenFlag": 9}));
    must_be_rejected::<ItemUpdateData>(json!({"id": 1, "iconStyleType": 9}));
    must_be_rejected::<ItemUpdateData>(json!({"id": 1, "typeIdList": ["abc"]}));
}

/// 物品新增（Java ItemVo → createItem 的 Jackson 语义）：`defaultContent` /
/// `defaultCount` / `typeIdList` 显式 null 与字段缺省等价。评测 P2
/// （report2.txt #255）：`"defaultContent": null` 曾因非 Option 的 `String`
/// 被提取器 400，Java 同请求 200 且落 NULL（MyBatis-Plus 不把 null 字段
/// 放进 INSERT，`item.default_content` 列无默认值）；`defaultCount` null 落
/// 列默认值 1；`typeIdList` null 跳过类型关联。
#[test]
fn item_add_request_accepts_nulls_like_jackson() {
    // 评测复现体：显式 null 的 defaultContent 必须能解析（修复前 400）
    let req: ItemAddRequest = parse(json!({
        "areaId": 1, "name": "n", "defaultContent": null,
    }));
    assert_eq!(req.default_content, None);
    assert_eq!(req.default_count, None);
    assert_eq!(req.type_id_list, None);

    let req: ItemAddRequest = parse(json!({
        "areaId": 1, "name": "n", "defaultContent": "模板",
        "defaultCount": null, "typeIdList": null,
    }));
    assert_eq!(req.default_content.as_deref(), Some("模板"));
    assert_eq!(req.default_count, None);
    assert_eq!(req.type_id_list, None);

    // 显式空数组与缺省是不同的值（Java 同样区分 [] 与 null）
    let req: ItemAddRequest = parse(json!({"areaId": 1, "name": "n", "typeIdList": []}));
    assert_eq!(req.type_id_list, Some(vec![]));

    // Jackson 标量强转：defaultContent 数字 → 文本；defaultCount 数字字符串 →
    // 数值；typeIdList 元素接受数字字符串
    let req: ItemAddRequest = parse(json!({
        "areaId": 1, "name": "n", "defaultContent": 12,
        "defaultCount": "4", "typeIdList": ["5", 7],
    }));
    assert_eq!(req.default_content.as_deref(), Some("12"));
    assert_eq!(req.default_count, Some(4));
    assert_eq!(req.type_id_list, Some(vec![5, 7]));

    // Java 仍然拒绝的形态保持拒绝
    must_be_rejected::<ItemAddRequest>(json!({"areaId": 1, "name": "n", "defaultContent": {}}));
    must_be_rejected::<ItemAddRequest>(json!({"areaId": 1, "name": "n", "typeIdList": ["x"]}));
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Function-level guards (no canned rows: any query fails)
// ─────────────────────────────────────────────────────────────────────────────

/// Java createArea / updateArea：父节点、名称、代码守卫在任何查询之前执行。
#[tokio::test]
async fn area_guards_run_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);

    // bi.area.missing-parentId-rejected / scenario.boundary.area-add-empty
    let err = area_fns::do_add(&map, auth.clone(), parse(json!({"name": "n", "code": "c"})))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "父节点不能为空");
    let err = area_fns::do_add(&map, auth.clone(), parse(json!({})))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "父节点不能为空");

    // 新增请求体回显了与 parentId 相同的 id（Java createArea 的自环判定）
    let err = area_fns::do_add(
        &map,
        auth.clone(),
        parse(json!({"id": 7, "parentId": 7, "name": "n", "code": "c"})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "指定的父节点无效");

    // 名称 / 代码守卫（父节点校验之后）
    let err = area_fns::do_add(
        &map,
        auth.clone(),
        parse(json!({"code": "c", "parentId": -1})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "地区名称不能为空");
    let err = area_fns::do_add(
        &map,
        auth.clone(),
        parse(json!({"name": "n", "parentId": -1})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "地区代码不能为空");

    // 修改：缺 parentId / 自环 / 缺 id
    let err = area_fns::do_update(
        &map,
        auth.clone(),
        parse(json!({"id": 7, "name": "n", "code": "c"})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "父节点不能为空");
    // bi.area.self-loop-rejected / invariant.area.self-parent
    let err = area_fns::do_update(
        &map,
        auth.clone(),
        parse(json!({"id": 7, "parentId": 7, "name": "n", "code": "c"})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "指定的父节点无效");
    let err = area_fns::do_update(
        &map,
        auth,
        parse(json!({"name": "n", "code": "c", "parentId": -1})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "地区不存在");
}

/// Java checkLinkList：端点校验先于任何查询。
#[tokio::test]
async fn marker_link_validation_runs_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::MapPunctuate);

    // 报告里的 invariant.link.create / ws.marker-linked：请求体 [{}]（点位 id
    // 缺省）在 Java 侧是「无效的关联节点ID」而不是 400
    let err = marker_link_fns::do_link(&map, auth.clone(), parse(json!([{}])))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "无效的关联节点ID");
    let err =
        marker_link_fns::do_link(&map, auth.clone(), parse(json!([{"fromId": 0, "toId": 0}])))
            .await
            .unwrap_err();
    assert_eq!(business_message(err), "无效的关联节点ID");
    let err = marker_link_fns::do_link(&map, auth, parse(json!([])))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "关联数据不可为空");
}

/// 点位更新缺 id：Java 是 NPE 500，本实现归入乐观锁分支的同一条文案，
/// 而不是提取器 422。
#[tokio::test]
async fn marker_update_without_id_is_a_business_error() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::MapPunctuate);
    let err = marker_fns::do_update_single(&map, auth, parse(json!({})))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "该点位已更新，请重新提交");
}

/// Java searchPage：userId 必填；updateDevice：id 缺省 → `data:false`。
#[tokio::test]
async fn device_list_requires_user_id_and_update_is_idempotent() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);

    // inventory.device.searchPage / scenario.paging.device-default
    let err = device_fns::do_list(
        &map,
        auth.clone(),
        None,
        None,
        None,
        None,
        None,
        _utils::models::Pagination::default().resolve(),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "用户ID不能为空");

    let updated = device_fns::do_update(&map, auth, None, Some(1))
        .await
        .unwrap();
    assert_eq!(
        updated.data,
        Some(false),
        "missing id answers data:false like Java"
    );
}

/// Java checkInvitation：code、username 守卫在任何查询之前执行。
#[tokio::test]
async fn invitation_info_validates_code_and_username() {
    let map = mock_map();
    let ip: std::net::SocketAddr = "192.0.2.1:40000".parse().unwrap();

    // inventory.invitation.checkInvitation
    let err = invitation_fns::do_info_public(&map, ip, None, None)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "邀请码不能为空");
    let err = invitation_fns::do_info_public(&map, ip, Some("  ".into()), None)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "邀请码不能为空");
    let err = invitation_fns::do_info_public(&map, ip, Some("C-1".into()), None)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "用户名不能为空");
    let auth = stub_auth(1, SystemUserRole::Admin);
    let err = invitation_fns::do_info(&map, auth, None, Some("u".into()))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "邀请码不能为空");
}

/// Java validateInviteCode：签名格式不对的邀请码在**触库之前**以「错误的邀请码，
/// 请重试」被拒（checkInvitation 与 consumeInvitation 同口径；consume 的顺序是
/// 用户名空白 → 邀请码空白 → 签名格式）。mock 库不预置任何查询结果，守卫一旦
/// 放行到查询就会在这里失败。
#[tokio::test]
async fn non_signed_invite_code_is_rejected_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);
    let ip = |last: u8| format!("203.0.113.{last}:40000").parse().unwrap();

    for code in ["C-1", "RGXINV12345", "0123456789ab"] {
        let err = invitation_fns::do_info_public(&map, ip(1), Some(code.into()), Some("u".into()))
            .await
            .unwrap_err();
        assert_eq!(business_message(err), "错误的邀请码，请重试", "{code}");
        let err = invitation_fns::do_info(&map, auth.clone(), Some(code.into()), Some("u".into()))
            .await
            .unwrap_err();
        assert_eq!(business_message(err), "错误的邀请码，请重试", "{code}");
    }

    let err = invitation_fns::do_consume(&map, ip(2), None, None, None, None)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "用户名不能为空");
    let err =
        invitation_fns::do_consume(&map, ip(3), Some(" ".into()), Some("u".into()), None, None)
            .await
            .unwrap_err();
    assert_eq!(business_message(err), "邀请码不能为空");
    // 签名格式先于查库
    let err = invitation_fns::do_consume(
        &map,
        ip(4),
        Some("RGXINV12345".into()),
        Some("u".into()),
        Some("pw12345678".into()),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "错误的邀请码，请重试");
}

/// QQ 注册的校验链顺序（Java `SysUserController.registerUserByQQ`，外加本仓库保留
/// 的口令策略）：空参数 → QQ 号格式 → 口令策略，全部在查重与腾讯核验**之前**
/// 被拒——被拒的输入既不发网络请求（注入的拉取器一被调用就 panic），也不碰
/// 数据库（mock 库不预置任何查询结果）。限流在无 Redis 时按 IP 落进程内计数，
/// 每个用例用不同的文档地址互不干扰。
#[tokio::test]
async fn register_qq_rejects_in_java_order_before_any_lookup() {
    struct PanicFetcher;
    impl user_fns::QqPortraitFetcher for PanicFetcher {
        fn fetch<'a>(
            &'a self,
            _qq: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<user_fns::QqPortraitResponse, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async { panic!("the QQ portrait lookup must not run for rejected input") })
        }
    }
    let map = &mock_map();
    let ip = |last: u8| format!("198.51.100.{last}:40000").parse().unwrap();
    let message_of = |username: Option<String>, password: Option<String>, last: u8| async move {
        user_fns::do_register_qq_with_fetcher(
            map,
            ip(last),
            None,
            None,
            None,
            username,
            password,
            None,
            &PanicFetcher,
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("rejected input must not register"))
        .to_string()
    };
    let some = |value: &'static str| Some(value.to_string());

    let blank = "请检查注册参数，不允许空qq号或者空密码";
    assert_eq!(message_of(None, None, 1).await, blank);
    assert_eq!(
        message_of(some("12345"), Some("   ".into()), 2).await,
        blank
    );
    assert_eq!(
        message_of(Some(String::new()), some("pw12345678"), 3).await,
        blank
    );

    let format = "qq号为空或格式不匹配";
    for (i, name) in [
        "__parity_nobody__",
        "012345",
        "1234",
        "123456789012",
        "１２３４５",
    ]
    .into_iter()
    .enumerate()
    {
        let message = message_of(some(name), some("pw12345678"), 10 + i as u8).await;
        assert_eq!(message, format, "{name}");
    }
    // 格式先于口令策略：格式与口令同时不合格时报的是格式错误。
    assert_eq!(message_of(some("1234"), some("short"), 20).await, format);
    // 口令策略在查重与腾讯核验之前：合法 QQ 号 + 弱口令不会走到 PanicFetcher。
    assert_eq!(
        message_of(some("12345"), some("short"), 21).await,
        "password must be at least 8 characters"
    );
}

/// 管理员注册的空参数守卫与 Java 文案（`SysUserController.registerUser`），
/// 同样先于查重（mock 库不预置任何查询结果）。
#[tokio::test]
async fn register_rejects_blank_parameters_with_java_message() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);
    let some = |value: &'static str| Some(value.to_string());
    for (username, password) in [
        (None, None),
        (some("  "), some("pw12345678")),
        (some("newcomer"), Some(String::new())),
    ] {
        let err = user_fns::do_register(&map, auth.clone(), None, None, None, username, password)
            .await
            .unwrap_err();
        assert_eq!(
            business_message(err),
            "请检查注册参数，不允许空用户名或者空密码"
        );
    }
}

/// Java validateData：时间范围先于颗粒度校验，在任何查询之前执行。
#[tokio::test]
async fn score_range_validation_runs_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(1, SystemUserRole::Admin);
    let t = 1_762_992_000_000.0;

    // inventory.score.getData
    let err = score_fns::do_get_score_data(&map, auth.clone(), None, None, None, None)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "无效的时间范围");
    let err = score_fns::do_get_score_data(&map, auth.clone(), Some(t), None, None, None)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "无效的时间范围");
    let err = score_fns::do_get_score_data(&map, auth.clone(), Some(t), Some(t), None, None)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "无效的时间颗粒度");

    let err = score_fns::do_generate_score(&map, auth, None, Some(t), None, Some("DAY"))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "无效的时间范围");
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. HTTP layer — the public invitation endpoint end to end
// ─────────────────────────────────────────────────────────────────────────────

/// 与 http_layer_test 相同的进程级准备：rustls CryptoProvider + JWT secret
/// （router() 组装 CDN 客户端、鉴权中间件都会用到）。
fn setup() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // SAFETY: 本 binary 的所有测试写入同一个值。
    unsafe { std::env::set_var("JWT_SECRET", TEST_JWT_SECRET) };
}

/// 注入真实监听器会提供的 ConnectInfo（/invitation/info 的限流按对端 IP 计数）。
fn with_connect_info(req: Request<Body>) -> Request<Body> {
    let (mut parts, body) = req.into_parts();
    parts.extensions.insert(ConnectInfo(
        "192.0.2.1:40000".parse::<std::net::SocketAddr>().unwrap(),
    ));
    Request::from_parts(parts, body)
}

async fn post_json(uri: &str, body: &str) -> (StatusCode, Value) {
    let app = _router::routes::router(std::sync::Arc::new(mock_map()))
        .await
        .expect("failed to assemble router");
    let resp = app
        .oneshot(with_connect_info(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("build request"),
        ))
        .await
        .expect("call router");
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value = serde_json::from_slice(&bytes).expect("body is JSON");
    (status, value)
}

/// `POST /system/invitation/info` 缺邀请码：Java 是 HTTP 200 +
/// `{error:true, errorStatus:500, message:"邀请码不能为空", data:null}`，
/// 不再是提取器的 422 text/plain。
#[tokio::test]
async fn invitation_info_with_empty_body_answers_business_error() {
    setup();

    let (status, body) = post_json("/system/invitation/info", "{}").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["error"], json!(true));
    assert_eq!(body["errorStatus"], json!(500));
    assert_eq!(body["message"], json!("邀请码不能为空"));
    assert_eq!(body["data"], Value::Null);

    let (status, body) = post_json("/system/invitation/info", r#"{"code": "C-1"}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["message"], json!("用户名不能为空"));
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. DB-backed behaviours (GCS_TEST_DB)
// ─────────────────────────────────────────────────────────────────────────────

async fn add_area(map: &DatabaseConnectionMap, auth: &AuthInfo, body: Value) -> i64 {
    area_fns::do_add(map, auth.clone(), parse(body))
        .await
        .expect("area add")
        .data
        .expect("area id")
}

async fn area_ids(map: &DatabaseConnectionMap, auth: &AuthInfo, body: Value) -> Vec<i64> {
    let listed: CommonResponse<AreaListResponse> =
        area_fns::do_list(map, auth.clone(), parse(body))
            .await
            .expect("area list");
    listed
        .data
        .expect("area list payload")
        .0
        .iter()
        .map(|a| a.id)
        .collect()
}

async fn add_marker(map: &DatabaseConnectionMap, auth: &AuthInfo, body: Value) -> i64 {
    marker_fns::do_add_single(map, auth.clone(), parse(body))
        .await
        .expect("marker add")
        .data
        .expect("marker id")
}

async fn load_markers(
    map: &DatabaseConnectionMap,
    auth: &AuthInfo,
    ids: Vec<i64>,
) -> CommonResponse<Vec<MarkerVO>> {
    marker_fns::do_get_list_by_id(map, auth.clone(), ids)
        .await
        .expect("marker list_byid")
}

/// 与 api_db_test 相同的外键剥离建表语句，但带 `IF NOT EXISTS`：CI 的全新库
/// 由此建表；已有表的库上则是空操作（绝不 drop / truncate 既有表）。
fn create_table_if_not_exists<E>(entity: E) -> String
where
    E: EntityTrait,
{
    let schema = sea_orm::Schema::new(sea_orm::DbBackend::Postgres);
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

/// 同一二进制内的用例默认并行运行，而 [`cleanup`] 按 `cstream_` 前缀清理：先
/// 结束的 DB 用例会把另一个 DB 用例正在使用的数据一并删掉（CI 的 DB
/// integration job 上实际发生过）。本套件的 DB 用例共用这把锁串行执行。
static DB_TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// `GCS_TEST_DB` 未设置时跳过；已设置时连库失败直接 panic（fail-closed），
/// 不再静默跳过。
async fn test_db() -> Option<sea_orm::DatabaseConnection> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!("skipped: set GCS_TEST_DB=1 with a reachable Postgres to run");
        return None;
    }
    let map = _database::connect_db_map()
        .await
        .expect("GCS_TEST_DB is set, but connect_db_map failed");
    Some(map.pg_conn)
}

async fn ensure_tables(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    let schema = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await?;
    for ddl in [
        create_table_if_not_exists(sys_user_model::Entity),
        create_table_if_not_exists(area_model::Entity),
        create_table_if_not_exists(tag_model::Entity),
        create_table_if_not_exists(item_model::Entity),
        create_table_if_not_exists(item_type_model::Entity),
        create_table_if_not_exists(item_type_link_model::Entity),
        create_table_if_not_exists(icon_model::Entity),
        create_table_if_not_exists(icon_type_model::Entity),
        create_table_if_not_exists(itl_model::Entity),
        create_table_if_not_exists(history_model::Entity),
        create_table_if_not_exists(marker_model::Entity),
        create_table_if_not_exists(mil_model::Entity),
        create_table_if_not_exists(linkage_model::Entity),
        create_table_if_not_exists(iap_model::Entity),
    ] {
        db.execute_unprepared(&ddl).await?;
    }
    // 其他 DB 套件（api_db）会重建 marker 表并以显式 id 播种而不推进序列，
    // 紧接其后跑本套件的自增插入会撞 marker_pkey；这里把序列对齐到 max(id) + 1。
    db.execute_unprepared(&format!(
        r#"SELECT setval(
            pg_get_serial_sequence('"{schema}"."marker"', 'id'),
            COALESCE((SELECT MAX(id) FROM "{schema}"."marker"), 0) + 1,
            false
        ) WHERE pg_get_serial_sequence('"{schema}"."marker"', 'id') IS NOT NULL"#
    ))
    .await?;
    Ok(())
}

/// 清掉本套件遗留 / 刚创建的全部 `cstream_` 行（硬删除，含软删行）。
async fn cleanup(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    // 其他 DB 套件会重建 marker 表（自增 id 从头开始）却留下自己的
    // marker_item_link / marker_linkage 行：本套件新建的点位一旦复用了这些
    // id，就会「继承」别人的旧关联（CI 的 DB integration job 在同一个库里顺序
    // 跑全部目标，必然撞上）。指向不存在 / 已删除点位的关联是任何读路径都
    // 触达不到的垃圾数据（产品删除点位时总是连同关联一起处理），一并清掉。
    let live_markers: Vec<i64> = marker_model::Entity::find()
        .select_only()
        .column(marker_model::Column::Id)
        .filter(marker_model::Column::DelFlag.eq(false))
        .into_tuple()
        .all(db)
        .await?;
    let stale_links = mil_model::Entity::delete_many();
    let stale_linkages = linkage_model::Entity::delete_many();
    if live_markers.is_empty() {
        stale_links.exec(db).await?;
        stale_linkages.exec(db).await?;
    } else {
        stale_links
            .filter(mil_model::Column::MarkerId.is_not_in(&live_markers))
            .exec(db)
            .await?;
        stale_linkages
            .filter(
                sea_orm::Condition::any()
                    .add(linkage_model::Column::FromId.is_not_in(&live_markers))
                    .add(linkage_model::Column::ToId.is_not_in(&live_markers)),
            )
            .exec(db)
            .await?;
    }

    // 其他 DB 套件会重建 `item` 表（自增 id 从头开始）却留下自己的
    // `item_area_public` 行：本套件新建物品一旦复用了这些 id，`item_common::do_add`
    // 按「已存在的公用名称」集合会把新物品误判成「同名已存在」而返回 false
    //（CI 的 DB integration job 上实际发生过）。指向不存在 / 已删物品的公用
    // 标记是任何读路径都触达不到的垃圾数据（删除物品时总是连同关联一起处理），
    // 一并清掉。
    let live_items: Vec<i64> = item_model::Entity::find()
        .select_only()
        .column(item_model::Column::Id)
        .filter(item_model::Column::DelFlag.eq(false))
        .into_tuple()
        .all(db)
        .await?;
    let stale_common = iap_model::Entity::delete_many();
    if live_items.is_empty() {
        stale_common.exec(db).await?;
    } else {
        stale_common
            .filter(iap_model::Column::ItemId.is_not_in(&live_items))
            .exec(db)
            .await?;
    }

    let users: Vec<i64> = sys_user_model::Entity::find()
        .filter(sys_user_model::Column::Username.starts_with("cstream_"))
        .all(db)
        .await?
        .into_iter()
        .map(|u| u.id)
        .collect();
    if !users.is_empty() {
        let markers: Vec<i64> = marker_model::Entity::find()
            .filter(marker_model::Column::CreatorId.is_in(&users))
            .all(db)
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect();
        if !markers.is_empty() {
            linkage_model::Entity::delete_many()
                .filter(
                    sea_orm::Condition::any()
                        .add(linkage_model::Column::FromId.is_in(&markers))
                        .add(linkage_model::Column::ToId.is_in(&markers)),
                )
                .exec(db)
                .await?;
            mil_model::Entity::delete_many()
                .filter(mil_model::Column::MarkerId.is_in(&markers))
                .exec(db)
                .await?;
            marker_model::Entity::delete_many()
                .filter(marker_model::Column::Id.is_in(markers))
                .exec(db)
                .await?;
        }
        history_model::Entity::delete_many()
            .filter(history_model::Column::CreatorId.is_in(&users))
            .exec(db)
            .await?;
        let item_ids: Vec<i64> = item_model::Entity::find()
            .filter(item_model::Column::Name.starts_with("cstream_"))
            .all(db)
            .await?
            .into_iter()
            .map(|i| i.id)
            .collect();
        if !item_ids.is_empty() {
            // 公共物品引用先于物品删除（item_area_public.item_id 外键指向 item）。
            iap_model::Entity::delete_many()
                .filter(iap_model::Column::ItemId.is_in(&item_ids))
                .exec(db)
                .await?;
            item_type_link_model::Entity::delete_many()
                .filter(item_type_link_model::Column::ItemId.is_in(&item_ids))
                .exec(db)
                .await?;
            mil_model::Entity::delete_many()
                .filter(mil_model::Column::ItemId.is_in(&item_ids))
                .exec(db)
                .await?;
            item_model::Entity::delete_many()
                .filter(item_model::Column::Id.is_in(item_ids))
                .exec(db)
                .await?;
        }
        area_model::Entity::delete_many()
            .filter(area_model::Column::Code.starts_with("CSTREAM_"))
            .exec(db)
            .await?;
    }
    // 图标引用守卫及写路径用例的行。删除顺序按外键依赖：分类关联引用图标/类型，
    // 物品分类与图标又通过 creator_id / updater_id 引用测试用户——在带外键的库
    // （迁移 / init_db 建出的）上，用户必须最后删。
    let scratch_icons: Vec<i64> = icon_model::Entity::find()
        .select_only()
        .column(icon_model::Column::Id)
        .filter(icon_model::Column::Tag.contains("cstream_"))
        .into_tuple()
        .all(db)
        .await?;
    if !scratch_icons.is_empty() {
        itl_model::Entity::delete_many()
            .filter(itl_model::Column::IconId.is_in(&scratch_icons))
            .exec(db)
            .await?;
    }
    let scratch_icon_types: Vec<i64> = icon_type_model::Entity::find()
        .select_only()
        .column(icon_type_model::Column::Id)
        .filter(icon_type_model::Column::Name.starts_with("cstream_"))
        .into_tuple()
        .all(db)
        .await?;
    if !scratch_icon_types.is_empty() {
        itl_model::Entity::delete_many()
            .filter(itl_model::Column::TypeId.is_in(&scratch_icon_types))
            .exec(db)
            .await?;
    }
    let scratch_item_types: Vec<i64> = item_type_model::Entity::find()
        .select_only()
        .column(item_type_model::Column::Id)
        .filter(item_type_model::Column::Name.starts_with("cstream_"))
        .into_tuple()
        .all(db)
        .await?;
    if !scratch_item_types.is_empty() {
        item_type_link_model::Entity::delete_many()
            .filter(item_type_link_model::Column::TypeId.is_in(&scratch_item_types))
            .exec(db)
            .await?;
    }
    item_type_model::Entity::delete_many()
        .filter(item_type_model::Column::Name.starts_with("cstream_"))
        .exec(db)
        .await?;
    icon_type_model::Entity::delete_many()
        .filter(icon_type_model::Column::Name.starts_with("cstream_"))
        .exec(db)
        .await?;
    icon_model::Entity::delete_many()
        .filter(icon_model::Column::Tag.contains("cstream_"))
        .exec(db)
        .await?;
    if !users.is_empty() {
        sys_user_model::Entity::delete_many()
            .filter(sys_user_model::Column::Id.is_in(users))
            .exec(db)
            .await?;
    }
    Ok(())
}

/// 仅保留本套件创建的地区 id（共享库上还有其他数据），保持原顺序。
fn only<'a>(ids: &'a [i64], mine: &'a [i64]) -> Vec<&'a i64> {
    ids.iter().filter(|id| mine.contains(id)).collect()
}

/// SQL 层行为对齐 Java：listArea 的遍历 / 排序 / 可见性、users 字典、
/// 修改时「缺省字段保持原值」，以及点位 / 关联的最小请求体写入链路。
#[tokio::test]
async fn area_marker_link_write_paths_against_db() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    cleanup(&db).await.expect("cleanup leftovers");

    let now = chrono::Utc::now().naive_utc();
    let run = format!("cstream_{}", now.and_utc().timestamp_millis() % 100_000_000);
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(run.clone()),
        password: Set(
            _utils::bcrypt::generate_storage_password("cstream-test-password")
                .expect("hash test password"),
        ),
        nickname: Set(Some("cstream".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed cstream user")
    .last_insert_id;

    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let admin = stub_auth(user_id, SystemUserRole::Admin);

    // ── 地区树：root(-1) → child → grand；root 下另有 Beta 地区；
    //    orphan 挂在不存在的父级上（Java 的遍历永远到不了它）────────────
    let root = add_area(
        &map,
        &admin,
        json!({
            "name": format!("{run}_root"), "code": "CSTREAM_ROOT", "parentId": -1,
            "sortIndex": 1, "specialFlag": 3,
        }),
    )
    .await;
    let child = add_area(
        &map,
        &admin,
        json!({
            "name": format!("{run}_child"), "code": "CSTREAM_CHILD", "parentId": root,
            "sortIndex": 5,
        }),
    )
    .await;
    let grand = add_area(
        &map,
        &admin,
        json!({
            "name": format!("{run}_grand"), "code": "CSTREAM_GRAND", "parentId": child,
            "sortIndex": 5,
        }),
    )
    .await;
    // 孤儿地区：写路径现在会拒绝「父级不存在」（round-10 N-02），因此这里直接
    // 写库造一行悬空 parent 的存量数据，验证读路径（遍历）仍然不可达——
    // 同时在下面断言 `do_add` 会以业务错误拒绝同样的入参。
    let orphan = area_model::Entity::insert(area_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(user_id)),
        updater_id: Set(Some(user_id)),
        del_flag: Set(false),
        name: Set(format!("{run}_orphan")),
        code: Set(Some("CSTREAM_ORPHAN".into())),
        content: Set(Some(String::new())),
        icon_id: Set(0),
        parent_id: Set(987_654_321),
        is_final: Set(true),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(9),
        special_flag: Set(0),
    })
    .exec(&db)
    .await
    .expect("seed ghost-parent area directly")
    .last_insert_id;
    // 写路径拒绝悬空父级：同样的入参经 do_add 必须报业务错误。
    let rejected = area_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "name": format!("{run}_ghost"), "code": "CSTREAM_GHOST",
            "parentId": 987_654_321, "sortIndex": 9,
        })),
    )
    .await;
    let err = rejected.expect_err("ghost parent must be rejected");
    assert!(
        err.to_string().contains("父级地区不存在"),
        "unexpected error: {err}"
    );
    let beta = add_area(
        &map,
        &admin,
        json!({
            "name": format!("{run}_beta"), "code": "CSTREAM_BETA", "parentId": root,
            "sortIndex": 1, "hiddenFlag": 2,
        }),
    )
    .await;
    let mine = [root, child, grand, orphan, beta];

    // 遍历（前端固定形态）：从 -1 可达的全部地区，sortIndex 降序且稳定
    let traversed = area_fns::do_list(
        &map,
        admin.clone(),
        parse(json!({"parentId": -1, "isTraverse": true})),
    )
    .await
    .expect("area list");
    let ids: Vec<i64> = traversed
        .data
        .as_ref()
        .expect("area list payload")
        .0
        .iter()
        .map(|a| a.id)
        .collect();
    assert_eq!(
        only(&ids, &mine),
        vec![&child, &grand, &root, &beta],
        "traverse: reachable areas only, sortIndex desc (stable)"
    );
    assert!(
        !ids.contains(&orphan),
        "ghost-parent areas are unreachable, like Java"
    );

    // users 字典（Java UserAppenderService）：创建人 = 更新人 = 当前用户
    let user_key = user_id.to_string();
    assert_eq!(
        traversed.users[user_key.as_str()]["username"],
        json!(run),
        "area list carries the users map"
    );

    // 可见性（hiddenFlagList）：MAP_MANAGER 等级看不到 Beta(2) 地区
    let manager = stub_auth(user_id, SystemUserRole::MapManager);
    let ids = area_ids(&map, &manager, json!({"parentId": -1, "isTraverse": true})).await;
    assert_eq!(only(&ids, &mine), vec![&child, &grand, &root]);

    // 非遍历：仅直接子级（parent_id 精确相等，含 -1 的根地区）
    let ids = area_ids(&map, &admin, json!({"parentId": -1, "isTraverse": false})).await;
    assert_eq!(
        only(&ids, &mine),
        vec![&root],
        "direct children of the root"
    );
    let ids = area_ids(&map, &admin, json!({"parentId": root, "isTraverse": false})).await;
    assert_eq!(only(&ids, &mine), vec![&child, &beta]);

    // isTraverse 缺省：Java 为 NPE 500，本实现保留旧行为（返回全部可见地区）
    let ids = area_ids(&map, &admin, json!({})).await;
    assert_eq!(only(&ids, &mine).len(), 5);

    // 单个地区：users 字典 + Java 文案「地区不存在」
    let got = area_fns::do_get(&map, admin.clone(), root)
        .await
        .expect("area get");
    assert_eq!(
        got.data.as_ref().expect("area").special_flag,
        3,
        "specialFlag set on add is stored"
    );
    assert_eq!(got.users[user_key.as_str()]["username"], json!(run));
    let err = area_fns::do_get(&map, admin.clone(), 987_654_321)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "地区不存在");

    // ── 修改：请求体不带 version / hiddenFlag / sortIndex / specialFlag ──
    // bi.area.parent-change / invariant.area.isFinal-override 这类最小请求体
    // 必须被接受；缺省字段保持原值（Java BeanUtils.copyNotNull）。
    let update: AreaUpdateRequest = parse(json!({
        "id": root, "parentId": -1, "name": format!("{run}_root_v2"), "code": "CSTREAM_ROOT",
    }));
    assert_eq!(
        area_fns::do_update(&map, admin.clone(), update)
            .await
            .expect("area update")
            .data,
        Some(true)
    );
    let got = area_fns::do_get(&map, admin.clone(), root)
        .await
        .expect("area get after update")
        .data
        .expect("area");
    assert_eq!(got.name, format!("{run}_root_v2"));
    assert_eq!(
        got.special_flag, 3,
        "missing specialFlag keeps the stored value"
    );
    assert_eq!(
        got.sort_index, 1,
        "missing sortIndex keeps the stored value"
    );
    assert_eq!(got.hidden_flag, HiddenFlag::Visible);
    assert!(!got.is_final, "root still has children");

    // 乐观锁（Java AreaService.updateArea:199-201 + @Version）：携带过期 version →
    // 返回 data:false 且不写库；携带匹配 version → 成功并递增 version。
    let cur_ver = got.version;
    let stale_resp = area_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({
            "id": root, "version": cur_ver + 99, "parentId": -1,
            "name": format!("{run}_root_stale"), "code": "CSTREAM_ROOT",
        })),
    )
    .await
    .expect("stale area update returns R{data:false}");
    assert_eq!(
        stale_resp.data,
        Some(false),
        "stale version must return false"
    );
    let after_stale = area_fns::do_get(&map, admin.clone(), root)
        .await
        .expect("area get after stale update")
        .data
        .expect("area");
    assert_eq!(
        after_stale.name,
        format!("{run}_root_v2"),
        "stale version must not overwrite name"
    );
    assert_eq!(
        after_stale.version, cur_ver,
        "stale version must not bump version"
    );
    let ok_ver_resp = area_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({
            "id": root, "version": cur_ver, "parentId": -1,
            "name": format!("{run}_root_v3"), "code": "CSTREAM_ROOT",
        })),
    )
    .await
    .expect("matching version area update");
    assert_eq!(ok_ver_resp.data, Some(true));
    let after_ok = area_fns::do_get(&map, admin.clone(), root)
        .await
        .expect("area get after matching version update")
        .data
        .expect("area");
    assert_eq!(after_ok.name, format!("{run}_root_v3"));
    assert_eq!(after_ok.version, cur_ver + 1);

    // 父级变更：grand 从 child 挪到 root，旧父级按剩余子级重算末端标志
    let moved: AreaUpdateRequest = parse(json!({
        "id": grand, "parentId": root, "name": format!("{run}_grand"), "code": "CSTREAM_GRAND",
    }));
    area_fns::do_update(&map, admin.clone(), moved)
        .await
        .expect("move area to another parent");
    let child_vo = area_fns::do_get(&map, admin.clone(), child)
        .await
        .unwrap()
        .data
        .unwrap();
    assert!(child_vo.is_final, "old parent becomes a leaf again");
    let grand_vo = area_fns::do_get(&map, admin.clone(), grand)
        .await
        .unwrap()
        .data
        .unwrap();
    assert_eq!(grand_vo.parent_id, root);
    let root_vo = area_fns::do_get(&map, admin.clone(), root)
        .await
        .unwrap()
        .data
        .unwrap();
    assert!(!root_vo.is_final, "new parent is no longer a leaf");

    let err = area_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({"id": root, "parentId": root, "name": "x", "code": "y"})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "指定的父节点无效");
    let err = area_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({"id": 987_654_321, "parentId": -1, "name": "x", "code": "y"})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "地区不存在");

    // ── 点位：最小请求体新增（缺 hiddenFlag / markerTitle / position /
    //    markerCreatorId），markerCreatorId 恒为当前用户（Java createMarker）──
    let item_id = item_model::Entity::insert(item_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(Some(user_id)),
        updater_id: Set(Some(user_id)),
        del_flag: Set(false),
        name: Set(format!("{run}_item")),
        area_id: Set(child),
        default_refresh_time: Set(0),
        default_content: Set(None),
        default_count: Set(1),
        icon_id: Set(0),
        icon_style_type: Set(IconStyleType::Default),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(0),
        special_flag: Set(Some(0)),
    })
    .exec(&db)
    .await
    .expect("seed cstream item")
    .last_insert_id;

    // ── Java createArea：公共物品（item_area_public）复制进每个新建地区 ──
    iap_model::Entity::insert(iap_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(Some(user_id)),
        updater_id: Set(None),
        del_flag: Set(false),
        item_id: Set(item_id),
    })
    .exec(&db)
    .await
    .expect("mark cstream item public");
    let with_commons = add_area(
        &map,
        &admin,
        json!({
            "name": format!("{run}_common"), "code": "CSTREAM_COMMON", "parentId": -1,
        }),
    )
    .await;
    let copies = item_model::Entity::find_safety()
        .filter(item_model::Column::AreaId.eq(with_commons))
        .all(&db)
        .await
        .expect("items in the new area");
    assert_eq!(
        copies.len(),
        1,
        "the public item is copied into the new area"
    );
    assert_eq!(copies[0].name, format!("{run}_item"));
    assert_ne!(copies[0].id, item_id, "the copy is a new row");
    // 撤销公共标记：后面的地区不应再带出复制品。
    iap_model::Entity::delete_many()
        .filter(iap_model::Column::ItemId.eq(item_id))
        .exec(&db)
        .await
        .expect("unmark public");
    item_model::Entity::delete_many()
        .filter(item_model::Column::Id.eq(copies[0].id))
        .exec(&db)
        .await
        .expect("drop the copy");
    area_model::Entity::delete_many()
        .filter(area_model::Column::Id.eq(with_commons))
        .exec(&db)
        .await
        .expect("drop the area");

    let punctuate = stub_auth(user_id, SystemUserRole::MapPunctuate);
    let m1 = add_marker(
        &map,
        &punctuate,
        json!({"position": "1,2", "itemList": [{"itemId": item_id, "count": 1}]}),
    )
    .await;
    let m2 = add_marker(
        &map,
        &punctuate,
        json!({
            "markerTitle": format!("{run}_m2"), "position": "1,2", "hiddenFlag": null,
            "itemList": null, "markerCreatorId": 123_456,
        }),
    )
    .await;
    assert!(m1 > 0 && m2 > 0 && m1 != m2);

    // 空列表 / 负数 ID：Java 200 + data: []（不再 422）
    assert!(
        load_markers(&map, &admin, vec![])
            .await
            .data
            .expect("empty list")
            .is_empty()
    );
    assert!(
        load_markers(&map, &admin, vec![-1])
            .await
            .data
            .expect("empty list")
            .is_empty()
    );

    // Java `listMarkerById` inner-joins `valid_id_list`：没有任何存活且可见的
    // 物品关联的点位不会被返回。m2 以 `itemList: null` 创建（不触发 Java 的
    // NPE 500，属有意不复刻），此刻因此查不到——只回来 m1；m2 关联物品后再断言。
    let loaded = load_markers(&map, &admin, vec![m1, m2]).await;
    let vos = loaded.data.expect("markers");
    assert_eq!(vos.len(), 1, "m2 has no item link yet");
    let vo1 = &vos[0];
    assert_eq!(vo1.id, m1);
    assert_eq!(loaded.users[user_key.as_str()]["username"], json!(run));
    assert_eq!(
        vo1.marker_creator_id, user_id,
        "markerCreatorId is the caller (Java fix)"
    );
    // 修复后新增必须携带合法坐标（m1 请求体带 "1,2"）；旧实现的「缺省
    // 落 0,0 垃圾点位」行为已不存在
    assert_eq!(
        (vo1.hidden_flag, vo1.position.as_str()),
        (HiddenFlag::Visible, "1,2")
    );
    assert_eq!(vo1.item_list.len(), 1);
    let v1_version = vo1.version;

    // 按地区 / 物品检索点位 ID（searchMarkerId）：经 marker_item_link 映射，
    // m2 此刻没有关联任何物品（itemList: null），所以只命中 m1
    let by_area = marker_fns::do_get_id(&map, admin.clone(), parse(json!({"areaIdList": [child]})))
        .await
        .expect("marker ids by area")
        .data
        .expect("ids");
    assert_eq!(by_area, sorted(vec![m1]));
    let by_item =
        marker_fns::do_get_id(&map, admin.clone(), parse(json!({"itemIdList": [item_id]})))
            .await
            .expect("marker ids by item")
            .data
            .expect("ids");
    assert_eq!(by_item, by_area);

    // ── 修改：不带 version / hiddenFlag / position（保持原值）──────────
    let update: MarkerUpdateData = parse(json!({
        "id": m2, "markerTitle": format!("{run}_m2_v2"),
        "itemList": [{"itemId": item_id, "count": 2}],
    }));
    assert_eq!(
        marker_fns::do_update_single(&map, punctuate.clone(), update)
            .await
            .expect("marker update")
            .data,
        Some(true)
    );
    let vo2 = load_markers(&map, &admin, vec![m2])
        .await
        .data
        .expect("markers")
        .remove(0);
    let expected_title = format!("{run}_m2_v2");
    assert_eq!(vo2.marker_title.as_deref(), Some(expected_title.as_str()));
    assert_eq!(
        vo2.hidden_flag,
        HiddenFlag::Visible,
        "missing hiddenFlag keeps the stored value"
    );
    assert_eq!(
        vo2.position, "1,2",
        "missing position keeps the stored value"
    );
    assert_eq!(
        vo2.marker_creator_id, user_id,
        "request markerCreatorId is ignored on create"
    );
    assert!(vo2.version > v1_version);
    assert_eq!(vo2.item_list[0].count, 2);
    // m2 关联上物品后，按地区检索同时命中两个点位
    let by_area = marker_fns::do_get_id(&map, admin.clone(), parse(json!({"areaIdList": [child]})))
        .await
        .expect("marker ids by area after update")
        .data
        .expect("ids");
    assert_eq!(by_area, sorted(vec![m1, m2]));

    // 不带 itemList（或 itemList: null）的局部更新不得动现有关联——否则一份
    // 只想改说明的请求会悄悄抹掉点位的全部物品（Java saveMarkers 对 null 不删除）
    for body in [
        json!({"id": m2, "content": "cstream touched"}),
        json!({"id": m2, "content": "cstream touched", "itemList": null}),
    ] {
        assert_eq!(
            marker_fns::do_update_single(&map, punctuate.clone(), parse(body.clone()))
                .await
                .expect("touch marker without itemList")
                .data,
            Some(true)
        );
        let vo2 = load_markers(&map, &admin, vec![m2])
            .await
            .data
            .expect("markers")
            .remove(0);
        assert_eq!(vo2.item_list.len(), 1, "links kept for {body}");
        assert_eq!(vo2.item_list[0].count, 2, "links kept for {body}");
        assert_eq!(vo2.content.as_deref(), Some("cstream touched"));
    }

    // 乐观锁冲突（bi.marker.stale-version / invariant.marker.version-conflict）
    let stale: MarkerUpdateData =
        parse(json!({"id": m2, "version": 1, "markerTitle": "x", "itemList": []}));
    let err = marker_fns::do_update_single(&map, punctuate.clone(), stale)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "该点位已更新，请重新提交");

    // ── 关联：bi.link.create / bi.link.read-back / bi.link.delete-group ──
    let links: Vec<MarkerLinkage> =
        parse(json!([{"fromId": m1, "toId": m2, "linkAction": "TRIGGER", "path": []}]));
    let group = marker_link_fns::do_link(&map, punctuate.clone(), links)
        .await
        .expect("link markers")
        .data
        .expect("group id");
    assert_eq!(group.len(), 32, "Java returns a 32-char fast uuid");

    let groups =
        marker_link_fns::do_get_list(&map, admin.clone(), parse(json!({"groupIds": [group]})))
            .await
            .expect("linkage list")
            .data
            .expect("groups");
    let edges = groups[group.as_str()]
        .as_array()
        .expect("edges of the new group");
    assert_eq!(edges.len(), 1);
    let endpoints: Vec<i64> = [
        edges[0]["fromId"].as_i64().expect("endpoint id"),
        edges[0]["toId"].as_i64().expect("endpoint id"),
    ]
    .to_vec();
    assert_eq!(sorted(endpoints), sorted(vec![m1, m2]));

    let err = marker_link_fns::do_link(&map, punctuate.clone(), parse(json!([{}])))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "无效的关联节点ID");
    let err = marker_link_fns::do_link(
        &map,
        punctuate.clone(),
        parse(json!([{"fromId": m1, "toId": m1}])),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "不能将点位关联到自身");

    let deleted =
        marker_link_fns::do_delete(&map, punctuate.clone(), parse(json!({"groupIds": [group]})))
            .await
            .expect("delete linkage group")
            .data
            .expect("delete result");
    let deleted_markers: Vec<i64> = deleted["markers"]
        .as_array()
        .expect("markers")
        .iter()
        .map(|v| v.as_i64().expect("marker id"))
        .collect();
    assert_eq!(deleted["groups"], json!([group]));
    assert!(deleted_markers.contains(&m1) && deleted_markers.contains(&m2));

    // ── 删除点位：Java 对存在 / 不存在的 id 都返回 true ──
    assert_eq!(
        marker_fns::do_delete(&map, punctuate.clone(), m1)
            .await
            .expect("delete marker")
            .data,
        Some(true)
    );
    assert_eq!(
        marker_fns::do_delete(&map, punctuate, m1)
            .await
            .expect("delete missing marker")
            .data,
        Some(true)
    );

    // ── 删除地区：Java「地区不存在」文案 ──
    let err = area_fns::do_delete(&map, admin, 987_654_321)
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "地区不存在");

    // ── 收尾：本套件的行必须全部清掉（共享库上不留 cstream_ 残留）──────
    cleanup(&db).await.expect("cleanup cstream rows");
    let leftover_users = sys_user_model::Entity::find()
        .filter(sys_user_model::Column::Username.starts_with("cstream_"))
        .count(&db)
        .await
        .expect("count leftover users");
    assert_eq!(leftover_users, 0, "no cstream users left behind");
    let leftover_areas = area_model::Entity::find()
        .filter(area_model::Column::Code.starts_with("CSTREAM_"))
        .count(&db)
        .await
        .expect("count leftover areas");
    assert_eq!(leftover_areas, 0, "no cstream areas left behind");
    let leftover_items = item_model::Entity::find()
        .filter(item_model::Column::Name.starts_with("cstream_"))
        .count(&db)
        .await
        .expect("count leftover items");
    assert_eq!(leftover_items, 0, "no cstream items left behind");
}

#[tokio::test]
async fn marker_list_by_id_filters_deleted_and_hidden_item_area() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    // 先清遗留：本用例断言的是「点位只凭自己的关联可见」，别的套件重建 marker 表后
    // 留下的旧关联会被新建点位的 id 继承（见 cleanup 的注释）。不能指望别的 DB
    // 用例碰巧先跑并替本用例清掉——CI 上两者顺序不固定。
    cleanup(&db).await.expect("cleanup leftovers");

    let run = format!(
        "cstream_lbid_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let now = chrono::Utc::now().naive_utc();
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(run.clone()),
        password: Set("{noop}test".into()),
        nickname: Set(Some("list_byid_test".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed user")
    .last_insert_id;
    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let admin = stub_auth(user_id, SystemUserRole::Admin);
    let visitor = stub_auth(user_id, SystemUserRole::Visitor);

    let area_vis = add_area(
        &map,
        &admin,
        json!({"parentId": -1, "name": format!("{run}_a_vis"), "code": format!("CSTREAM_AV_{run}"), "hiddenFlag": 0}),
    )
    .await;
    let area_beta = add_area(
        &map,
        &admin,
        json!({"parentId": -1, "name": format!("{run}_a_beta"), "code": format!("CSTREAM_AB_{run}"), "hiddenFlag": 2}),
    )
    .await;

    let seed_item = |area_id: i64, name: String| {
        let db = db.clone();
        async move {
            item_model::Entity::insert(item_model::ActiveModel {
                version: Set(1),
                id: NotSet,
                create_time: Set(now),
                update_time: Set(Some(now)),
                creator_id: Set(Some(user_id)),
                updater_id: Set(Some(user_id)),
                del_flag: Set(false),
                name: Set(name),
                area_id: Set(area_id),
                default_refresh_time: Set(0),
                default_content: Set(None),
                default_count: Set(1),
                icon_id: Set(0),
                icon_style_type: Set(_utils::types::IconStyleType::Default),
                hidden_flag: Set(HiddenFlag::Visible),
                sort_index: Set(0),
                special_flag: Set(Some(0)),
            })
            .exec(&db)
            .await
            .expect("seed item")
            .last_insert_id
        }
    };
    let item_live = seed_item(area_vis, format!("{run}_i_live")).await;
    let item_del = seed_item(area_vis, format!("{run}_i_del")).await;
    let item_beta_area = seed_item(area_beta, format!("{run}_i_ba")).await;

    let m_live = add_marker(
        &map,
        &admin,
        json!({"position": "1,2", "itemList": [{"itemId": item_live, "count": 1}]}),
    )
    .await;
    let m_del_item = add_marker(
        &map,
        &admin,
        json!({"position": "1,2", "itemList": [{"itemId": item_del, "count": 1}]}),
    )
    .await;
    let m_hidden_area = add_marker(
        &map,
        &admin,
        json!({"position": "1,2", "itemList": [{"itemId": item_beta_area, "count": 1}]}),
    )
    .await;

    // 软删 item_del（对应 Java 场景 bi.cross.delete-item-clears-marker）
    item_model::Entity::update_many()
        .col_expr(
            item_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(item_model::Column::Id.eq(item_del))
        .exec(&db)
        .await
        .expect("soft-delete item");

    // Visitor 仅能看到 hiddenFlag = Visible(0) 的 item/area
    let got_visitor = load_markers(&map, &visitor, vec![m_live, m_del_item, m_hidden_area])
        .await
        .data
        .expect("markers for visitor");
    let got_visitor_ids: Vec<i64> = got_visitor.iter().map(|m| m.id).collect();
    assert_eq!(got_visitor_ids, vec![m_live]);

    // Admin 可见 Beta(2) 地区，但依然看不到已软删物品关联的点位
    let got_admin = load_markers(&map, &admin, vec![m_live, m_del_item, m_hidden_area])
        .await
        .data
        .expect("markers for admin");
    let got_admin_ids = sorted(got_admin.iter().map(|m| m.id).collect());
    assert_eq!(got_admin_ids, sorted(vec![m_live, m_hidden_area]));

    cleanup(&db).await.expect("cleanup cstream rows");
}

/// 图标引用守卫（真库）：未删除的物品 / 物品分类 / 地区引用会拦下删除，已软删的
/// 引用行不算；引用全部消失后才能删，删掉后再删返回 `data:false`。
#[tokio::test]
async fn icon_delete_guard_against_db() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    cleanup(&db).await.expect("cleanup leftovers");

    let run = format!(
        "cstream_icg_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let now = chrono::Utc::now().naive_utc();
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(run.clone()),
        password: Set("{noop}test".into()),
        nickname: Set(Some("icon_guard_test".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed user")
    .last_insert_id;
    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let admin = stub_auth(user_id, SystemUserRole::Admin);

    let icon_id = icon_model::Entity::insert(icon_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(user_id)),
        updater_id: Set(Some(user_id)),
        del_flag: Set(false),
        tag: Set(run.clone()),
        description: Set(String::new()),
        url: Set(format!("https://example.com/{run}.png")),
        url_variants: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed icon")
    .last_insert_id;
    let seed_item = |area_id: i64, icon_id: i64, name: String| {
        let db = db.clone();
        async move {
            item_model::Entity::insert(item_model::ActiveModel {
                version: Set(1),
                id: NotSet,
                create_time: Set(now),
                update_time: Set(Some(now)),
                creator_id: Set(Some(user_id)),
                updater_id: Set(Some(user_id)),
                del_flag: Set(false),
                name: Set(name),
                area_id: Set(area_id),
                default_refresh_time: Set(0),
                default_content: Set(None),
                default_count: Set(1),
                icon_id: Set(icon_id),
                icon_style_type: Set(_utils::types::IconStyleType::Default),
                hidden_flag: Set(HiddenFlag::Visible),
                sort_index: Set(0),
                special_flag: Set(Some(0)),
            })
            .exec(&db)
            .await
            .expect("seed item")
            .last_insert_id
        }
    };
    let soft_delete = |entity: &'static str, id: i64| {
        let db = db.clone();
        async move {
            let flag = sea_orm::sea_query::Expr::value(true);
            let stmt = match entity {
                "item" => item_model::Entity::update_many()
                    .col_expr(item_model::Column::DelFlag, flag)
                    .filter(item_model::Column::Id.eq(id))
                    .exec(&db)
                    .await
                    .map(|_| ()),
                "item_type" => item_type_model::Entity::update_many()
                    .col_expr(item_type_model::Column::DelFlag, flag)
                    .filter(item_type_model::Column::Id.eq(id))
                    .exec(&db)
                    .await
                    .map(|_| ()),
                "area" => area_model::Entity::update_many()
                    .col_expr(area_model::Column::DelFlag, flag)
                    .filter(area_model::Column::Id.eq(id))
                    .exec(&db)
                    .await
                    .map(|_| ()),
                other => panic!("unknown entity {other}"),
            };
            stmt.expect("soft-delete row");
        }
    };
    let icon_live = |icon_id: i64| {
        let db = db.clone();
        async move {
            icon_model::Entity::find()
                .filter(icon_model::Column::Id.eq(icon_id))
                .filter(icon_model::Column::DelFlag.eq(false))
                .count(&db)
                .await
                .expect("count live icon")
        }
    };

    // 1) 被未删除的物品引用 → 拒绝，图标仍在（物品挂在一个不带图标的临时地区下：
    // item.area_id 在带外键的库上必须指向真实地区）
    let item_area = add_area(
        &map,
        &admin,
        json!({
            "parentId": -1,
            "name": format!("{run}_ia"),
            "code": format!("CSTREAM_IB_{run}"),
            "hiddenFlag": 0,
            "iconId": 0,
        }),
    )
    .await;
    let item_id = seed_item(item_area, icon_id, format!("{run}_i")).await;
    let err = icon_fns::do_delete(&map, admin.clone(), icon_id)
        .await
        .expect_err("referenced by a live item");
    assert_eq!(business_message(err), "该图标已被引用，无法删除（物品 1）");
    assert_eq!(icon_live(icon_id).await, 1);

    // 2) 物品软删后不再算引用；物品分类与地区引用它 → 拒绝，文案只列这两类
    soft_delete("item", item_id).await;
    let type_id = item_type_model::Entity::insert(item_type_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(user_id)),
        updater_id: Set(Some(user_id)),
        del_flag: Set(false),
        icon_id: Set(icon_id),
        name: Set(format!("{run}_t")),
        content: Set(None),
        parent_id: Set(-1),
        is_final: Set(true),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(0),
    })
    .exec(&db)
    .await
    .expect("seed item type")
    .last_insert_id;
    let area_id = add_area(
        &map,
        &admin,
        json!({
            "parentId": -1,
            "name": format!("{run}_a"),
            "code": format!("CSTREAM_IA_{run}"),
            "hiddenFlag": 0,
            "iconId": icon_id,
        }),
    )
    .await;
    let err = icon_fns::do_delete(&map, admin.clone(), icon_id)
        .await
        .expect_err("referenced by a live item type and area");
    assert_eq!(
        business_message(err),
        "该图标已被引用，无法删除（物品分类 1、地区 1）"
    );
    assert_eq!(icon_live(icon_id).await, 1);

    // 3) 引用全部软删 → 删除成功；再删返回 data:false
    soft_delete("item_type", type_id).await;
    soft_delete("area", area_id).await;
    let deleted = icon_fns::do_delete(&map, admin.clone(), icon_id)
        .await
        .expect("unreferenced icon is deleted");
    assert_eq!(deleted.data, Some(true));
    assert_eq!(icon_live(icon_id).await, 0);
    let again = icon_fns::do_delete(&map, admin, icon_id)
        .await
        .expect("second delete");
    assert_eq!(again.data, Some(false));

    cleanup(&db).await.expect("cleanup cstream rows");
    let leftover_icons = icon_model::Entity::find()
        .filter(icon_model::Column::Tag.starts_with("cstream_"))
        .count(&db)
        .await
        .expect("count leftover icons");
    assert_eq!(leftover_icons, 0, "no cstream icons left behind");
    let leftover_types = item_type_model::Entity::find()
        .filter(item_type_model::Column::Name.starts_with("cstream_"))
        .count(&db)
        .await
        .expect("count leftover item types");
    assert_eq!(leftover_types, 0, "no cstream item types left behind");
}

/// Java `ItemService.createItem` / `IconService.createIcon` / `MarkerService.createMarker`
/// 都是 `@Transactional`：后续步骤失败（类型 ID 不存在、itemId 不存在）时必须把
/// 已经写入的主行一并回滚，不能留下孤儿物品 / 图标 / 点位。
#[tokio::test]
async fn create_paths_roll_back_when_a_later_step_fails() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    cleanup(&db).await.expect("cleanup leftovers");

    let run = format!(
        "cstream_rb_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let now = chrono::Utc::now().naive_utc();
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(run.clone()),
        password: Set("{noop}test".into()),
        nickname: Set(Some("rollback_test".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed user")
    .last_insert_id;
    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let admin = stub_auth(user_id, SystemUserRole::Admin);
    let area_id = add_area(
        &map,
        &admin,
        json!({
            "parentId": -1,
            "name": format!("{run}_a"),
            "code": format!("CSTREAM_RB_{run}"),
            "hiddenFlag": 0,
            "iconId": 0,
        }),
    )
    .await;

    // 1) 物品：类型 ID 不存在 → 「类型ID错误」，且不留物品行。
    let err = item_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "areaId": area_id,
            "name": format!("{run}_i"),
            "typeIdList": [9_000_000_001i64],
        })),
    )
    .await
    .expect_err("unknown type id must fail the item create");
    assert_eq!(business_message(err), "类型ID错误");
    let orphan_items = item_model::Entity::find()
        .filter(item_model::Column::Name.eq(format!("{run}_i")))
        .count(&db)
        .await
        .expect("count item rows");
    assert_eq!(orphan_items, 0, "the item row must be rolled back");

    // 2) 图标：类型 ID 不存在 → 不留图标行。
    let err = icon_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "tag": format!("{run}_icon"),
            "url": "https://example.com/x.png",
            "typeIdList": [9_000_000_001i64],
        })),
    )
    .await
    .expect_err("unknown type id must fail the icon create");
    assert_eq!(business_message(err), "类型ID错误");
    let orphan_icons = icon_model::Entity::find()
        .filter(icon_model::Column::Tag.eq(format!("{run}_icon")))
        .count(&db)
        .await
        .expect("count icon rows");
    assert_eq!(orphan_icons, 0, "the icon row must be rolled back");

    // 3) 图标更新：类型 ID 不存在 → 图标行（含新 tag）必须回滚。这条路径不依赖
    //    数据库外键，在剥离了外键的 CI 建表上同样生效。
    let icon_id = icon_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({"tag": format!("{run}_icon_upd"), "url": "https://example.com/y.png"})),
    )
    .await
    .expect("create icon for the update case")
    .data
    .expect("icon id");
    let err = icon_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({
            "id": icon_id,
            "version": 1,
            "tag": format!("{run}_icon_renamed"),
            "url": "https://example.com/z.png",
            "typeIdList": [9_000_000_001i64],
        })),
    )
    .await
    .expect_err("unknown type id must fail the icon update");
    assert_eq!(business_message(err), "类型ID错误");
    let after = icon_model::Entity::find()
        .filter(icon_model::Column::Id.eq(icon_id))
        .one(&db)
        .await
        .expect("load icon")
        .expect("icon still exists");
    assert_eq!(
        after.tag,
        format!("{run}_icon_upd"),
        "the icon update must be rolled back"
    );

    cleanup(&db).await.expect("cleanup cstream rows");
}

/// 图标新增 / 修改（Java `IconService.createIcon:193-227` / `updateIcon:128-183`）：
/// 缺省 tag 报错、不 trim、urlVariants 缺省落 `{}`、新增查重含软删行、更新查重不含软删行
/// 且带空格文案、部分更新保持 url/description/typeIdList、客户端 version 乐观锁。
#[tokio::test]
async fn icon_write_paths_against_db() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    cleanup(&db).await.expect("cleanup leftovers");

    let run = format!(
        "cstream_icw_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let now = chrono::Utc::now().naive_utc();
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(run.clone()),
        password: Set("{noop}test".into()),
        nickname: Set(Some("icon_write_test".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed user")
    .last_insert_id;
    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let admin = stub_auth(user_id, SystemUserRole::Admin);

    // 1) add: 缺省 / null / 空白 tag → 「图标标签不能为空」
    for body in [json!({}), json!({"tag": null}), json!({"tag": "   "})] {
        let req: IconAddRequest = parse(body.clone());
        let err = icon_fns::do_add(&map, admin.clone(), req)
            .await
            .expect_err("blank tag must fail on add");
        assert_eq!(business_message(err), "图标标签不能为空", "{body}");
    }

    // 2) add: 不 trim，且 urlVariants 缺省落 `{}`（不是 NULL）
    let padded_tag = format!(" {run}_pad ");
    let pad_id = icon_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "tag": padded_tag,
            "url": "http://192.0.2.1/pad.png",
            "description": "keep-pad",
        })),
    )
    .await
    .expect("add icon with padded tag")
    .data
    .expect("icon id");
    let pad_row = icon_model::Entity::find_safety_by_id(pad_id)
        .one(&db)
        .await
        .expect("read padded icon")
        .expect("padded icon exists");
    assert_eq!(
        pad_row.tag, padded_tag,
        "Java createIcon does not trim non-blank tag"
    );
    assert_eq!(
        pad_row.url_variants,
        Some(json!({})),
        "Java createIcon stores empty object for missing urlVariants"
    );

    // 3) add: 查重含软删行（Java getIcon(tag, true)），文案无空格
    let deleted_tag = format!("{run}_deleted");
    let del_id = icon_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "tag": deleted_tag,
            "url": "http://192.0.2.1/del.png",
            "urlVariants": {"small": "http://192.0.2.1/s.png", "drop": null},
        })),
    )
    .await
    .expect("add icon to delete")
    .data
    .expect("icon id");
    let del_row = icon_model::Entity::find_safety_by_id(del_id)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        del_row.url_variants,
        Some(json!({"small": "http://192.0.2.1/s.png"})),
        "null keys in urlVariants must be stripped on add"
    );
    icon_fns::do_delete(&map, admin.clone(), del_id)
        .await
        .expect("soft-delete icon");
    let err = icon_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({"tag": deleted_tag, "url": "http://192.0.2.1/del2.png"})),
    )
    .await
    .expect_err("add must reject tag matching soft-deleted icon");
    assert_eq!(
        business_message(err),
        format!("图标标签 [{deleted_tag}]已存在")
    );

    // 4) update: 部分更新不带 url / description / version / typeIdList → 保持原值
    let type_id = icon_type_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({"name": format!("{run}_itype"), "parentId": -1})),
    )
    .await
    .expect("add icon type");
    let icon_a_tag = format!("{run}_a");
    let icon_a = icon_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "tag": icon_a_tag,
            "url": "http://192.0.2.1/a.png",
            "description": "keep-me",
            "typeIdList": [type_id],
        })),
    )
    .await
    .expect("add icon_a")
    .data
    .expect("icon_a id");
    let icon_b_tag = format!("{run}_b");
    let _icon_b = icon_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({"tag": icon_b_tag, "url": "http://192.0.2.1/b.png"})),
    )
    .await
    .expect("add icon_b")
    .data
    .expect("icon_b id");

    let renamed_a = format!("{run}_a_v2");
    let upd: IconUpdateRequest = parse(json!({
        "id": icon_a,
        "tag": renamed_a,
    }));
    assert_eq!(
        icon_fns::do_update(&map, admin.clone(), upd)
            .await
            .expect("partial update icon")
            .data,
        Some(true)
    );
    let after_partial = icon_fns::do_get_single(&map, admin.clone(), icon_a)
        .await
        .expect("get icon_a")
        .data
        .expect("icon_a")
        .expect("icon_a vo");
    assert_eq!(after_partial.tag, renamed_a);
    assert_eq!(
        after_partial.url, "http://192.0.2.1/a.png",
        "missing url must keep DB value"
    );
    assert_eq!(
        after_partial.description, "keep-me",
        "missing description must keep DB value"
    );
    assert_eq!(
        after_partial.type_id_list,
        vec![type_id],
        "missing typeIdList must keep existing links"
    );

    // 显式 null 等价于缺省，同样保持原值
    let upd_nulls: IconUpdateRequest = parse(json!({
        "id": icon_a,
        "tag": renamed_a,
        "url": null,
        "description": null,
        "typeIdList": null,
        "version": null,
    }));
    assert_eq!(
        icon_fns::do_update(&map, admin.clone(), upd_nulls)
            .await
            .expect("partial update with nulls")
            .data,
        Some(true)
    );
    let after_nulls = icon_fns::do_get_single(&map, admin.clone(), icon_a)
        .await
        .unwrap()
        .data
        .unwrap()
        .unwrap();
    assert_eq!(after_nulls.url, "http://192.0.2.1/a.png");
    assert_eq!(after_nulls.description, "keep-me");
    assert_eq!(after_nulls.type_id_list, vec![type_id]);

    // 5) update: 空白 / 缺省 tag → 「图标标签不能为空」
    for body in [
        json!({"id": icon_a, "tag": ""}),
        json!({"id": icon_a, "tag": "   "}),
        json!({"id": icon_a, "tag": null}),
        json!({"id": icon_a}),
    ] {
        let err = icon_fns::do_update(&map, admin.clone(), parse(body.clone()))
            .await
            .expect_err("blank tag must fail on update");
        assert_eq!(business_message(err), "图标标签不能为空", "{body}");
    }

    // 6) update: 改成另一个未删图标的标签 → 「图标标签 [x] 已存在」（含空格）
    let err = icon_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({"id": icon_a, "tag": icon_b_tag})),
    )
    .await
    .expect_err("duplicate live tag must fail on update");
    assert_eq!(
        business_message(err),
        format!("图标标签 [{icon_b_tag}] 已存在")
    );

    // 7) update: 客户端 version 过期 → data:false 且不写库；匹配 version → true 且自增
    let cur_ver = after_nulls.version;
    let stale = icon_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({"id": icon_a, "version": 999, "tag": format!("{run}_stale")})),
    )
    .await
    .expect("stale icon update returns R{data:false}");
    assert_eq!(stale.data, Some(false));
    let still = icon_fns::do_get_single(&map, admin.clone(), icon_a)
        .await
        .unwrap()
        .data
        .unwrap()
        .unwrap();
    assert_eq!(still.tag, renamed_a, "stale update must not mutate tag");
    assert_eq!(still.version, cur_ver, "stale update must not bump version");

    // 8) update: 改成已软删图标的标签允许通过（Java getIcon(tag, false)）+ 匹配 version
    let ok = icon_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({"id": icon_a, "version": cur_ver, "tag": deleted_tag})),
    )
    .await
    .expect("update to soft-deleted tag with matching version");
    assert_eq!(ok.data, Some(true));
    let final_vo = icon_fns::do_get_single(&map, admin.clone(), icon_a)
        .await
        .unwrap()
        .data
        .unwrap()
        .unwrap();
    assert_eq!(final_vo.tag, deleted_tag);
    assert_eq!(final_vo.version, cur_ver + 1);

    cleanup(&db).await.expect("cleanup cstream rows");
}

/// 图标分类修改（Java `IconTypeService.updateIconType:111-137` +
/// `MybatisPlusMetaObjectHandler.updateFill`）：缺省 name/parentId/version 可解析且
/// 保持原值、自动填充 updater_id、客户端过期 version 拒写并返回严格业务错误。
#[tokio::test]
async fn icon_type_write_paths_against_db() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    cleanup(&db).await.expect("cleanup leftovers");

    let run = format!(
        "cstream_ict_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let now = chrono::Utc::now().naive_utc();
    let seed_u = |suffix: &str| {
        let db = db.clone();
        let uname = format!("{run}_{suffix}");
        async move {
            sys_user_model::Entity::insert(sys_user_model::ActiveModel {
                version: Set(1),
                id: NotSet,
                create_time: Set(now),
                update_time: Set(Some(now)),
                creator_id: Set(None),
                updater_id: Set(None),
                del_flag: Set(false),
                username: Set(uname),
                password: Set("{noop}test".into()),
                nickname: Set(Some("ict_test".into())),
                qq: Set(None),
                phone: Set(None),
                logo: Set(None),
                role_id: Set(SystemUserRole::Admin),
                access_policy: Set(None),
                remark: Set(None),
            })
            .exec(&db)
            .await
            .expect("seed user")
            .last_insert_id
        }
    };
    let creator_id = seed_u("creator").await;
    let updater_id = seed_u("updater").await;
    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let creator = stub_auth(creator_id, SystemUserRole::Admin);
    let updater = stub_auth(updater_id, SystemUserRole::Admin);

    let parent = icon_type_fns::do_add(
        &map,
        creator.clone(),
        parse(json!({"name": format!("{run}_parent"), "parentId": -1})),
    )
    .await
    .expect("add parent icon_type");
    let child = icon_type_fns::do_add(
        &map,
        creator.clone(),
        parse(json!({"name": format!("{run}_child"), "parentId": parent})),
    )
    .await
    .expect("add child icon_type");

    // 把 update_time 拨回过去：修改后必须被刷新（Java updateFill），
    // 断言才不是「插入时写入的时间 >= 测试开始时间」的空话。
    let stale_time = chrono::NaiveDate::from_ymd_opt(2020, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    icon_type_model::Entity::update_many()
        .col_expr(
            icon_type_model::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(Some(stale_time)),
        )
        .filter(icon_type_model::Column::Id.eq(child))
        .exec(&db)
        .await
        .expect("backdate update_time");

    // 1) 仅提交 id + name（缺 parentId / version / isFinal）→ 保持 parentId、写 updater_id
    let renamed = format!("{run}_child_v2");
    let resp = icon_type_fns::do_update(
        &map,
        updater.clone(),
        parse(json!({"id": child, "name": renamed})),
    )
    .await
    .expect("partial update name only");
    assert_eq!(resp.data, Some(true));
    let row = icon_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.name, renamed);
    assert!(
        row.update_time.is_some_and(|t| t > stale_time),
        "update must refresh update_time, got {:?}",
        row.update_time
    );
    assert_eq!(row.parent_id, parent, "omitted parentId must stay intact");
    assert_eq!(
        row.updater_id,
        Some(updater_id),
        "update must record current operator as updater_id"
    );
    assert_eq!(row.version, 2);
    let parent_row = icon_type_model::Entity::find_safety_by_id(parent)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(!parent_row.is_final, "parent still has child");

    // 2) 仅提交 id + parentId（缺 name / version）→ 保持 name、旧父级重算为末端
    let resp = icon_type_fns::do_update(
        &map,
        updater.clone(),
        parse(json!({"id": child, "parentId": -1})),
    )
    .await
    .expect("partial update parentId only");
    assert_eq!(resp.data, Some(true));
    let row = icon_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.name, renamed, "omitted name must stay intact");
    assert_eq!(row.parent_id, -1);
    let cur_ver = row.version;
    let parent_row = icon_type_model::Entity::find_safety_by_id(parent)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(parent_row.is_final, "old parent becomes leaf again");

    // 3) 携带过期 version → 严格业务错误「数据已更新，请刷新后重试」，行与父级均不被改写
    let err = icon_type_fns::do_update(
        &map,
        updater.clone(),
        parse(json!({
            "id": child,
            "version": 999,
            "name": format!("{run}_stale"),
            "parentId": parent,
        })),
    )
    .await
    .expect_err("stale version must fail strictly");
    assert_eq!(business_message(err), "数据已更新，请刷新后重试");
    let row = icon_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.name, renamed);
    assert_eq!(row.parent_id, -1);
    assert_eq!(row.version, cur_ver);
    let parent_row = icon_type_model::Entity::find_safety_by_id(parent)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        parent_row.is_final,
        "stale update must not flip parent is_final"
    );

    // 4) 携带匹配 version → 成功并递增 version
    let final_name = format!("{run}_child_v3");
    let resp = icon_type_fns::do_update(
        &map,
        updater,
        parse(json!({"id": child, "version": cur_ver, "name": final_name})),
    )
    .await
    .expect("matching version update");
    assert_eq!(resp.data, Some(true));
    let row = icon_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.name, final_name);
    assert_eq!(row.version, cur_ver + 1);

    cleanup(&db).await.expect("cleanup cstream rows");
}

/// 物品分类新增 / 修改 / 移动（Java `ItemTypeService.addItemType:123-136` /
/// `updateItemType:151-173` / `moveItemType:189-215`）：
/// 根分类新增 is_final 恒为 true、部分更新保持 hiddenFlag/iconId/content/parentId、
/// 客户端过期 version 严格报错、move/-1 将子分类提升为根分类。
#[tokio::test]
async fn item_type_write_paths_against_db() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    cleanup(&db).await.expect("cleanup leftovers");

    let run = format!(
        "cstream_itp_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let now = chrono::Utc::now().naive_utc();
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(run.clone()),
        password: Set("{noop}test".into()),
        nickname: Set(Some("itp_test".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed user")
    .last_insert_id;
    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let admin = stub_auth(user_id, SystemUserRole::Admin);

    // 1) add: 新建根分类（parentId = -1，不传 isFinal）→ is_final 恒为 true
    let root = item_type_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "name": format!("{run}_root"),
            "parentId": -1,
        })),
    )
    .await
    .expect("add root item_type")
    .data
    .expect("root id");
    let root_row = item_type_model::Entity::find_safety_by_id(root)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        root_row.is_final,
        "Java addItemType:128-129 always creates new root with is_final = true"
    );

    // 2) add child with hiddenFlag=1, iconId=289, content='secret-content', sortIndex=7
    let child = item_type_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "name": format!("{run}_child"),
            "parentId": root,
            "hiddenFlag": 1,
            "iconId": 289,
            "content": "secret-content",
            "sortIndex": 7,
        })),
    )
    .await
    .expect("add child item_type")
    .data
    .expect("child id");
    let root_after_child = item_type_model::Entity::find_safety_by_id(root)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !root_after_child.is_final,
        "parent becomes non-leaf after adding child"
    );

    // 3) update: 仅提交 id + name（不带 hiddenFlag / iconId / content / parentId / isFinal / version）
    //    必须保持原值，不能把隐藏分类公开或清空 iconId / content
    let renamed = format!("{run}_child_v2");
    assert_eq!(
        item_type_fns::do_update(
            &map,
            admin.clone(),
            parse(json!({"id": child, "name": renamed})),
        )
        .await
        .expect("partial update item_type")
        .data,
        Some(true)
    );
    let child_row = item_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child_row.name, renamed);
    assert_eq!(
        child_row.hidden_flag,
        HiddenFlag::Hidden,
        "omitted hiddenFlag must not reset to Visible(0)"
    );
    assert_eq!(child_row.icon_id, 289, "omitted iconId must not reset to 0");
    assert_eq!(
        child_row.content.as_deref(),
        Some("secret-content"),
        "omitted content must not be cleared to NULL"
    );
    assert_eq!(child_row.parent_id, root);
    assert_eq!(child_row.sort_index, 7);

    // 显式 null 等价于缺省
    assert_eq!(
        item_type_fns::do_update(
            &map,
            admin.clone(),
            parse(json!({
                "id": child,
                "name": renamed,
                "hiddenFlag": null,
                "iconId": null,
                "content": null,
                "parentId": null,
                "sortIndex": null,
                "version": null,
            })),
        )
        .await
        .expect("partial update with nulls")
        .data,
        Some(true)
    );
    let child_after_nulls = item_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child_after_nulls.hidden_flag, HiddenFlag::Hidden);
    assert_eq!(child_after_nulls.icon_id, 289);
    assert_eq!(child_after_nulls.content.as_deref(), Some("secret-content"));
    let cur_ver = child_after_nulls.version;

    // 4) update: 客户端过期 version → 严格业务错误且不写库；匹配 version → 成功并递增
    let err = item_type_fns::do_update(
        &map,
        admin.clone(),
        parse(json!({
            "id": child,
            "version": 999,
            "name": format!("{run}_stale"),
            "parentId": -1,
        })),
    )
    .await
    .expect_err("stale version must fail strictly");
    assert_eq!(business_message(err), "数据已更新，请刷新后重试");
    let still = item_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(still.name, renamed);
    assert_eq!(still.parent_id, root);
    assert_eq!(still.version, cur_ver);

    let v3_name = format!("{run}_child_v3");
    assert_eq!(
        item_type_fns::do_update(
            &map,
            admin.clone(),
            parse(json!({"id": child, "version": cur_ver, "name": v3_name})),
        )
        .await
        .expect("matching version update")
        .data,
        Some(true)
    );
    let after_ok = item_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_ok.name, v3_name);
    assert_eq!(after_ok.version, cur_ver + 1);

    // 5) move/-1: 把子分类提升为根分类（Java moveItemType:189-215 不要求目标存在）
    assert_eq!(
        item_type_fns::do_move_to_target(&map, admin, -1, vec![child])
            .await
            .expect("move child to root (-1) must succeed")
            .data,
        Some(true)
    );
    let moved_child = item_type_model::Entity::find_safety_by_id(child)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved_child.parent_id, -1);
    let root_after_move = item_type_model::Entity::find_safety_by_id(root)
        .one(&db)
        .await
        .unwrap()
        .unwrap();
    assert!(
        root_after_move.is_final,
        "old parent becomes leaf again after child moved to root"
    );

    cleanup(&db).await.expect("cleanup cstream rows");
}

/// 物品批量修改（Java `ItemService.updateItem:189-283`）：
/// 部分更新保留未提交字段与 typeIdList、客户端 version 被忽略（按库内版本递增）、
/// editSame == 1 同时更新自身与新名同名物品并覆盖 history 与类型关联、
/// editSame == 2 仅更新自身、未知 id 不报错且原样返回 `[id]`、返回值是 `Vec<i64>`。
#[tokio::test]
async fn item_update_write_paths_against_db() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    cleanup(&db).await.expect("cleanup leftovers");

    let run = format!(
        "cstream_itu_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let now = chrono::Utc::now().naive_utc();
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(run.clone()),
        password: Set("{noop}test".into()),
        nickname: Set(Some("itu_test".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed user")
    .last_insert_id;
    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let admin = stub_auth(user_id, SystemUserRole::Admin);

    let area_id = add_area(
        &map,
        &admin,
        json!({"parentId": -1, "name": format!("{run}_area"), "code": format!("CSTREAM_ITU_{run}")}),
    )
    .await;
    let t1 = item_type_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({"name": format!("{run}_t1"), "parentId": -1})),
    )
    .await
    .expect("add t1")
    .data
    .expect("t1 id");
    let t2 = item_type_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({"name": format!("{run}_t2"), "parentId": -1})),
    )
    .await
    .expect("add t2")
    .data
    .expect("t2 id");

    let item_a = item_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "areaId": area_id,
            "name": format!("{run}_orig"),
            "hiddenFlag": 1,
            "iconId": 289,
            "iconStyleType": 3,
            "defaultRefreshTime": 43_200_000,
            "defaultContent": "keep-content",
            "defaultCount": 4,
            "sortIndex": 9,
            "specialFlag": 3,
            "typeIdList": [t1],
        })),
    )
    .await
    .expect("add item_a")
    .data
    .expect("item_a id");
    let shared_name = format!("{run}_shared");
    let item_b = item_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "areaId": area_id,
            "name": shared_name,
            "hiddenFlag": 1,
            "defaultContent": "b-orig",
            "typeIdList": [t1],
        })),
    )
    .await
    .expect("add item_b")
    .data
    .expect("item_b id");
    let item_c = item_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({
            "areaId": area_id,
            "name": format!("{run}_other"),
            "defaultContent": "c-orig",
            "typeIdList": [t1],
        })),
    )
    .await
    .expect("add item_c")
    .data
    .expect("item_c id");

    let load_item = |id: i64| {
        let map = map.clone();
        let admin = admin.clone();
        async move {
            item_fns::do_get_list_by_id(&map, admin, vec![id])
                .await
                .expect("load item")
                .data
                .expect("items")
                .remove(0)
        }
    };

    // 1) 部分更新只提交 id + name（外加过期 version=999，验证 item 按库内版本递增）：
    //    所有未提交字段与 typeIdList 必须保持原值，返回 [item_a]。
    let renamed_a = format!("{run}_a_v2");
    let ret = item_fns::do_update(
        &map,
        admin.clone(),
        0,
        parse(json!([{"id": item_a, "name": renamed_a, "version": 999}])),
    )
    .await
    .expect("partial item update")
    .data
    .expect("returned id list");
    assert_eq!(ret, vec![item_a]);
    let vo_a = load_item(item_a).await;
    assert_eq!(vo_a.name, renamed_a);
    assert_eq!(vo_a.area_id, area_id);
    assert_eq!(vo_a.hidden_flag, HiddenFlag::Hidden);
    assert_eq!(vo_a.icon_id, 289);
    assert_eq!(vo_a.icon_style_type, IconStyleType::Oculus);
    assert_eq!(vo_a.default_refresh_time, 43_200_000);
    assert_eq!(vo_a.default_content.as_deref(), Some("keep-content"));
    assert_eq!(vo_a.default_count, 4);
    assert_eq!(vo_a.sort_index, 9);
    assert_eq!(vo_a.special_flag, Some(3));
    assert_eq!(vo_a.type_id_list, vec![t1]);
    assert_eq!(
        vo_a.version, 2,
        "item update uses DB version and bumps by 1"
    );

    // 显式 null 等价于缺省，同样不清空字段与类型关联
    let ret = item_fns::do_update(
        &map,
        admin.clone(),
        0,
        parse(json!([{
            "id": item_a,
            "name": renamed_a,
            "hiddenFlag": null,
            "iconId": null,
            "defaultRefreshTime": null,
            "defaultContent": null,
            "specialFlag": null,
            "typeIdList": null,
        }])),
    )
    .await
    .expect("partial item update with nulls")
    .data
    .expect("id list");
    assert_eq!(ret, vec![item_a]);
    let vo_a = load_item(item_a).await;
    assert_eq!(vo_a.hidden_flag, HiddenFlag::Hidden);
    assert_eq!(vo_a.icon_id, 289);
    assert_eq!(vo_a.default_refresh_time, 43_200_000);
    assert_eq!(vo_a.default_content.as_deref(), Some("keep-content"));
    assert_eq!(vo_a.special_flag, Some(3));
    assert_eq!(vo_a.type_id_list, vec![t1]);

    // 2) editSame == 1 且新名字在库里查不到同名物品 → 仍必须更新自身并返回 [item_a]
    let brand_new = format!("{run}_brand_new");
    let ret = item_fns::do_update(
        &map,
        admin.clone(),
        1,
        parse(json!([{"id": item_a, "name": brand_new}])),
    )
    .await
    .expect("editSame=1 with unique new name")
    .data
    .expect("id list");
    assert_eq!(ret, vec![item_a]);
    assert_eq!(load_item(item_a).await.name, brand_new);

    // 3) editSame == 1 且新名字命中 item_b → 同时更新 item_a 与 item_b 的字段、类型关联与 history
    let hist_before = history_model::Entity::find()
        .filter(history_model::Column::TId.eq(item_b))
        .count(&db)
        .await
        .expect("count item_b history before");
    let ret = item_fns::do_update(
        &map,
        admin.clone(),
        1,
        parse(json!([{
            "id": item_a,
            "name": shared_name,
            "defaultContent": "synced-desc",
            "typeIdList": [t2],
        }])),
    )
    .await
    .expect("editSame=1 syncing item_a and item_b")
    .data
    .expect("id list");
    assert_eq!(ret, vec![item_a, item_b]);
    let vo_a = load_item(item_a).await;
    let vo_b = load_item(item_b).await;
    assert_eq!(vo_a.name, shared_name);
    assert_eq!(vo_a.default_content.as_deref(), Some("synced-desc"));
    assert_eq!(vo_a.type_id_list, vec![t2]);
    assert_eq!(vo_b.name, shared_name);
    assert_eq!(vo_b.default_content.as_deref(), Some("synced-desc"));
    assert_eq!(vo_b.type_id_list, vec![t2]);
    assert_eq!(
        vo_b.hidden_flag,
        HiddenFlag::Hidden,
        "same-name target also keeps omitted fields"
    );
    let hist_after = history_model::Entity::find()
        .filter(history_model::Column::TId.eq(item_b))
        .count(&db)
        .await
        .expect("count item_b history after");
    assert_eq!(
        hist_after,
        hist_before + 1,
        "history must be recorded for same-name items too"
    );

    // 4) editSame == 1 且自身已与 item_b 同名 → 返回去重后的 [item_a, item_b] 且不插重复关联
    let ret = item_fns::do_update(
        &map,
        admin.clone(),
        1,
        parse(json!([{
            "id": item_a,
            "name": shared_name,
            "typeIdList": [t1, t2],
        }])),
    )
    .await
    .expect("editSame=1 when self already shares name")
    .data
    .expect("id list");
    assert_eq!(ret, vec![item_a, item_b]);
    assert_eq!(
        sorted(load_item(item_a).await.type_id_list),
        sorted(vec![t1, t2])
    );
    assert_eq!(
        sorted(load_item(item_b).await.type_id_list),
        sorted(vec![t1, t2])
    );

    // 5) editSame == 2（非 1）→ 仅编辑自身，不联动同名物品（Java `editSame.equals(1)`）
    let ret = item_fns::do_update(
        &map,
        admin.clone(),
        2,
        parse(json!([{
            "id": item_c,
            "name": shared_name,
            "defaultContent": "only-c",
        }])),
    )
    .await
    .expect("editSame=2 edits self only")
    .data
    .expect("id list");
    assert_eq!(ret, vec![item_c]);
    assert_eq!(
        load_item(item_c).await.default_content.as_deref(),
        Some("only-c")
    );
    assert_eq!(
        load_item(item_a).await.default_content.as_deref(),
        Some("synced-desc"),
        "editSame=2 must not touch same-name item_a"
    );
    assert_eq!(
        load_item(item_b).await.default_content.as_deref(),
        Some("synced-desc"),
        "editSame=2 must not touch same-name item_b"
    );

    // 6) 未知 id 不报错，返回 [id]（Java updateItem:205-207 + 258-282）
    let ghost_id = 987_654_321i64;
    let ret = item_fns::do_update(
        &map,
        admin,
        0,
        parse(json!([{"id": ghost_id, "name": "ghost"}])),
    )
    .await
    .expect("unknown id must not error")
    .data
    .expect("id list");
    assert_eq!(ret, vec![ghost_id]);

    cleanup(&db).await.expect("cleanup cstream rows");
}

/// 公用物品删除（Java `ItemCommonService.deleteCommonItem:128-131`）：
/// 首次删除存在的关联返回 `true` 并写入 `updater_id`；重复删除已软删记录或删除不存在的
/// `itemId` 均返回 `false`，且不触碰 `item` 主表。
#[tokio::test]
async fn item_common_delete_write_path_against_db() {
    let Some(db) = test_db().await else {
        return;
    };
    let _serial = DB_TEST_SERIAL.lock().await;
    ensure_tables(&db).await.expect("ensure tables");
    cleanup(&db).await.expect("cleanup leftovers");

    let run = format!(
        "cstream_icm_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..8]
    );
    let now = chrono::Utc::now().naive_utc();
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(run.clone()),
        password: Set("{noop}test".into()),
        nickname: Set(Some("icm_test".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed user")
    .last_insert_id;
    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    let admin = stub_auth(user_id, SystemUserRole::Admin);

    let area_id = add_area(
        &map,
        &admin,
        json!({"parentId": -1, "name": format!("{run}_area"), "code": format!("CSTREAM_ICM_{run}")}),
    )
    .await;
    let item_id = item_fns::do_add(
        &map,
        admin.clone(),
        parse(json!({"areaId": area_id, "name": format!("{run}_item")})),
    )
    .await
    .expect("add item")
    .data
    .expect("item id");
    // 其它套件重建过 item 表（自增 id 从头开始）却留下了 item_area_public 行：
    // 这次新建的物品一旦复用了那个 id，`item_common::do_add` 会把它当成
    // 「同名已存在」而提前返回 false（CI 的 DB integration job 上实际发生过）。
    // `cleanup` 已清掉大部分孤儿行，这里再按本次的 item_id 精确扫一遍兜底。
    iap_model::Entity::delete_many()
        .filter(iap_model::Column::ItemId.eq(item_id))
        .exec(&db)
        .await
        .expect("clear stale item_area_public row for reused item id");

    assert_eq!(
        item_common_fns::do_add(&map, admin.clone(), vec![item_id])
            .await
            .expect("mark item common")
            .data,
        Some(true)
    );
    // 只看本次 do_add 写入的关联行：同一 item_id 下可能留有其它套件建的、
    // 已软删的旧行（各套件都会重建 item 表，自增 id 从头开始）。
    let own_links = || {
        iap_model::Entity::find()
            .filter(iap_model::Column::ItemId.eq(item_id))
            .filter(iap_model::Column::CreatorId.eq(Some(user_id)))
    };
    // 把 update_time 拨回过去：软删也是修改，必须被刷新（Java 删除时同样写
    // update 组），断言才不是「插入时写入的时间 >= 测试开始时间」的空话。
    let stale_time = chrono::NaiveDate::from_ymd_opt(2020, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap();
    iap_model::Entity::update_many()
        .col_expr(
            iap_model::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(Some(stale_time)),
        )
        .filter(iap_model::Column::ItemId.eq(item_id))
        .filter(iap_model::Column::CreatorId.eq(Some(user_id)))
        .exec(&db)
        .await
        .expect("backdate update_time");

    assert_eq!(
        item_common_fns::do_delete(&map, admin.clone(), item_id)
            .await
            .expect("delete existing common item")
            .data,
        Some(true),
        "first delete of live item_area_public link must return true"
    );
    let deleted_rows = own_links().all(&db).await.expect("read deleted link rows");
    assert!(
        !deleted_rows.is_empty(),
        "the common link row must stay (soft delete)"
    );
    for row in &deleted_rows {
        assert!(row.del_flag, "first delete must soft-delete the link");
        assert_eq!(
            row.updater_id,
            Some(user_id),
            "delete must record the operator"
        );
        assert!(
            row.update_time.is_some_and(|t| t > stale_time),
            "delete must stamp update_time, got {:?}",
            row.update_time
        );
    }

    assert_eq!(
        item_common_fns::do_delete(&map, admin.clone(), item_id)
            .await
            .expect("repeat delete of soft-deleted common item")
            .data,
        Some(false),
        "repeat delete of already soft-deleted link must return false"
    );
    let twice = own_links()
        .all(&db)
        .await
        .expect("reread deleted link rows");
    assert_eq!(
        twice.len(),
        deleted_rows.len(),
        "repeat delete must not add or remove rows"
    );
    for (before, after) in deleted_rows.iter().zip(&twice) {
        assert_eq!(
            after.update_time, before.update_time,
            "repeat delete must not touch the already deleted row"
        );
    }
    assert_eq!(
        item_common_fns::do_delete(&map, admin, 987_654_321)
            .await
            .expect("delete unknown common item")
            .data,
        Some(false),
        "deleting non-existent item_id must return false"
    );
    assert!(
        item_model::Entity::find_safety_by_id(item_id)
            .one(&db)
            .await
            .expect("check item row")
            .is_some(),
        "deleting common link must not soft-delete the item row"
    );

    cleanup(&db).await.expect("cleanup cstream rows");
}
