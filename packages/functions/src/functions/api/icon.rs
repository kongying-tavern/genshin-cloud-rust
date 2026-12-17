use anyhow::Result;

use chrono::Utc;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    PaginatorTrait, QueryFilter, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::DatabaseConnectionMap;
use _database::models::area::area as area_model;
use _database::models::icon::icon as icon_model;
use _database::models::icon::icon_type_link as icon_type_link_model;
use _database::models::item::item as item_model;
use _database::models::item::item_type as item_type_model;
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        IconAddRequest, IconListRequest, IconUpdateRequest, audit_user_ids,
        icon::{IconListResponse, IconVO},
        wrapper::CommonResponse,
    },
    text::escape_like,
};

// 新增图标
pub async fn do_add(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: IconAddRequest,
) -> Result<CommonResponse<i64>> {
    auth.require_non_anonymous()?;
    let now = Utc::now().naive_utc();

    // Java IconService.createIcon:195-202：标签不能空白（StrUtil.blankToDefault +
    // StrUtil.isBlank，不裁剪非空白标签），且查重含软删行（iconMapper.getIcon(tagName, true)）。
    let tag = payload.tag.unwrap_or_default();
    if tag.trim().is_empty() {
        return Err(DomainError::Business("图标标签不能为空".into()).into());
    }
    if icon_model::Entity::find()
        .filter(icon_model::Column::Tag.eq(tag.clone()))
        .one(&db.pg_conn)
        .await?
        .is_some()
    {
        return Err(DomainError::Business(format!("图标标签 [{tag}]已存在")).into());
    }

    // Java IconService.createIcon:207-208：JsonUtils.merge(new HashMap<>(), urlVariants)
    // 缺省 / null 落 `{}`，且剔除新 map 中值为 null 的键。
    let empty_obj = serde_json::json!({});
    let url_variants = merge_url_variants(Some(&empty_obj), payload.url_variants.as_ref());

    let active = icon_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),

        tag: Set(tag),
        description: Set(payload.description.unwrap_or_default()),
        url: Set(payload.url.unwrap_or_default()),
        url_variants: Set(url_variants),
    };

    // Java `createIcon` 是 `@Transactional`：图标行与其分类关联要么一起落库，要么
    // 一起回滚——`typeIdList` 里有不存在的类型时（「类型ID错误」）不能留下一个
    // 没有关联的孤儿图标。整个写入链路走同一事务。
    let txn = db.pg_conn.begin().await?;
    let res = active.insert(&txn).await?;
    // 类型关联（Java createIcon）：typeIdList 非空时校验类型存在并写入
    // icon_type_link；类型 ID 不存在报「类型ID错误」。
    if let Some(type_ids) = payload.type_id_list.filter(|l| !l.is_empty()) {
        write_icon_type_links(&txn, auth.info.id, res.id, &type_ids).await?;
    }
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    Ok(CommonResponse::new(Ok(res.id)))
}

/// 校验类型 ID 全部存在（对齐 Java「类型ID错误」文案）并重建该图标的
/// icon_type_link（Java updateIcon 的 diff-then-replace 语义：变更时全删重建）。
///
/// 接受 `ConnectionTrait`（而不是具体连接），调用方能把它放进创建 / 更新图标
/// 的同一事务里：类型 ID 不存在时整个写入回滚，不留孤儿图标或半重建的关联。
async fn write_icon_type_links<C: sea_orm::ConnectionTrait>(
    db: &C,
    operator_id: i64,
    icon_id: i64,
    type_ids: &[i64],
) -> Result<()> {
    use _database::models::icon::icon_type as icon_type_model;
    let existing: Vec<i64> = icon_type_model::Entity::find_safety()
        .filter(icon_type_model::Column::Id.is_in(type_ids.to_vec()))
        .select_only()
        .column(icon_type_model::Column::Id)
        .into_tuple::<i64>()
        .all(db)
        .await?;
    if existing.len() != type_ids.len() {
        return Err(DomainError::Business("类型ID错误".into()).into());
    }
    // replace semantics: soft-delete the old links, then insert the new set.
    // 物理删除会绕过 `before_delete` 的「禁止硬删」钩子、丢掉关联表的审计
    // 轨迹，也与其它关联表（marker_item_link / tag_type_link）的软删口径
    // 不一致——同一个图标换分类后，旧关联应当留痕可查。
    let now = chrono::Utc::now().naive_utc();
    icon_type_link_model::Entity::update_many()
        .col_expr(
            icon_type_link_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .col_expr(
            icon_type_link_model::Column::UpdaterId,
            sea_orm::sea_query::Expr::value(Some(operator_id)),
        )
        .col_expr(
            icon_type_link_model::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(Some(now)),
        )
        .filter(icon_type_link_model::Column::IconId.eq(icon_id))
        .filter(icon_type_link_model::Column::DelFlag.eq(false))
        .exec(db)
        .await?;
    for tid in type_ids {
        icon_type_link_model::ActiveModel {
            version: Set(1),
            id: NotSet,
            // 审计字段：新增时 create/update 两组全部设置
            create_time: Set(now),
            update_time: Set(Some(now)),
            creator_id: Set(Some(operator_id)),
            updater_id: Set(Some(operator_id)),
            del_flag: Set(false),
            icon_id: Set(icon_id),
            type_id: Set(*tid),
        }
        .insert(db)
        .await?;
    }
    Ok(())
}

// 列表查询（支持分页）
pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    payload: IconListRequest,
) -> Result<CommonResponse<IconListResponse>> {
    let mut query = icon_model::Entity::find_safety();
    if let Some(creator) = payload.creator {
        query = query.filter(icon_model::Column::CreatorId.eq(creator));
    }
    // iconList（旧字段）与 iconIdList（前端契约）均生效
    let id_list = payload.icon_list.or(payload.icon_id_list);
    if let Some(ids) = id_list
        && !ids.is_empty()
    {
        query = query.filter(icon_model::Column::Id.is_in(ids));
    }
    if let Some(tag) = payload.tag {
        query = query.filter(icon_model::Column::Tag.like(format!("%{}%", escape_like(&tag))));
    }
    // 按图标分类（icon_type_link）过滤，同 Java `IconMapper.selectPageIcon`：
    // `typeIdList` 为 null **或空列表**都不联表、不过滤；非空时按分类过滤
    //（icon_id IN (SELECT icon_id FROM icon_type_link WHERE type_id IN ...)），
    // 且空命中集仍返回空页（不能因为结果为空就丢掉过滤条件回落成全量）。
    if let Some(type_ids) = payload.type_id_list
        && !type_ids.is_empty()
    {
        let icon_ids: Vec<i64> = icon_type_link_model::Entity::find_safety()
            .filter(icon_type_link_model::Column::TypeId.is_in(type_ids))
            .all(&db.pg_conn)
            .await?
            .into_iter()
            .map(|l| l.icon_id)
            .collect();
        query = query.filter(icon_model::Column::Id.is_in(icon_ids));
    }

    let total = query.clone().count(&db.pg_conn).await?;

    // 分页（Java IconSearchDto：current=0、size=10）：分页参数缺省即取第 1 页
    // 10 条。此前仅当 current 与 size 同时给出才分页 —— body 为空会返回全量
    // 图标，却仍标 `size: 10`。Java 侧没有 ORDER BY，这里同样不加隐式排序，
    // 无参请求取到的行集才与 Java 一致。
    let win = payload.page.resolve();

    let items = query
        .limit(win.limit)
        .offset(win.offset)
        .all(&db.pg_conn)
        .await?;
    let type_map = icon_type_map(&db.pg_conn).await?;
    let mut arr = Vec::with_capacity(items.len());
    for it in &items {
        arr.push(icon_to_vo(it, &type_map));
    }
    // Java IconController.listIcon：对当前页记录各调一次 appendUser（creatorId、
    // updaterId）—— 前端图标管理页按 users 显示创建者昵称。
    let user_ids = audit_user_ids(&items, |it| it.creator_id, |it| it.updater_id);
    let users = super::sys_user_map(&db.pg_conn, &user_ids, _auth.info.role_id).await?;
    let resp = IconListResponse {
        total: total as i64,
        size: win.size,
        items: arr,
    };
    Ok(CommonResponse::new(Ok(resp)).with_users(users))
}

// 获取单个图标（前端契约 RIconVo：data 直接是 IconVO；图标不存在时 data:null）
pub async fn do_get_single(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<Option<IconVO>>> {
    let item = icon_model::Entity::find_safety_by_id(id)
        .one(&db.pg_conn)
        .await?;
    // Java `IconService.getIcon`：查不到就返回 null，控制器回 `data:null` 的成功信封
    // （实测 `POST /api/icon/get/single/999999999` → 200 + `error:false` +
    // `data:null`）。不是业务错误。
    let Some(item) = item else {
        return Ok(CommonResponse::new(Ok(None)));
    };
    let type_map = icon_type_map(&db.pg_conn).await?;
    // Java IconController.getIcon 同样追加 users（该图标的创建者与最后编辑者）。
    let user_ids = audit_user_ids(
        std::slice::from_ref(&item),
        |it| it.creator_id,
        |it| it.updater_id,
    );
    let users = super::sys_user_map(&db.pg_conn, &user_ids, _auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(Some(icon_to_vo(&item, &type_map)))).with_users(users))
}

/// 仍引用某个图标的业务行数（只数未删除的行）：物品 / 物品分类 / 地区的
/// `icon_id`。
///
/// 不参与判定的两类：`icon_type_link` 是图标自己的分类归属，随图标一起软删；
/// 遗留 `tag` 表是图标的旧目录项（一行基本对应一个图标），不是依赖它的业务数据。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IconReferences {
    pub items: u64,
    pub item_types: u64,
    pub areas: u64,
}

impl IconReferences {
    pub fn is_empty(&self) -> bool {
        self.items == 0 && self.item_types == 0 && self.areas == 0
    }
}

/// 统计未删除的物品 / 物品分类 / 地区里 `icon_id = id` 的行数（顺序固定：
/// 物品 → 物品分类 → 地区）。
pub async fn icon_reference_counts(
    pg: &sea_orm::DatabaseConnection,
    id: i64,
) -> Result<IconReferences> {
    Ok(IconReferences {
        items: item_model::Entity::find_safety()
            .filter(item_model::Column::IconId.eq(id))
            .count(pg)
            .await?,
        item_types: item_type_model::Entity::find_safety()
            .filter(item_type_model::Column::IconId.eq(id))
            .count(pg)
            .await?,
        areas: area_model::Entity::find_safety()
            .filter(area_model::Column::IconId.eq(id))
            .count(pg)
            .await?,
    })
}

/// 拒绝删除时的业务文案，按固定顺序列出仍引用该图标的各类行数。
fn referenced_message(refs: &IconReferences) -> String {
    let mut parts = Vec::new();
    if refs.items > 0 {
        parts.push(format!("物品 {}", refs.items));
    }
    if refs.item_types > 0 {
        parts.push(format!("物品分类 {}", refs.item_types));
    }
    if refs.areas > 0 {
        parts.push(format!("地区 {}", refs.areas));
    }
    // 调用方只在 !is_empty() 时走到这里；全零的引用数不该产出空括号文案。
    debug_assert!(
        !parts.is_empty(),
        "referenced_message needs a non-empty reference count"
    );
    format!("该图标已被引用，无法删除（{}）", parts.join("、"))
}

// 删除（软删除）
pub async fn do_delete(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    let Some(item) = icon_model::Entity::find_safety_by_id(id)
        .one(&db.pg_conn)
        .await?
    else {
        return Ok(CommonResponse::new(Ok(false)));
    };
    // 引用守卫（本仓库有意偏离 Java）：Java 的 deleteIcon 不校验引用，删掉后
    // 物品 / 分类 / 地区留下悬空 iconId，而图标文档只含未删除的图标，受影响的
    // 条目在客户端拿不到图标定义。被引用时拒绝整次删除，文案列出引用它的各类
    // 行数；已软删的引用行不算。判定与软删之间不是同一事务：并发写入在这期间
    // 新建指向该图标的行不会被拦下。
    let refs = icon_reference_counts(&db.pg_conn, id).await?;
    if !refs.is_empty() {
        return Err(DomainError::Business(referenced_message(&refs)).into());
    }
    let mut am: icon_model::ActiveModel = item.into();
    am.del_flag = Set(true);
    // 审计字段：软删也是修改，设置 update 组
    am.updater_id = Set(Some(auth.info.id));
    // Java `deleteIcon` 是 `@Transactional`：图标行与 icon_type_link 关联一起软删。
    let txn = db.pg_conn.begin().await?;
    icon_model::Entity::delete_safety(am)?.exec(&txn).await?;
    // Java deleteIcon：同步删除 icon_type_link，避免悬空关联
    _database::models::icon::icon_type_link::Entity::update_many()
        .col_expr(
            _database::models::icon::icon_type_link::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .filter(_database::models::icon::icon_type_link::Column::IconId.eq(id))
        .exec(&txn)
        .await?;
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    Ok(CommonResponse::new(Ok(true)))
}

// 更新图标（Java IconService.updateIcon:128-183）
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: IconUpdateRequest,
) -> Result<CommonResponse<bool>> {
    auth.require_non_anonymous()?;
    // Java IconService.updateIcon:130-137：标签不能空白（不 trim），且不能与其它
    // 未删除图标重名（getIcon(tagName, false)；注意文案 `]` 与 `已存在` 间有空格）。
    let tag = payload.base.tag.unwrap_or_default();
    if tag.trim().is_empty() {
        return Err(DomainError::Business("图标标签不能为空".into()).into());
    }
    let mut dup_query =
        icon_model::Entity::find_safety().filter(icon_model::Column::Tag.eq(tag.clone()));
    if let Some(id) = payload.id {
        dup_query = dup_query.filter(icon_model::Column::Id.ne(id));
    }
    if dup_query.one(&db.pg_conn).await?.is_some() {
        return Err(DomainError::Business(format!("图标标签 [{tag}] 已存在")).into());
    }

    let Some(id) = payload.id else {
        return Err(DomainError::Business("Icon not found".into()).into());
    };
    let item = icon_model::Entity::find_safety_by_id(id)
        .one(&db.pg_conn)
        .await?;
    let item = item.ok_or_else(|| DomainError::Business("Icon not found".into()))?;

    // 乐观锁（Java IconService.updateIcon:178-182 + @Version）：
    // 携带 version 时按客户端版本条件更新，过期返回 data:false 且不写库；
    // 缺省时沿用库内当前版本并严格检查（避免并发丢更新）。
    if let Some(v) = payload.version
        && v != item.version
    {
        return Ok(CommonResponse::new(Ok(false)));
    }

    let old_url_variants = item.url_variants.clone();
    let mut am: icon_model::ActiveModel = item.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(auth.info.id));
    if let Some(v) = payload.version {
        am.version = Set(v);
    }
    am.tag = Set(tag);
    // Java `iconMapper.update(entity, wrapper)` 默认 FieldStrategy.NOT_NULL：
    // 请求里缺省 / null 的 url 与 description 保持库中原值。
    if let Some(url) = payload.base.url {
        am.url = Set(url);
    }
    if let Some(description) = payload.base.description {
        am.description = Set(description);
    }
    // Java JsonUtils.merge：urlVariants 按 map 合并——新值为 null 的键删除，
    // 其余覆盖；未提交该字段则保持原值（不是整体替换）。
    am.url_variants = Set(merge_url_variants(
        old_url_variants.as_ref(),
        payload.base.url_variants.as_ref(),
    ));
    // Java `updateIcon` 也是 `@Transactional`：图标行与分类关联的替换一起回滚
    // （类型 ID 不存在时不能留下「图标已改、关联清空一半」的中间态）。
    let txn = db.pg_conn.begin().await?;
    match icon_model::Entity::update_safety(am)?
        .exec_without_returning(&txn)
        .await
    {
        Ok(_) => {},
        // 并发窗口下客户端 version 过期：事务自动回滚并返回 data:false（Java == 1）。
        Err(sea_orm::DbErr::RecordNotUpdated) if payload.version.is_some() => {
            return Ok(CommonResponse::new(Ok(false)));
        },
        Err(sea_orm::DbErr::RecordNotUpdated) => {
            return Err(DomainError::Business("数据已更新，请刷新后重试".into()).into());
        },
        Err(err) => return Err(err.into()),
    }
    // 类型关联（Java updateIcon）：typeIdList 缺省不改动（避免误清空），
    // 提供时按 replace 语义重建。
    if let Some(type_ids) = payload.base.type_id_list.clone() {
        write_icon_type_links(&txn, auth.info.id, id, &type_ids).await?;
    }
    txn.commit().await?;
    super::binary_doc::invalidate_doc_cache(db).await;
    Ok(CommonResponse::new(Ok(true)))
}

/// icon_id -> [type_id] 反查映射（IconVO.typeIdList 数据源）。
pub(crate) async fn icon_type_map(
    db: &sea_orm::DatabaseConnection,
) -> Result<std::collections::HashMap<i64, Vec<i64>>> {
    let mut map: std::collections::HashMap<i64, Vec<i64>> = std::collections::HashMap::new();
    for l in icon_type_link_model::Entity::find_safety().all(db).await? {
        map.entry(l.icon_id).or_default().push(l.type_id);
    }
    Ok(map)
}

/// 实体行 → 完整 `IconVO`（Java `IconVo` 全字段契约）。
fn icon_to_vo(
    it: &icon_model::Model,
    type_map: &std::collections::HashMap<i64, Vec<i64>>,
) -> IconVO {
    IconVO {
        id: it.id,
        version: it.version,
        creator_id: it.creator_id,
        create_time: it.create_time.and_utc().timestamp_millis() as f64,
        updater_id: it.updater_id,
        update_time: it
            .update_time
            .map(|dt| dt.and_utc().timestamp_millis() as f64),
        tag: it.tag.clone(),
        type_id_list: type_map.get(&it.id).cloned().unwrap_or_default(),
        url: super::rewrite_image_url(&it.url),
        // urlVariants 与主 url 按同一规则改写（每个字符串值独立判定，
        // 已是代理地址的不二次包裹）。
        url_variants: super::rewrite_image_url_value(it.url_variants.clone()),
        description: it.description.clone(),
    }
}

/// tag 名 -> icon_id 映射（前端 iconTag → 图标 ID，取第一条匹配）。
pub(crate) async fn icon_id_by_tag<C: sea_orm::ConnectionTrait>(
    db: &C,
    tag: &str,
) -> Result<Option<i64>> {
    use _database::models::tag::tag as tag_model;
    let t = tag_model::Entity::find_safety()
        .filter(tag_model::Column::Tag.eq(tag))
        .one(db)
        .await?;
    Ok(t.map(|t| t.icon_id))
}

/// `urlVariants` 的 Java `JsonUtils.merge` 语义：以旧 map 为底，逐键应用
/// 新 map（null 表示删除该键）；新值非对象时整体替换。
fn merge_url_variants(
    old: Option<&serde_json::Value>,
    new: Option<&serde_json::Value>,
) -> Option<serde_json::Value> {
    match new {
        None => old.cloned(),
        Some(serde_json::Value::Object(new_map)) => {
            let mut merged = old.and_then(|v| v.as_object().cloned()).unwrap_or_default();
            for (k, v) in new_map {
                if v.is_null() {
                    merged.remove(k);
                } else {
                    merged.insert(k.clone(), v.clone());
                }
            }
            Some(serde_json::Value::Object(merged))
        },
        Some(other) => Some(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::api::IMAGE_PROXY_TRIGGER_HOST;

    /// 拒绝文案按「物品 → 物品分类 → 地区」的固定顺序列出非零项。
    #[test]
    fn referenced_message_lists_non_zero_kinds_in_fixed_order() {
        assert_eq!(
            referenced_message(&IconReferences {
                items: 3,
                item_types: 1,
                areas: 2,
            }),
            "该图标已被引用，无法删除（物品 3、物品分类 1、地区 2）"
        );
        assert_eq!(
            referenced_message(&IconReferences {
                items: 0,
                item_types: 0,
                areas: 1,
            }),
            "该图标已被引用，无法删除（地区 1）"
        );
        assert!(IconReferences::default().is_empty());
        assert!(
            !IconReferences {
                items: 0,
                item_types: 1,
                areas: 0,
            }
            .is_empty()
        );
    }

    fn sample_icon(url: &str, url_variants: Option<serde_json::Value>) -> icon_model::Model {
        icon_model::Model {
            id: 1,
            version: 1,
            create_time: chrono::NaiveDateTime::default(),
            update_time: Some(chrono::NaiveDateTime::default()),
            creator_id: Some(1),
            updater_id: Some(1),
            del_flag: false,
            tag: "宝箱".into(),
            description: String::new(),
            url: url.into(),
            url_variants,
        }
    }

    /// icon_to_vo 的改写接线：主 url 与 urlVariants 的字符串值都过代理改写
    /// （历史缺陷只改 url、漏掉 urlVariants），已包裹地址不二次包裹。
    #[test]
    fn icon_vo_rewrites_url_and_variants() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = LOCK.lock().expect("env lock");
        unsafe { std::env::set_var("ICON_PROXY_BASE", "https://icon-proxy.example.com") };

        let type_map = std::collections::HashMap::new();
        // 图床地址由触发 host 常量拼出——测试不再各写一遍真实 host。
        let source = |path: &str| format!("https://{IMAGE_PROXY_TRIGGER_HOST}{path}");
        let x = source("/images/x.png");
        let x2 = source("/images/x@2x.png");
        let y = source("/images/y.png");

        // 前端提交链路：上传返回的代理地址被原样存库，读回必须保持可用
        // （不动点），而不是再次包裹。
        let submitted = format!(
            "https://icon-proxy.example.com/cdn/img-proxy?u={}",
            urlencoding::encode(&x)
        );
        let vo = icon_to_vo(
            &sample_icon(
                &submitted,
                Some(serde_json::json!({ "2x": x2.clone(), "1x": submitted })),
            ),
            &type_map,
        );
        let inner = urlencoding::encode(&x);
        assert_eq!(
            vo.url,
            format!("https://icon-proxy.example.com/cdn/img-proxy?u={inner}")
        );
        assert_eq!(
            vo.url_variants,
            Some(serde_json::json!({
                "2x": format!("https://icon-proxy.example.com/cdn/img-proxy?u={}",
                    urlencoding::encode(&x2)),
                "1x": format!("https://icon-proxy.example.com/cdn/img-proxy?u={inner}"),
            }))
        );

        // 库中源站直链 → 包裹；urlVariants 为 SQL NULL 时保持 None。
        let vo = icon_to_vo(&sample_icon(&y, None), &type_map);
        assert_eq!(
            vo.url,
            format!(
                "https://icon-proxy.example.com/cdn/img-proxy?u={}",
                urlencoding::encode(&y)
            )
        );
        assert_eq!(vo.url_variants, None);

        unsafe { std::env::remove_var("ICON_PROXY_BASE") };
    }
}
