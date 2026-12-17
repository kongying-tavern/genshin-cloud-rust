use anyhow::Result;
use chrono::Utc;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::{
    DatabaseConnectionMap,
    models::{icon::icon as icon_model, tag::tag as tag_model, tag::tag_type_link as ttl_model},
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        tag::{
            TagAddRequest, TagListRequest, TagListResponse, TagUpdateRequest, TagUpdateTypeRequest,
            TagVO,
        },
        wrapper::CommonResponse,
    },
    text::escape_like,
};

/// 新增标签（响应为统一信封 `R<Long>`，与 tag_type/add 相同——此前是裸
/// `{"id": …}`，前端 axios 读不到 `error` / `message` 槽位）
pub async fn do_add(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: TagAddRequest,
) -> Result<CommonResponse<i64>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    let now = Utc::now().naive_utc();

    // 与 icon 域同口径的输入校验（该域 Java 侧不存在，此前只查了非空都没做）：
    // 标签名去空白后不得为空，且不得与未软删的标签重名——重名会破坏「按 tag
    // 解析图标」的链路。文案沿用 icon 域的「图标标签…」形态的同类措辞。
    let tag_name = payload.tag.trim().to_string();
    if tag_name.is_empty() {
        return Err(DomainError::Business("标签名不能为空".into()).into());
    }
    let duplicate = tag_model::Entity::find_safety()
        .filter(tag_model::Column::Tag.eq(&tag_name))
        .count(pg)
        .await?
        > 0;
    if duplicate {
        return Err(DomainError::Business(format!("标签 [{tag_name}] 已存在")).into());
    }
    // icon_id 指向的图标必须存在且未删（缺省 0 表示不绑定）。
    if payload.icon_id > 0 {
        let icon_exists = _database::models::icon::icon::Entity::find_safety_by_id(payload.icon_id)
            .one(pg)
            .await?
            .is_some();
        if !icon_exists {
            return Err(DomainError::Business("图标不存在".into()).into());
        }
    }

    let am = tag_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),
        tag: Set(tag_name.clone()),
        icon_id: Set(payload.icon_id),
        hidden_flag: Set(Some(0)),
        sort_index: Set(Some(0)),
    };

    // 唯一索引兜底（round-9 P2）：并发同名插入只有一方成功，落败方按「已存在」
    // 的业务文案返回，而不是把 23505 暴露成通用 500。
    let res = match tag_model::Entity::insert(am).exec(pg).await {
        Ok(res) => res,
        Err(error) if super::is_unique_violation(&error) => {
            return Err(DomainError::Business(format!("标签 [{tag_name}] 已存在")).into());
        },
        Err(error) => return Err(error.into()),
    };
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(res.last_insert_id)))
}

/// 更新标签（部分更新：请求里缺省 / null 的字段保持库中原值；`version`
/// 携带时按客户端版本校验，语义同 icon_type 的乐观锁——不一致返回
/// 「数据已更新，请刷新后重试」，缺省时沿用库内当前版本）
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: TagUpdateRequest,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    let t = tag_model::Entity::find_safety_by_id(payload.id)
        .one(pg)
        .await?;
    let t = t.ok_or_else(|| DomainError::Business("Tag not found".into()))?;
    // 乐观锁（请求 version 与库内当前版本不一致 → 业务错误；沿用 icon_type
    // 的实现：update_safety 的 WHERE version 条件兜底并发窗口内的二次变更）
    if let Some(v) = payload.version
        && v != t.version
    {
        return Err(DomainError::Business("数据已更新，请刷新后重试".into()).into());
    }

    let old_tag = t.tag.clone();
    // trim + 非空 / 重名校验（与 do_add 同口径；tag_type_link 以 tag_name 为键，
    // 空名/重名会破坏按名称关联）。
    let new_tag = payload.base.tag.map(|tag| tag.trim().to_string());
    if let Some(tag) = new_tag.as_deref() {
        if tag.is_empty() {
            return Err(DomainError::Business("标签名不能为空".into()).into());
        }
        let duplicate = tag_model::Entity::find_safety()
            .filter(tag_model::Column::Tag.eq(tag))
            .filter(tag_model::Column::Id.ne(payload.id))
            .count(pg)
            .await?
            > 0;
        if duplicate {
            return Err(DomainError::Business(format!("标签 [{tag}] 已存在")).into());
        }
    }
    let mut am: tag_model::ActiveModel = t.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(auth.info.id));
    if let Some(v) = payload.version {
        am.version = Set(v);
    }

    // Java BeanUtils.copyNotNull 语义（本域无 Java 基线，沿用同族实现）：
    // 请求里缺省 / null 的字段保持库中原值
    if let Some(icon_id) = payload.base.icon_id {
        am.icon_id = Set(icon_id);
    }
    if let Some(new_tag) = &new_tag {
        am.tag = Set(new_tag.clone());
    }

    // 标签改名与 tag_type_link 的同步重写在同一事务里：不能出现「tag 已改名、
    // 旧关联还挂在旧名字下」的悬空状态。
    let txn = pg.begin().await?;
    tag_model::Entity::update_safety_strict(am, &txn).await?;

    // 改名时同步 tag_type_link（该表以 tag_name 为键，否则旧关联悬空）
    if let Some(new_tag) = new_tag
        && new_tag != old_tag
    {
        ttl_model::Entity::update_many()
            .col_expr(
                ttl_model::Column::TagName,
                sea_orm::sea_query::Expr::value(new_tag.clone()),
            )
            .filter(ttl_model::Column::TagName.eq(old_tag))
            .exec(&txn)
            .await?;
    }
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

/// 标签列表（分页 + 模糊搜索）
pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    payload: TagListRequest,
) -> Result<CommonResponse<TagListResponse>> {
    let db = &db.pg_conn;
    let mut query = tag_model::Entity::find_safety();

    if let Some(tag) = payload.tag {
        query = query.filter(tag_model::Column::Tag.like(format!("%{}%", escape_like(&tag))));
    }
    if let Some(icon_id) = payload.icon_id {
        query = query.filter(tag_model::Column::IconId.eq(icon_id));
    }
    if let Some(tag_list) = payload.tag_list
        && !tag_list.is_empty()
    {
        query = query.filter(tag_model::Column::Tag.is_in(tag_list));
    }
    // typeIdList 有值时恒执行过滤：空命中集也必须过滤（返回空页），
    // 否则 `!tag_names.is_empty()` 守卫会丢弃过滤条件而返回全量数据。
    if let Some(type_id_list) = payload.type_id_list {
        let tag_names: Vec<String> = ttl_model::Entity::find_safety()
            .filter(ttl_model::Column::TypeId.is_in(type_id_list))
            .all(db)
            .await?
            .into_iter()
            .map(|l| l.tag_name)
            .collect();
        query = query.filter(tag_model::Column::Tag.is_in(tag_names));
    }

    // 分页（Java PageSearchDto：current=0、size=10；MyBatis-Plus `size<0` 不拼
    // LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限封顶，登记偏离）。
    let win = payload.page.resolve();

    let total = query.clone().count(db).await? as i64;
    let items = query.limit(win.limit).offset(win.offset).all(db).await?;

    // 列表 VO 与 get/single、tag_doc 档案同契约：typeIdList（tag_type_link 按
    // tag_name 反查）与图标 url 恒有值——此前恒为空数组 / 空串，调用方拿到的
    // 行无法渲染图标与分类。批量反查当前页涉及的 tag_name 与 icon_id。
    // 关联按 tag_name 反查，同页里同名的多行共用同一份 typeIdList（map 只读，
    // 不消费）。
    let tag_names: std::collections::BTreeSet<String> =
        items.iter().map(|t| t.tag.clone()).collect();
    let mut type_map: std::collections::HashMap<String, Vec<i64>> =
        std::collections::HashMap::new();
    if !tag_names.is_empty() {
        // 关联行按主键（插入顺序）升序，typeIdList 的元素顺序才是确定的
        //（与 tag_doc 的档案构建同口径）。
        for link in ttl_model::Entity::find_safety()
            .filter(ttl_model::Column::TagName.is_in(tag_names))
            .order_by_asc(ttl_model::Column::Id)
            .all(db)
            .await?
        {
            type_map
                .entry(link.tag_name)
                .or_default()
                .push(link.type_id);
        }
    }

    let icon_ids: Vec<i64> = items
        .iter()
        .map(|t| t.icon_id)
        .collect::<std::collections::BTreeSet<i64>>()
        .into_iter()
        .collect();
    let mut url_map: std::collections::HashMap<i64, String> = std::collections::HashMap::new();
    if !icon_ids.is_empty() {
        for icon in icon_model::Entity::find_safety()
            .filter(icon_model::Column::Id.is_in(icon_ids))
            .all(db)
            .await?
        {
            url_map.insert(icon.id, super::rewrite_image_url(&icon.url));
        }
    }

    let list: Vec<TagVO> = items
        .into_iter()
        .map(|t| TagVO {
            version: t.version,
            id: t.id,
            create_time: Some(t.create_time.and_utc().timestamp_millis() as f64),
            update_time: t
                .update_time
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            creator_id: t.creator_id,
            updater_id: t.updater_id,
            tag: t.tag.clone(),
            type_id_list: type_map.get(&t.tag).cloned().unwrap_or_default(),
            icon_id: t.icon_id,
            url: url_map.get(&t.icon_id).cloned().unwrap_or_default(),
        })
        .collect();

    Ok(CommonResponse::new(Ok(TagListResponse { total, list })))
}

/// 软删除标签
pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    let t = tag_model::Entity::find_safety_by_id(id).one(pg).await?;
    let t = t.ok_or_else(|| DomainError::Business("Tag not found".into()))?;
    let tag_name = t.tag.clone();
    // 与按名删除（do_delete_by_name）同口径：先清 tag_type_link 再软删 tag，
    // 两步同一事务。此前按 id 删除只翻 tag 本体，关联行留在库里成为孤儿，
    // 两个删除入口因此留下两种终态。
    let txn = pg.begin().await?;
    ttl_model::Entity::update_many()
        .col_expr(
            ttl_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .col_expr(
            ttl_model::Column::UpdaterId,
            sea_orm::sea_query::Expr::value(Some(auth.info.id)),
        )
        .col_expr(
            ttl_model::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(Some(Utc::now().naive_utc())),
        )
        .filter(ttl_model::Column::TagName.eq(&tag_name))
        .filter(ttl_model::Column::DelFlag.eq(false))
        .exec(&txn)
        .await?;
    let mut am: tag_model::ActiveModel = t.into();
    am.del_flag = Set(true);
    // 审计字段：软删也是修改，设置 update 组
    am.updater_id = Set(Some(auth.info.id));
    tag_model::Entity::delete_safety(am)?.exec(&txn).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

/// 修改标签的分类信息（Java `updateTypeInTag`，仅供后台使用）：
/// 重建 `tag_type_link`（按 tag_name 全量替换 typeIdList）。
pub async fn do_update_type(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: TagUpdateTypeRequest,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;
    let now = Utc::now().naive_utc();

    let _tag = tag_model::Entity::find_safety()
        .filter(tag_model::Column::Tag.eq(&payload.tag))
        .one(pg)
        .await?
        .ok_or_else(|| DomainError::Business("Tag not found".into()))?;

    // Java TagService.updateTypeInTag：typeIdList 中存在未创建的类型即报错
    if !payload.type_id_list.is_empty() {
        let existing: std::collections::HashSet<i64> =
            _database::models::tag::tag_type::Entity::find_safety()
                .filter(
                    _database::models::tag::tag_type::Column::Id
                        .is_in(payload.type_id_list.clone()),
                )
                .all(pg)
                .await?
                .into_iter()
                .map(|t| t.id)
                .collect();
        if payload.type_id_list.iter().any(|t| !existing.contains(t)) {
            return Err(DomainError::Business("类型ID错误".into()).into());
        }
    }

    // 旧关联的软删与新关联的重建在同一事务里：中途失败不能留下「旧的删了、
    // 新的没写」——那会让该标签从所有分类里消失。
    let txn = pg.begin().await?;
    // 删除该 tag 的旧关联
    let links = ttl_model::Entity::find_safety()
        .filter(ttl_model::Column::TagName.eq(&payload.tag))
        .all(&txn)
        .await?;
    for mut link in links {
        // 审计字段：软删也是修改，设置 update 组（Model 原值随 into() 落库）
        link.updater_id = Some(auth.info.id);
        ttl_model::Entity::delete_safety(link.into())?
            .exec(&txn)
            .await?;
    }

    // 重建关联（去重：`uq_tag_type_link_live(tag_name,type_id)` 生效后重复 id
    // 会撞 23505 变成通用 500，与 item 侧同口径处理）。
    let mut type_id_list = payload.type_id_list;
    type_id_list.sort_unstable();
    type_id_list.dedup();
    for type_id in type_id_list {
        ttl_model::Entity::insert(ttl_model::ActiveModel {
            version: Set(1),
            id: NotSet,
            // 审计字段：新增时 create/update 两组全部设置
            create_time: Set(now),
            update_time: Set(Some(now)),
            creator_id: Set(Some(auth.info.id)),
            updater_id: Set(Some(auth.info.id)),
            del_flag: Set(false),
            type_id: Set(type_id),
            tag_name: Set(payload.tag.clone()),
        })
        .exec(&txn)
        .await?;
    }
    txn.commit().await?;

    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

/// 按标签名新增标签（前端 `createTag` 兼容路由，仅传标签名）：
/// 已存在同名标签时返回 `false`（对齐 Java 语义，前端据此回退为查询）。
pub async fn do_create_by_name(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    tag_name: String,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    let exists = tag_model::Entity::find_safety()
        .filter(tag_model::Column::Tag.eq(&tag_name))
        .count(pg)
        .await?;
    if exists > 0 {
        return Ok(CommonResponse::new(Ok(false)));
    }

    let now = Utc::now().naive_utc();
    // 唯一索引兜底（round-9 P2）：`uq_tag_tag_live` 让并发创建同名标签只有一方
    // 成功；落败方按「已存在」语义返回 false，而不是把 23505 暴露成通用 500。
    let inserted = tag_model::Entity::insert(tag_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),
        tag: Set(tag_name),
        icon_id: Set(0),
        hidden_flag: Set(Some(0)),
        sort_index: Set(Some(0)),
    })
    .exec(pg)
    .await;
    if let Err(error) = inserted {
        if super::is_unique_violation(&error) {
            return Ok(CommonResponse::new(Ok(false)));
        }
        return Err(error.into());
    }
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

/// 按标签名软删除标签（前端 `deleteTag` 兼容路由）。
pub async fn do_delete_by_name(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    tag_name: String,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    let t = tag_model::Entity::find_safety()
        .filter(tag_model::Column::Tag.eq(&tag_name))
        .one(pg)
        .await?
        .ok_or_else(|| DomainError::Business("无删除的标签".into()))?;
    // Java deleteTag：先删 tag_type_link 再删 tag，避免悬空关联；两步同一事务。
    let txn = pg.begin().await?;
    // 关联行软删也是修改：审计列（updater_id / update_time）一并刷新——
    // 此前只翻 del_flag，审计列停在创建时的值。update_time 以
    // Option<NaiveDateTime> 绑定（与可空列定义对齐，值恒为 Some）。
    ttl_model::Entity::update_many()
        .col_expr(
            ttl_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .col_expr(
            ttl_model::Column::UpdaterId,
            sea_orm::sea_query::Expr::value(Some(auth.info.id)),
        )
        .col_expr(
            ttl_model::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(Some(Utc::now().naive_utc())),
        )
        .filter(ttl_model::Column::TagName.eq(&tag_name))
        .exec(&txn)
        .await?;
    let mut am: tag_model::ActiveModel = t.into();
    am.del_flag = Set(true);
    // 审计字段：软删也是修改，设置 update 组
    am.updater_id = Set(Some(auth.info.id));
    tag_model::Entity::delete_safety(am)?.exec(&txn).await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

/// 按标签名更新图标绑定（前端 `updateTag` 兼容路由）。
pub async fn do_update_by_name(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    tag_name: String,
    icon_id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let pg = &db.pg_conn;

    let t = tag_model::Entity::find_safety()
        .filter(tag_model::Column::Tag.eq(&tag_name))
        .one(pg)
        .await?
        .ok_or_else(|| DomainError::Business("Tag not found".into()))?;
    let mut am: tag_model::ActiveModel = t.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(auth.info.id));
    am.icon_id = Set(icon_id);
    tag_model::Entity::update_safety_strict(am, pg).await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    super::super::ws::ws_broadcast_debounced(
        "IconBinaryPurged",
        serde_json::Value::Null,
        super::super::ws::PURGE_DEBOUNCE_WINDOW,
    );
    Ok(CommonResponse::new(Ok(true)))
}

/// 按标签名查询单个标签（前端 `getTag` 兼容路由），返回完整 TagVO。
pub async fn do_get_single(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    tag_name: String,
) -> Result<CommonResponse<TagVO>> {
    auth.require_non_anonymous()?;
    let db = &db.pg_conn;

    let t = tag_model::Entity::find_safety()
        .filter(tag_model::Column::Tag.eq(&tag_name))
        .one(db)
        .await?
        .ok_or_else(|| DomainError::Business("Tag not found".into()))?;

    let type_id_list: Vec<i64> = ttl_model::Entity::find_safety()
        .filter(ttl_model::Column::TagName.eq(&tag_name))
        .all(db)
        .await?
        .into_iter()
        .map(|l| l.type_id)
        .collect();

    // 单个 tag 的 icon url 与 tag_doc 档案 / icon 响应同一规则过代理改写。
    let url = icon_model::Entity::find_safety_by_id(t.icon_id)
        .one(db)
        .await?
        .map(|i| super::rewrite_image_url(&i.url))
        .unwrap_or_default();

    Ok(CommonResponse::new(Ok(TagVO {
        version: t.version,
        id: t.id,
        create_time: Some(t.create_time.and_utc().timestamp_millis() as f64),
        update_time: t
            .update_time
            .map(|dt| dt.and_utc().timestamp_millis() as f64),
        creator_id: t.creator_id,
        updater_id: t.updater_id,
        tag: t.tag,
        type_id_list,
        icon_id: t.icon_id,
        url,
    })))
}
