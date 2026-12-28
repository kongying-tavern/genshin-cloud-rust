//! User invitation business logic — mirrors Java `SysUserInvitationService`.

use std::net::SocketAddr;

use anyhow::Result;
use chrono::Utc;
use sea_orm::{
    ActiveValue::{NotSet, Set},
    QueryFilter, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::{
    DatabaseConnectionMap,
    models::system::{sys_user as sys_user_model, sys_user_invitation as inv_model},
};
use _utils::{
    bcrypt,
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{
        PageWindow, SysUserInvitationSmallVo, SysUserInvitationVo, audit_user_ids,
        wrapper::CommonResponse,
    },
    types::{AccessPolicyList, SystemUserRole},
};

/// List invitations with optional filtering by code / username.
pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    code: Option<String>,
    username: Option<String>,
    sort: Option<Vec<String>>,
    window: PageWindow,
) -> Result<CommonResponse<serde_json::Value>> {
    let db = &db.pg_conn;
    let mut query = inv_model::Entity::find_safety();

    if let Some(c) = code {
        query = query.filter(inv_model::Column::Code.eq(c));
    }
    if let Some(u) = username {
        query = query.filter(inv_model::Column::Username.eq(u));
    }

    // 排序（Java `SysUserInvitationService.searchInvitationPage` 的 SortConfig
    // 注册了 id / username / createTime / updateTime）。wire 形态为「字段+」升序 /
    // 「字段-」降序；`PgsqlUtils.toSortConfigurations` 对未知键、无 +/- 后缀的串
    // 一律忽略（不报错），这里同样 continue，全部合法键按顺序生效。
    if let Some(sorts) = sort {
        use sea_orm::QueryOrder;
        for s in sorts {
            let (column, desc) = match s.as_str() {
                "createTime+" => (inv_model::Column::CreateTime, false),
                "createTime-" => (inv_model::Column::CreateTime, true),
                "id+" => (inv_model::Column::Id, false),
                "id-" => (inv_model::Column::Id, true),
                "updateTime+" => (inv_model::Column::UpdateTime, false),
                "updateTime-" => (inv_model::Column::UpdateTime, true),
                "username+" => (inv_model::Column::Username, false),
                "username-" => (inv_model::Column::Username, true),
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
    // Java SysUserInvitationController.listInvitation：对当前页记录各调一次
    // appendUser（creatorId、updaterId）—— 前端邀请管理页按 users 显示创建者昵称。
    let user_ids = audit_user_ids(&items, |inv| inv.creator_id, |inv| inv.updater_id);
    let record: Vec<SysUserInvitationVo> = items
        .into_iter()
        .map(|inv| SysUserInvitationVo {
            version: inv.version,
            id: inv.id,
            create_time: inv.create_time.and_utc().timestamp_millis() as f64,
            updater_id: inv.updater_id,
            update_time: inv
                .update_time
                .map(|t| t.and_utc().timestamp_millis() as f64),
            creator_id: inv.creator_id,
            code: inv.code,
            username: inv.username,
            role_id: inv.role_id.map(|r| r as i64),
            remark: inv.remark,
            access_policy: inv.access_policy,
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

/// Java `StrUtil.isBlank`：null / 空串 / 全空白 → None，否则返回原文（不裁剪）。
fn non_blank(text: Option<String>) -> Option<String> {
    text.filter(|value| !value.trim().is_empty())
}

/// 邀请码相关的 Java 文案（`SysUserInvitationService`）。
const ERR_CODE_REQUIRED: &str = "邀请码不能为空";
const ERR_USERNAME_REQUIRED: &str = "用户名不能为空";
const ERR_CODE_INVALID: &str = "错误的邀请码，请重试";

/// 字节串的小写 hex（hutool `SecureUtil.sha256` / `md5` 的输出形式）。
fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Java `SysUserInvitationDaoImpl` 的邀请码签名：`sign1` = sha256("site." + uuid)
/// 前 6 位，`sign2` = md5(uuid + ".yuanshen") 前 8 位。
///
/// 这里的 MD5 只为复刻 Java 的码格式（兼容性要求，不是安全控制）：两个哈希都
/// 无密钥，任何人都能自行算出；邀请码的有效性取决于 `(code, username)` 必须
/// 命中库中一条未消费的邀请，而非这串签名。
fn invite_code_signs(uuid: &str) -> (String, String) {
    use sha2::{Digest, Sha256};
    let sign1 = hex_lower(&Sha256::digest(format!("site.{uuid}").as_bytes()))[..6].to_string();
    let sign2 = hex_lower(&md5::compute(format!("{uuid}.yuanshen").as_bytes()).0)[..8].to_string();
    (sign1, sign2)
}

/// Java `createInviteCode`：生成 `sign1-sign2-uuid`，uuid 为带连字符的小写随机
/// UUID（`IdUtil.randomUUID()`）。与 Java 同格式，两个后端共用一张邀请表时，
/// 本仓库签发的码在 Java 侧同样能通过校验。
fn generate_invite_code() -> String {
    let uuid = uuid::Uuid::new_v4().to_string();
    let (sign1, sign2) = invite_code_signs(&uuid);
    format!("{sign1}-{sign2}-{uuid}")
}

/// Java `validateInviteCode`：按 `-` 至多切 3 段，不足 3 段即无效；以第 3 段为
/// uuid 重算签名，两段签名逐字相等才有效。Java 的 `/update` 新建邀请时不采纳
/// 请求里的 code、只发签名码，库里的码正常都是这个格式；非签名格式的码（直接
/// 写库，或本仓库旧版本签发的 12 位 hex）在这里被拒，与 Java 一致。
fn validate_invite_code(code: &str) -> bool {
    let mut chunks = code.splitn(3, '-');
    let (Some(sign1), Some(sign2), Some(uuid)) = (chunks.next(), chunks.next(), chunks.next())
    else {
        return false;
    };
    let (expected1, expected2) = invite_code_signs(uuid);
    sign1 == expected1 && sign2 == expected2
}

/// Update or create an invitation by code (upsert semantics).
/// 对齐 Java `updateInvitation`：
/// - username 不能为空；目标用户已存在则不可邀请；
/// - code+username 精确命中 → 更新该行（保留原 code）；
/// - 未命中但同名邀请已存在 → 拒绝（请编辑已有邀请）；
/// - 否则新建：**请求里的 code 被忽略**，一律按 Java 格式签名生成新邀请码；
/// - roleId 缺省 → VISITOR，remark 缺省 → 空串（Java `defaultIfNull` / `blankToDefault`）；
/// - 返回 `{code, username}`（Java `SysUserInvitationSmallVo`）。
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    code: Option<String>,
    username: Option<String>,
    role_id: Option<i64>,
    remark: Option<String>,
    access_policy: Vec<_utils::types::AccessPolicyItemEnum>,
) -> Result<CommonResponse<SysUserInvitationSmallVo>> {
    let db = &db.pg_conn;

    // Java updateInvitation：用户名不能为空
    let Some(username) = non_blank(username) else {
        return Err(DomainError::Business(ERR_USERNAME_REQUIRED.into()).into());
    };
    // Java updateInvitation：用户已存在则不可再邀请
    let user_exists = sys_user_model::Entity::find_safety()
        .filter(sys_user_model::Column::Username.eq(&username))
        .count(db)
        .await?
        > 0;
    if user_exists {
        return Err(DomainError::Business(format!("用户【{username}】已存在，无法邀请")).into());
    }

    // Java：roleId 缺省落 VISITOR；空白 remark 归一化为空串；空白 code 视同
    // 未提供（getInvitation / createInviteCode 对空白值同样按「无 code」处理）。
    let role_id = role_id.unwrap_or(SystemUserRole::Visitor as i64);
    let remark = non_blank(remark).unwrap_or_default();
    let code = non_blank(code);

    let role = match role_id {
        0 => _utils::types::SystemUserRole::Admin,
        1 => _utils::types::SystemUserRole::MapManager,
        2 => _utils::types::SystemUserRole::MapBeta,
        3 => _utils::types::SystemUserRole::MapPunctuate,
        4 => _utils::types::SystemUserRole::MapUser,
        5 => _utils::types::SystemUserRole::Visitor,
        _ => return Err(DomainError::Business("Invalid role id".into()).into()),
    };
    // 安全边界：邀请码不可授予 Admin（管理员仅能由 Admin 直接注册/提拔）。
    // 显式拒绝而非静默降级，防止低权限操作者通过邀请码扩散管理员权限。
    if role == SystemUserRole::Admin {
        return Err(DomainError::Business(
            "Admin role cannot be granted via invitation code".into(),
        )
        .into());
    }
    let access_policy = serde_json::to_value(AccessPolicyList(access_policy))?;

    // Java getInvitation(code, username)：code+username 精确匹配才视为「编辑」
    let existing = match &code {
        Some(c) => {
            inv_model::Entity::find_safety()
                .filter(inv_model::Column::Code.eq(c))
                .filter(inv_model::Column::Username.eq(&username))
                .one(db)
                .await?
        },
        None => None,
    };

    if let Some(inv) = existing {
        let mut am: inv_model::ActiveModel = inv.into();
        am.username = Set(username.clone());
        am.role_id = Set(Some(role));
        am.remark = Set(Some(remark));
        am.access_policy = Set(Some(access_policy));
        am.updater_id = Set(Some(auth.info.id));
        inv_model::Entity::update_safety_strict(am, db).await?;
        return Ok(CommonResponse::new(Ok(SysUserInvitationSmallVo {
            code: code.unwrap_or_default(),
            username,
        })));
    }

    // Java：code+username 未命中时，同名（不同 code）邀请已存在 → 拒绝
    let same_username = inv_model::Entity::find_safety()
        .filter(inv_model::Column::Username.eq(&username))
        .one(db)
        .await?;
    if same_username.is_some() {
        return Err(DomainError::Business(format!(
            "已存在用户【{username}】的邀请，请编辑已有邀请信息"
        ))
        .into());
    }

    // 邀请码：Java 以 `maybeInvitation.orElse(new SysUserInvitation())` 落库，code 取
    // `createInviteCode(invitation.getCode())`——新实体的 code 为 null，所以新建时
    // 请求里的 code 根本不参与，一律按 Java 格式签名生成（`sign1-sign2-uuid`）。
    let code = generate_invite_code();
    let now = Utc::now().naive_utc();
    let am = inv_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),
        code: Set(code.clone()),
        username: Set(username.clone()),
        role_id: Set(Some(role)),
        remark: Set(Some(remark)),
        access_policy: Set(Some(access_policy)),
    };
    // 唯一索引兜底（round-13 P3）：并发同用户名邀请只有一方成功，落败方按
    // 与预检查同一文案返回，而不是把 23505 暴露成通用 500。
    if let Err(error) = inv_model::Entity::insert(am).exec(db).await {
        if crate::functions::api::is_unique_violation(&error) {
            return Err(DomainError::Business("该用户名已有邀请码".into()).into());
        }
        return Err(error.into());
    }
    Ok(CommonResponse::new(Ok(SysUserInvitationSmallVo {
        code,
        username,
    })))
}

/// Java `checkInvitation` 的入参守卫与 `consumeInvitation` 共用：`checkInvitation`
/// 先校验 code 再校验 username，文案与顺序一致。
fn check_invitation_args(
    code: Option<String>,
    username: Option<String>,
) -> Result<(String, String)> {
    let Some(code) = non_blank(code) else {
        return Err(DomainError::Business(ERR_CODE_REQUIRED.into()).into());
    };
    let Some(username) = non_blank(username) else {
        return Err(DomainError::Business(ERR_USERNAME_REQUIRED.into()).into());
    };
    Ok((code, username))
}

/// 按邀请码精简 VO 响应（仅 code + username）。
///
/// 直接序列化实体会把 create_time / del_flag / access_policy 等内部字段泄漏给
/// 未注册的公开调用方。
fn small_vo_response(inv: &inv_model::Model) -> Result<CommonResponse<serde_json::Value>> {
    Ok(CommonResponse::new(Ok(serde_json::to_value(
        _utils::models::SysUserInvitationSmallVo {
            code: inv.code.clone(),
            username: inv.username.clone(),
        },
    )?)))
}

/// Java `checkInvitation` 的签名校验 + 查询部分：`validateInviteCode` 不过 →
/// 「错误的邀请码，请重试」（先于查库）；`code + username` 同时命中 → 返回精简
/// VO，未命中 → `data: null`（Java `getInvitation(code, username)` 为空时的返回，
/// 不另行判断邀请码是否存在）。
async fn find_invitation_for(
    db: &sea_orm::DatabaseConnection,
    code: &str,
    username: &str,
) -> Result<CommonResponse<serde_json::Value>> {
    if !validate_invite_code(code) {
        return Err(DomainError::Business(ERR_CODE_INVALID.into()).into());
    }
    let matched = inv_model::Entity::find_safety()
        .filter(inv_model::Column::Code.eq(code))
        .filter(inv_model::Column::Username.eq(username))
        .one(db)
        .await?;
    match matched {
        Some(inv) => small_vo_response(&inv),
        None => Ok(CommonResponse::new(Ok(serde_json::Value::Null))),
    }
}

/// Check invitation info by code.
/// 公开查询（Java 免登 pass-filter）：校验邀请码并返回邀请信息。
/// 不做登录态校验——该端点在注册流程中于登录前调用。
///
/// 对齐 Java `checkInvitation`：code 空白 →「邀请码不能为空」，username 空白 →
/// 「用户名不能为空」，签名格式不对 →「错误的邀请码，请重试」，格式正确但
/// `code + username` 未命中 → `data: null`。
pub async fn do_info_public(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
    code: Option<String>,
    username: Option<String>,
) -> Result<CommonResponse<serde_json::Value>> {
    // 公开端点限流：每 IP 每分钟最多 30 次查询（邀请码探测/爆破面，
    // 每次请求都打一次 DB 等值查询）
    super::rate_limit::enforce_ip_rate_limit("invite_info", ip.ip(), 30, 60).await?;
    let (code, username) = check_invitation_args(code, username)?;
    find_invitation_for(&db.pg_conn, &code, &username).await
}

pub async fn do_info(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    code: Option<String>,
    username: Option<String>,
) -> Result<CommonResponse<serde_json::Value>> {
    auth.require_non_anonymous()?;
    let (code, username) = check_invitation_args(code, username)?;
    find_invitation_for(&db.pg_conn, &code, &username).await
}

/// 消费邀请时建号用的权限策略：沿用邀请上的配置（Java
/// `defaultIfNull(foundInvitation.getAccessPolicy(), List.of())`）。SQL NULL 与 JSON
/// `null` 都按未配置落空列表（与 Java 写入一致，不落 NULL）；值读不懂时明确报错，
/// 不把「读不懂的策略」静默当成「无限制」。
fn inherited_access_policy(value: Option<&serde_json::Value>) -> Result<AccessPolicyList> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(AccessPolicyList::default()),
        Some(value) => Ok(serde_json::from_value::<AccessPolicyList>(value.clone())?),
    }
}

/// Consume (use) an invitation code — creates the invited user with the
/// invitation's role, then deletes the invitation code.
/// 返回 `{userId, result}`，对齐前端 `SysUserInvitationConsumeResultVo`。
#[allow(clippy::too_many_arguments)]
pub async fn do_consume(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
    code: Option<String>,
    username: Option<String>,
    password: Option<String>,
    nickname: Option<String>,
) -> Result<CommonResponse<serde_json::Value>> {
    // 公开端点限流：每 IP 每分钟最多 30 次消费尝试（邀请码猜测面；每次
    // 请求含事务 + bcrypt cost-12，先于任何 DB 工作拒绝滥用）
    super::rate_limit::enforce_ip_rate_limit("invite_consume", ip.ip(), 30, 60).await?;
    // Java consumeInvitation 校验顺序：先用户名空白 →「用户名不能为空」，
    // 再邀请码空白 →「邀请码不能为空」，再签名格式 →「错误的邀请码，请重试」
    // （`validateInviteCode`，先于查库），最后按 (code, username) 命中邀请记录。
    let Some(username) = non_blank(username) else {
        return Err(DomainError::Business(ERR_USERNAME_REQUIRED.into()).into());
    };
    let Some(code) = non_blank(code) else {
        return Err(DomainError::Business(ERR_CODE_REQUIRED.into()).into());
    };
    if !validate_invite_code(&code) {
        return Err(DomainError::Business(ERR_CODE_INVALID.into()).into());
    }
    let db = &db.pg_conn;

    // 先确认 (code, username) 命中未消费邀请再做密码哈希/策略校验：否则
    // 合法格式但不存在的邀请码也能触发一次 bcrypt（公开端点 CPU 放大面）。
    // 真正消费仍在事务内原子抢占（防并发重复消费）。
    inv_model::Entity::find_safety()
        .filter(inv_model::Column::Code.eq(&code))
        .filter(inv_model::Column::Username.eq(&username))
        .one(db)
        .await?
        // Java consumeInvitation：邀请码无效（不存在 / 已消费被软删 / 与用户名不匹配）同文案
        .ok_or_else(|| DomainError::Business(ERR_CODE_INVALID.into()))?;

    let now = Utc::now().naive_utc();
    // 前端注册流程必带密码；缺省时生成随机密码（邀请人可再通过管理员改密）。
    // 随机短串（uuid 前 12 位）替代 `{code}_{timestamp}`：后者可从邀请码与
    // 时间戳推算，随机串不可推算。
    let password = password
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..12].to_string());
    // 与注册 / 改密共用同一强度策略；哈希（CPU 密集）放在事务开启之前，
    // 避免在异步 worker 上阻塞并缩短行锁持有时间。
    super::user::ensure_password_policy(&password)?;
    // bcrypt 只编码前 72 字节：超长口令按业务错误拒绝（round-9 P3）。
    super::user::ensure_password_length_public(&password)?;
    let password_hash = bcrypt::generate_storage_password_async(password).await?;

    // 事务内完成「查邀请 → 抢占消费 → 建用户」，防并发重复消费
    let txn = db.begin().await?;

    let inv = inv_model::Entity::find_safety()
        .filter(inv_model::Column::Code.eq(&code))
        .filter(inv_model::Column::Username.eq(&username))
        .one(&txn)
        .await?
        // Java consumeInvitation：邀请码无效（不存在 / 已消费被软删 / 与用户名不匹配）同文案
        .ok_or_else(|| DomainError::Business(ERR_CODE_INVALID.into()))?;

    // 条件软删抢占邀请码：并发消费时，后到的事务会等锁并在拿到行锁后重新
    // 评估 WHERE（del_flag=false 已不再满足）→ 影响行数为 0，说明已被消费，
    // 回滚并报错，杜绝同一邀请码被重复使用。
    let claimed = inv_model::Entity::update_many()
        .col_expr(
            inv_model::Column::DelFlag,
            sea_orm::sea_query::Expr::value(true),
        )
        .col_expr(
            inv_model::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(now),
        )
        .filter(inv_model::Column::Id.eq(inv.id))
        .filter(inv_model::Column::DelFlag.eq(false))
        .exec(&txn)
        .await?
        .rows_affected;
    if claimed == 0 {
        txn.rollback().await?;
        return Err(DomainError::Business(ERR_CODE_INVALID.into()).into());
    }

    // 用户已存在：不重复创建，返回 EXISTING 供前端直接走登录（回滚抢占，
    // 保留邀请码不被消耗）
    if let Some(user) = sys_user_model::Entity::find_safety()
        .filter(sys_user_model::Column::Username.eq(&username))
        .one(&txn)
        .await?
    {
        txn.rollback().await?;
        return Ok(CommonResponse::new(Ok(serde_json::json!({
            "userId": user.id,
            "result": "EXISTING",
        }))));
    }

    // 策略沿用邀请上的配置（Java defaultIfNull(foundInvitation.getAccessPolicy(),
    // List.of())）。
    let access_policy = inherited_access_policy(inv.access_policy.as_ref())?;
    let user_am = sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置；自助注册/邀请码消费时尚无
        // 操作者行（新用户 ID 插入前不存在，FK 不接受 0）——记 NULL 表示系统/匿名
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),

        username: Set(username),
        password: Set(password_hash),
        // Java `StrUtil.blankToDefault(invitationDto.getNickname(), "")`
        nickname: Set(Some(non_blank(nickname).unwrap_or_default())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(match inv.role_id {
            // 防御：历史遗留的 Admin 邀请码（新逻辑已禁止创建）消费时降级为 MapUser
            Some(SystemUserRole::Admin) => SystemUserRole::MapUser,
            // Java `defaultIfNull(foundInvitation.getRoleId(), VISITOR.ordinal())`
            Some(role) => role,
            None => SystemUserRole::Visitor,
        }),
        access_policy: Set(Some(access_policy)),
        // Java `StrUtil.blankToDefault(foundInvitation.getRemark(), "")`
        remark: Set(Some(non_blank(inv.remark.clone()).unwrap_or_default())),
    };
    // 唯一索引兜底（round-13 P3）：并发消费不同邀请码但用户名相同，落败方
    // 按预检查同一文案返回业务错误（事务回滚，邀请码不被误耗），而不是把
    // 23505 暴露成通用 500。
    let res = match sys_user_model::Entity::insert(user_am).exec(&txn).await {
        Ok(res) => res,
        Err(error) if crate::functions::api::is_unique_violation(&error) => {
            return Err(DomainError::Business("该用户名已存在".into()).into());
        },
        Err(error) => return Err(error.into()),
    };

    // 提交事务：用户落库 + 邀请码软删一起生效；任一步失败则整体回滚
    txn.commit().await?;
    Ok(CommonResponse::new(Ok(serde_json::json!({
        "userId": res.last_insert_id,
        "result": "SUCCESS",
    }))))
}

/// Delete an invitation by id (soft delete).
///
/// 对齐 Java `deleteInvitation`：任何情况都返回 `data:true`——不存在的 id
/// 视为「已删除」（幂等），不报错。
pub async fn do_delete(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    id: i64,
) -> Result<CommonResponse<bool>> {
    let db = &db.pg_conn;
    let Some(inv) = inv_model::Entity::find_safety_by_id(id).one(db).await? else {
        return Ok(CommonResponse::new(Ok(true)));
    };
    let mut am: inv_model::ActiveModel = inv.into();
    am.del_flag = Set(true);
    // 审计字段：软删也是修改，设置 update 组
    am.updater_id = Set(Some(_auth.info.id));
    inv_model::Entity::delete_safety(am)?.exec(db).await?;
    Ok(CommonResponse::new(Ok(true)))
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

    /// Java StrUtil.isBlank：null / 空串 / 全空白都是「空」，非空白原样保留。
    #[test]
    fn non_blank_treats_whitespace_as_blank_and_keeps_raw_text() {
        assert_eq!(non_blank(None), None);
        assert_eq!(non_blank(Some(String::new())), None);
        assert_eq!(non_blank(Some("  \t ".into())), None);
        assert_eq!(
            non_blank(Some(" invitee ".into())),
            Some(" invitee ".into())
        );
    }

    /// Java checkInvitation 的守卫顺序：先 code 后 username，文案逐字一致。
    #[test]
    fn check_invitation_args_reports_code_before_username() {
        assert_eq!(
            business_message(check_invitation_args(None, None).unwrap_err()),
            "邀请码不能为空"
        );
        assert_eq!(
            business_message(check_invitation_args(Some("  ".into()), None).unwrap_err()),
            "邀请码不能为空"
        );
        assert_eq!(
            business_message(
                check_invitation_args(Some("C-1".into()), Some(" ".into())).unwrap_err()
            ),
            "用户名不能为空"
        );
        assert_eq!(
            check_invitation_args(Some("C-1".into()), Some("u".into())).unwrap(),
            ("C-1".to_string(), "u".to_string())
        );
    }

    /// 签名算法与 Java `createInviteCode` 一致：期望值由独立实现（Python
    /// hashlib：sha256("site." + uuid) 前 6 位、md5(uuid + ".yuanshen") 前 8 位）
    /// 预先算出，不是用本函数自己生成的。
    #[test]
    fn invite_code_signs_match_independently_computed_vectors() {
        assert_eq!(
            invite_code_signs("00000000-0000-4000-8000-000000000000"),
            ("53c696".to_string(), "eee458d7".to_string())
        );
        assert_eq!(
            invite_code_signs("ffffffff-ffff-4fff-8fff-ffffffffffff"),
            ("44d370".to_string(), "7b520bdc".to_string())
        );
    }

    /// 生成的码即 Java 格式（`sign1-sign2-uuid`，uuid 为规范带连字符小写），
    /// 且能通过 `validate_invite_code`。
    #[test]
    fn generated_invite_code_has_java_shape_and_validates() {
        let first = generate_invite_code();
        let second = generate_invite_code();
        assert_ne!(first, second);
        for code in [&first, &second] {
            let mut chunks = code.splitn(3, '-');
            let (sign1, sign2, uuid) = (chunks.next(), chunks.next(), chunks.next());
            let (Some(sign1), Some(sign2), Some(uuid)) = (sign1, sign2, uuid) else {
                panic!("{code} must have three dash-separated chunks")
            };
            assert_eq!(sign1.len(), 6, "{code}");
            assert_eq!(sign2.len(), 8, "{code}");
            assert_eq!(
                uuid::Uuid::parse_str(uuid).unwrap().to_string(),
                uuid,
                "{code}: uuid chunk must be the canonical dashed lowercase form"
            );
            assert!(
                sign1
                    .bytes()
                    .chain(sign2.bytes())
                    .all(|b| b.is_ascii_hexdigit())
            );
            assert!(validate_invite_code(code), "{code} must validate");
        }
    }

    /// Java `validateInviteCode`：不足 3 段、签名不符、被改动的 uuid 与大小写
    /// 差异一律无效；本仓库旧版的 12 位 hex 码同样过不了。
    #[test]
    fn validate_invite_code_rejects_non_signed_and_tampered_codes() {
        assert!(validate_invite_code(
            "53c696-eee458d7-00000000-0000-4000-8000-000000000000"
        ));
        for code in [
            "",
            "WELCOME2026",
            "0123456789ab",
            "53c696-eee458d7",
            "-eee458d7-00000000-0000-4000-8000-000000000000",
            "53c696--00000000-0000-4000-8000-000000000000",
            "53c697-eee458d7-00000000-0000-4000-8000-000000000000",
            "53c696-eee458d8-00000000-0000-4000-8000-000000000000",
            "53c696-eee458d7-00000000-0000-4000-8000-000000000001",
            "53C696-EEE458D7-00000000-0000-4000-8000-000000000000",
            " 53c696-eee458d7-00000000-0000-4000-8000-000000000000",
        ] {
            assert!(!validate_invite_code(code), "{code:?} must be rejected");
        }
    }

    /// Java `defaultIfNull(foundInvitation.getAccessPolicy(), List.of())`：SQL NULL
    /// 与 JSON `null` 都落空列表；读不懂的值报错而不是静默放宽成「无限制」。
    #[test]
    fn inherited_access_policy_defaults_null_and_rejects_garbage() {
        use _utils::types::AccessPolicyItemEnum;
        let empty = AccessPolicyList(vec![]);
        assert_eq!(inherited_access_policy(None).unwrap(), empty);
        assert_eq!(
            inherited_access_policy(Some(&serde_json::Value::Null)).unwrap(),
            empty
        );
        assert_eq!(
            inherited_access_policy(Some(&serde_json::json!([]))).unwrap(),
            empty
        );
        assert_eq!(
            inherited_access_policy(Some(&serde_json::json!(["ip:same_last_ip"]))).unwrap(),
            AccessPolicyList(vec![AccessPolicyItemEnum::IpSameLastIp])
        );
        assert!(inherited_access_policy(Some(&serde_json::json!({"a": 1}))).is_err());
        assert!(inherited_access_policy(Some(&serde_json::json!("ip:same_last_ip"))).is_err());
    }
}
