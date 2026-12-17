//! 公用物品（地区公用物品）业务层。
//!
//! 对齐 Java `ItemCommonService`：`item_area_public` 是 **item 的关联表**
//! （把现有 item 标记为公用，按名称去重），不是 item 表本身。

use anyhow::Result;
use chrono::Utc;

use sea_orm::{
    ActiveValue::Set, ColumnTrait, QueryFilter, QuerySelect, TransactionTrait, prelude::*,
};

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
    auth: AuthInfo,
    payload: Pagination,
) -> Result<CommonResponse<ItemAreaPublicListResponse>> {
    let db = &db.pg_conn;
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);

    // 分页（Java ItemSearchDto 继承 PageSearchDto：current=0、size=10；
    // MyBatis-Plus `size<0` 不拼 LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限
    // 封顶，登记偏离）。
    let win = payload.resolve();

    // 可见性：公用物品详情只能来自调用者可见 hidden_flag 的未删物品（关联行
    // 指向隐藏/测试服物品时同样从 total 与 page 中排除）。
    let visible_items = sea_orm::sea_query::Query::select()
        .column(item_model::Column::Id)
        .from(item_model::Entity)
        .and_where(item_model::Column::DelFlag.eq(false))
        .and_where(item_model::Column::HiddenFlag.is_in(allowed.clone()))
        .to_owned();
    let total = iap_model::Entity::find_safety()
        .filter(iap_model::Column::ItemId.in_subquery(visible_items.clone()))
        .count(db)
        .await?;
    // Java ItemCommonService.listCommonItem：分页查询没有 ORDER BY，取到当前页
    // 后在内存里按 id 升序排。此前 Rust 侧按 id 倒序取页，行集与 Java 不同。
    let links = iap_model::Entity::find_safety()
        .filter(iap_model::Column::ItemId.in_subquery(visible_items))
        .limit(win.limit)
        .offset(win.offset)
        .all(db)
        .await?;

    let ids: Vec<i64> = links.iter().map(|l| l.item_id).collect();
    let mut by_id = std::collections::HashMap::with_capacity(ids.len());
    if !ids.is_empty() {
        for it in item_model::Entity::find_safety()
            .filter(item_model::Column::Id.is_in(ids))
            .filter(item_model::Column::HiddenFlag.is_in(allowed))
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
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);

    // 已存在的公用名称集合（Java：过滤掉名称已存在的）。
    let existing_links = iap_model::Entity::find_safety().all(pg).await?;
    let existing_ids: Vec<i64> = existing_links.iter().map(|l| l.item_id).collect();
    let mut existing_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    if !existing_ids.is_empty() {
        for it in item_model::Entity::find_safety()
            .filter(item_model::Column::Id.is_in(existing_ids))
            .filter(item_model::Column::HiddenFlag.is_in(allowed.clone()))
            .all(pg)
            .await?
        {
            existing_names.insert(it.name);
        }
    }

    // 候选 item：按名称分组去重，取每组的第一个 id（Java 逻辑）；隐藏等级不在
    // 调用者可见集合内的物品不参与标记（写路径可见性对称）。
    let candidates = item_model::Entity::find_safety()
        .filter(item_model::Column::Id.is_in(item_id_list))
        .filter(item_model::Column::HiddenFlag.is_in(allowed))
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

    // 已存在的「公共物品」标记不再重复插入（round-10 N-16）：批量 INSERT 是
    // 单语句原子的——只要其中一行撞 `uq_item_area_public_live(item_id)`，同批
    // 其余新物品也会被回滚，而旧实现直接回 `Ok(true)`，等于把「部分新标公共」
    // 静默丢掉。
    //
    // round-12 F12-06 再收一轮：整批放进一个事务，逐行 `ON CONFLICT DO NOTHING`
    // （按部分唯一索引的谓词 `del_flag = false` 推断）。
    //   * 中段遇到非冲突的 DB 错误 → 整批回滚（旧版逐行 autocommit 会半提交）；
    //   * 只有真插入过行才失效 item 文档缓存；
    //   * 一行都没插入（并发窗口里全被跳过）→ 返回 false，与函数文档「至少插入
    //     一条」一致（旧实现永远回 true）。
    let wanted: Vec<i64> = first_by_name.into_values().collect();
    let now = Utc::now().naive_utc();
    let txn = pg.begin().await?;
    let mut inserted_any = false;
    for item_id in wanted {
        let model = iap_model::ActiveModel {
            version: Set(1),
            id: sea_orm::ActiveValue::NotSet,
            // 审计字段：新增时 create/update 两组全部设置
            create_time: Set(now),
            update_time: Set(Some(now)),
            creator_id: Set(Some(auth.info.id)),
            updater_id: Set(Some(auth.info.id)),
            del_flag: Set(false),
            item_id: Set(item_id),
        };
        // 不写冲突目标：生产库的部分唯一索引 `uq_item_area_public_live(item_id)`
        // 是迁移建的，而 CI 的 DB 测试表来自实体 DDL、没有这个索引——
        // 「ON CONFLICT DO NOTHING」两者都成立（没有索引时退化成普通 INSERT，
        // 前置的 existing/名称过滤保证了测试里不会重复插入）。
        let mut on_conflict = sea_orm::sea_query::OnConflict::new();
        on_conflict.do_nothing();
        // Postgres RETURNING 模式下，ON CONFLICT DO NOTHING 没插入任何行时
        // sea-orm 以 `RecordNotInserted` 表达「没插进去」，按冲突跳过处理。
        match iap_model::Entity::insert(model)
            .on_conflict(on_conflict)
            .exec(&txn)
            .await
        {
            Ok(_) => inserted_any = true,
            Err(sea_orm::DbErr::RecordNotInserted) => {},
            Err(error) => return Err(error.into()),
        }
    }
    txn.commit().await?;
    if inserted_any {
        super::binary_doc::invalidate_item_doc_cache(db).await;
    }
    Ok(CommonResponse::new(Ok(inserted_any)))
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
    if let Some(item) = item_model::Entity::find_safety_by_id(id).one(pg).await? {
        super::ensure_hidden_flag_allowed(&auth, item.hidden_flag as i32)?;
    }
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
