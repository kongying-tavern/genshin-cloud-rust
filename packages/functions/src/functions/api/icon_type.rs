use anyhow::Result;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait, QueryFilter, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::DatabaseConnectionMap;
use _database::models::icon::{icon_type as icon_type_model, icon_type_link as itl_model};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        IconTypeAddRequest, IconTypeUpdateRequest, audit_user_ids,
        icon_type::{IconTypeListRequest, IconTypeListResponse, IconTypeVO},
        wrapper::CommonResponse,
    },
};

/// Java `IconTypeService` 同文案：禁止自身父子（含 `Objects.equals(null, null)`）。
fn check_id_parent(id: Option<i64>, parent_id: Option<i64>) -> Result<()> {
    if id == parent_id {
        return Err(
            DomainError::Business("图标类型ID不允许与父ID相同，会造成自身父子".into()).into(),
        );
    }
    Ok(())
}

/// 父级存在（id > 0）时直接设置 isFinal（Java updateIconTypeIsFinal）。
/// 实现统一见 super::set_derived_is_final；失败向上传播（调用方在事务内，
/// 重算失败必须回滚，不能再静默吞掉）。
async fn set_parent_is_final<C: sea_orm::ConnectionTrait>(
    db: &C,
    parent_id: i64,
    is_final: bool,
) -> Result<()> {
    super::set_derived_is_final(
        db,
        icon_type_model::Entity,
        icon_type_model::Column::Id,
        icon_type_model::Column::IsFinal,
        icon_type_model::Column::UpdateTime,
        icon_type_model::Column::DelFlag,
        parent_id,
        is_final,
    )
    .await
}

/// 父级 isFinal 重算（Java recalculateIconTypeIsFinal）：
/// 剩余子级数 == (before_modify ? 1 : 0) 时置 true，否则 false。
async fn recalc_parent_is_final<C: sea_orm::ConnectionTrait>(
    db: &C,
    parent_id: i64,
    before_modify: bool,
) -> Result<()> {
    if parent_id <= 0 {
        return Ok(());
    }
    let count = icon_type_model::Entity::find_safety()
        .filter(icon_type_model::Column::ParentId.eq(parent_id))
        .count(db)
        .await?;
    let target = if before_modify {
        count == 1
    } else {
        count == 0
    };
    set_parent_is_final(db, parent_id, target).await
}

// 更新图标类型（Java IconTypeService.updateIconType:111-137：自环校验 + 父级 isFinal 联动 + 自身重算）
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: IconTypeUpdateRequest,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    check_id_parent(payload.id, payload.base.parent_id)?;

    let Some(id) = payload.id else {
        // Java：id 为空且与 parentId 不等时 selectOne 返回 null → data:false
        return Ok(CommonResponse::new(Ok(false)));
    };
    let Some(item) = icon_type_model::Entity::find_safety_by_id(id)
        .one(pg)
        .await?
    else {
        // Java：实体不存在返回 false（HTTP 200 + R{data:false}）
        return Ok(CommonResponse::new(Ok(false)));
    };

    // 乐观锁（Java IconTypeService.updateIconType:133-136 忽略 updateById 影响行数
    // 静默返回 true；本实现保留严格业务错误「数据已更新，请刷新后重试」，避免静默丢更新）。
    if let Some(v) = payload.version
        && v != item.version
    {
        return Err(DomainError::Business("数据已更新，请刷新后重试".into()).into());
    }

    // 父级必须存在（round-10 复检 N-02）：`creates_parent_cycle` 对不存在的
    // 父级返回 false，不先挡就会把分类挂到悬空 parent 上。
    if let Some(new_parent_id) = payload.base.parent_id
        && new_parent_id > 0
        && icon_type_model::Entity::find_safety_by_id(new_parent_id)
            .one(pg)
            .await?
            .is_none()
    {
        return Err(DomainError::Business("父级类型不存在".into()).into());
    }

    // 父子环防护：Java 只挡自指，这里额外挡「挂到自己的后代下」。
    if let Some(new_parent_id) = payload.base.parent_id
        && super::creates_parent_cycle(
            pg,
            icon_type_model::Entity,
            icon_type_model::Column::Id,
            icon_type_model::Column::ParentId,
            icon_type_model::Column::DelFlag,
            id,
            new_parent_id,
        )
        .await?
    {
        return Err(DomainError::Business(
            "不能把图标类型移动到自己的子类型下，会造成父子环".into(),
        )
        .into());
    }

    // Java `updateIconType` 是 `@Transactional`：新旧父级末端标志与本类型行一起
    // 提交或回滚。
    let txn = pg.begin().await?;
    // 父级显式变更时联动新旧父级的末端标志（parentId 缺省时保持原父级不动）
    if let Some(new_parent_id) = payload.base.parent_id
        && item.parent_id != new_parent_id
    {
        set_parent_is_final(&txn, new_parent_id, false).await?;
        recalc_parent_is_final(&txn, item.parent_id, true).await?;
    }

    let mut am: icon_type_model::ActiveModel = item.into();
    // 审计字段（Java MybatisPlusMetaObjectHandler.updateFill）：修改时设置 update 组
    am.updater_id = Set(Some(auth.info.id));
    if let Some(v) = payload.version {
        am.version = Set(v);
    }
    // Java BeanUtils.copyNotNull：缺省 / null 的 name 与 parentId 保持库中原值
    if let Some(name) = payload.base.name {
        am.name = Set(name);
    }
    if let Some(parent_id) = payload.base.parent_id {
        am.parent_id = Set(parent_id);
    }
    // Java updateIconTypeIsFinal(iconType)：请求中的 isFinal 会被重算覆盖 ——
    // 无子级才是末端
    let children = icon_type_model::Entity::find_safety()
        .filter(icon_type_model::Column::ParentId.eq(id))
        .count(&txn)
        .await?;
    am.is_final = Set(children == 0);
    icon_type_model::Entity::update_safety_strict(am, &txn).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    Ok(CommonResponse::new(Ok(true)))
}

// 列表（Java IconTypeService.listIconType，IconTypeService.java:48-57：
// typeIdList 为 null → `parentId IN (-1)`（根分类）；**非 null 时数组原样进
// `parentId IN (...)`** —— 不滤负数、不回退根分类，`[-1, 5]` 同时取根分类与
// 5 的子级）
pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    payload: IconTypeListRequest,
) -> Result<CommonResponse<IconTypeListResponse>> {
    let db = &db.pg_conn;
    // 分页（Java PageAndTypeSearchDto：current=0、size=10；MyBatis-Plus
    // `size<0` 不拼 LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限封顶，登记偏离）。
    let win = payload.page.resolve();
    let mut query = icon_type_model::Entity::find_safety();
    match payload.type_id_list {
        // Java：null → Collections.singletonList(-1L)（根分类）；不回退全量。
        // 字面量必须带 i64 后缀：它与修改 / 删除路径的 `ParentId.eq(<i64 id>)`
        // 是同一句 SQL，而 sqlx 按 SQL 文本缓存预编译语句、命中后不再核对参数
        // 类型——宽度不同，同一连接上后到的那种调用会一直失败。
        None => {
            query = query.filter(icon_type_model::Column::ParentId.eq(-1i64));
        },
        // Java：MyBatis-Plus 3.5.3.1 对空集合生成 `parentId IN ()` 的非法 SQL
        //（AbstractWrapper.inExpression 空集合返回 `()`），PostgreSQL 直接报错
        // 500。Rust 不复刻该崩溃：空 IN 集合逻辑上不命中任何行，返回空页
        //（total=0、record=[]，响应字段集不变）—— 登记偏离。
        Some(ids) if ids.is_empty() => {
            return Ok(CommonResponse::new(Ok(IconTypeListResponse {
                total: 0,
                size: win.size,
                items: vec![],
            })));
        },
        // 有值（含 -1 / 0 / 负数与正数混用）时按 Java 原样过滤：先滤掉 t > 0
        // 以外的值、滤空退回根分类的旧行为会把 `[-1, 5]` 缩成 `IN (5)` ——
        // 丢掉根分类（评测报告「分类列表过滤」项）。
        Some(ids) => {
            query = query.filter(icon_type_model::Column::ParentId.is_in(ids));
        },
    }

    // Java 侧没有 ORDER BY（PageAndTypeSearchDto：current=0、size=10）：不加
    // 隐式排序，无参请求取到的行集才与 Java 一致。
    let total = query.clone().count(db).await? as i64;

    let items = query.limit(win.limit).offset(win.offset).all(db).await?;
    // Java IconTypeController.listIconType：对当前页记录各调一次 appendUser
    //（creatorId、updaterId）。
    let user_ids = audit_user_ids(&items, |it| it.creator_id, |it| it.updater_id);
    let mut arr = Vec::with_capacity(items.len());
    for it in items {
        arr.push(IconTypeVO {
            version: it.version,
            id: it.id,
            create_time: it.create_time.and_utc().timestamp_millis() as f64,
            update_time: it
                .update_time
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            creator_id: it.creator_id,
            updater_id: it.updater_id,

            name: it.name,
            parent_id: it.parent_id,
            is_final: it.is_final,
        });
    }
    let users = super::sys_user_map(db, &user_ids, _auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(IconTypeListResponse {
        total,
        size: win.size,
        items: arr,
    }))
    .with_users(users))
}

// 删除（Java deleteIconType：递归删除整棵子树 + 图标类型关联 + 父级 isFinal 重算）
pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    let Some(item) = icon_type_model::Entity::find_safety_by_id(id)
        .one(pg)
        .await?
    else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    let parent_id = item.parent_id;

    // BFS 逐层：软删类型 → 删除 icon_type_link → 收集子级。
    // 整棵子树的级联包单一事务：中途失败不能留下「父类已删、子类/关联还在」
    // 的半删状态。
    let txn = pg.begin().await?;
    let mut now: Vec<i64> = vec![id];
    while !now.is_empty() {
        for chunk in now.chunks(1000) {
            // 类型关联（icon → type）
            for l in itl_model::Entity::find()
                .filter(itl_model::Column::TypeId.is_in(chunk))
                .all(&txn)
                .await?
            {
                let mut am: itl_model::ActiveModel = l.into();
                // 审计字段：软删也是修改，设置 update 组
                am.updater_id = Set(Some(auth.info.id));
                // 必须走 delete_safety（update_safety 固定 del_flag=NotSet）
                itl_model::Entity::delete_safety(am)?.exec(&txn).await?;
            }
            // 类型本体
            for t in icon_type_model::Entity::find_safety()
                .filter(icon_type_model::Column::Id.is_in(chunk))
                .all(&txn)
                .await?
            {
                let mut am: icon_type_model::ActiveModel = t.into();
                am.del_flag = Set(true);
                // 审计字段：软删也是修改，设置 update 组
                am.updater_id = Set(Some(auth.info.id));
                icon_type_model::Entity::delete_safety(am)?
                    .exec(&txn)
                    .await?;
            }
        }
        let mut children: Vec<i64> = Vec::new();
        for chunk in now.chunks(1000) {
            children.extend(
                icon_type_model::Entity::find_safety()
                    .filter(icon_type_model::Column::ParentId.is_in(chunk))
                    .select_only()
                    .column(icon_type_model::Column::Id)
                    .into_tuple::<i64>()
                    .all(&txn)
                    .await?,
            );
        }
        now = children;
    }
    // 父级 is_final 重算必须在同一事务内：提交后再算，一旦计数或更新失败
    // 就会永久留下「子级已删、父级仍非末端」的状态且无法回滚。此前这里在
    // commit 之后用自动提交连接重算，属于事务边界画错。
    recalc_parent_is_final(&txn, parent_id, false).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    Ok(CommonResponse::new(Ok(true)))
}

// 新增图标类型（Java addIconType：isFinal 恒 true + 父级置非末端）
pub async fn do_add(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: IconTypeAddRequest,
) -> Result<i64> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    let now = chrono::Utc::now().naive_utc();

    // Java `IconTypeService.addIconType:82-85`：新增时 id 为 null，`parentId` 也缺省
    // 时 `Objects.equals(null, null)` 成立，报自环错误——不会静默建出一个根分类。
    check_id_parent(None, payload.parent_id)?;
    let parent_id = payload.parent_id.unwrap_or(-1);
    // 父级必须存在（round-10 复检 N-02）：库层无外键，查不到就放行会写出
    // 父级悬空的孤儿分类，读路径按 parent 组装树时整枝丢失。
    if parent_id > 0
        && icon_type_model::Entity::find_safety_by_id(parent_id)
            .one(pg)
            .await?
            .is_none()
    {
        return Err(DomainError::Business("父级类型不存在".into()).into());
    }
    let active = icon_type_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),

        name: Set(payload.name.unwrap_or_default()),
        parent_id: Set(parent_id),
        // Java withIsFinal(true)：新增节点无子级，必为末端
        is_final: Set(true),
    };

    // Java `addIconType` 是 `@Transactional`：类型行与父级末端标志一起提交。
    let txn = pg.begin().await?;
    let res = active.insert(&txn).await?;
    // 父级不再是末端
    set_parent_is_final(&txn, parent_id, false).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    Ok(res.id)
}
