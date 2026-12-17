use anyhow::Result;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    QueryOrder, QuerySelect, TransactionTrait,
    prelude::*,
};

use std::collections::HashSet;

use _database::{
    DatabaseConnectionMap,
    models::{
        area::area as area_model, area::item_area_public as iap_model, item::item as item_model,
        marker::marker as marker_model, marker::marker_item_link as mil_model,
    },
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        AreaAddRequest, AreaListRequest, AreaListResponse, AreaUpdateRequest, AreaVO,
        wrapper::CommonResponse,
    },
};

/// 地区相关业务错误文案（Java `AreaService` 原文）。
const ERR_AREA_NOT_FOUND: &str = "地区不存在";
const ERR_PARENT_REQUIRED: &str = "父节点不能为空";
const ERR_PARENT_INVALID: &str = "指定的父节点无效";
const ERR_NAME_REQUIRED: &str = "地区名称不能为空";
const ERR_CODE_REQUIRED: &str = "地区代码不能为空";

/// 去掉首尾空白后的非空文本；全空白视为 None（Java `StrUtil.isBlank`）。
fn non_blank(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|trimmed| !trimmed.is_empty())
}

/// Java `createArea` / `updateArea` 共用的父节点校验（判定顺序与文案一致）：
/// `parentId` 缺省 / null →「父节点不能为空」；`parentId` 等于地区自身 id
/// （自己挂到自己下面）→「指定的父节点无效」。返回通过校验的父节点 ID。
fn guard_parent_id(parent_id: Option<i64>, id: Option<i64>) -> Result<i64> {
    let Some(parent_id) = parent_id else {
        return Err(DomainError::Business(ERR_PARENT_REQUIRED.into()).into());
    };
    if id == Some(parent_id) {
        return Err(DomainError::Business(ERR_PARENT_INVALID.into()).into());
    }
    Ok(parent_id)
}

/// Java `guardAreaFields`：name 与 code 不能为空白；content 空白值归一化为
/// 空字符串（非空白原样保留）。返回 `(name, code, content)`。
fn guard_area_fields(req: &AreaAddRequest) -> Result<(String, String, String)> {
    let name = non_blank(req.name.as_deref())
        .ok_or_else(|| DomainError::Business(ERR_NAME_REQUIRED.into()))?
        .to_string();
    let code = non_blank(req.code.as_deref())
        .ok_or_else(|| DomainError::Business(ERR_CODE_REQUIRED.into()))?
        .to_string();
    // Java StrUtil.blankToDefault(content, "")：仅空白值归一化，非空白不裁剪
    let content = match non_blank(req.content.as_deref()) {
        Some(_) => req.content.clone().unwrap_or_default(),
        None => String::new(),
    };
    Ok((name, code, content))
}

/// 数据库行 → 前端 VO（列表与单个地区共用）。
fn area_to_vo(it: &area_model::Model) -> AreaVO {
    AreaVO {
        version: it.version,
        id: it.id,
        create_time: it.create_time.and_utc().timestamp_millis() as f64,
        update_time: it
            .update_time
            .map(|dt| dt.and_utc().timestamp_millis() as f64),
        creator_id: it.creator_id,
        updater_id: it.updater_id,
        name: it.name.clone(),
        code: it.code.clone(),
        content: it.content.clone(),
        icon_id: it.icon_id,
        parent_id: it.parent_id,
        is_final: it.is_final,
        hidden_flag: it.hidden_flag,
        sort_index: it.sort_index,
        special_flag: it.special_flag,
    }
}

/// Java `listArea` 的排序：`sorted(Comparator.comparing(AreaDto::getSortIndex).reversed())`
/// ——按 sortIndex 降序；`Stream.sorted` 是稳定排序，同值保持查询顺序
/// （本实现以 id 升序作为查询顺序）。
fn sort_by_sort_index_desc(items: &mut [area_model::Model]) {
    // sort_by_key 同样是稳定排序：sortIndex 相同的地区保持查询顺序。
    items.sort_by_key(|area| std::cmp::Reverse(area.sort_index));
}

/// 新增地区（Java `createArea`）
pub async fn do_add(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: AreaAddRequest,
) -> Result<CommonResponse<i64>> {
    auth.require_non_anonymous()?;
    super::ensure_hidden_flag_allowed(&auth, payload.hidden_flag.unwrap_or_default() as i32)?;
    let map = db;
    let db = &db.pg_conn;
    let now = chrono::Utc::now().naive_utc();
    let parent_id = guard_parent_id(payload.parent_id, payload.id)?;
    let (name, code, content) = guard_area_fields(&payload)?;

    // 缺省 / null 的可空字段按 Java「INSERT 省略 null 列 → 数据库默认值」落库：
    // icon_id / hidden_flag / sort_index / special_flag 默认均为 0。
    // 父级必须存在（round-10 复检 N-02）：库层没有外键，查不到就放行会写出
    // 父级悬空的孤儿地区，前端按 parent 组装树时整枝丢失。
    if parent_id > 0 {
        match area_model::Entity::find_safety_by_id(parent_id)
            .one(db)
            .await?
        {
            Some(parent) => {
                super::ensure_hidden_flag_allowed(&auth, parent.hidden_flag as i32)?;
            },
            None => return Err(DomainError::Business("父级地区不存在".into()).into()),
        }
    }

    let icon_id = resolve_icon_id(
        db,
        payload.icon_id.unwrap_or(0),
        payload.icon_tag.as_deref(),
    )
    .await?;

    let active = area_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),

        name: Set(name),
        code: Set(Some(code)),
        content: Set(Some(content)),
        icon_id: Set(icon_id),
        parent_id: Set(parent_id),
        // Java createArea：新地区恒为末端（客户端传入的 isFinal 被忽略）。
        is_final: Set(true),
        hidden_flag: Set(payload.hidden_flag.unwrap_or_default()),
        sort_index: Set(payload.sort_index.unwrap_or(0)),
        special_flag: Set(payload.special_flag.unwrap_or(0)),
    };

    let res = {
        // Java `createArea` 是 `@Transactional`：地区行、公共物品复制与父级末端标志
        // 一起提交或一起回滚。
        let txn = db.begin().await?;
        let res = active.insert(&txn).await?;
        // Java createArea：把公共物品（`item_area_public` 标记的 item）复制进新地区。
        copy_public_items_into_area(&txn, auth.info.id, res.id).await?;
        // Java createArea：父级（>0）因新增子级不再是末端。
        set_parent_is_final(&txn, parent_id, false).await?;
        txn.commit().await?;
        res
    };
    // 地区的 flag / is_final / 层级都参与 item_doc 与 marker_doc 的分组键，
    // 新增地区（含复制公共物品）必须让档案缓存失效，否则其它副本在 TTL 内
    // 继续下发旧分组。
    super::binary_doc::invalidate_doc_cache(map).await;
    Ok(CommonResponse::new(Ok(res.id)))
}

/// Java `createArea` 的「插入公共物品」：`item_area_public` 标记的每个未删除
/// 物品在新地区复制一行，审计字段记为本次操作（与 `copy` 端点同口径）。
/// 与 Java 一致，只复制物品行本身，不复制类型关联。
async fn copy_public_items_into_area<C: sea_orm::ConnectionTrait + Send + Sync>(
    db: &C,
    operator_id: i64,
    area_id: i64,
) -> Result<()> {
    let common_ids: Vec<i64> = iap_model::Entity::find_safety()
        .select_only()
        .column(iap_model::Column::ItemId)
        .into_tuple()
        .all(db)
        .await?;
    if common_ids.is_empty() {
        return Ok(());
    }
    let items = item_model::Entity::find_safety()
        .filter(item_model::Column::Id.is_in(common_ids))
        .all(db)
        .await?;
    let now = chrono::Utc::now().naive_utc();
    let copies: Vec<item_model::ActiveModel> = items
        .into_iter()
        .map(|item| {
            let mut am: item_model::ActiveModel = item.into();
            // 复制为新行：IDENTITY 列走自增。
            am.id = NotSet;
            am.area_id = Set(area_id);
            am.create_time = Set(now);
            am.update_time = Set(Some(now));
            am.version = Set(0);
            am.creator_id = Set(Some(operator_id));
            am.updater_id = Set(Some(operator_id));
            am
        })
        .collect();
    if copies.is_empty() {
        return Ok(());
    }
    item_model::Entity::insert_many(copies).exec(db).await?;
    Ok(())
}

/// 更新地区（Java `updateArea`）
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: AreaUpdateRequest,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let parent_id = guard_parent_id(payload.parent_id, payload.id)?;
    let (name, code, content) = guard_area_fields(&payload)?;
    let map = db;
    let db = &db.pg_conn;
    // Java：id 缺省 / 地区不存在时 selectOne 返回 null，随后 NPE → HTTP 500；
    // 本实现不复制该崩溃，统一按「地区不存在」返回。
    let Some(id) = payload.id else {
        return Err(DomainError::Business(ERR_AREA_NOT_FOUND.into()).into());
    };
    let item = area_model::Entity::find_safety_by_id(id)
        .one(db)
        .await?
        .ok_or_else(|| DomainError::Business(ERR_AREA_NOT_FOUND.into()))?;
    super::ensure_hidden_flag_allowed(&auth, item.hidden_flag as i32)?;

    // 乐观锁（Java AreaService.updateArea:199-201 + @Version）：
    // 携带 version 时按客户端版本做条件更新，不等时返回 data:false 且不写库；
    // 未携带 version 时沿用库内当前版本并走严格校验（避免并发丢更新）。
    if let Some(v) = payload.version
        && v != item.version
    {
        return Ok(CommonResponse::new(Ok(false)));
    }

    // 父级必须存在（round-10 复检 N-02）：`creates_parent_cycle` 对「父级
    // 不存在」返回 false（它只查得到的关系），不先挡就会写出孤儿地区。
    // 父级未变时跳过：存量「父级已被软删」的孤儿地区仍能改其他字段（N-17）。
    if parent_id > 0
        && parent_id != item.parent_id
        && area_model::Entity::find_safety_by_id(parent_id)
            .one(db)
            .await?
            .is_none()
    {
        return Err(DomainError::Business("父级地区不存在".into()).into());
    }

    // 父子环防护：Java 只挡自指，这里额外挡「把地区挂到自己的后代下」。
    // 读路径 list_descendants 有 seen 去重不会死循环，但写路径放过去就会在
    // 库里留下环，之后任何「沿 parent 上溯」的逻辑都得靠防环兜底。
    if super::creates_parent_cycle(
        db,
        area_model::Entity,
        area_model::Column::Id,
        area_model::Column::ParentId,
        area_model::Column::DelFlag,
        id,
        parent_id,
    )
    .await?
    {
        return Err(
            DomainError::Business("不能把地区移动到自己的子地区下，会造成父子环".into()).into(),
        );
    }

    // Java `updateArea` 是 `@Transactional`：新旧父级的末端标志、本地区行（含
    // 乐观锁拒绝）要么一起生效、要么一起回滚，不能出现「父级标志已改、地区没挪」。
    let txn = db.begin().await?;
    // Java updateArea：父级变化时，新父级不再是末端；旧父级按**修改前**的
    // 子级数量重算（recalculateAreaIsFinal(parentId, beforeModify = true)）：
    // 此刻本地区还挂在旧父级下，所以「修改前只剩这一个子级」才会在挪走后
    // 重新成为末端。此前这里按「修改后无子级」判定，而计数发生在本地区
    // 挪走之前，唯一的子级被挪走后旧父级永远不会恢复成末端。
    let old_parent_id = item.parent_id;
    if old_parent_id != parent_id {
        set_parent_is_final(&txn, parent_id, false).await?;
        let old_parent_becomes_leaf = child_count(&txn, old_parent_id).await? == 1;
        set_parent_is_final(&txn, old_parent_id, old_parent_becomes_leaf).await?;
    }

    let mut am: area_model::ActiveModel = item.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(auth.info.id));
    if let Some(v) = payload.version {
        am.version = Set(v);
    }
    am.name = Set(name);
    am.code = Set(Some(code));
    am.content = Set(Some(content));
    // Java `BeanUtils.copyNotNull(dto, entity)`：请求里缺省 / null 的字段保持
    // 库中原值（不会被默认值 0 覆盖）；iconId 仅在显式提交时解析落库。
    if let Some(icon_id) = payload.icon_id {
        am.icon_id = Set(resolve_icon_id(&txn, icon_id, payload.icon_tag.as_deref()).await?);
    }
    am.parent_id = Set(parent_id);
    // Java updateAreaIsFinal(area)：本地区是否末端按子级数量重算，
    // 客户端传入的 isFinal 被忽略。
    am.is_final = Set(is_leaf(&txn, id).await?);
    if let Some(hidden_flag) = payload.hidden_flag {
        super::ensure_hidden_flag_allowed(&auth, hidden_flag as i32)?;
        am.hidden_flag = Set(hidden_flag);
    }
    if let Some(sort_index) = payload.sort_index {
        am.sort_index = Set(sort_index);
    }
    if let Some(special_flag) = payload.special_flag {
        am.special_flag = Set(special_flag);
    }

    match area_model::Entity::update_safety(am)?
        .exec_without_returning(&txn)
        .await
    {
        Ok(_) => {},
        // 并发窗口下客户端 version 过期：事务随函数返回自动回滚（含父级 is_final），
        // 返回 data:false 对齐 Java `areaMapper.updateById(area) == 1`。
        Err(sea_orm::DbErr::RecordNotUpdated) if payload.version.is_some() => {
            return Ok(CommonResponse::new(Ok(false)));
        },
        Err(sea_orm::DbErr::RecordNotUpdated) => {
            return Err(DomainError::Business("数据已更新，请刷新后重试".into()).into());
        },
        Err(err) => return Err(err.into()),
    }
    txn.commit().await?;
    // 地区 update 会改 flag / is_final / parentId，全部参与档案分组。
    super::binary_doc::invalidate_doc_cache(map).await;
    Ok(CommonResponse::new(Ok(true)))
}

/// 地区的未删除子级数量。
async fn child_count<C: sea_orm::ConnectionTrait>(db: &C, area_id: i64) -> Result<u64> {
    area_model::Entity::find_safety()
        .filter(area_model::Column::ParentId.eq(area_id))
        .count(db)
        .await
        .map_err(Into::into)
}

/// 该地区是否为末端（无未删除子级）。Java updateAreaIsFinal(area) 的判定。
async fn is_leaf<C: sea_orm::ConnectionTrait>(db: &C, area_id: i64) -> Result<bool> {
    Ok(child_count(db, area_id).await? == 0)
}

/// Java updateAreaIsFinal(parentId, isFinal)：直接设置地区（父级）的末端标志。
/// parentId <= 0（如根级 -1）表示无父级，跳过。
/// 实现统一见 super::set_derived_is_final。
async fn set_parent_is_final<C: sea_orm::ConnectionTrait>(
    db: &C,
    parent_id: i64,
    is_final: bool,
) -> Result<()> {
    super::set_derived_is_final(
        db,
        area_model::Entity,
        area_model::Column::Id,
        area_model::Column::IsFinal,
        area_model::Column::UpdateTime,
        area_model::Column::DelFlag,
        parent_id,
        is_final,
    )
    .await
}

/// Java recalculateAreaIsFinal：按剩余非删除子级数量重算末端标志。
async fn recalc_is_final<C: sea_orm::ConnectionTrait>(db: &C, area_id: i64) -> Result<()> {
    set_parent_is_final(db, area_id, is_leaf(db, area_id).await?).await
}

/// 列表查询的可见性基座（Java `hiddenFlagList` 过滤 + 逻辑删除过滤）：
/// 按调用者角色可见的 hiddenFlag 集合过滤，无此过滤时隐藏/测试服地区会
/// 泄露给普通用户。`data_level` 为本实现的数据级过滤参数（与 marker 域的
/// hiddenFlagList 过滤一致，让客户端按 normal / insider 数据级请求地区列表）。
fn visible_areas(
    data_level: Option<_utils::types::HiddenFlag>,
    allowed: &[i32],
) -> sea_orm::Select<area_model::Entity> {
    let mut query = area_model::Entity::find_safety()
        .filter(area_model::Column::HiddenFlag.is_in(allowed.to_vec()));
    if let Some(hidden_flag) = data_level {
        query = query.filter(area_model::Column::HiddenFlag.eq(hidden_flag));
    }
    query
}

/// Java `listArea` 的遍历分支：从 `root` 出发逐层取子地区（每层都带可见性
/// 过滤——上级不可见时整棵子树同样不可达），直到没有新的子级。以 `seen`
/// 记录已入列的地区：每个地区只返回一次，脏数据里的父子环（含指向自己的
/// 根）不会让遍历死循环（Java 会挂死），也不会把同一地区重复追加。
async fn list_descendants<F>(
    db: &sea_orm::DatabaseConnection,
    base: &F,
    root: i64,
) -> Result<Vec<area_model::Model>>
where
    // 泛型而非 `&dyn Fn`：具体闭包类型的引用才能让持有它的异步状态机
    // 保持 Send（axum handler 的 Future 约束）。
    F: Fn() -> sea_orm::Select<area_model::Entity>,
{
    let mut result = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    let mut frontier: Vec<i64> = vec![root];
    while !frontier.is_empty() {
        let level = base()
            .filter(area_model::Column::ParentId.is_in(&frontier))
            .order_by_asc(area_model::Column::Id)
            .all(db)
            .await?;
        frontier.clear();
        for area in level {
            if seen.insert(area.id) {
                frontier.push(area.id);
                result.push(area);
            }
        }
    }
    Ok(result)
}

// 列表
pub async fn do_list(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: AreaListRequest,
) -> Result<CommonResponse<AreaListResponse>> {
    let db = &db.pg_conn;
    // 可见性（Java getAreaList 的 hiddenFlagList）：按调用者角色过滤，
    // 无此过滤时隐藏/测试服地区会泄露给普通用户。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    let base = || visible_areas(payload.hidden_flag, &allowed);
    // Java：parentId 缺省按 -1（根）处理。
    let root = payload.parent_id.unwrap_or(-1);

    let mut items = match payload.is_traverse {
        // 递归遍历：root 的全部后代（root 自身不含在结果里）
        Some(true) => list_descendants(db, &base, root).await?,
        // 非递归：仅直接子级（parent_id 精确等于 root，含 -1 的根地区）
        Some(false) => {
            base()
                .filter(area_model::Column::ParentId.eq(root))
                .order_by_asc(area_model::Column::Id)
                .all(db)
                .await?
        },
        // isTraverse 缺省：Java 对 null 直接 NPE（HTTP 500），本实现不复制该
        // 崩溃，沿用旧行为——不按父级过滤、返回调用者可见的全部地区
        // （parentId > 0 时仍按直接子级过滤，前端 area store 固定传
        // { parentId: -1, isTraverse: true }，不受此分支影响）。
        None => {
            let query = match payload.parent_id.filter(|p| *p > 0) {
                Some(parent) => base()
                    .filter(area_model::Column::ParentId.eq(parent))
                    .order_by_asc(area_model::Column::Id),
                None => base().order_by_asc(area_model::Column::Id),
            };
            query.all(db).await?
        },
    };
    sort_by_sort_index_desc(&mut items);

    // users 字典（Java UserAppenderService.appendUser ×2）：列表内全部地区的
    // 创建人 + 更新人。
    let mut user_ids: HashSet<i64> = HashSet::new();
    let mut ret = Vec::with_capacity(items.len());
    for it in &items {
        user_ids.extend(it.creator_id);
        user_ids.extend(it.updater_id);
        ret.push(area_to_vo(it));
    }
    let users = super::sys_user_map(db, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(AreaListResponse(ret))).with_users(users))
}

// 获取单个
pub async fn do_get(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    area_id: i64,
) -> Result<CommonResponse<AreaVO>> {
    let db = &db.pg_conn;
    let item = area_model::Entity::find_safety_by_id(area_id)
        .one(db)
        .await?
        .ok_or_else(|| DomainError::Business(ERR_AREA_NOT_FOUND.into()))?;
    // 可见性：不可见 flag 的地区对调用者如同不存在（Java getArea 的
    // hiddenFlagList 过滤同口径）。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    if !allowed.contains(&(item.hidden_flag as i32)) {
        return Err(DomainError::Business(ERR_AREA_NOT_FOUND.into()).into());
    }
    // users 字典（Java UserAppenderService.appendUser ×2）：创建人 + 更新人。
    let mut user_ids: HashSet<i64> = HashSet::new();
    user_ids.extend(item.creator_id);
    user_ids.extend(item.updater_id);
    let users = super::sys_user_map(db, &user_ids, auth.info.role_id).await?;
    let vo = area_to_vo(&item);
    Ok(CommonResponse::new(Ok(vo)).with_users(users))
}

// 删除（软删除，递归子树并级联物品/点位，Java AreaService.deleteArea:210-233 同语义）
pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    area_id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    let item = area_model::Entity::find_safety_by_id(area_id)
        .one(pg)
        .await?
        .ok_or_else(|| DomainError::Business(ERR_AREA_NOT_FOUND.into()))?;
    super::ensure_hidden_flag_allowed(&auth, item.hidden_flag as i32)?;
    let parent_area_id = item.parent_id;

    // Java `AreaService.deleteArea` 标注 `@Transactional`：子树地区、其下物品、
    // 点位关联、独占点位以及父级 is_final 重算必须在同一事务内一起提交或回滚，
    // 中途失败不可留下删了一半的状态。
    let txn = pg.begin().await?;
    let now = chrono::Utc::now().naive_utc();
    // 逐层删除子树（visited 防脏数据父子环死循环）：先软删本层地区与其中物品/点位，
    // 再找下一层未删除子地区。
    let mut visited: HashSet<i64> = HashSet::new();
    visited.insert(area_id);
    let mut now_ids: Vec<i64> = vec![area_id];
    while !now_ids.is_empty() {
        // 软删前检查本层及其后代等级：不可见子树（如隐藏 Beta 子地区）不能被
        // 经由可见父地区级联删除。
        for area in area_model::Entity::find_safety()
            .filter(area_model::Column::Id.is_in(&now_ids))
            .all(&txn)
            .await?
        {
            super::ensure_hidden_flag_allowed(&auth, area.hidden_flag as i32)?;
        }
        // 软删本层地区
        area_model::Entity::update_many()
            .col_expr(area_model::Column::DelFlag, Expr::value(true))
            .col_expr(
                area_model::Column::UpdaterId,
                Expr::value(Some(auth.info.id)),
            )
            .col_expr(area_model::Column::UpdateTime, Expr::value(Some(now)))
            .filter(area_model::Column::DelFlag.eq(false))
            .filter(area_model::Column::Id.is_in(&now_ids))
            .exec(&txn)
            .await?;
        delete_marker_and_item_in_area(&txn, &auth, now, &now_ids).await?;
        let next_ids: Vec<i64> = area_model::Entity::find_safety()
            .filter(area_model::Column::ParentId.is_in(&now_ids))
            .select_only()
            .column(area_model::Column::Id)
            .into_tuple::<i64>()
            .all(&txn)
            .await?;
        now_ids = next_ids
            .into_iter()
            .filter(|id| visited.insert(*id))
            .collect();
    }

    // Java deleteArea 收尾：重算父级 isFinal（无剩余子级 → 叶子）
    recalc_is_final(&txn, parent_area_id).await?;
    txn.commit().await?;
    // 级联软删会移除物品与点位，并改动父级 is_final——档案分组随之变化。
    super::binary_doc::invalidate_doc_cache(db).await;
    Ok(CommonResponse::new(Ok(true)))
}

/// Java deleteMarkerAndItemInArea 同语义：删除地区内的物品，以及只关联到
/// 这些物品的点位（仍关联其他地区物品的点位保留）。与 Java 不同的是删除
/// 物品时按 itemIdList（Java 原样复刻会把 areaIdList 当 itemIdList 用）。
async fn delete_marker_and_item_in_area<C: sea_orm::ConnectionTrait + Send + Sync>(
    db: &C,
    auth: &AuthInfo,
    now: chrono::NaiveDateTime,
    area_ids: &[i64],
) -> Result<()> {
    let operator_id = auth.info.id;
    let items = item_model::Entity::find_safety()
        .filter(item_model::Column::AreaId.is_in(area_ids.to_vec()))
        .all(db)
        .await?;
    for item in &items {
        super::ensure_hidden_flag_allowed(auth, item.hidden_flag as i32)?;
    }
    let item_ids: Vec<i64> = items.iter().map(|item| item.id).collect();
    if item_ids.is_empty() {
        return Ok(());
    }
    // 软删物品
    item_model::Entity::update_many()
        .col_expr(item_model::Column::DelFlag, Expr::value(true))
        .col_expr(
            item_model::Column::UpdaterId,
            Expr::value(Some(operator_id)),
        )
        .col_expr(item_model::Column::UpdateTime, Expr::value(Some(now)))
        .filter(item_model::Column::DelFlag.eq(false))
        .filter(item_model::Column::Id.is_in(&item_ids))
        .exec(db)
        .await?;

    // 受影响的点位
    let marker_ids: Vec<i64> = mil_model::Entity::find_safety()
        .filter(mil_model::Column::ItemId.is_in(&item_ids))
        .select_only()
        .column(mil_model::Column::MarkerId)
        .into_tuple::<i64>()
        .all(db)
        .await?;
    if marker_ids.is_empty() {
        return Ok(());
    }
    // 删除这些物品的点位-物品关联
    mil_model::Entity::update_many()
        .col_expr(mil_model::Column::DelFlag, Expr::value(true))
        .col_expr(mil_model::Column::UpdaterId, Expr::value(Some(operator_id)))
        .col_expr(mil_model::Column::UpdateTime, Expr::value(Some(now)))
        .filter(mil_model::Column::DelFlag.eq(false))
        .filter(mil_model::Column::ItemId.is_in(&item_ids))
        .exec(db)
        .await?;
    // 仍关联其他（未删除）物品的点位保留，其余软删
    let surviving: Vec<i64> = mil_model::Entity::find_safety()
        .filter(mil_model::Column::MarkerId.is_in(&marker_ids))
        .select_only()
        .column(mil_model::Column::MarkerId)
        .into_tuple::<i64>()
        .all(db)
        .await?;
    let surviving: std::collections::HashSet<i64> = surviving.into_iter().collect();
    let to_delete: Vec<i64> = marker_ids
        .iter()
        .copied()
        .filter(|mid| !surviving.contains(mid))
        .collect();
    if !to_delete.is_empty() {
        for marker in marker_model::Entity::find_safety()
            .filter(marker_model::Column::Id.is_in(&to_delete))
            .all(db)
            .await?
        {
            super::ensure_hidden_flag_allowed(auth, marker.hidden_flag as i32)?;
        }
        marker_model::Entity::update_many()
            .col_expr(marker_model::Column::DelFlag, Expr::value(true))
            .col_expr(
                marker_model::Column::UpdaterId,
                Expr::value(Some(operator_id)),
            )
            .col_expr(marker_model::Column::UpdateTime, Expr::value(Some(now)))
            .filter(marker_model::Column::DelFlag.eq(false))
            .filter(marker_model::Column::Id.is_in(&to_delete))
            .exec(db)
            .await?;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn business_message(err: anyhow::Error) -> String {
        match err.downcast_ref::<DomainError>() {
            Some(DomainError::Business(message)) => message.clone(),
            _ => panic!("expected a business error, got {err:?}"),
        }
    }

    /// 从 JSON 请求体构造请求模型（解析失败即测试失败）。
    fn request(body: serde_json::Value) -> AreaAddRequest {
        serde_json::from_value(body).expect("request body must parse")
    }

    fn area(id: i64, sort_index: i32) -> area_model::Model {
        let now = chrono::Utc::now().naive_utc();
        area_model::Model {
            version: 1,
            id,
            create_time: now,
            update_time: None,
            creator_id: None,
            updater_id: None,
            del_flag: false,
            name: format!("area-{id}"),
            code: None,
            content: None,
            icon_id: 0,
            parent_id: -1,
            is_final: true,
            hidden_flag: _utils::types::HiddenFlag::Visible,
            sort_index,
            special_flag: 0,
        }
    }

    /// Java createArea / updateArea 的父节点守卫：缺省 →「父节点不能为空」，
    /// 自环 →「指定的父节点无效」，判定顺序与文案逐字一致。
    #[test]
    fn parent_id_guard_matches_java_messages_and_order() {
        assert_eq!(
            business_message(guard_parent_id(None, None).unwrap_err()),
            "父节点不能为空"
        );
        // parentId 与自身 id 相同（自己挂到自己下面）
        assert_eq!(
            business_message(guard_parent_id(Some(7), Some(7)).unwrap_err()),
            "指定的父节点无效"
        );
        // id 缺省 / 不同 → 通过；根级哨兵 -1 与 0 只是普通的父节点值
        assert_eq!(guard_parent_id(Some(-1), None).unwrap(), -1);
        assert_eq!(guard_parent_id(Some(0), None).unwrap(), 0);
        assert_eq!(guard_parent_id(Some(7), Some(8)).unwrap(), 7);
    }

    /// Java guardAreaFields：name / code 不能为空白，content 空白归一化为空串。
    #[test]
    fn area_fields_guard_matches_java() {
        // name 缺省 / 空白 →「地区名称不能为空」（先于 code 校验）
        assert_eq!(
            business_message(guard_area_fields(&request(serde_json::json!({}))).unwrap_err()),
            "地区名称不能为空"
        );
        assert_eq!(
            business_message(
                guard_area_fields(&request(serde_json::json!({"name": "  "}))).unwrap_err()
            ),
            "地区名称不能为空"
        );
        // code 缺省 / 空白 →「地区代码不能为空」
        assert_eq!(
            business_message(
                guard_area_fields(&request(serde_json::json!({"name": "n"}))).unwrap_err()
            ),
            "地区代码不能为空"
        );
        assert_eq!(
            business_message(
                guard_area_fields(&request(serde_json::json!({"name": "n", "code": ""})))
                    .unwrap_err()
            ),
            "地区代码不能为空"
        );
        // 通过：name / code 裁剪首尾空白；content 空白 / null → 空串
        assert_eq!(
            guard_area_fields(&request(serde_json::json!({
                "name": " n ", "code": " c ", "content": "  "
            })))
            .unwrap(),
            ("n".to_string(), "c".to_string(), String::new())
        );
        assert_eq!(
            guard_area_fields(&request(serde_json::json!({
                "name": "n", "code": "c", "content": null
            })))
            .unwrap()
            .2,
            ""
        );
        // 非空白 content 原样保留（Java blankToDefault 不裁剪）
        assert_eq!(
            guard_area_fields(&request(serde_json::json!({
                "name": "n", "code": "c", "content": " keep "
            })))
            .unwrap()
            .2,
            " keep "
        );
    }

    /// Java listArea：按 sortIndex 降序的稳定排序（同值保持原顺序）。
    #[test]
    fn list_order_is_sort_index_desc_and_stable() {
        let mut items = vec![area(1, 0), area(2, 5), area(3, 5), area(4, 1), area(5, -3)];
        sort_by_sort_index_desc(&mut items);
        let ids: Vec<i64> = items.iter().map(|a| a.id).collect();
        assert_eq!(ids, vec![2, 3, 4, 1, 5]);
    }
}
