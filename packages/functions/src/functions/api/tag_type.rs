use anyhow::Result;
use chrono::Utc;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    QueryFilter, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::{
    DatabaseConnectionMap,
    models::tag::{tag_type as tag_type_model, tag_type_link as ttl_model},
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        tag_type::{
            TagTypeBaseRequest, TagTypeListRequest, TagTypeListResponse, TagTypeUpdateRequest,
            TagTypeVO,
        },
        wrapper::CommonResponse,
    },
    text::escape_like,
};

/// 新增标签类型
pub async fn do_add(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: TagTypeBaseRequest,
) -> Result<CommonResponse<i64>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    let now = Utc::now().naive_utc();

    // 父级必须存在（round-10 复检 N-02）：库层无外键，查不到就放行会写出孤儿
    // 分类，读路径按 parent 组装树时整枝丢失。负数是根哨兵，不查。
    if payload.parent_id > 0
        && tag_type_model::Entity::find_safety_by_id(payload.parent_id)
            .one(pg)
            .await?
            .is_none()
    {
        return Err(DomainError::Business("父级类型不存在".into()).into());
    }

    let am = tag_type_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),
        name: Set(payload.name),
        parent_id: Set(payload.parent_id),
        // Java withIsFinal(true)：新增节点无子级，必为末端
        is_final: Set(true),
        sort_index: Set(Some(0)),
    };

    // Java `addTagType` 同域的其它写接口一样在事务里：类型行与父级末端标志一起
    // 提交（本仓库遗留接口，无对应 Java 端点，遵循同族实现的一致性）。
    let txn = pg.begin().await?;
    let res = tag_type_model::Entity::insert(am).exec(&txn).await?;
    // 父级不再是末端（Java updateTagTypeIsFinal）
    set_parent_is_final(&txn, payload.parent_id, false).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(res.last_insert_id)))
}

/// 更新标签类型（Java updateTagType 同族的语义：自环校验 + 父级 isFinal
/// 联动 + 自身重算）。部分更新：请求里缺省 / null 的字段保持库中原值；
/// `version` 携带时按客户端版本校验（语义同 icon_type 的乐观锁）。
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: TagTypeUpdateRequest,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    if Some(payload.id) == payload.base.parent_id {
        return Err(
            DomainError::Business("标签类型ID不允许与父ID相同，会造成自身父子".into()).into(),
        );
    }

    let Some(t) = tag_type_model::Entity::find_safety_by_id(payload.id)
        .one(pg)
        .await?
    else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    // 乐观锁（请求 version 与库内当前版本不一致 → 业务错误；update_safety 的
    // WHERE version 条件兜底并发窗口内的二次变更）
    if let Some(v) = payload.version
        && v != t.version
    {
        return Err(DomainError::Business("数据已更新，请刷新后重试".into()).into());
    }
    // 父级必须存在（round-10 复检 N-02）：负数/0 是根哨兵，不查。放在目标行
    // 存在性与乐观锁之后，保持「不存在 → data:false / 版本过期 → 冲突文案」的
    // 既有响应顺序（round-10 N-17）。
    if let Some(new_parent_id) = payload.base.parent_id
        && new_parent_id > 0
        && tag_type_model::Entity::find_safety_by_id(new_parent_id)
            .one(pg)
            .await?
            .is_none()
    {
        return Err(DomainError::Business("父级类型不存在".into()).into());
    }
    // 父子环防护：与 area / icon_type / item_type 同口径，禁止挂到自己的后代下。
    if let Some(new_parent_id) = payload.base.parent_id
        && super::creates_parent_cycle(
            pg,
            tag_type_model::Entity,
            tag_type_model::Column::Id,
            tag_type_model::Column::ParentId,
            tag_type_model::Column::DelFlag,
            payload.id,
            new_parent_id,
        )
        .await?
    {
        return Err(DomainError::Business(
            "不能把标签类型移动到自己的子类型下，会造成父子环".into(),
        )
        .into());
    }
    // 父级显式变更时联动新旧父级的末端标志；与本类型行同一事务。
    let txn = pg.begin().await?;
    if let Some(new_parent_id) = payload.base.parent_id
        && t.parent_id != new_parent_id
    {
        set_parent_is_final(&txn, new_parent_id, false).await?;
        recalc_parent_is_final(&txn, t.parent_id, true).await?;
    }
    let mut am: tag_type_model::ActiveModel = t.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(auth.info.id));
    if let Some(v) = payload.version {
        am.version = Set(v);
    }

    // Java BeanUtils.copyNotNull 语义（本域无 Java 基线，沿用同族实现）：
    // 请求里缺省 / null 的字段保持库中原值
    if let Some(name) = payload.base.name {
        am.name = Set(name);
    }
    if let Some(parent_id) = payload.base.parent_id {
        am.parent_id = Set(parent_id);
    }
    // Java updateTagTypeIsFinal(tagType)：无子级才是末端（请求里的 isFinal
    // 被重算覆盖，与 icon_type 同）
    let children = tag_type_model::Entity::find_safety()
        .filter(tag_type_model::Column::ParentId.eq(payload.id))
        .count(&txn)
        .await?;
    am.is_final = Set(children == 0);

    tag_type_model::Entity::update_safety_strict(am, &txn).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

/// 标签类型列表（分页 + 模糊搜索 + 父级过滤）
pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    payload: TagTypeListRequest,
) -> Result<CommonResponse<TagTypeListResponse>> {
    let db = &db.pg_conn;
    let mut query = tag_type_model::Entity::find_safety();

    if let Some(name) = payload.name {
        query =
            query.filter(tag_type_model::Column::Name.like(format!("%{}%", escape_like(&name))));
    }
    // 父级条件的单一来源，与 icon_type 列表同一口径（此前 parentId 与 typeIdList
    // 会各自拼一个 ParentId 条件，AND 起来 `parent_id = X AND parent_id = -1`
    // 恒空）：
    // - `typeIdList` 优先，非 null 时数组**原样**进 `parent_id IN (...)`：
    //   `[-1]` 取根分类、`[nodeId]` 取其直接子级、`[-1, 5]` 同时取根与 5 的
    //   子级；`[0]` 这类非正单值不命中任何行，不再回退根分类；
    // - `typeIdList` 缺省时 `parentId` 等价于 `typeIdList: [parentId]`；
    // - 两者皆缺省 → 根分类（`parent_id = -1`，不回退全量）；
    // - 空数组 → 空页且不发查询（MyBatis-Plus 对空集合拼出 `IN ()` 的非法
    //   SQL，PostgreSQL 直接报错；Rust 不复刻该崩溃）。
    let win = payload.page.resolve();
    match payload
        .type_id_list
        .or_else(|| payload.parent_id.map(|p| vec![p]))
    {
        Some(type_list) if type_list.is_empty() => {
            return Ok(CommonResponse::new(Ok(TagTypeListResponse {
                total: 0,
                list: vec![],
                size: win.size,
            })));
        },
        Some(type_list) => {
            query = query.filter(tag_type_model::Column::ParentId.is_in(type_list));
        },
        None => {
            // `-1` 必须带 i64 后缀：与 `ParentId.eq(<i64 id>)` 等调用点共用
            // SQL 文本，而 sqlx 按 SQL 文本缓存预编译语句、命中后不再核对
            // 参数类型，宽度不同会让同一连接上后到的调用一直失败。
            query = query.filter(tag_type_model::Column::ParentId.eq(-1i64));
        },
    }

    // 分页（Java PageAndTypeSearchDto：current=0、size=10；MyBatis-Plus
    // `size<0` 不拼 LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限封顶，登记偏离）。

    let total = query.clone().count(db).await? as i64;
    let items = query.limit(win.limit).offset(win.offset).all(db).await?;

    let list: Vec<TagTypeVO> = items
        .into_iter()
        .map(|t| TagTypeVO {
            version: t.version,
            id: t.id,
            create_time: t.create_time.and_utc().timestamp_millis() as f64,
            update_time: t
                .update_time
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            creator_id: t.creator_id,
            updater_id: t.updater_id,
            name: t.name,
            parent_id: t.parent_id,
            is_final: t.is_final,
        })
        .collect();

    Ok(CommonResponse::new(Ok(TagTypeListResponse {
        total,
        list,
        size: win.size,
    })))
}

/// 删除标签类型（Java deleteTagType：递归删除整棵子树 + 标签类型关联 +
/// 父级 isFinal 重算）
pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    let Some(t) = tag_type_model::Entity::find_safety_by_id(id)
        .one(pg)
        .await?
    else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    let parent_id = t.parent_id;

    // 整棵子树的级联包单一事务（与 icon_type 删除同构）。
    let txn = pg.begin().await?;
    let mut now: Vec<i64> = vec![id];
    let mut visited: std::collections::HashSet<i64> = std::collections::HashSet::new();
    visited.insert(id);
    while !now.is_empty() {
        for chunk in now.chunks(1000) {
            // 标签类型关联（tag → type）
            for l in ttl_model::Entity::find()
                .filter(ttl_model::Column::TypeId.is_in(chunk))
                .all(&txn)
                .await?
            {
                let mut am: ttl_model::ActiveModel = l.into();
                // 审计字段：软删也是修改，设置 update 组
                am.updater_id = Set(Some(auth.info.id));
                // 必须走 delete_safety（update_safety 固定 del_flag=NotSet）
                ttl_model::Entity::delete_safety(am)?.exec(&txn).await?;
            }
            // 类型本体
            for tt in tag_type_model::Entity::find_safety()
                .filter(tag_type_model::Column::Id.is_in(chunk))
                .all(&txn)
                .await?
            {
                let mut am: tag_type_model::ActiveModel = tt.into();
                am.del_flag = Set(true);
                // 审计字段：软删也是修改，设置 update 组
                am.updater_id = Set(Some(auth.info.id));
                tag_type_model::Entity::delete_safety(am)?
                    .exec(&txn)
                    .await?;
            }
        }
        let mut children: Vec<i64> = Vec::new();
        for chunk in now.chunks(1000) {
            children.extend(
                tag_type_model::Entity::find_safety()
                    .filter(tag_type_model::Column::ParentId.is_in(chunk))
                    .select_only()
                    .column(tag_type_model::Column::Id)
                    .into_tuple::<i64>()
                    .all(&txn)
                    .await?,
            );
        }
        now = children
            .into_iter()
            .filter(|child| visited.insert(*child))
            .collect();
    }
    // 与 icon_type 同理：父级 is_final 重算必须留在事务内，提交后再算一旦
    // 失败就会永久留下错误派生值且无法回滚。
    recalc_parent_is_final(&txn, parent_id, false).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

/// 父级存在（id > 0）时直接设置 isFinal（Java updateTagTypeIsFinal）。
/// 实现统一见 super::set_derived_is_final；失败向上传播（调用方在事务内，
/// 重算失败必须回滚，不能再静默吞掉）。
async fn set_parent_is_final<C: sea_orm::ConnectionTrait>(
    db: &C,
    parent_id: i64,
    is_final: bool,
) -> Result<()> {
    super::set_derived_is_final(
        db,
        tag_type_model::Entity,
        tag_type_model::Column::Id,
        tag_type_model::Column::IsFinal,
        tag_type_model::Column::UpdateTime,
        tag_type_model::Column::DelFlag,
        parent_id,
        is_final,
    )
    .await
}

/// 父级 isFinal 重算（Java recalculateTagTypeIsFinal）。
async fn recalc_parent_is_final<C: sea_orm::ConnectionTrait>(
    db: &C,
    parent_id: i64,
    before_modify: bool,
) -> Result<()> {
    if parent_id == 0 {
        return Ok(());
    }
    let count = tag_type_model::Entity::find_safety()
        .filter(tag_type_model::Column::ParentId.eq(parent_id))
        .count(db)
        .await?;
    let target = if before_modify {
        count == 1
    } else {
        count == 0
    };
    set_parent_is_final(db, parent_id, target).await
}
