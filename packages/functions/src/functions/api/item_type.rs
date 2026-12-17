use anyhow::Result;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    ExprTrait, QueryFilter, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::{
    DatabaseConnectionMap, models::item::item_type as item_type_model,
    models::item::item_type_link as link_model,
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        audit_user_ids,
        item_type::{
            ItemTypeAddRequest, ItemTypeAllResponse, ItemTypeListRequest, ItemTypeListResponse,
            ItemTypeUpdateData, ItemTypeVO,
        },
        wrapper::CommonResponse,
    },
};

/// 重算某类型的 `is_final`：无未删除子级 → true（末端），有子级 → false。
/// 仅在实际值变化时写库。type_id <= 0（根占位）直接跳过。
async fn refresh_is_final<C: sea_orm::ConnectionTrait>(db: &C, type_id: i64) -> Result<()> {
    if type_id <= 0 {
        return Ok(());
    }
    if let Some(parent) = item_type_model::Entity::find_safety_by_id(type_id)
        .one(db)
        .await?
    {
        let remain = item_type_model::Entity::find_safety()
            .filter(item_type_model::Column::ParentId.eq(parent.id))
            .count(db)
            .await?;
        let is_final = remain == 0;
        if parent.is_final != is_final {
            let mut pam: item_type_model::ActiveModel = parent.into();
            pam.is_final = Set(is_final);
            item_type_model::Entity::update_safety(pam)?
                .exec(db)
                .await?;
        }
    }
    Ok(())
}

// 更新类型（Java ItemTypeService.updateItemType:151-173）
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: ItemTypeUpdateData,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    // Java updateItemType:152-154：禁止自身父子（含 Objects.equals(null, null)）
    if payload.id == payload.parent_id {
        return Err(
            DomainError::Business("物品类型ID不允许与父ID相同，会造成自身父子".into()).into(),
        );
    }
    let Some(id) = payload.id else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    let item = item_type_model::Entity::find_safety_by_id(id)
        .one(&db.pg_conn)
        .await?;
    let Some(item) = item else {
        return Ok(CommonResponse::new(Ok(false)));
    };

    // 乐观锁（Java ItemTypeService.updateItemType:169-172 忽略 updateById 影响行数
    // 静默返回 true；本实现保留严格业务错误「数据已更新，请刷新后重试」，避免静默丢更新）。
    if let Some(v) = payload.version
        && v != item.version
    {
        return Err(DomainError::Business("数据已更新，请刷新后重试".into()).into());
    }
    super::ensure_hidden_flag_allowed(&auth, item.hidden_flag as i32)?;

    // 父子环防护：Java 只挡自指，这里额外挡「挂到自己的后代下」。
    if let Some(new_parent_id) = payload.parent_id
        && super::creates_parent_cycle(
            &db.pg_conn,
            item_type_model::Entity,
            item_type_model::Column::Id,
            item_type_model::Column::ParentId,
            item_type_model::Column::DelFlag,
            id,
            new_parent_id,
        )
        .await?
    {
        return Err(DomainError::Business(
            "不能把物品类型移动到自己的子类型下，会造成父子环".into(),
        )
        .into());
    }

    if let Some(new_parent_id) = payload.parent_id
        && new_parent_id > 0
    {
        // 父级必须存在且可见（round-9 P2）。
        let Some(parent) = item_type_model::Entity::find_safety_by_id(new_parent_id)
            .one(&db.pg_conn)
            .await?
        else {
            return Err(DomainError::Business("父级类型不存在".into()).into());
        };
        super::ensure_hidden_flag_allowed(&auth, parent.hidden_flag as i32)?;
    }

    // Java `updateItemType` 是 `@Transactional`：新旧父级末端标志与本类型行一起
    // 提交或回滚（乐观锁拒绝时不能留下父级标志已改的中间态）。
    let txn = db.pg_conn.begin().await?;
    // 父级显式变更时联动新旧父级的末端标志（parentId 缺省时保持原父级不动）
    if let Some(new_parent_id) = payload.parent_id
        && item.parent_id != new_parent_id
    {
        set_parent_is_final(&txn, new_parent_id, false).await?;
        recalc_parent_is_final(&txn, item.parent_id, true).await?;
    }

    let mut am: item_type_model::ActiveModel = item.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(auth.info.id));
    if let Some(v) = payload.version {
        am.version = Set(v);
    }

    // Java `BeanUtils.copyNotNull(dto, entity)`：请求里缺省 / null 的字段保持库中原值
    if let Some(icon_id) = payload.icon_id {
        am.icon_id = Set(resolve_icon_id(&txn, icon_id, payload.icon_tag.as_deref()).await?);
    } else if let Some(tag) = payload.icon_tag.as_deref().filter(|t| !t.is_empty())
        && let Some(resolved) = super::icon::icon_id_by_tag(&txn, tag).await?
    {
        am.icon_id = Set(resolved);
    }

    if let Some(name) = payload.name {
        am.name = Set(name);
    }
    if let Some(content) = payload.content {
        am.content = Set(Some(content));
    }
    if let Some(parent_id) = payload.parent_id {
        am.parent_id = Set(parent_id);
    }
    // Java updateItemTypeIsFinal(entity)：无子级才是末端（请求值被重算覆盖）
    let children = item_type_model::Entity::find_safety()
        .filter(item_type_model::Column::ParentId.eq(id))
        .count(&txn)
        .await?;
    am.is_final = Set(children == 0);
    if let Some(hidden_flag) = payload.hidden_flag {
        super::ensure_hidden_flag_allowed(&auth, hidden_flag as i32)?;
        am.hidden_flag = Set(hidden_flag);
    }
    if let Some(si) = payload.sort_index {
        am.sort_index = Set(si.clamp(i32::MIN as i64, i32::MAX as i64) as i32);
    }

    item_type_model::Entity::update_safety_strict(am, &txn).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_item_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

// 将一组类型（typeId 列表）移动到目标类型下（更新 item_type.parent_id）
pub async fn do_move_to_target(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    target_type_id: i64,
    payload: Vec<i64>,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    const MAX_BATCH: usize = 1000;
    if payload.len() > MAX_BATCH {
        return Err(DomainError::Business(format!(
            "batch too large: {} > {}",
            payload.len(),
            MAX_BATCH
        ))
        .into());
    }
    let pg = &db.pg_conn;
    // Java moveItemType:190-192：目标类型不得在移动集合内（防自身父子，同文案）
    if payload.contains(&target_type_id) {
        return Err(
            DomainError::Business("物品类型ID不允许与父ID相同，会造成自身父子".into()).into(),
        );
    }
    // Java `moveItemType:189-215` 不要求目标类型存在（`updateItemTypeIsFinal`
    // 对 `parentId <= 0` 直接跳过），允许 `POST /api/item_type/move/-1` 把子分类
    // 提升为根分类；正数目标不存在时 `refresh_is_final` 同样静默跳过。
    //
    // 父子环防护：Java 只挡「目标在移动集合内」，这里额外挡「目标本身是待移动
    // 类型的后代」——A 挂到自己的孙节点下同样成环，且不会出现在 payload 里。
    if target_type_id > 0 {
        // 目标类型必须存在且可见（round-9 P2）：此前查不到时静默跳过，整批类型会被
        // 挂到一个不存在的父级下，成为不可达孤儿。
        let Some(target) = item_type_model::Entity::find_safety_by_id(target_type_id)
            .one(pg)
            .await?
        else {
            return Err(DomainError::Business("目标类型不存在".into()).into());
        };
        super::ensure_hidden_flag_allowed(&auth, target.hidden_flag as i32)?;
        for type_id in &payload {
            if super::creates_parent_cycle(
                pg,
                item_type_model::Entity,
                item_type_model::Column::Id,
                item_type_model::Column::ParentId,
                item_type_model::Column::DelFlag,
                *type_id,
                target_type_id,
            )
            .await?
            {
                return Err(DomainError::Business(
                    "不能把物品类型移动到自己的子类型下，会造成父子环".into(),
                )
                .into());
            }
        }
    }
    // 整批移动加上目标 / 原父级的末端重算包入同一事务（Java `@Transactional`）。
    let txn = pg.begin().await?;
    // 记录被移动类型的原父级，移动后重算 is_final。
    // Java selectList(in ids)：集合中不存在的类型静默跳过。
    let mut old_parents: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut moved_any = false;
    for type_id in payload {
        let Some(item) = item_type_model::Entity::find_safety_by_id(type_id)
            .one(&txn)
            .await?
        else {
            continue;
        };
        super::ensure_hidden_flag_allowed(&auth, item.hidden_flag as i32)?;
        moved_any = true;
        if item.parent_id != target_type_id {
            old_parents.insert(item.parent_id);
            let mut am: item_type_model::ActiveModel = item.into();
            am.parent_id = Set(target_type_id);
            // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
            am.updater_id = Set(Some(auth.info.id));
            item_type_model::Entity::update_safety_strict(am, &txn).await?;
        }
    }
    if moved_any {
        refresh_is_final(&txn, target_type_id).await?;
        for p in old_parents {
            refresh_is_final(&txn, p).await?;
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

/// 父级存在（id > 0）时直接设置 isFinal（Java updateItemTypeIsFinal）。
/// 实现统一见 super::set_derived_is_final；沿用本域吞错语义（失败静默，
/// 与原实现一致），调用点不感知错误。
async fn set_parent_is_final<C: sea_orm::ConnectionTrait + Send + Sync>(
    db: &C,
    parent_id: i64,
    is_final: bool,
) -> Result<()> {
    super::set_derived_is_final(
        db,
        item_type_model::Entity,
        item_type_model::Column::Id,
        item_type_model::Column::IsFinal,
        item_type_model::Column::UpdateTime,
        item_type_model::Column::DelFlag,
        parent_id,
        is_final,
    )
    .await
}

/// 父级 isFinal 重算（Java recalculateItemTypeIsFinal）。
async fn recalc_parent_is_final<C: sea_orm::ConnectionTrait + Send + Sync>(
    db: &C,
    parent_id: i64,
    before_modify: bool,
) -> Result<()> {
    if parent_id <= 0 {
        return Ok(());
    }
    let count = item_type_model::Entity::find_safety()
        .filter(item_type_model::Column::ParentId.eq(parent_id))
        .count(db)
        .await?;
    let target = if before_modify {
        count == 1
    } else {
        count == 0
    };
    set_parent_is_final(db, parent_id, target).await
}

pub async fn do_get_list(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    self_flag: i64,
    payload: ItemTypeListRequest,
) -> Result<CommonResponse<ItemTypeListResponse>> {
    let db = &db.pg_conn;
    // 可见性（Java listItemType 的 hiddenFlagList）：按调用者角色过滤。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let mut query = item_type_model::Entity::find_safety()
        .filter(item_type_model::Column::HiddenFlag.is_in(allowed));
    // Java ItemTypeService.listItemType（ItemTypeService.java:53-80）的
    // typeIdList 口径：self=0（查自身）→ 非空列表原样进 `id IN (...)`（含 -1
    // 也一样，id=-1 不存在 → 空页），null / 空列表 → 空页（total=0）；
    // self=1（查子级）→ 非空列表原样进 `parent_id IN (...)`（不滤负数、不
    // 特判 -1），null / 空列表 → `parent_id IN (-1)`（根分类）。此前 Rust 在
    // self=0 时「含 -1 就不过滤」返回了全量、在 self=1 混用 `[-1, 5]` 时丢掉
    // 5 的子级（评测报告「分类列表过滤」项）。
    //
    // 保留的登记偏离（PR #104 与前端对齐的树契约）：根类型的判定带
    // `parent_id = id`（自指顶层）扩展 —— 前端 typeManager 以 `[-1]` 取根。
    // `self` 只认 Java 的 0 / 1 两个分支（`self.equals(0)` / `self.equals(1)`）；
    // 其它值两个分支都不进，`new Page<>()` 原样返回：total 0、size 10、空页。
    let self_is_children = match self_flag {
        0 => false,
        1 => true,
        _ => {
            return Ok(CommonResponse::new(Ok(ItemTypeListResponse {
                total: 0,
                items: vec![],
                // Java `new Page<>()` 的缺省 size 是 10，不是请求值。
                size: 10,
            })));
        },
    };
    let type_list = payload.type_id_list.clone().unwrap_or_default();
    // `-1` 必须带 i64 后缀：与 `ParentId.eq(<i64 id>)` 等调用点共用 SQL 文本，
    // 而 sqlx 按 SQL 文本缓存预编译语句、命中后不再核对参数类型，宽度不同
    // 会让同一连接上后到的调用一直失败。
    let root_or_self = || {
        sea_orm::Condition::any()
            .add(item_type_model::Column::ParentId.eq(-1i64))
            .add(Expr::col(item_type_model::Column::ParentId).equals(item_type_model::Column::Id))
    };
    if type_list.is_empty() {
        if !self_is_children {
            return Ok(CommonResponse::new(Ok(ItemTypeListResponse {
                total: 0,
                items: vec![],
                // Java 这条分支是 `itemTypePage.setTotal(0L)`，page 仍是构造时的
                // `new Page<>()` → size 固定 10（不随请求 size 变化）。
                size: 10,
            })));
        }
        query = query.filter(root_or_self());
    } else if self_is_children {
        if type_list.contains(&-1) {
            // Java：`parent_id IN (typeIdList 原样)`；此处额外并上自指顶层扩展，
            // 使 `[-1]` / `[-1, 5]` 同时返回根分类（含自指）与 5 的子级。
            query = query.filter(
                sea_orm::Condition::any()
                    .add(item_type_model::Column::ParentId.is_in(type_list))
                    .add(
                        Expr::col(item_type_model::Column::ParentId)
                            .equals(item_type_model::Column::Id),
                    ),
            );
        } else {
            query = query.filter(item_type_model::Column::ParentId.is_in(type_list));
        }
    } else {
        // self=0：Java 原样 `id IN (typeIdList)` —— 不再对 -1 特判跳过滤。
        query = query.filter(item_type_model::Column::Id.is_in(type_list));
    }

    // 分页（Java PageAndTypeSearchDto：current=0、size=10；MyBatis-Plus
    // `size<0` 不拼 LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限封顶，登记偏离）。
    let win = payload.page.resolve();

    let total = query.clone().count(db).await?;
    let mut items = query.limit(win.limit).offset(win.offset).all(db).await?;
    // Java ItemTypeService.listItemType：取到当页记录后按 sortIndex 降序排
    // （内存排序，发生在分页之后，不改变分页结果）。
    items.sort_by_key(|it| std::cmp::Reverse(it.sort_index));
    // Java ItemTypeController.listItemType：对当页记录各调一次 appendUser
    //（creatorId、updaterId）。
    let user_ids = audit_user_ids(&items, |it| it.creator_id, |it| it.updater_id);

    let items_val: Vec<ItemTypeVO> = items
        .into_iter()
        .map(|i| ItemTypeVO {
            version: i.version,
            id: i.id,
            create_time: i.create_time.and_utc().timestamp_millis() as f64,
            update_time: i
                .update_time
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            creator_id: i.creator_id,
            updater_id: i.updater_id,
            name: i.name,
            icon_id: i.icon_id,
            content: i.content,
            parent_id: i.parent_id,
            is_final: i.is_final,
            hidden_flag: i.hidden_flag,
            sort_index: i.sort_index,
        })
        .collect();
    let body = ItemTypeListResponse {
        total: total as i64,
        items: items_val,
        size: win.size,
    };
    let users = super::sys_user_map(db, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(body)).with_users(users))
}

pub async fn do_get_list_all(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
) -> Result<CommonResponse<ItemTypeAllResponse>> {
    // 可见性：list_all 与 list 同口径过滤。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let items = item_type_model::Entity::find_safety()
        .filter(item_type_model::Column::HiddenFlag.is_in(allowed))
        .all(&db.pg_conn)
        .await?;
    // Java ItemTypeController.listItemType（list_all）：同样追加 users。
    let user_ids = audit_user_ids(&items, |it| it.creator_id, |it| it.updater_id);
    let vec = items
        .into_iter()
        .map(|i| ItemTypeVO {
            version: i.version,
            id: i.id,
            create_time: i.create_time.and_utc().timestamp_millis() as f64,
            update_time: i
                .update_time
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            creator_id: i.creator_id,
            updater_id: i.updater_id,
            name: i.name,
            icon_id: i.icon_id,
            content: i.content,
            parent_id: i.parent_id,
            is_final: i.is_final,
            hidden_flag: i.hidden_flag,
            sort_index: i.sort_index,
        })
        .collect();
    let users = super::sys_user_map(&db.pg_conn, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(ItemTypeAllResponse(vec))).with_users(users))
}

// 逻辑删除类型
pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    // Java `deleteItemType` 是 `@Transactional`：子树软删、类型关联清理与父级
    // is_final 重算一起提交或一起回滚，不能留下「父级已删、后代还在」的半棵树。
    //
    // BFS 的读取也必须在事务内：此前先在自动提交连接上一次性读出全部类型做
    // 快照、再开事务按快照逐行软删，读与删之间并发新增的子类型不在快照里，
    // 会留下「父已删、子仍在」的孤儿行。
    let txn = pg.begin().await?;

    // 一次性加载全部未删除类型，BFS 收集自身及全部后代（事务快照内）
    let all = item_type_model::Entity::find_safety().all(&txn).await?;
    let root = all
        .iter()
        .find(|t| t.id == id)
        .ok_or_else(|| DomainError::Business("ItemType not found".into()))?;
    let root_parent_id = root.parent_id;
    let mut children: std::collections::HashMap<i64, Vec<i64>> = std::collections::HashMap::new();
    for t in &all {
        children.entry(t.parent_id).or_default().push(t.id);
    }
    let mut to_delete: Vec<i64> = Vec::new();
    let mut queue: Vec<i64> = vec![id];
    // visited 防环：parent_id 由客户端控制，可构造 A.parent=B、B.parent=A 的环
    // （或自指 parent_id=id），不加去重会无限遍历/无限写库。
    let mut visited: std::collections::HashSet<i64> = std::collections::HashSet::new();
    visited.insert(id);
    while let Some(cur) = queue.pop() {
        to_delete.push(cur);
        if let Some(cs) = children.get(&cur) {
            for c in cs {
                if visited.insert(*c) {
                    queue.push(*c);
                }
            }
        }
    }

    // 写路径可见性对称：删除整棵子树前确认每个节点都在调用者可见集合内。
    for model in &all {
        if to_delete.contains(&model.id) {
            super::ensure_hidden_flag_allowed(&auth, model.hidden_flag as i32)?;
        }
    }
    // 软删自身与所有后代
    for tid in &to_delete {
        if let Some(model) = all.iter().find(|t| t.id == *tid) {
            let mut am: item_type_model::ActiveModel = model.clone().into();
            am.del_flag = Set(true);
            // 审计字段：软删也是修改，设置 update 组
            am.updater_id = Set(Some(auth.info.id));
            item_type_model::Entity::delete_safety(am)?
                .exec(&txn)
                .await?;
        }
    }

    // 清理这些类型下的 item_type_link（软删）
    link_model::Entity::update_many()
        .col_expr(
            link_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(link_model::Column::TypeId.is_in(to_delete.iter().copied()))
        .exec(&txn)
        .await?;

    // is_final 重算：被删类型的父级若再无子级，恢复为末端类型
    refresh_is_final(&txn, root_parent_id).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_item_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

// 新增类型
pub async fn do_add(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: ItemTypeAddRequest,
) -> Result<CommonResponse<i64>> {
    auth.require_non_anonymous()?;
    super::ensure_hidden_flag_allowed(&auth, payload.hidden_flag as i32)?;
    if payload.parent_id > 0 {
        // 父级必须存在且可见（round-9 P2）：库层已无外键，查不到时静默放行会写出
        // 孤儿类型（任何列表都不可达）。
        let Some(parent) = item_type_model::Entity::find_safety_by_id(payload.parent_id)
            .one(&db.pg_conn)
            .await?
        else {
            return Err(DomainError::Business("父级类型不存在".into()).into());
        };
        super::ensure_hidden_flag_allowed(&auth, parent.hidden_flag as i32)?;
    }
    let now = chrono::Utc::now().naive_utc();
    // name 在逻辑上为必填
    let name = payload
        .name
        .ok_or_else(|| DomainError::Business("name required".into()))?;

    let sort_index = payload
        .sort_index
        .unwrap_or(0)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;

    let icon_id =
        resolve_icon_id(&db.pg_conn, payload.icon_id, payload.icon_tag.as_deref()).await?;

    // Java ItemTypeService.addItemType:128-129 恒 `.withIsFinal(true)`：新建节点
    // 尚未有子级，无论是否根分类必为末端（与 icon_type::do_add / area::do_add 同口径）。
    let is_final = true;

    let active = item_type_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),

        icon_id: Set(icon_id),
        name: Set(name),
        content: Set(payload.content),
        parent_id: Set(payload.parent_id),
        is_final: Set(is_final),
        hidden_flag: Set(payload.hidden_flag),
        sort_index: Set(sort_index),
    };

    // Java `addItemType` 是 `@Transactional`：类型行与父级末端标志一起提交。
    let txn = db.pg_conn.begin().await?;
    let res = active.insert(&txn).await?;
    // 父级新增子级后不再是末端类型
    refresh_is_final(&txn, payload.parent_id).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_item_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "ItemBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(res.id)))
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
