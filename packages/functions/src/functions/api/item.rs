use anyhow::Result;

// serde_json not needed after concrete response conversion

use sea_orm::{
    ActiveValue::{NotSet, Set},
    ExprTrait, JoinType, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::{
    DatabaseConnectionMap, models::area::area as area_model,
    models::area::item_area_public as common_item_model, models::item::item as item_model,
    models::item::item_type as item_type_model, models::item::item_type_link as link_model,
    models::marker::marker as marker_model, models::marker::marker_item_link as marker_link_model,
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        ItemAddRequest, ItemFilterRequest, ItemListResponse, ItemUpdateData, ItemVO,
        audit_user_ids, wrapper::CommonResponse,
    },
    text::escape_like,
};

/// 全部 `item_type_link` 的 item_id → type_id 列表映射。
/// 前端按 `typeIdList` 过滤/分组物品，`ItemVO` 必须携带该字段。
pub(crate) async fn type_id_map<C: sea_orm::ConnectionTrait>(
    db: &C,
) -> Result<std::collections::HashMap<i64, Vec<i64>>> {
    let links = link_model::Entity::find_safety().all(db).await?;
    let mut map: std::collections::HashMap<i64, Vec<i64>> = std::collections::HashMap::new();
    for l in links {
        map.entry(l.item_id).or_default().push(l.type_id);
    }
    Ok(map)
}

/// Java `ItemService.listItem` 的 `ItemVo.count`：物品在**调用者可见且未删除**
/// 的点位里的 `MarkerItemLink.count` 合计——是数量之和而不是关联行数，隐藏 /
/// 测试服点位与已删点位都不计入。
pub(crate) async fn visible_marker_count_map(
    db: &sea_orm::DatabaseConnection,
    allowed_hidden_flags: &[i32],
) -> Result<std::collections::HashMap<i64, i64>> {
    #[derive(sea_orm::FromQueryResult)]
    struct CountRow {
        item_id: i64,
        total: i64,
    }
    let rows = marker_link_model::Entity::find()
        .select_only()
        .column(marker_link_model::Column::ItemId)
        .column_as(marker_link_model::Column::Count.sum(), "total")
        .join(
            JoinType::InnerJoin,
            marker_link_model::Relation::MarkerId.def(),
        )
        .filter(marker_link_model::Column::DelFlag.eq(false))
        .filter(marker_model::Column::DelFlag.eq(false))
        .filter(marker_model::Column::HiddenFlag.is_in(allowed_hidden_flags.to_vec()))
        .group_by(marker_link_model::Column::ItemId)
        .into_model::<CountRow>()
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.item_id, row.total))
        .collect())
}

/// 实体行 → `ItemVO`（Java `ItemVo` 字段集），`/api/item` 列表与按 ID 查询
/// 共用。`count` / `typeIdList` 取 Java `listItemById` 的口径：未统计、无
/// 类型关联即 `null` / `[]`；`listItem` 调用点再把 `count` 填成实际关联数。
pub(crate) fn item_to_wire_vo(
    it: &item_model::Model,
    type_map: &std::collections::HashMap<i64, Vec<i64>>,
) -> ItemVO {
    ItemVO {
        version: it.version,
        id: it.id,
        create_time: it.create_time.and_utc().timestamp_millis() as f64,
        update_time: it
            .update_time
            .map(|dt| dt.and_utc().timestamp_millis() as f64),
        creator_id: it.creator_id,
        updater_id: it.updater_id,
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
        count: None,
        count_split: Default::default(),
    }
}

/// `item_doc` 归档页的 VO 组装入口：在 [`item_to_wire_vo`] 之上带 `count`。
pub(crate) fn item_to_vo(
    it: &item_model::Model,
    type_map: &std::collections::HashMap<i64, Vec<i64>>,
    count_map: &std::collections::HashMap<i64, i64>,
) -> ItemVO {
    let mut vo = item_to_wire_vo(it, type_map);
    vo.count = count_map.get(&it.id).copied();
    vo
}

// 批量更新物品（对齐 Java `ItemService.updateItem:189-283`）
// 返回所有涉及的物品 ID 列表（`allItemIds`），供前端刷新本地缓存。
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    edit_same: i64,
    payload: Vec<ItemUpdateData>,
) -> Result<CommonResponse<Vec<i64>>> {
    const MAX_BATCH: usize = 1000;
    if payload.len() > MAX_BATCH {
        return Err(DomainError::Business(format!(
            "batch too large: {} > {}",
            payload.len(),
            MAX_BATCH
        ))
        .into());
    }
    auth.require_non_anonymous()?;
    // Java `ItemService.updateItem:198` 严格判定 `editSame.equals(1)`，
    // 非 1 值（如 0、2）只编辑自身 id，不触发同名联动。
    let is_edit_same = edit_same == 1;
    let mut all_item_ids: Vec<i64> = Vec::new();

    // Java `ItemService.updateItem` 是整个 `itemVoList` 批次一个 `@Transactional`：
    // 历史记录、类型关联刷新与物品行更新一起提交或回滚。
    let txn = db.pg_conn.begin().await?;
    for p in payload {
        // 1) 同名物品：仅 editSame == 1 且提交了新 name 时按新 name 查找未删除物品
        //    （Java ItemService.updateItem:197-203）
        let same_items = if is_edit_same && let Some(ref name) = p.name {
            item_model::Entity::find_safety()
                .filter(item_model::Column::Name.eq(name.clone()))
                .all(&txn)
                .await?
        } else {
            Vec::new()
        };

        // 2) itemIds = [自身 id] + sameItems 的 id（按出现顺序去重，避免自身同时命中
        //    sameItems 时重复写 history / 重复插 item_type_link）
        let mut item_ids: Vec<i64> = Vec::with_capacity(1 + same_items.len());
        let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
        if let Some(self_id) = p.id
            && seen.insert(self_id)
        {
            item_ids.push(self_id);
        }
        for s in &same_items {
            if seen.insert(s.id) {
                item_ids.push(s.id);
            }
        }
        all_item_ids.extend_from_slice(&item_ids);
        if item_ids.is_empty() {
            continue;
        }

        // 查询实际存在的目标行：未知 id 在 Java 中不报错，跳过写库但保留在 allItemIds 中返回
        let existing_items = item_model::Entity::find_safety()
            .filter(item_model::Column::Id.is_in(item_ids.clone()))
            .all(&txn)
            .await?;
        if existing_items.is_empty() {
            continue;
        }
        // 写路径可见性对称：目标行与请求设置的新等级都必须在调用者可见集合内。
        for it in &existing_items {
            super::ensure_hidden_flag_allowed(&auth, it.hidden_flag as i32)?;
        }
        if let Some(flag) = p.hidden_flag {
            super::ensure_hidden_flag_allowed(&auth, flag as i32)?;
        }
        if let Some(area_id) = p.area_id {
            // 地区必须存在且可见（round-9 P2）：否则会写出不可达的孤儿物品。
            let Some(area) = area_model::Entity::find_safety_by_id(area_id)
                .one(&txn)
                .await?
            else {
                return Err(DomainError::Business("地区不存在".into()).into());
            };
            super::ensure_hidden_flag_allowed(&auth, area.hidden_flag as i32)?;
        }

        // 3) 历史记录（Java saveHistoryItem:210）：在变更类型关联与物品字段之前记录旧状态；
        //    仅查询本次涉及物品的关联行，避免批量更新时反复全表扫描 item_type_link。
        let existing_ids: Vec<i64> = existing_items.iter().map(|it| it.id).collect();
        let mut type_map: std::collections::HashMap<i64, Vec<i64>> =
            std::collections::HashMap::new();
        for l in link_model::Entity::find_safety()
            .filter(link_model::Column::ItemId.is_in(existing_ids.clone()))
            .all(&txn)
            .await?
        {
            type_map.entry(l.item_id).or_default().push(l.type_id);
        }
        for it in &existing_items {
            let content = item_history_content(it, &type_map);
            super::history::record(
                &txn,
                _utils::types::HistoryOperationType::Item,
                _utils::types::HistoryEditType::Modified,
                it.id,
                content,
                Some(auth.info.id),
            )
            .await?;
        }

        // 4) 类型关联刷新（Java ItemService.updateItem:212-255）：
        //    typeIdList 缺省 / null 时不改动现有关联（Java 为 NPE 500，这里不复刻崩溃）；
        //    显式提交时对比自身旧集合，有变化则软删 itemIds 旧关联，editSame == 1 给所有
        //    存在项重建，否则仅给自身重建。
        if let Some(ref new_type_list) = p.type_id_list {
            // 与 do_add / do_join_type 同口径（round-9 P2）：update 分支此前把
            // 客户端给的 typeIdList 原样写进 item_type_link，而库层已无外键兜底，
            // 于是能挂到不存在的类型、或调用者不可见的 Beta 类型上。
            let new_type_ids: std::collections::HashSet<i64> =
                new_type_list.iter().copied().collect();
            if !new_type_ids.is_empty() {
                let existing_types: std::collections::HashMap<i64, i32> =
                    item_type_model::Entity::find_safety()
                        .filter(
                            item_type_model::Column::Id
                                .is_in(new_type_ids.iter().copied().collect::<Vec<_>>()),
                        )
                        .all(&txn)
                        .await?
                        .into_iter()
                        .map(|t| (t.id, t.hidden_flag as i32))
                        .collect();
                for type_id in &new_type_ids {
                    let Some(hidden_flag) = existing_types.get(type_id).copied() else {
                        return Err(DomainError::Business("类型ID错误".into()).into());
                    };
                    super::ensure_hidden_flag_allowed(&auth, hidden_flag)?;
                }
            }
            let old_type_ids: std::collections::HashSet<i64> =
                p.id.and_then(|self_id| type_map.get(&self_id))
                    .map(|ids| ids.iter().copied().collect())
                    .unwrap_or_default();
            let new_type_ids: std::collections::HashSet<i64> =
                new_type_list.iter().copied().collect();
            if old_type_ids != new_type_ids {
                let now = chrono::Utc::now().naive_utc();
                link_model::Entity::update_many()
                    .col_expr(
                        link_model::Column::DelFlag,
                        sea_orm::sea_query::Expr::value(true),
                    )
                    .col_expr(
                        link_model::Column::UpdaterId,
                        sea_orm::sea_query::Expr::value(Some(auth.info.id)),
                    )
                    .col_expr(
                        link_model::Column::UpdateTime,
                        sea_orm::sea_query::Expr::value(Some(now)),
                    )
                    .filter(link_model::Column::DelFlag.eq(false))
                    .filter(link_model::Column::ItemId.is_in(existing_ids.clone()))
                    .exec(&txn)
                    .await?;

                let link_target_ids: Vec<i64> = if is_edit_same {
                    existing_ids
                } else {
                    p.id.into_iter()
                        .filter(|id| existing_ids.contains(id))
                        .collect()
                };
                let mut dedup_new_types: Vec<i64> = Vec::with_capacity(new_type_ids.len());
                let mut type_seen: std::collections::HashSet<i64> =
                    std::collections::HashSet::with_capacity(new_type_ids.len());
                for &t in new_type_list {
                    if type_seen.insert(t) {
                        dedup_new_types.push(t);
                    }
                }
                for target_id in link_target_ids {
                    for &t in &dedup_new_types {
                        let active = link_model::ActiveModel {
                            version: Set(1),
                            id: NotSet,
                            // 审计字段：新增时 create/update 两组全部设置
                            create_time: Set(now),
                            update_time: Set(Some(now)),
                            creator_id: Set(Some(auth.info.id)),
                            updater_id: Set(Some(auth.info.id)),
                            del_flag: Set(false),

                            type_id: Set(t),
                            item_id: Set(target_id),
                        };
                        active.insert(&txn).await?;
                    }
                }
            }
        }

        // 5) 逐行局部更新（Java ItemService.updateItem:258-280）：
        //    使用库内当前版本递增（忽略客户端 version），仅写入请求里非 None 的字段。
        let resolved_icon_id = if let Some(icon_id) = p.icon_id {
            Some(resolve_icon_id(&txn, icon_id, p.icon_tag.as_deref()).await?)
        } else if let Some(tag) = p.icon_tag.as_deref().filter(|t| !t.is_empty()) {
            super::icon::icon_id_by_tag(&txn, tag).await?
        } else {
            None
        };
        for item in existing_items {
            let mut am: item_model::ActiveModel = item.into();
            // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
            am.updater_id = Set(Some(auth.info.id));
            if let Some(icon_id) = resolved_icon_id {
                am.icon_id = Set(icon_id);
            }
            if let Some(ref name) = p.name {
                am.name = Set(name.clone());
            }
            if let Some(area_id) = p.area_id {
                am.area_id = Set(area_id);
            }
            if let Some(ref default_content) = p.default_content {
                am.default_content = Set(Some(default_content.clone()));
            }
            if let Some(count) = p.default_count {
                am.default_count = Set(count.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
            }
            if let Some(rt) = p.default_refresh_time {
                am.default_refresh_time = Set(rt);
            }
            if let Some(style) = p.icon_style_type {
                am.icon_style_type = Set(style);
            }
            if let Some(flag) = p.hidden_flag {
                am.hidden_flag = Set(flag);
            }
            if let Some(si) = p.sort_index {
                am.sort_index = Set(si.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
            }
            if let Some(sf) = p.special_flag {
                am.special_flag = Set(Some(sf.clamp(i32::MIN as i64, i32::MAX as i64) as i32));
            }
            item_model::Entity::update_safety_strict(am, &txn).await?;
        }
    }
    txn.commit().await?;
    super::binary_doc::invalidate_item_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(all_item_ids)))
}

/// 物品实体的历史内容序列化（Java `ItemDto` 的 camelCase JSON 形态）。
fn item_history_content(
    it: &item_model::Model,
    type_map: &std::collections::HashMap<i64, Vec<i64>>,
) -> String {
    serde_json::to_string(&serde_json::json!({
        "version": it.version,
        "id": it.id,
        "creatorId": it.creator_id,
        "createTime": it.create_time.and_utc().timestamp_millis(),
        "updaterId": it.updater_id,
        "updateTime": it.update_time.map(|dt| dt.and_utc().timestamp_millis()),
        "name": it.name,
        "areaId": it.area_id,
        "defaultRefreshTime": it.default_refresh_time,
        "defaultContent": it.default_content,
        "defaultCount": it.default_count,
        "iconId": it.icon_id,
        "iconStyleType": it.icon_style_type,
        "hiddenFlag": it.hidden_flag as i32,
        "sortIndex": it.sort_index,
        "specialFlag": it.special_flag,
        "typeIdList": type_map.get(&it.id).cloned().unwrap_or_default(),
    }))
    .unwrap_or_default()
}

// 列表（带过滤、分页、排序）
pub async fn do_get_list(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: ItemFilterRequest,
) -> Result<CommonResponse<ItemListResponse>> {
    let db = &db.pg_conn;
    // 可见性（Java listItem 的 hiddenFlagList）：按调用者角色过滤。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let mut query = item_model::Entity::find_safety()
        .filter(item_model::Column::HiddenFlag.is_in(allowed.clone()));

    if let Some(area_ids) = payload.area_id_list
        && !area_ids.is_empty()
    {
        query = query.filter(item_model::Column::AreaId.is_in(area_ids));
    }
    if let Some(name) = payload.name {
        query = query.filter(item_model::Column::Name.like(format!("%{}%", escape_like(&name))));
    }
    if let Some(sf) = payload.special_flag {
        // Java parity: special_flag is a bit-mask. param == 0 means "no special
        // flag set" (filter special_flag = 0); param > 0 means "has any of these
        // bits" (filter (special_flag & param) != 0).
        let sf = (sf as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        if sf == 0 {
            query = query.filter(item_model::Column::SpecialFlag.eq(0i32));
        } else {
            query = query.filter(
                Expr::col(item_model::Column::SpecialFlag)
                    .bit_and(sf)
                    .ne(0i32),
            );
        }
    }
    // 类型过滤同 Java `ItemMapper.selectPageItem`：
    match payload.type_id_list {
        // `typeIdList == null`：不联表、不过滤。
        None => {},
        // 空列表：Java 仍然 `LEFT JOIN item_type_link` 并要求 `itl.del_flag = false`
        //（`IN (...)` 只在 size > 0 时追加）—— 即「至少有一条有效类型关联的
        // 物品」。前端未选类型时提交的就是 `[]`，此前被当成空命中集而返回空页。
        // 这里是全部有效关联，用子查询而不是 IN 列表，避免参数数量失控。
        Some(type_list) if type_list.is_empty() => {
            let live_links = sea_orm::sea_query::Query::select()
                .column(link_model::Column::ItemId)
                .from(link_model::Entity)
                .and_where(link_model::Column::DelFlag.eq(false))
                .to_owned();
            query = query.filter(item_model::Column::Id.in_subquery(live_links));
        },
        // 非空：按类型过滤。命中集为空时必须返回空页（不能因为结果为空就丢掉
        // 过滤条件回落成全量）—— 这是 #104/#106 定下的约定，保持不变。
        Some(type_list) => {
            // 用子查询而不是把命中的 item_id 拼成 IN 列表：命中集可能成千上万，
            // 绑定参数会撞 sqlx 的 65535 上限。软删的关联与 find_safety 同口径排除。
            let matched = sea_orm::sea_query::Query::select()
                .column(link_model::Column::ItemId)
                .from(link_model::Entity)
                .and_where(link_model::Column::TypeId.is_in(type_list))
                .and_where(link_model::Column::DelFlag.eq(false))
                .to_owned();
            query = query.filter(item_model::Column::Id.in_subquery(matched));
        },
    }

    let total = query.clone().count(db).await?;

    // 排序（Java ItemService.listItem 的 SortConfig 只注册 sortIndex；未知键
    // 忽略）：请求的排序键在前，恒以 `id ASC` 收尾作稳定键；未给 sort 时即
    // `ORDER BY id ASC`。此前未给 sort 时没有 ORDER BY（行序随物理存储漂移），
    // 且缺 id 兜底键 —— 同 sort_index 的物品翻页时会重复或丢失。
    let mut select = query;
    if let Some(sorts) = payload.sort {
        for sort in sorts {
            select = match sort.as_str() {
                "sortIndex-" => {
                    select.order_by(item_model::Column::SortIndex, sea_orm::Order::Desc)
                },
                "sortIndex+" => select.order_by(item_model::Column::SortIndex, sea_orm::Order::Asc),
                _ => select,
            };
        }
    }
    select = select.order_by(item_model::Column::Id, sea_orm::Order::Asc);

    // 分页（Java ItemSearchDto 继承 PageSearchDto：current=0、size=10；
    // MyBatis-Plus `size<0` 不拼 LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限
    // 封顶，登记偏离）。
    let win = payload.page.resolve();

    let items = select.limit(win.limit).offset(win.offset).all(db).await?;
    let type_map = type_id_map(db).await?;
    let count_map = visible_marker_count_map(db, &allowed).await?;
    let mut arr = Vec::with_capacity(items.len());
    for it in &items {
        let mut vo = item_to_wire_vo(it, &type_map);
        // Java listItem：withCount(markerItemLinkCount.getOrDefault(id, 0))
        // —— 调用者可见点位里的关联数量合计，无关联即 0，不是 null。
        vo.count = Some(count_map.get(&it.id).copied().unwrap_or(0));
        arr.push(vo);
    }
    let resp = ItemListResponse {
        total: total as i64,
        size: win.size,
        items: arr,
    };
    // Java ItemController.listItemIdByType：对当前页记录各调一次 appendUser
    //（creatorId、updaterId）—— 前端物品管理页按 users 显示创建者昵称。
    let user_ids = audit_user_ids(&items, |it| it.creator_id, |it| it.updater_id);
    let users = super::sys_user_map(db, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(resp)).with_users(users))
}

// 将多个物品加入到某个类型（在 link 表中插入或更新）
pub async fn do_join_type(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    type_id: i64,
    payload: Vec<i64>,
) -> Result<CommonResponse<bool>> {
    const MAX_BATCH: usize = 1000;
    if payload.len() > MAX_BATCH {
        {
            return Err(DomainError::Business(format!(
                "batch too large: {} > {}",
                payload.len(),
                MAX_BATCH
            ))
            .into());
        }
    }
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    // 校验类型存在（item_type 表）
    let Some(type_row) = item_type_model::Entity::find_safety_by_id(type_id)
        .one(pg)
        .await?
    else {
        return Err(DomainError::Business("类型ID错误".into()).into());
    };
    super::ensure_hidden_flag_allowed(&auth, type_row.hidden_flag as i32)?;
    // Java ItemService.joinItemsInType：全部 itemId 必须存在，否则「物品ID存在错误」
    {
        let ids: Vec<i64> = payload.clone();
        let existing_models = item_model::Entity::find_safety()
            .filter(item_model::Column::Id.is_in(ids))
            .all(pg)
            .await?;
        let existing: std::collections::HashSet<i64> =
            existing_models.iter().map(|m| m.id).collect();
        if payload.iter().any(|id| !existing.contains(id)) {
            return Err(DomainError::Business("物品ID存在错误".into()).into());
        }
        for model in &existing_models {
            super::ensure_hidden_flag_allowed(&auth, model.hidden_flag as i32)?;
        }
    }
    // Java `joinItemsInType` 是 `@Transactional`：整批 link 插入要么全成、要么全回滚。
    let txn = pg.begin().await?;
    for item_id in payload {
        // 该 item 已存在此 type 的 link 则跳过（追加语义，不再覆盖其他类型关联）
        let ex = link_model::Entity::find_safety()
            .filter(link_model::Column::ItemId.eq(item_id))
            .filter(link_model::Column::TypeId.eq(type_id))
            .one(&txn)
            .await?;
        if ex.is_some() {
            continue;
        }
        let now = chrono::Utc::now().naive_utc();
        let active = link_model::ActiveModel {
            version: Set(1),
            id: NotSet,
            // 审计字段：新增时 create/update 两组全部设置
            create_time: Set(now),
            update_time: Set(Some(now)),
            creator_id: Set(Some(auth.info.id)),
            updater_id: Set(Some(auth.info.id)),
            del_flag: Set(false),

            type_id: Set(type_id),
            item_id: Set(item_id),
        };
        // 唯一索引兜底（round-13 P3）：并发同 (item, type) 关联只有一方成功，
        // 落败方按「追加语义」静默跳过（目标状态已达成），不把 23505 暴露成 500。
        if let Err(error) = active.insert(&txn).await {
            if super::is_unique_violation(&error) {
                continue;
            }
            return Err(error.into());
        }
    }
    txn.commit().await?;
    super::binary_doc::invalidate_item_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

pub async fn do_get_list_by_id(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: Vec<i64>,
) -> Result<CommonResponse<Vec<ItemVO>>> {
    const MAX_BATCH: usize = 1000;
    if payload.len() > MAX_BATCH {
        {
            return Err(DomainError::Business(format!(
                "batch too large: {} > {}",
                payload.len(),
                MAX_BATCH
            ))
            .into());
        }
    }
    let db = &db.pg_conn;
    // 可见性：不可见 flag 的物品对调用者如同不存在。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let mut items = item_model::Entity::find_safety()
        .filter(item_model::Column::Id.is_in(payload))
        .filter(item_model::Column::HiddenFlag.is_in(allowed))
        .all(db)
        .await?;
    // Java listItemById：结果按 sortIndex 倒序（稳定排序）；`count` 不统计
    //（恒为 null），所以这里不需要扫 marker_item_link。
    items.sort_by_key(|it| std::cmp::Reverse(it.sort_index));
    let type_map = type_id_map(db).await?;
    let mut arr = Vec::with_capacity(items.len());
    for it in &items {
        arr.push(item_to_wire_vo(it, &type_map));
    }
    // Java ItemController.listItemById：对结果各调一次 appendUser（creatorId、
    // updaterId）—— 前端点位弹窗按 users 解析物品作者。
    let user_ids = audit_user_ids(&items, |it| it.creator_id, |it| it.updater_id);
    let users = super::sys_user_map(db, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(arr)).with_users(users))
}

pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    let Some(item) = item_model::Entity::find_safety_by_id(id).one(pg).await? else {
        // Java deleteItem：不存在的 id 返回 data:false（200 + R）
        return Ok(CommonResponse::new(Ok(false)));
    };
    super::ensure_hidden_flag_allowed(&auth, item.hidden_flag as i32)?;

    // Java ItemService：公共物品（item_common 命中）不允许删除
    let is_common = common_item_model::Entity::find_safety()
        .filter(common_item_model::Column::ItemId.eq(id))
        .count(pg)
        .await?
        > 0;
    if is_common {
        return Err(DomainError::Business("不允许删除公共物品".into()).into());
    }

    // Java `deleteItem` 是 `@Transactional`：历史行、物品软删与两类关联清理一起
    // 提交或回滚，不留「物品已删、关联还在」的半成品。
    let txn = pg.begin().await?;
    // 历史（Java deleteItem.saveHistoryItem(DELETE)）：记录**删除前**状态。
    {
        let type_map = type_id_map(&txn).await?;
        let content = item_history_content(&item, &type_map);
        super::history::record(
            &txn,
            _utils::types::HistoryOperationType::Item,
            _utils::types::HistoryEditType::Deleted,
            id,
            content,
            Some(auth.info.id),
        )
        .await?;
    }
    let mut am: item_model::ActiveModel = item.into();
    am.del_flag = Set(true);
    // 审计字段：软删也是修改，设置 update 组
    am.updater_id = Set(Some(auth.info.id));
    item_model::Entity::delete_safety(am)?.exec(&txn).await?;

    // 清理 item_type_link 关联（软删）
    link_model::Entity::update_many()
        .col_expr(
            link_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(link_model::Column::ItemId.eq(id))
        .exec(&txn)
        .await?;

    // Java ItemService：同步清理 marker_item_link（Java 为物理删除，此处软删）
    marker_link_model::Entity::update_many()
        .col_expr(
            marker_link_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(marker_link_model::Column::ItemId.eq(id))
        .exec(&txn)
        .await?;
    txn.commit().await?;

    // Java ItemController：删除成功后同时清 item 缓存与 marker 缓存
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    super::super::ws::ws_broadcast_debounced(
        "MarkerBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

// 复制物品到指定地区（简单实现：复制记录并关联相同类型）
// 前端契约 RListLong：返回新复制出的物品 ID 列表（data: number[]）。
pub async fn do_copy_to_area(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    area_id: i64,
    payload: Vec<i64>,
) -> Result<CommonResponse<Vec<i64>>> {
    const MAX_BATCH: usize = 1000;
    if payload.len() > MAX_BATCH {
        {
            return Err(DomainError::Business(format!(
                "batch too large: {} > {}",
                payload.len(),
                MAX_BATCH
            ))
            .into());
        }
    }

    auth.require_non_anonymous()?;
    let mut new_ids = Vec::with_capacity(payload.len());
    // Java `copyItemToArea` 是 `@Transactional`：整批复制（物品行 + 类型关联）要么
    // 全成、要么全回滚。
    let txn = db.pg_conn.begin().await?;
    let target_area = area_model::Entity::find_safety_by_id(area_id)
        .one(&txn)
        .await?
        .ok_or_else(|| DomainError::Business("地区不存在".into()))?;
    super::ensure_hidden_flag_allowed(&auth, target_area.hidden_flag as i32)?;
    for id in payload {
        if let Some(item) = item_model::Entity::find_safety_by_id(id).one(&txn).await? {
            super::ensure_hidden_flag_allowed(&auth, item.hidden_flag as i32)?;
            let mut am: item_model::ActiveModel = item.into();
            // 复制为新行：IDENTITY 列走自增（显式 Set(0) 会在第二次复制时撞主键）
            am.id = NotSet;
            am.area_id = Set(area_id);
            // 审计字段：新增时 create/update 两组全部设置（复制人即操作者）
            let copy_now = chrono::Utc::now().naive_utc();
            am.create_time = Set(copy_now);
            am.update_time = Set(Some(copy_now));
            // 新行乐观锁从 0 起步
            am.version = Set(0);
            am.creator_id = Set(Some(auth.info.id));
            am.updater_id = Set(Some(auth.info.id));
            let res = am.insert(&txn).await?;
            let new_id = res.id;
            // 复制类型关联
            let links = link_model::Entity::find_safety()
                .filter(link_model::Column::ItemId.eq(id))
                .all(&txn)
                .await?;
            for l in links {
                let active = link_model::ActiveModel {
                    version: Set(1),
                    id: NotSet,
                    // 审计字段：新增时 create/update 两组全部设置
                    create_time: Set(chrono::Utc::now().naive_utc()),
                    update_time: Set(Some(chrono::Utc::now().naive_utc())),
                    creator_id: Set(Some(auth.info.id)),
                    updater_id: Set(Some(auth.info.id)),
                    del_flag: Set(false),

                    type_id: Set(l.type_id),
                    item_id: Set(new_id),
                };
                active.insert(&txn).await?;
            }
            new_ids.push(new_id);
        }
    }
    txn.commit().await?;
    super::binary_doc::invalidate_item_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(new_ids)))
}

pub async fn do_add(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: ItemAddRequest,
) -> Result<CommonResponse<i64>> {
    auth.require_non_anonymous()?;
    super::ensure_hidden_flag_allowed(&auth, payload.hidden_flag as i32)?;
    // 地区必须存在且可见（round-9 P2）：库层已无外键，查不到时静默放行会写出
    // 孤儿物品（任何列表都不可达）。
    let Some(area) = area_model::Entity::find_safety_by_id(payload.area_id)
        .one(&db.pg_conn)
        .await?
    else {
        return Err(DomainError::Business("地区不存在".into()).into());
    };
    super::ensure_hidden_flag_allowed(&auth, area.hidden_flag as i32)?;
    let now = chrono::Utc::now().naive_utc();

    let icon_id =
        resolve_icon_id(&db.pg_conn, payload.icon_id, payload.icon_tag.as_deref()).await?;

    let active = item_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),

        name: Set(payload.name),
        area_id: Set(payload.area_id),
        default_refresh_time: Set(payload.default_refresh_time.unwrap_or(0)),
        // Java：defaultContent 缺省 / null 时不进 INSERT（MyBatis-Plus
        // FieldStrategy.NOT_NULL），列无默认值 → 落库 NULL。
        default_content: Set(payload.default_content),
        // Java：defaultCount 缺省 / null 时不进 INSERT，列默认值是 1
        //（`item.default_count integer NOT NULL DEFAULT 1`）。
        default_count: Set(payload
            .default_count
            .unwrap_or(1)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        icon_id: Set(icon_id),
        icon_style_type: Set(payload.icon_style_type),
        hidden_flag: Set(payload.hidden_flag),
        sort_index: Set(payload
            .sort_index
            .unwrap_or(0)
            .clamp(i32::MIN as i64, i32::MAX as i64) as i32),
        special_flag: Set(payload
            .special_flag
            .map(|v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32)),
    };

    // Java `ItemService.createItem` 是 `@Transactional`：物品行与类型关联一起
    // 落库或一起回滚——`typeIdList` 里有不存在的类型时（「类型ID错误」）不能
    // 留下一个没有关联的孤儿物品。
    let txn = db.pg_conn.begin().await?;
    let res = active.insert(&txn).await?;
    let new_id = res.id;

    // Java：typeIdList 缺省 / null 都跳过类型关联处理（`if (typeIdList != null)`）。
    let mut type_id_list = payload.type_id_list.unwrap_or_default();
    // 去重（round-10 复检 N-04）：`uq_item_type_link_live(item_id,type_id)` 生效后，
    // 客户端传 `[5,5]` 这类重复 id 会在第二条撞 23505，整个新增事务回滚成
    // 通用「请求失败」。Java 的两参 `Collectors.toMap` 对重复是抛异常，但
    // 处理重复输入本来就不该是 500——与 update 分支的 `dedup_new_types` 同口径。
    type_id_list.sort_unstable();
    type_id_list.dedup();
    // 插入类型关联前校验类型存在（item_type 表）：
    // Java ItemService 对不存在的类型抛「类型ID错误」，不做静默跳过。
    if !type_id_list.is_empty() {
        let existing: std::collections::HashSet<i64> = item_type_model::Entity::find_safety()
            .filter(item_type_model::Column::Id.is_in(type_id_list.clone()))
            .all(&txn)
            .await?
            .into_iter()
            .map(|t| t.id)
            .collect();
        if type_id_list.iter().any(|t| !existing.contains(t)) {
            return Err(DomainError::Business("类型ID错误".into()).into());
        }
        for t in &type_id_list {
            let now = chrono::Utc::now().naive_utc();
            let active = link_model::ActiveModel {
                version: Set(1),
                id: NotSet,
                // 审计字段：新增时 create/update 两组全部设置
                create_time: Set(now),
                update_time: Set(Some(now)),
                creator_id: Set(Some(auth.info.id)),
                updater_id: Set(Some(auth.info.id)),
                del_flag: Set(false),

                type_id: Set(*t),
                item_id: Set(new_id),
            };
            active.insert(&txn).await?;
        }
    }
    txn.commit().await?;

    super::binary_doc::invalidate_item_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(new_id)))
}

/// 前端以 `iconTag`（tag 表标签名）而非 `iconId` 提交图标：
/// iconId 为 0 且提供了 iconTag 时，按 tag 名查 tag 表得到 icon_id；
/// 查不到则回退 0（不强制失败，保持与旧行为一致）。
async fn resolve_icon_id<C: sea_orm::ConnectionTrait>(
    db: &C,
    icon_id: i64,
    icon_tag: Option<&str>,
) -> Result<i64> {
    if icon_id != 0 {
        return Ok(icon_id);
    }
    let Some(tag) = icon_tag.filter(|t| !t.is_empty()) else {
        return Ok(0);
    };
    Ok(super::icon::icon_id_by_tag(db, tag).await?.unwrap_or(0))
}
