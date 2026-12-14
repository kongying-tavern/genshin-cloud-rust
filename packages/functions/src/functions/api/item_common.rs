//! 公用物品（地区公用物品）业务层。
//!
//! 对齐 Java `ItemCommonService`：`item_area_public` 是 **item 的关联表**
//! （把现有 item 标记为公用，按名称去重），不是 item 表本身。

use anyhow::Result;
use chrono::Utc;

use sea_orm::{ActiveValue::Set, ColumnTrait, QueryFilter, QuerySelect, prelude::*};

use _utils::{
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        item::{ItemAreaPublicListResponse, ItemAreaPublicVo},
        wrapper::CommonResponse,
        wrapper::Pagination,
    },
};

use _utils::db_operations::SafeEntityTrait;

use _database::{
    DatabaseConnectionMap,
    models::{area::item_area_public as iap_model, item::item as item_model},
};

use super::item::type_id_map;

/// 批量添加上限（防恶意大列表）。
const MAX_BATCH: usize = 1000;

/// `POST /item_common/get/list`
///
/// 列出公用物品：分页查询 `item_area_public` 关联表，组合 item 信息。
/// 响应为 `ItemAreaPublicVo`（Java `ItemAreaPublicVo` 字段集），与前端契约一致。
/// Java `ItemCommonController.listCommonItem` 不追加 `users`。
pub async fn do_get_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    payload: Pagination,
) -> Result<CommonResponse<ItemAreaPublicListResponse>> {
    let db = &db.pg_conn;

    // 分页（Java ItemSearchDto 继承 PageSearchDto：current=0、size=10；
    // MyBatis-Plus `size<0` 不拼 LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限
    // 封顶，登记偏离）。
    let win = payload.resolve();

    let total = iap_model::Entity::find_safety().clone().count(db).await?;
    // Java ItemCommonService.listCommonItem：分页查询没有 ORDER BY，取到当前页
    // 后在内存里按 id 升序排。此前 Rust 侧按 id 倒序取页，行集与 Java 不同。
    let links = iap_model::Entity::find_safety()
        .limit(win.limit)
        .offset(win.offset)
        .all(db)
        .await?;

    let ids: Vec<i64> = links.iter().map(|l| l.item_id).collect();
    let mut by_id = std::collections::HashMap::with_capacity(ids.len());
    if !ids.is_empty() {
        for it in item_model::Entity::find_safety()
            .filter(item_model::Column::Id.is_in(ids))
            .all(db)
            .await?
        {
            by_id.insert(it.id, it);
        }
    }

    let type_map = type_id_map(db).await?;
    let mut arr = Vec::with_capacity(links.len());
    for link in &links {
        let Some(it) = by_id.get(&link.item_id) else {
            continue;
        };
        arr.push(ItemAreaPublicVo {
            // 关联行自身的字段（Java：id / version / updaterId / updateTime 不被物品行覆盖）
            version: link.version,
            id: link.id,
            updater_id: link.updater_id,
            update_time: link
                .update_time
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            // 物品行字段；creatorId 为空才回退关联行（Java copyNotNull 语义）
            creator_id: it.creator_id.or(link.creator_id),
            create_time: it.create_time.and_utc().timestamp_millis() as f64,
            item_id: it.id,
            name: it.name.clone(),
            area_id: it.area_id,
            default_refresh_time: it.default_refresh_time,
            default_content: it.default_content.clone(),
            default_count: it.default_count,
            icon_id: it.icon_id,
            icon_style_type: it.icon_style_type,
            hidden_flag: it.hidden_flag,
            sort_index: it.sort_index,
            special_flag: it.special_flag.map(|v| v as i64),
            type_id_list: type_map.get(&it.id).cloned().unwrap_or_default(),
        });
    }
    arr.sort_by_key(|vo| vo.id);

    let resp = ItemAreaPublicListResponse {
        total: total as i64,
        size: win.size,
        items: arr,
    };
    Ok(CommonResponse::new(Ok(resp)))
}

/// `PUT /item_common/add`
///
/// 对齐 Java：把 itemId 列表中**名称尚未成为公用物品**的 item 批量标记为
/// 公用（写入 `item_area_public`）。同名 item 只取第一个；名称已存在于
/// 关联表中的跳过。返回是否成功（至少插入一条）。
pub async fn do_add(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    item_id_list: Vec<i64>,
) -> Result<CommonResponse<bool>> {
    if item_id_list.len() > MAX_BATCH {
        return Err(DomainError::Business(format!(
            "batch too large: {} > {}",
            item_id_list.len(),
            MAX_BATCH
        ))
        .into());
    }
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    // 已存在的公用名称集合（Java：过滤掉名称已存在的）。
    let existing_links = iap_model::Entity::find_safety().all(pg).await?;
    let existing_ids: Vec<i64> = existing_links.iter().map(|l| l.item_id).collect();
    let mut existing_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !existing_ids.is_empty() {
        for it in item_model::Entity::find_safety()
            .filter(item_model::Column::Id.is_in(existing_ids))
            .all(pg)
            .await?
        {
            existing_names.insert(it.name);
        }
    }

    // 候选 item：按名称分组去重，取每组的第一个 id（Java 逻辑）。
    let candidates = item_model::Entity::find_safety()
        .filter(item_model::Column::Id.is_in(item_id_list))
        .all(pg)
        .await?;
    let mut first_by_name: std::collections::BTreeMap<String, i64> =
        std::collections::BTreeMap::new();
    for it in candidates {
        if existing_names.contains(&it.name) {
            continue;
        }
        first_by_name.entry(it.name).or_insert(it.id);
    }

    if first_by_name.is_empty() {
        return Ok(CommonResponse::new(Ok(false)));
    }

    let now = Utc::now().naive_utc();
    let mut models = Vec::with_capacity(first_by_name.len());
    for item_id in first_by_name.into_values() {
        models.push(iap_model::ActiveModel {
            version: Set(1),
            id: sea_orm::ActiveValue::NotSet,
            // 审计字段：新增时 create/update 两组全部设置
            create_time: Set(now),
            update_time: Set(Some(now)),
            creator_id: Set(Some(auth.info.id)),
            updater_id: Set(Some(auth.info.id)),
            del_flag: Set(false),
            item_id: Set(item_id),
        });
    }
    iap_model::Entity::insert_many(models).exec(pg).await?;
    super::binary_doc::invalidate_item_doc_cache(db).await;
    Ok(CommonResponse::new(Ok(true)))
}

/// `DELETE /item_common/delete/{itemId}`
///
/// 对齐 Java `ItemCommonService.deleteCommonItem:128-131`：按 item_id 软删
/// 未删除的 `item_area_public` 关联行（不动 item 表），返回 `rows_affected == 1`
/// （不存在或已删均返回 `false`）。
pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    let now = Utc::now().naive_utc();
    let res = iap_model::Entity::update_many()
        .col_expr(
            iap_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .col_expr(
            iap_model::Column::UpdaterId,
            sea_orm::sea_query::Expr::value(Some(auth.info.id)),
        )
        .col_expr(
            iap_model::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(Some(now)),
        )
        .filter(iap_model::Column::ItemId.eq(id))
        .filter(iap_model::Column::DelFlag.eq(false))
        .exec(pg)
        .await?;
    let deleted = res.rows_affected == 1;
    if res.rows_affected > 0 {
        super::binary_doc::invalidate_item_doc_cache(db).await;
    }
    Ok(CommonResponse::new(Ok(deleted)))
}
