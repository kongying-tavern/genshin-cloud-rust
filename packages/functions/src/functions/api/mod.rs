pub mod app;
pub mod area;
pub mod binary_doc;
pub mod cache;
pub mod history;
pub mod icon;
pub mod icon_doc;
pub mod icon_type;
pub mod item;
pub mod item_common;
pub mod item_doc;
pub mod item_type;
pub mod marker;
pub mod marker_doc;
pub mod marker_link;
pub mod marker_link_doc;
pub mod notice;
pub mod res;
// 已弃用（对齐决策，见 docs/zh-Hans/guides/sync-with-java-roadmap.md）：
// Java 的 route / punctuate / punctuate_audit 三域业务不在本后端实现。
// pub mod route;
pub mod score;
pub mod tag;
pub mod tag_doc;
pub mod tag_type;

use std::collections::HashSet;

use anyhow::Result;
use sea_orm::QuerySelect;
use sea_orm::prelude::*;

use _database::models::system::sys_user as sys_user_model;
use _utils::{errors::DomainError, jwt::AuthInfo};

/// 是否为唯一约束冲突（PG 23505，或错误文本里带 `duplicate key value
/// violates unique constraint`）。
///
/// 并发「先查后插」的落败方靠它转成业务语义（round-9 P2：业务键已加部分唯一
/// 索引），而不是把 23505 当成通用内部错误回 `请求失败`。
pub(super) fn is_unique_violation(error: &sea_orm::DbErr) -> bool {
    let text = error.to_string();
    text.contains("23505")
        || text.contains("duplicate key value violates unique constraint")
        || text.contains("UNIQUE constraint failed")
}

/// 写路径的隐藏内容等级授权（与 marker / marker_link 域同口径）：调用者只能
/// 创建、修改、删除自己可见等级（`allowed_hidden_flags(role)`）内的对象。
pub(super) fn ensure_hidden_flag_allowed(auth: &AuthInfo, flag: i32) -> Result<()> {
    if _utils::types::allowed_hidden_flags(auth.info.role_id).contains(&flag) {
        Ok(())
    } else {
        Err(DomainError::Business("无权操作该内容等级".into()).into())
    }
}

/// 图片直链代理改写的触发 host：开发期 MinIO 图床（无 CORS 头，浏览器端
/// fetch 会被拦截，须经本后端 `/cdn/img-proxy` 转发）。触发判定为**子串
/// 匹配**——改写只在本后端生成，触发 host 与 `/cdn/img-proxy` 白名单
/// （`packages/router/src/routes/cdn.rs`）保持同一 host 集合。
pub const IMAGE_PROXY_TRIGGER_HOST: &str = "ddns.minemc.top";
/// 本后端图片代理路由的 path + query 前缀（改写输出的固定形态）。
const IMAGE_PROXY_ROUTE: &str = "/cdn/img-proxy?u=";
/// 解包嵌套代理层的上限：正常数据最多两层（历史缺陷产生的二次包裹），
/// 这里留出余量；恰好 ≤4 层的包裹收敛为单层，更多层的病态嵌套视为
/// **已是代理地址**原样返回，不再包裹。
const IMAGE_PROXY_MAX_UNWRAP: usize = 4;

/// `ICON_PROXY_BASE` 的取值：未设置 / 空白 / 仅斜杠时返回 None（改写关闭）。
fn image_proxy_base() -> Option<String> {
    std::env::var("ICON_PROXY_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
}

/// 图片直链代理改写（`ICON_PROXY_BASE` 设置时生效，读取环境变量的入口）。
///
/// 语义（Rust 独有功能，无 Java 基线，要求**幂等**）：
/// - 未设置 `ICON_PROXY_BASE`：原样返回；
/// - 源站地址（含触发 host 子串）→ 包裹为本后端代理地址
///   `{ICON_PROXY_BASE}/cdn/img-proxy?u=<pct-encoded>`；
/// - 已经是本代理形态的地址（含历史缺陷产生的多层包裹）→ 解到最内层
///   源站地址后按当前 base 重新包裹，即收敛为**恰好一层**；
/// - 其余地址原样返回。`rewrite(rewrite(x)) == rewrite(x)` 对所有输入成立。
pub fn rewrite_image_url(url: &str) -> String {
    let base = image_proxy_base();
    rewrite_image_url_with_base(url, base.as_deref())
}

/// [`rewrite_image_url`] 的纯函数形式（base 由调用方显式传入，便于单测）。
/// base 同样做规范化（去首尾空白与尾斜杠），与环境变量入口语义一致。
pub fn rewrite_image_url_with_base(url: &str, proxy_base: Option<&str>) -> String {
    let base = proxy_base
        .map(str::trim)
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty());
    let Some(base) = base else {
        return url.to_string();
    };
    // 不含触发 host 的地址直接放行。本代理包裹层内层是 pct-encoded 的源站
    // URL（host 子串在编码后原样保留），因此该判定同时覆盖「源站直链」与
    // 「本代理地址」两类输入。
    if !url.contains(IMAGE_PROXY_TRIGGER_HOST) {
        return url.to_string();
    }
    let mut current = url.to_string();
    // 解包至多 IMAGE_PROXY_MAX_UNWRAP 层（正常数据 ≤2 层，4 层是充足余量），
    // 必然落到「非代理形态」的源站地址：按当前 base 归一化（源站直链 → 一层
    // 包裹；同 base 的既有包裹 → 编码确定性保证输出与输入逐字节相同）。
    for _ in 0..=IMAGE_PROXY_MAX_UNWRAP {
        let Some(inner) = unwrap_image_proxy(&current) else {
            return format!("{base}{IMAGE_PROXY_ROUTE}{}", urlencoding::encode(&current));
        };
        current = inner;
    }
    // 解包上限用尽仍是代理形态（≥5 层的病态嵌套）：视为已是代理地址，
    // 原样返回，不再叠加包裹。
    url.to_string()
}

/// 若 `url` 是本后端 `/cdn/img-proxy` 的包裹地址，返回解出的一层内层 URL；
/// 其余输入返回 None。任何非法输入都不 panic。
fn unwrap_image_proxy(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let idx = rest.find('/')?;
    let host = &rest[..idx];
    if host.is_empty() || host.contains('?') || host.contains('#') {
        return None;
    }
    let (path, query) = rest[idx..].split_once('?')?;
    if path != "/cdn/img-proxy" {
        return None;
    }
    let u = query.split('&').find_map(|kv| kv.strip_prefix("u="))?;
    let decoded = urlencoding::decode(u).ok()?.into_owned();
    if decoded.is_empty() {
        return None;
    }
    Some(decoded)
}

/// 对 `urlVariants`（icon VO / icon_doc 档案透传存储的 jsonb map）的每个
/// **字符串值**应用与主 `url` 相同的代理改写。非对象值与非字符串值原样
/// 保留（字段由客户端按 Java `JsonUtils.merge` 语义提交，可能是任意 JSON）。
pub fn rewrite_image_url_value(v: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let Some(base) = image_proxy_base() else {
        return v;
    };
    match v {
        Some(serde_json::Value::Object(map)) => Some(serde_json::Value::Object(
            map.into_iter()
                .map(|(k, val)| {
                    let val = match val {
                        serde_json::Value::String(s) => serde_json::Value::String(
                            rewrite_image_url_with_base(&s, Some(base.as_str())),
                        ),
                        other => other,
                    };
                    (k, val)
                })
                .collect(),
        )),
        other => other,
    }
}

/// 调用者能否看到他人的联系方式（`qq` / `phone` / `remark`）。
///
/// round-9 P2（C1-P2-01）：Visitor 与 MapUser 只能拿到 `username` /
/// `nickname` / `logo`——这三个字段是前端展示作者名所需的全部。JSON 信封的
/// `sys_user_map` 与二进制档案 `marker_doc/list_markers` 共用本判定，两处口径
/// 不能各写一份（否则又会出现「一个端点裁了、另一个没裁」）。
pub(crate) fn user_contacts_visible(role: _utils::types::SystemUserRole) -> bool {
    !matches!(
        role,
        _utils::types::SystemUserRole::Visitor | _utils::types::SystemUserRole::MapUser
    )
}

/// 按用户 id 批量查询，构建前端 `Record<string, SysUserSmallVo>` 契约的
/// `users` map，用于 `CommonResponse.users`（Java `UserAppenderService.getUserMap`）。
///
/// 值形态即 Java `SysUserSmallVo`（见 `_utils::models::SysUserSmallVo`）：
/// username/nickname/qq/phone/logo/remark 六个字段恒在（null 序列化为
/// null），**无 id 字段**（key 即用户 id，前端按 key 关联）。
///
/// 查询**不过滤软删**：Java `SysUserMapper.selectUserWithDelete` 取的就是
/// 含软删用户的行 —— 记录的创建者/编辑者被删后，昵称仍要能被前端解析。
///
/// **字段按调用者角色裁剪**（round-9 P2）：`phone` / `qq` 是个人身份信息，
/// 而访客（匿名 client_credentials）与普通用户通过任意读接口都能拿到点位/
/// 物品的创建者列表。低权角色只回 `username` / `nickname` / `logo` 三个与
/// 前端展示相关的字段，`qq` / `phone` / `remark` 仅对 MapManager 及以上返回。
pub(crate) async fn sys_user_map(
    db: &sea_orm::DatabaseConnection,
    user_ids: &HashSet<i64>,
    role: _utils::types::SystemUserRole,
) -> Result<serde_json::Value> {
    if user_ids.is_empty() {
        return Ok(serde_json::json!({}));
    }
    let mut ids: Vec<i64> = user_ids.iter().copied().collect();
    ids.sort_unstable();
    let mut users = serde_json::Map::new();
    for chunk in ids.chunks(1000) {
        let rows = sys_user_model::Entity::find()
            .filter(sys_user_model::Column::Id.is_in(chunk))
            .all(db)
            .await?;
        for u in rows {
            // 低权角色读不到联系方式（见函数文档）。
            let contact_visible = user_contacts_visible(role);
            let (qq, phone, remark) = if contact_visible {
                (u.qq, u.phone, u.remark)
            } else {
                (None, None, None)
            };
            users.insert(
                u.id.to_string(),
                serde_json::to_value(_utils::models::SysUserSmallVo {
                    username: Some(u.username),
                    nickname: u.nickname,
                    qq,
                    phone,
                    logo: u.logo,
                    remark,
                })?,
            );
        }
    }
    Ok(serde_json::Value::Object(users))
}

/// 父级 is_final（末端标志）维护的统一实现：子级增删后刷新父级派生字段。
///
/// 语义（四域统一）：
/// - `update_many` 批量直写——is_final 是由子级数量推导的**派生字段**，
///   维护它不参与乐观锁：并发子级新增不会因版本号互相冲突，也不会让
///   正在编辑父级实体的用户撞「已更新」；
/// - 同时刷新 update_time（子树变更也是父级变更，审计时间应前进），
///   但不动 version / updater_id（前者见上，后者由真实编辑者语义持有）；
/// - 过滤 del_flag = false（对齐原 find_safety_by_id 语义：软删父级不维护）；
/// - parent_id <= 0（根级哨兵，如 -1/0）直接 Ok 跳过。
///
/// 各域以薄包装传入自己的 Entity 与列（见 area/icon_type/item_type/tag_type
/// 的 set_parent_is_final），调用方错误处理策略不变。
// 列参数（id/is_final/update_time/del_flag）由各域显式传入，换取 helper
// 对任意实体泛化；参数数超 clippy 默认上限，与 action_log 等处同样放行。
#[allow(clippy::too_many_arguments)]
pub(super) async fn set_derived_is_final<E, C>(
    db: &C,
    // sea-orm 2.0 的 update_many() 是关联函数，实体实例不参与调用；
    // 但 E 无法从 E::Column 参数反推（投影不可逆向推断），必须显式传入
    // 以锚定泛型，故保留下划线参数。
    _entity: E,
    id_col: E::Column,
    is_final_col: E::Column,
    update_time_col: E::Column,
    del_flag_col: E::Column,
    parent_id: i64,
    is_final: bool,
) -> Result<()>
where
    E: EntityTrait,
    C: sea_orm::ConnectionTrait,
{
    if parent_id <= 0 {
        return Ok(());
    }
    // update_time 以 Option<NaiveDateTime> 绑定，与四域实体统一的
    // Option<DateTime> 可空列定义对齐（值恒为 Some）。
    E::update_many()
        .col_expr(is_final_col, Expr::value(is_final))
        .col_expr(
            update_time_col,
            Expr::value(Some(chrono::Utc::now().naive_utc())),
        )
        .filter(id_col.eq(parent_id))
        .filter(del_flag_col.eq(false))
        .exec(db)
        .await?;
    Ok(())
}

/// 把 `node_id` 挂到 `candidate_parent_id` 下是否会造出环？
///
/// 自指（parent == self）各域已单独挡掉；这里挡的是更长的一条：
/// 把 A 挂到自己的后代 B 之下（A → … → B → A）。做法是从候选父级沿
/// `parent_id` 向上走到根，途中若遇到 `node_id` 就是环。
///
/// 只遍历未软删的行，并对重复访问去重：脏数据里若已存在环，本函数会终止
/// 而不是死循环。`parent_id <= 0` 视为根，直接放行。
pub(super) async fn creates_parent_cycle<E, C>(
    db: &C,
    _entity: E,
    id_col: E::Column,
    parent_id_col: E::Column,
    del_flag_col: E::Column,
    node_id: i64,
    candidate_parent_id: i64,
) -> Result<bool>
where
    E: EntityTrait,
    C: ConnectionTrait,
{
    if candidate_parent_id <= 0 || candidate_parent_id == node_id {
        // 根级 / 自指：自指由调用方按 Java 文案单独报错，这里不重复判。
        return Ok(false);
    }
    let mut current = candidate_parent_id;
    let mut visited: std::collections::HashSet<i64> = std::collections::HashSet::new();
    while current > 0 && visited.insert(current) {
        if current == node_id {
            return Ok(true);
        }
        let next: Option<i64> = E::find()
            .filter(del_flag_col.eq(false))
            .filter(id_col.eq(current))
            .select_only()
            .column(parent_id_col)
            .into_tuple::<i64>()
            .one(db)
            .await?;
        match next {
            Some(parent) => current = parent,
            None => break,
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::user_contacts_visible;
    use _utils::types::SystemUserRole;

    /// round-10 N-01：联系方式可见性只给 Manager 及以上；JSON 信封与二进制档案
    /// 共用这一个判定。
    #[test]
    fn contacts_are_hidden_from_visitor_and_map_user() {
        assert!(!user_contacts_visible(SystemUserRole::Visitor));
        assert!(!user_contacts_visible(SystemUserRole::MapUser));
        assert!(user_contacts_visible(SystemUserRole::MapPunctuate));
        assert!(user_contacts_visible(SystemUserRole::MapBeta));
        assert!(user_contacts_visible(SystemUserRole::MapManager));
        assert!(user_contacts_visible(SystemUserRole::Admin));
    }
}
