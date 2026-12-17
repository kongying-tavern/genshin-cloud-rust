//! Action log business logic — mirrors Java `SysActionLogService`.

use anyhow::Result;
use sea_orm::{QueryFilter, QueryOrder, QuerySelect, prelude::*};

use _database::{DatabaseConnectionMap, models::system::sys_action_log as log_model};
use _utils::{
    db_operations::SafeEntityTrait,
    jwt::AuthInfo,
    models::{PageWindow, SysActionLogVo, audit_user_ids, wrapper::CommonResponse},
    text::escape_like,
};

/// List action logs with optional filtering by user_id / action / device_id / ipv4 / is_error.
///
/// 对齐 Java `SysActionLogController.searchActionLog` + `SysActionLogService.listPage`：
/// - `action` 为自由字符串（非枚举），按 `StrUtil.isNotBlank` 做等值过滤；未知动作
///   （如 `"5"` / `"UNKNOWN"`）走正常查询返回空分页，而非 400 或自造 `{note: ...}`；
/// - `users` 字典收集当前页记录的 `creatorId ∪ updaterId`（含软删用户）。
#[allow(clippy::too_many_arguments)]
pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    user_id: Option<i64>,
    action: Option<String>,
    device_id: Option<String>,
    ipv4: Option<String>,
    is_error: Option<bool>,
    sort: Option<Vec<String>>,
    window: PageWindow,
) -> Result<CommonResponse<serde_json::Value>> {
    let db = &db.pg_conn;
    let mut query = log_model::Entity::find_safety();

    if let Some(uid) = user_id {
        query = query.filter(log_model::Column::UserId.eq(uid));
    }
    if let Some(action) = action
        && !action.trim().is_empty()
    {
        query = query.filter(log_model::Column::Action.eq(action));
    }
    if let Some(did) = device_id
        && !did.trim().is_empty()
    {
        query = query.filter(log_model::Column::DeviceId.like(format!("%{}%", escape_like(&did))));
    }
    if let Some(ip) = ipv4
        && !ip.trim().is_empty()
    {
        query = query.filter(log_model::Column::Ipv4.like(format!("%{}%", escape_like(&ip))));
    }
    if let Some(err) = is_error {
        query = query.filter(log_model::Column::IsError.eq(err));
    }

    // 排序（Java SysActionLogService.listPage 的 SortConfig 只注册 id /
    // deviceId / ipv4 / action / isError / updateTime —— **没有 createTime**，
    // "createTime+" 在 Java 被静默忽略）：wire 字符串（"action+" /
    // "updateTime-" 等）→ 列 + 方向，未知键 continue（不报错）。
    if let Some(sorts) = sort {
        for s in sorts {
            let (column, desc) = match s.as_str() {
                "action+" => (log_model::Column::Action, false),
                "action-" => (log_model::Column::Action, true),
                "deviceId+" => (log_model::Column::DeviceId, false),
                "deviceId-" => (log_model::Column::DeviceId, true),
                "id+" => (log_model::Column::Id, false),
                "id-" => (log_model::Column::Id, true),
                "ipv4+" => (log_model::Column::Ipv4, false),
                "ipv4-" => (log_model::Column::Ipv4, true),
                "isError+" => (log_model::Column::IsError, false),
                "isError-" => (log_model::Column::IsError, true),
                "updateTime+" => (log_model::Column::UpdateTime, false),
                "updateTime-" => (log_model::Column::UpdateTime, true),
                _ => continue,
            };
            query = if desc {
                query.order_by(column, sea_orm::Order::Desc)
            } else {
                query.order_by(column, sea_orm::Order::Asc)
            };
        }
    }

    let total = query.clone().count(db).await?;
    let items = query
        .limit(window.limit)
        .offset(window.offset)
        .all(db)
        .await?;
    // Java SysActionLogController.searchActionLog：对当前页记录各调一次
    // appendUser（creatorId、updaterId）。
    let user_ids = audit_user_ids(&items, |l| l.creator_id, |l| l.updater_id);
    let record: Vec<SysActionLogVo> = items
        .into_iter()
        .map(|l| SysActionLogVo {
            version: l.version,
            id: l.id,
            creator_id: l.creator_id,
            create_time: l.create_time.and_utc().timestamp_millis() as f64,
            updater_id: l.updater_id,
            update_time: l.update_time.map(|t| t.and_utc().timestamp_millis() as f64),
            user_id: l.user_id,
            ipv4: l.ipv4,
            device_id: l.device_id,
            // 自由字符串原样输出（Java `String action`）：共享库里其它系统写入的
            // 动作名（如 `DSP_ISSUE`）同样可读，不再按枚举解码。
            action: l.action,
            is_error: l.is_error,
            // Java `SysActionLogVo.extraData` 是 `Map<String, Object>`：存储的
            // JSON 对象原样回显（含 Java 网关 DSP_ISSUE 记录的任意键），不再按
            // 强类型解码。
            extra_data: l.extra_data,
        })
        .collect();

    let users = crate::functions::api::sys_user_map(db, &user_ids, _auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(serde_json::json!({
        "total": total,
        "size": window.size,
        "record": record,
    })))
    .with_users(users))
}
