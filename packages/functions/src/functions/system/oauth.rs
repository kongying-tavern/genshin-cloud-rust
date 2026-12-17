use anyhow::{Result, anyhow};
use once_cell::sync::Lazy;
use std::net::SocketAddr;

use redis::{AsyncTypedCommands, SetOptions};
use sea_orm::{
    ActiveEnum,
    ActiveValue::{NotSet, Set},
    QueryOrder,
    prelude::*,
};

use _database::{DatabaseConnectionMap, models};
use _utils::{
    bcrypt::verify_password_async,
    db_operations::SafeEntityTrait,
    env_flags::env_flag,
    errors::DomainError,
    jwt::{Claims, EXPIRED_APPEND_DURATION, REFRESH_APPEND_DURATION, generate_token, verify_token},
    models::{AccessPathVo, SysUserVO},
    types::{
        AccessPolicyItemEnum, AccessPolicyList, SystemActionLogAction, SystemUserRole,
        auth::{OauthAnonymousResponse, OauthLoginResponse, OauthScopeType, OauthTokenType},
    },
};

/// 基础设施错误（数据库 / Redis 等）不回传实现细节，统一为通用文案，
/// 避免向客户端暴露 SQL / 连接等内部信息。
fn internal_error(_err: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("Internal server error")
}

/// Java `DeviceStatusEnum`（DeviceStatusEnum.java:10-14）三态在
/// `sys_user_device.status` 列上的取值：0 = 未知（登录时登记的默认态）、
/// 1 = 有效（白名单）、2 = 禁用。
const DEVICE_STATUS_UNKNOWN: i32 = 0;
const DEVICE_STATUS_VALID: i32 = 1;
const DEVICE_STATUS_BLOCKED: i32 = 2;

/// 单条策略的判定输出（Java `BoolLogicPair` 的三个字段）。
///
/// - `passed`：该策略是否通过；
/// - `is_or`：聚合逻辑（Java `LogicEnum`）——`same_last_*` / `pass_allow_*`
///   是 OR（任一通过即通过），`block_disallow_*` 是 AND；
/// - `truncated`：AND 型策略失败即截断整条判定链（Java tester 的
///   `truncated = isAccess != true`），后续策略不再判定。
struct PolicyResult {
    passed: bool,
    is_or: bool,
    truncated: bool,
}

impl PolicyResult {
    /// OR 型策略（Java tester 的 `truncated = false`）。
    fn or(passed: bool) -> Self {
        Self {
            passed,
            is_or: true,
            truncated: false,
        }
    }

    /// AND 型策略：失败即截断（Java `BoolLogicPair.create(isAccess, AND,
    /// isAccess != true)`——`truncated` 恰为 `!passed`）。
    fn and(passed: bool) -> Self {
        Self {
            passed,
            is_or: false,
            truncated: !passed,
        }
    }
}

/// 最近一次登录的设备行（Java 各 tester 的 `lastLoginDevice`）：在
/// `last_login_time` 非空的行里取时间最大者；并列时取 id 较小者（Java 的
/// 设备列表按 id 升序取出（`getDeviceList` 的 orderByAsc），稳定排序后
/// `findFirst`）。
fn last_login_device(
    device_list: &[models::system::sys_user_device::Model],
) -> Option<&models::system::sys_user_device::Model> {
    let mut candidates: Vec<&models::system::sys_user_device::Model> = device_list
        .iter()
        .filter(|device| device.last_login_time.is_some())
        .collect();
    candidates.sort_by(|a, b| {
        b.last_login_time
            .cmp(&a.last_login_time)
            .then_with(|| a.id.cmp(&b.id))
    });
    candidates.first().copied()
}

/// 单条策略判定（Java `AccessPolicyTester` 的四个已实现策略）。返回 `None`
/// 表示该策略本仓库未实现（三个地区策略：`ip:same_last_region` /
/// `ip:pass_allow_region` / `ip:block_disallow_region`，见仓库文档登记），
/// 聚合器按 Java 对「无 tester 策略」的处理跳过。
fn test_policy(
    policy: AccessPolicyItemEnum,
    device_list: &[models::system::sys_user_device::Model],
    current_ipv4: Option<&str>,
    current_device_id: &str,
) -> Option<PolicyResult> {
    match policy {
        // Java `testIpWithSameLastIp`（OR）：当前 IP 等于最近一次登录的 IP；
        // 没有任何登录过的历史行 → 通过（:26-27）。
        AccessPolicyItemEnum::IpSameLastIp => Some(PolicyResult::or(
            last_login_device(device_list)
                .map(|last| last.ipv4.as_deref() == current_ipv4)
                .unwrap_or(true),
        )),
        // Java `testDevWithSameLastDevice`（OR）：当前设备等于最近一次登录的设备。
        AccessPolicyItemEnum::DevSameLastDevice => Some(PolicyResult::or(
            last_login_device(device_list)
                .map(|last| last.device_id == current_device_id)
                .unwrap_or(true),
        )),
        // Java `testIpWithPassAllowIp`（OR）：当前 IP 在**全部 VALID(1) 行**的
        // IP 集内（:38-43）——status=1 是白名单，不参与封禁判定（A1）。
        AccessPolicyItemEnum::IpPassAllowIp => {
            Some(PolicyResult::or(device_list.iter().any(|device| {
                device.status == DEVICE_STATUS_VALID && device.ipv4.as_deref() == current_ipv4
            })))
        },
        // Java `testDevWithPassAllowDevice`（OR）：当前设备在全部 VALID 行的
        // 设备集内（:140-145）。
        AccessPolicyItemEnum::DevPassAllowDevice => {
            Some(PolicyResult::or(device_list.iter().any(|device| {
                device.status == DEVICE_STATUS_VALID && device.device_id == current_device_id
            })))
        },
        // Java `testIpWithBlockDisallowIp`（AND）：当前 IP 不在**BLOCKED(2) 行**
        // 的 IP 集内（:53-58）——只拦禁用，VALID / UNKNOWN 行不命中（A1）。
        AccessPolicyItemEnum::IpBlockDisallowIp => {
            Some(PolicyResult::and(!device_list.iter().any(|device| {
                device.status == DEVICE_STATUS_BLOCKED && device.ipv4.as_deref() == current_ipv4
            })))
        },
        // Java `testDevWithBlockDisallowDevice`（AND）：当前设备不在 BLOCKED 行
        // 的设备集内（:155-160）。
        AccessPolicyItemEnum::DevBlockDisallowDevice => {
            Some(PolicyResult::and(!device_list.iter().any(|device| {
                device.status == DEVICE_STATUS_BLOCKED && device.device_id == current_device_id
            })))
        },
        // 地区三策略未实现：继续放行（Java 上它们有 tester，会真实判定——
        // 这是登记在案的已知偏差）。
        _ => None,
    }
}

/// 策略聚合器（Java `SysUserDeviceService.checkDeviceAccessPolicies` :94-130）：
/// 单变量按策略顺序折叠——OR 型 `policyPass |= value`、AND 型
/// `policyPass &= value`；AND 失败即截断（tester 的 truncated），提前返回；
/// 空策略列表直接通过（`CollUtil.isEmpty` → true）。
///
/// 注意 Java 的折叠是**顺序敏感**的单变量：`[AND 通过, OR 失败]` 折出
/// `true | false = true`（通过），与「OR 组任一通过 AND AND 组全通过」的
/// 概括在混合乱序时不同——这里照抄 Java 的精确语义。
///
/// 返回 `(accessible, 逐策略判定结果)`；后者按 Java :113-120 的顺序追加
/// （`{policy, passed}`），随登录日志 `extraData.accessPaths` 落库，截断时
/// 停在截断处。未实现的策略不产出条目（对齐 Java 对无 tester 策略的跳过）。
///
/// 无任何已实现策略命中时 Java 对 null 拆箱会 NPE（`Boolean → boolean`），
/// 本仓库只有未实现的地区策略会走到该分支，按放行处理（镜像原则：不照抄崩溃）。
fn judge_device_access(
    device_list: &[models::system::sys_user_device::Model],
    current_ipv4: Option<&str>,
    current_device_id: &str,
    access_policy: &[AccessPolicyItemEnum],
) -> (bool, Vec<AccessPathVo>) {
    if access_policy.is_empty() {
        return (true, Vec::new());
    }
    let mut policy_pass: Option<bool> = None;
    let mut access_paths: Vec<AccessPathVo> = Vec::new();
    for policy in access_policy {
        let Some(result) = test_policy(*policy, device_list, current_ipv4, current_device_id)
        else {
            continue;
        };
        policy_pass = Some(match (policy_pass, result.is_or) {
            (None, _) => result.passed,
            (Some(previous), true) => previous | result.passed,
            (Some(previous), false) => previous & result.passed,
        });
        access_paths.push(AccessPathVo {
            policy: policy.to_string(),
            passed: result.passed,
        });
        if result.truncated {
            // Java checkDeviceAccessPolicies:123-125：截断提前返回
            return (policy_pass.unwrap_or(false), access_paths);
        }
    }
    (policy_pass.unwrap_or(true), access_paths)
}

/// 该用户的全部设备行（Java `SysUserDeviceDaoImpl.getDeviceList`：
/// eq(userId) + orderByAsc(id)，软删行由 find_safety 过滤）。
async fn load_device_list(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
) -> Result<Vec<models::system::sys_user_device::Model>> {
    models::system::sys_user_device::Entity::find_safety()
        .filter(models::system::sys_user_device::Column::UserId.eq(Some(user_id)))
        .order_by_asc(models::system::sys_user_device::Column::Id)
        .all(db)
        .await
        .map_err(internal_error)
}

/// 按用户的 access_policy **只读**判定登录环境（IP / 设备）。
///
/// refresh 授权路径使用本函数（维持现状：只影响响应 `message`，不写设备行、
/// 不写日志——Java refresh 是否也走 token enhancer 待线上双端动态确认后再补）。
/// 密码登录路径走 [`register_device_and_check_policy`]（含设备登记）。
///
/// 数据源为 `sys_user_device` 表的全量设备行：
/// - `ip:same_last_ip` / `dev:same_last_device`：与最近一次登录的 IP / 设备
///   相同（无历史行 → 通过）；多条 OR 型策略任一通过即通过
/// - `ip:pass_allow_ip` / `dev:pass_allow_device`：当前 IP / 设备在全部
///   VALID(1) 行的白名单集内
/// - `ip:block_disallow_ip` / `dev:block_disallow_device`：当前 IP / 设备
///   不在 BLOCKED(2) 行的封禁集内，失败即截断整条判定链
/// - 地区三策略未实现，放行（登记为已知偏差）
///
/// `SKIP_ACCESS_POLICY` 为真时直接判通过（`accessPaths = []`，e2e 依赖该分支）。
/// 判定数据源故障时按「策略未通过」警告放行（与既有错误语义一致，不拦截登录）。
async fn judge_access_policy(
    db: &DatabaseConnectionMap,
    user_id: i64,
    access_policy: &[AccessPolicyItemEnum],
    ip: SocketAddr,
    user_agent: &str,
) -> (bool, Vec<AccessPathVo>) {
    // 本地/测试环境可跳过全部登录环境策略（IP/设备绑定等）。
    if env_flag("SKIP_ACCESS_POLICY") {
        return (true, Vec::new());
    }
    let device_list = match load_device_list(&db.pg_conn, user_id).await {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!(user_id, error = %err, "load device list failed (treated as policy violation, allowed through)");
            return (false, Vec::new());
        },
    };
    judge_device_access(
        &device_list,
        Some(&ip.ip().to_string()),
        user_agent,
        access_policy,
    )
}

/// 登录成功路径的设备登记 + 策略判定（Java `SysUserDeviceService.checkDeviceAccess`
/// :60-79 的完整顺序）：
/// 1. 取该用户的全部设备行（`getDeviceList`，id 升序）；
/// 2. 按 (IP, User-Agent) 找当前行（`findDevice` 的两元组匹配），未命中则插入
///    新行（`createNewDevice` + `addNewDevice`：status=UNKNOWN(0)、
///    `last_login_time = NULL`）；
/// 3. 以**插入前**的设备列表跑策略判定（Java 的 deviceList 在建行之前取好，
///    新插入的行不参与本次判定）；
/// 4. 策略通过才刷新当前行的 `last_login_time`（`updateDeviceLoginTime`）。
///
/// 返回 `(accessible, accessPaths)`；判定失败（设备行读不出来）按「策略未通过」
/// 警告放行；登记 / 刷时间失败只记 warn，不拦截登录。`SKIP_ACCESS_POLICY` 为真
/// 时跳过判定（`accessible = true`、`accessPaths = []`），设备登记与刷时间照常
/// 执行（e2e 依赖该分支）。
async fn register_device_and_check_policy(
    db: &DatabaseConnectionMap,
    user_id: i64,
    ip: SocketAddr,
    user_agent: &str,
    access_policy: &[AccessPolicyItemEnum],
) -> (bool, Vec<AccessPathVo>) {
    let skip = env_flag("SKIP_ACCESS_POLICY");
    let db = &db.pg_conn;
    let ip_str = ip.ip().to_string();

    // 1. 设备列表（判定与登记共用一次读取）
    let device_list = match load_device_list(db, user_id).await {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!(user_id, error = %err, "load device list failed (treated as policy violation, allowed through)");
            return (false, Vec::new());
        },
    };

    // 2. 找当前 (IP, UA) 行，未命中登记新行。登记与判定解耦：建行失败不拦截
    //    判定（Java 在此处失败会让登录 500，镜像原则取最近合理行为——照常
    //    判定与放行，只丢一行设备登记）。
    let current_row: Option<i64> = match device_list.iter().find(|device| {
        device.ipv4.as_deref() == Some(ip_str.as_str()) && device.device_id == user_agent
    }) {
        Some(device) => Some(device.id),
        None => match insert_new_device(db, user_id, &ip_str, user_agent).await {
            Ok(id) => Some(id),
            Err(err) => {
                tracing::warn!(user_id, error = %err, "register device failed (login allowed through)");
                None
            },
        },
    };

    // 3. 策略判定（SKIP 分支：直接通过、空 accessPaths）
    let (accessible, access_paths) = if skip {
        (true, Vec::new())
    } else {
        judge_device_access(&device_list, Some(&ip_str), user_agent, access_policy)
    };

    // 4. 策略通过才刷新最近登录时间（SKIP 分支照常刷，e2e 依赖）
    if accessible
        && let Some(row_id) = current_row
        && let Err(err) = update_device_login_time(db, row_id).await
    {
        tracing::warn!(user_id, device_row = row_id, error = %err, "refresh last_login_time failed (login allowed through)");
    }

    (accessible, access_paths)
}

/// 新登记一行设备（Java `SysUserDeviceDaoImpl.createNewDevice` + `addNewDevice`：
/// status=UNKNOWN(0)、`last_login_time = NULL`，返回带 id 的行）。设备按
/// (user_id, ipv4, device_id) 键控（Java `findDevice` 的两元组 + userId 过滤）；
/// 已有行不再覆写 IP（修复前按 (user, UA) 建行并覆写 IP，管理员对 (IP, UA)
/// 的封禁会被 IP 漂移静默失效）。审计字段 create/update 两组全设；creator /
/// updater 记登录用户本人（Java 登录请求无 userId 头、落 NULL——Rust 刻意保留
/// 审计信息，登记为差异）。
async fn insert_new_device(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
    ip_str: &str,
    user_agent: &str,
) -> Result<i64> {
    let now = chrono::Utc::now().naive_utc();
    let am = models::system::sys_user_device::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(user_id)),
        updater_id: Set(Some(user_id)),
        del_flag: Set(false),
        user_id: Set(Some(user_id)),
        device_id: Set(user_agent.to_string()),
        ipv4: Set(Some(ip_str.to_string())),
        status: Set(DEVICE_STATUS_UNKNOWN),
        last_login_time: Set(None),
    };
    let res = models::system::sys_user_device::Entity::insert(am)
        .exec(db)
        .await?;
    Ok(res.last_insert_id)
}

/// 刷新设备行的最近登录时间（Java `SysUserDeviceDaoImpl.updateDeviceLoginTime`
/// :83-92：`UPDATE … SET last_login_time = now WHERE id = ?`——只刷这一个字段，
/// 不经过 updateFill（update_time / updater_id 不动、乐观锁 version 不递增），
/// 也不覆写 IP / status。0 行命中（并发软删等）与 Java 一致视为无事发生）。
async fn update_device_login_time(db: &sea_orm::DatabaseConnection, row_id: i64) -> Result<()> {
    let am = models::system::sys_user_device::ActiveModel {
        id: Set(row_id),
        last_login_time: Set(Some(chrono::Utc::now().naive_utc())),
        ..Default::default()
    };
    match models::system::sys_user_device::Entity::update(am)
        .exec(db)
        .await
    {
        Ok(_) | Err(DbErr::RecordNotFound(_)) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// 登录响应 `env` 字段来源（Java 契约：Spring active profile 的对应物）。
/// 读 `APP_ENV`（去空白、转小写），未设置或为空时默认 `dev`；生产部署应
/// 显式设置 `APP_ENV=prod`。
fn environment_id() -> String {
    std::env::var("APP_ENV")
        .ok()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "dev".to_string())
}

/// Java `AuthorizationServerConfiguration` tokenEnhancer 告警文案：
/// 设备或 IP 策略不命中时随 token 响应返回，放行但提示前端告警。
const DEVICE_ACCESS_WARNING_MESSAGE: &str = "账户登录设备或IP存在波动，请注意账号安全";

fn device_access_message(device_accessible: bool) -> String {
    if device_accessible {
        String::new()
    } else {
        DEVICE_ACCESS_WARNING_MESSAGE.to_string()
    }
}

/// 为用户签发 access/refresh token（含 Redis 会话存储，Redis 不可用时降级）。
///
/// access 与 refresh 使用**不同的 jti**（S2：access token 无法冒充 refresh），
/// Redis 键结构：
/// - `jwt:access:{uid}:{access_jti}` → 用户 VO JSON（受保护端点校验）
/// - `jwt:refresh:{uid}:{refresh_jti}` → 配对 access_jti 字符串（refresh
///   端点校验；轮换时据此吊销旧 access token）
async fn issue_token(
    db: &DatabaseConnectionMap,
    item: &models::system::sys_user::Model,
    device_accessible: bool,
) -> Result<OauthLoginResponse> {
    let access_jti = Uuid::now_v7();
    let refresh_jti = Uuid::now_v7();
    let now = chrono::Utc::now();
    let access_token = generate_token(
        now,
        item.id,
        access_jti,
        "access",
        chrono::Duration::days(15),
    )
    .await?;
    let refresh_token = generate_token(
        now,
        item.id,
        refresh_jti,
        "refresh",
        chrono::Duration::days(30),
    )
    .await?;

    let id = item.id;
    let vo: SysUserVO = item.clone().into();

    // Store the session pair in Redis. With REDIS_REQUIRED=true a failed
    // write must fail the login (a token that oauth_parse_token immediately
    // rejects is worse than an explicit error); otherwise keep the documented
    // best-effort degradation for e2e/dev without Redis.
    let access_key = format!("jwt:access:{}:{}", id, access_jti);
    let refresh_key = format!("jwt:refresh:{}:{}", id, refresh_jti);
    store_session_pair(
        db,
        access_key,
        serde_json::to_string(&vo)?,
        refresh_key,
        access_jti.to_string(),
    )
    .await?;

    Ok(OauthLoginResponse {
        access_token,
        refresh_token,
        token_type: OauthTokenType::Bearer,
        expires_in: EXPIRED_APPEND_DURATION.as_seconds_f32() as i64,
        scope: OauthScopeType::All,
        jti: access_jti,
        // Java 契约（AuthorizationServerConfiguration additionalInfo）：
        // 前端 `SysToken` 依赖 userId / userRoles 恢复用户态与权限掩码；
        // env / message 为必有字符串字段（null 会破坏前端契约）。
        user_id: id,
        user_roles: vec![role_code(item.role_id)],
        env: Some(environment_id()),
        message: Some(device_access_message(device_accessible)),
    })
}

/// SystemUserRole → Java `RoleEnum` code（前端 `RoleTypeEnum` 契约）。
///
/// 代码必须与 Java `RoleEnum`（`genshin-map-data-system-model` 的 `RoleEnum.java`）
/// 逐字一致：`userRoles` 随登录 / 刷新响应发给前端，前端按 code 查权限掩码
/// （`ROLE_MASK_MAP[role.code]`、`HIDDEN_FLAG_BINARY_MASK`），对不上的 code 得到
/// `undefined` 掩码。`MAP_NEIGUI` 是测试打点员的历史名——Java 与前端
/// （`RoleTypeEnum.MAP_BETA`，2026-04 起）都已改用 `MAP_BETA`，这里不再签发。
fn role_code(role: _utils::types::SystemUserRole) -> String {
    match role {
        _utils::types::SystemUserRole::Admin => "ADMIN",
        _utils::types::SystemUserRole::MapManager => "MAP_MANAGER",
        _utils::types::SystemUserRole::MapBeta => "MAP_BETA",
        _utils::types::SystemUserRole::MapPunctuate => "MAP_PUNCTUATE",
        _utils::types::SystemUserRole::MapUser => "MAP_USER",
        _utils::types::SystemUserRole::Visitor => "VISITOR",
    }
    .to_string()
}

/// 密码登录签发的完整结果：token 响应体之外还带策略判定结果
/// （`device_accessible` / `accessPaths`），供外层按 Java 语义写登录日志
/// （`is_error = !isDeviceAccessible`，AuthorizationServerConfiguration.java:84）。
struct LoginOutcome {
    resp: OauthLoginResponse,
    device_accessible: bool,
    access_paths: Vec<AccessPathVo>,
}

async fn oauth_password_login_inner(
    db: &DatabaseConnectionMap,
    item: models::system::sys_user::Model,
    password_raw: String,
    ip: SocketAddr,
    user_agent: &str,
) -> Result<LoginOutcome> {
    if !verify_password_async(password_raw, item.password.clone()).await? {
        return Err(DomainError::Business("Invalid username or password".into()).into());
    }

    // 身份验证通过后，按用户的 access_policy 判定登录环境并登记设备
    // （Java `SysUserDeviceService.checkDeviceAccess` 的顺序：取设备列表 →
    // 找/建当前 (IP, UA) 行 → 跑策略 → 通过才刷 last_login_time）。
    // 策略不命中只影响提示信息与审计日志，登录仍然成功——对齐 Java
    // `AuthorizationServerConfiguration` 的「警告放行」。
    let policy: Vec<_> = item.access_policy.clone().map(|a| a.0).unwrap_or_default();
    let (device_accessible, access_paths) =
        register_device_and_check_policy(db, item.id, ip, user_agent, &policy).await;

    let resp = issue_token(db, &item, device_accessible).await?;
    Ok(LoginOutcome {
        resp,
        device_accessible,
        access_paths,
    })
}

/// 匿名（client_credentials）身份 VO：id=0 + VISITOR 角色。
///
/// `AuthInfo::is_anonymous` / `require_non_anonymous`（jwt.rs）只按
/// `info.id == 0` 判定，因此构造 id=0 即自动实现：只读接口放行、
/// 写操作（require_non_anonymous）拒绝。
fn anonymous_vo() -> SysUserVO {
    SysUserVO {
        id: 0,
        username: "anonymous".into(),
        nickname: None,
        qq: None,
        phone: None,
        logo: None,
        role_id: SystemUserRole::Visitor,
        access_policy: AccessPolicyList(vec![]),
        remark: None,
    }
}

pub async fn oauth_parse_token(
    db: &DatabaseConnectionMap,
    token: String,
) -> Result<(SysUserVO, Claims)> {
    let claims = verify_token(&token).await?;

    // S2：refresh token 不得当 access token 使用。旧令牌无 token_type
    // 声明（None），走下方 access key 校验路径，保持兼容。
    if claims.token_type.as_deref() == Some("refresh") {
        return Err(DomainError::Business(
            "Refresh token cannot be used as an access token".into(),
        )
        .into());
    }

    // S1：会话校验。Redis key 命中 → 放行；key 明确不存在 → 会话已被吊销
    // （登出/踢出/改密/刷新轮换删除），必须拒绝；仅当 Redis 连接/命令失败
    // （无法判定存在性）或未配置连接时降级 DB 校验。REDIS_REQUIRED=true 时
    // 无论连接失败还是 db.redis_conn 为 None 一律 fail-closed，与
    // oauth_refresh_token 保持一致。
    let redis_required = env_flag("REDIS_REQUIRED");
    match &db.redis_conn {
        Some(pool) => {
            let key = format!("jwt:access:{}:{}", claims.sub, claims.jti);
            match pool.connection().await {
                Some(mut redis_conn) => match redis_conn.get::<String>(key).await {
                    // 会话命中：以 Redis 中缓存的 VO 为准
                    Ok(Some(item)) => return parse_cached_payload(&item, &claims),
                    // 键明确不存在 = 吊销已生效（登出/踢出/改密/刷新轮换）
                    Ok(None) => return Err(DomainError::Business("Token revoked".into()).into()),
                    // Redis 命令失败/响应超时（连接中断等）→ 无法判定存在性
                    Err(_) if redis_required => {
                        return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
                    },
                    Err(_) => {},
                },
                // Redis 连接失败 → 无法判定存在性
                None if redis_required => {
                    return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
                },
                None => {},
            }
        },
        None if redis_required => {
            return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
        },
        None => {},
    }

    // 匿名身份（sub=0）不需要也不能查库（库中无 id=0 用户），直接构造匿名 VO。
    if claims.sub == 0 {
        return Ok((anonymous_vo(), claims));
    }

    // Fallback: look up user from DB by the JWT subject (user_id)
    let user = models::system::sys_user::Entity::find()
        .filter(models::system::sys_user::Column::Id.eq(claims.sub))
        .filter(models::system::sys_user::Column::DelFlag.eq(false))
        .one(&db.pg_conn)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| DomainError::Business("User not found for token".into()))?;
    Ok((user.into(), claims))
}

/// 解析 Redis 中缓存的 access payload：`{"anon":true}`（client_credentials
/// 发牌）→ 构造匿名 VO；否则按 `SysUserVO` 反序列化用户 VO。
fn parse_cached_payload(item: &str, claims: &Claims) -> Result<(SysUserVO, Claims)> {
    let value: serde_json::Value = serde_json::from_str(item)?;
    if value.get("anon").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok((anonymous_vo(), claims.clone()));
    }
    Ok((serde_json::from_value::<SysUserVO>(value)?, claims.clone()))
}

/// 登录暴力破解限流：按 IP 固定窗口（每窗口最多 5 次口令尝试，成功登录
/// 退还额度），窗口自首次尝试起算，不随后续尝试滑动。计数在 bcrypt 校验
/// **之前**原子占用（SET NX EX + INCR），并发请求无法在首败落账前同时通过
/// 检查（旧的两段式 check→verify→record 可被并发突发放大）。
///
/// 计数优先走 Redis（key `login_fail:{ip}`），多实例共享；Redis 不可用时
/// 降级为进程内 HashMap。
const LOGIN_RATE_LIMIT_PER_MINUTE: u32 = 5;
const LOGIN_RATE_LIMIT_WINDOW_SECS: u64 = 60;

static LOGIN_FAILURES: Lazy<std::sync::Mutex<std::collections::HashMap<String, (u32, i64)>>> =
    Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 未知用户名的时序填充哈希（round-8 P3-06）：与真实用户同一 cost（12），
/// 首次使用时在 blocking pool 生成一次后复用。明文是固定占位串，不对应
/// 任何账号，也不进任何存储。
static DUMMY_PASSWORD_HASH: tokio::sync::OnceCell<String> = tokio::sync::OnceCell::const_new();

/// 取时序填充哈希（见 [`DUMMY_PASSWORD_HASH`]）。
async fn dummy_password_hash() -> String {
    DUMMY_PASSWORD_HASH
        .get_or_init(|| async {
            _utils::bcrypt::generate_storage_password_async(
                "genshin-cloud-unknown-user-timing".into(),
            )
            .await
            .expect("hash the timing filler")
        })
        .await
        .clone()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CounterSource {
    Redis,
    Local,
}

/// 清理窗口已过期的限流条目（防止 `LOGIN_FAILURES` 按唯一 IP 无限累积）。
fn sweep_stale_login_failures(map: &mut std::collections::HashMap<String, (u32, i64)>, now: i64) {
    map.retain(|_, (_, window_start)| {
        now.saturating_sub(*window_start) < LOGIN_RATE_LIMIT_WINDOW_SECS as i64
    });
}

fn login_fail_key(ip: SocketAddr) -> String {
    format!("login_fail:{}", ip.ip())
}

fn client_auth_fail_key(ip: SocketAddr) -> String {
    format!("oauth_client_auth_fail:{}", ip.ip())
}

/// Redis 原子占位：`SET key 1 NX EX <window>` 建立固定窗口，已有键只 `INCR`
/// 不续期（锚定首次尝试）；仅当 INCR 返回 1（键在 SET 与 INCR 之间过期被
/// 重建）时补一次 EXPIRE。返回 None 表示 Redis 不可用/命令失败，由调用方
/// 降级。
async fn reserve_counter_redis(
    db: &DatabaseConnectionMap,
    key: String,
    window_secs: u64,
) -> Option<u32> {
    let mut conn = db.redis_conn.as_ref()?.connection().await?;
    let created: bool = redis::cmd("SET")
        .arg(&key)
        .arg(1)
        .arg("NX")
        .arg("EX")
        .arg(window_secs)
        .query_async(&mut conn)
        .await
        .ok()?;
    let count: u32 = if created {
        1
    } else {
        let n: i64 = redis::cmd("INCR")
            .arg(&key)
            .query_async(&mut conn)
            .await
            .ok()?;
        if n == 1 {
            let _: i64 = redis::cmd("EXPIRE")
                .arg(&key)
                .arg(window_secs)
                .query_async(&mut conn)
                .await
                .ok()?;
        }
        n.max(0) as u32
    };
    Some(count)
}

/// 退还一次占位（成功不消耗配额）。Lua 保证键已过期时不会 DECR 出一个
/// 无 TTL 的负计数键。
async fn refund_counter_redis(db: &DatabaseConnectionMap, key: String) {
    let Some(pool) = db.redis_conn.as_ref() else {
        return;
    };
    let Some(mut conn) = pool.connection().await else {
        return;
    };
    const REFUND_SCRIPT: &str = r#"local v = redis.call('GET', KEYS[1])
if v and tonumber(v) and tonumber(v) > 0 then
  return redis.call('DECR', KEYS[1])
end
return 0"#;
    let _: Result<i64, redis::RedisError> = redis::cmd("EVAL")
        .arg(REFUND_SCRIPT)
        .arg(1)
        .arg(key)
        .query_async(&mut conn)
        .await;
}

fn reserve_counter_local(key: &str, window_secs: u64) -> u32 {
    let now = chrono::Utc::now().timestamp();
    let mut map = LOGIN_FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    sweep_stale_login_failures(&mut map, now);
    // 条目数到顶时淘汰窗口起点最早的条目（round-8 P3-05，理由见
    // `rate_limit::bounded_entry`）。
    let entry = super::rate_limit::bounded_entry(
        &mut map,
        key,
        super::rate_limit::LOCAL_BUCKETS_CAP,
        (0, now),
    );
    if now.saturating_sub(entry.1) >= window_secs as i64 {
        *entry = (0, now);
    }
    entry.0 = entry.0.saturating_add(1);
    entry.0
}

fn refund_counter_local(key: &str) {
    let mut map = LOGIN_FAILURES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = map.get_mut(key) {
        entry.0 = entry.0.saturating_sub(1);
    }
}

/// 在口令校验前原子占用一次尝试额度；返回 (当前计数, 计数来源)。
async fn reserve_login_attempt(db: &DatabaseConnectionMap, ip: SocketAddr) -> (u32, CounterSource) {
    match reserve_counter_redis(db, login_fail_key(ip), LOGIN_RATE_LIMIT_WINDOW_SECS).await {
        Some(count) => (count, CounterSource::Redis),
        None => (
            reserve_counter_local(&login_fail_key(ip), LOGIN_RATE_LIMIT_WINDOW_SECS),
            CounterSource::Local,
        ),
    }
}

/// 成功登录后归还占位（不消耗本窗口额度）。
async fn refund_login_attempt(db: &DatabaseConnectionMap, ip: SocketAddr, source: CounterSource) {
    match source {
        CounterSource::Redis => refund_counter_redis(db, login_fail_key(ip)).await,
        CounterSource::Local => refund_counter_local(&login_fail_key(ip)),
    }
}

/// `/oauth/token` 客户端鉴权的失败限流（round-7 A-2）：客户端凭据随前端
/// 构建产物分发（事实公开），对已知 `client_id` 的每次鉴权都是一次查库 +
/// 一次 spawn_blocking 里的 bcrypt-12；该阶段原本完全不限流，匿名爆破可以
/// 按网络速率打满阻塞池并拖垮全部端点。占位-退还语义与登录限流一致：
/// **仅失败消耗配额**（鉴权成功全额退还），超限请求按该通道原本的失败形态
/// 响应（Basic → 302 /login；参数 → 401），攻击者无法区分限流与坏凭据。
pub const CLIENT_AUTH_FAIL_LIMIT_PER_MINUTE: u32 = 60;
const CLIENT_AUTH_FAIL_WINDOW_SECS: u64 = 60;

/// 在客户端鉴权前原子占用一次额度；返回 (当前计数, 计数来源)。
pub async fn reserve_client_auth_attempt(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
) -> (u32, CounterSource) {
    let key = client_auth_fail_key(ip);
    match reserve_counter_redis(db, key.clone(), CLIENT_AUTH_FAIL_WINDOW_SECS).await {
        Some(count) => (count, CounterSource::Redis),
        None => (
            reserve_counter_local(&key, CLIENT_AUTH_FAIL_WINDOW_SECS),
            CounterSource::Local,
        ),
    }
}

/// 客户端鉴权成功后归还占位（不消耗本窗口额度）。
pub async fn refund_client_auth_attempt(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
    source: CounterSource,
) {
    let key = client_auth_fail_key(ip);
    match source {
        CounterSource::Redis => refund_counter_redis(db, key).await,
        CounterSource::Local => refund_counter_local(&key),
    }
}

/// 写入 access / refresh 两个会话键。`REDIS_REQUIRED=true` 时 Redis 缺失或
/// 任一 SET 失败即返回错误（fail-closed，避免签发无法被解析的令牌）；否则
/// 保持降级语义（e2e/dev 无 Redis 时静默跳过）。
async fn store_session_pair(
    db: &DatabaseConnectionMap,
    access_key: String,
    access_value: String,
    refresh_key: String,
    refresh_value: String,
) -> Result<()> {
    let required = env_flag("REDIS_REQUIRED");
    let Some(pool) = db.redis_conn.as_ref() else {
        if required {
            return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
        }
        return Ok(());
    };
    let Some(mut redis_conn) = pool.connection().await else {
        if required {
            return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
        }
        return Ok(());
    };
    let access_res = redis_conn
        .set_options(
            access_key,
            access_value,
            SetOptions::default()
                .conditional_set(redis::ExistenceCheck::NX)
                .with_expiration(redis::SetExpiry::EX(
                    EXPIRED_APPEND_DURATION.as_seconds_f32() as u64,
                )),
        )
        .await;
    let refresh_res = redis_conn
        .set_options(
            refresh_key,
            refresh_value,
            SetOptions::default()
                .conditional_set(redis::ExistenceCheck::NX)
                .with_expiration(redis::SetExpiry::EX(
                    REFRESH_APPEND_DURATION.as_seconds_f32() as u64,
                )),
        )
        .await;
    if required && (access_res.is_err() || refresh_res.is_err()) {
        return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
    }
    Ok(())
}

/// 写登录审计日志（成功/失败统一入口）。失败路径（限流命中、用户不存在、
/// QQ 未注册、密码错误）同样落库保证审计完整；user_id 未知时记 None。
/// 审计写入失败不影响登录主流程（调用方按需忽略/透传）。
///
/// `is_error` 的语义对齐 Java `AuthorizationServerConfiguration.java:84`
/// （`addNewLog(userId, "LOGIN", !isDeviceAccessible, …)`）：**登录成功但设备
/// 策略未命中也记 `is_error = true`**（管理端语义是「登录环境异常」而非
/// 「密码错误」）。失败尝试（密码错误 / 限流 / 用户不存在）是 Rust 超出 Java
/// 的审计加固，恒 `is_error = true`、`accessPaths = []`（Java 对这些根本不落日志）。
async fn record_login_log(
    db: &DatabaseConnectionMap,
    user_id: Option<i64>,
    ip: SocketAddr,
    user_agent: &str,
    is_error: bool,
    access_paths: &[AccessPathVo],
) -> Result<()> {
    models::system::sys_action_log::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置；操作者即登录主体
        //（未知用户名的失败登录记 0）
        create_time: Set(chrono::Utc::now().naive_utc()),
        update_time: Set(Some(chrono::Utc::now().naive_utc())),
        creator_id: Set(Some(user_id.unwrap_or(0))),
        updater_id: Set(Some(user_id.unwrap_or(0))),
        del_flag: Set(false),
        user_id: Set(user_id),
        ipv4: Set(Some(ip.ip().to_string())),
        device_id: Set(user_agent.to_string()),
        // 列是自由字符串（Java `String action`）；本仓库只写 "LOGIN"。
        action: Set(SystemActionLogAction::Login.to_value()),
        is_error: Set(is_error),
        // Java 登录日志的 extraData 形态：`{"accessPaths":[{policy, passed}]}`
        //（AccessPathVo 的两个字段，SysUserDeviceService.java:113-120 按判定
        // 顺序追加、AuthorizationServerConfiguration.java:81-84 写入；AND 型
        // 策略失败即截断，条目停在截断处）。失败尝试没有判定结果，恒空列表；
        // extraData 本身可容纳任意 JSON 对象（Java `Map<String, Object>`）。
        extra_data: Set(Some(serde_json::json!({ "accessPaths": access_paths }))),
    }
    .insert(&db.pg_conn)
    .await
    .map_err(internal_error)?;
    Ok(())
}

pub async fn oauth_password_login(
    db: &DatabaseConnectionMap,
    username: String,
    password_raw: String,
    ip: SocketAddr,
    user_agent: String,
) -> Result<OauthLoginResponse> {
    // 在用户名查询与 bcrypt 之前原子占用一次尝试额度：并发请求不能一起
    // 通过「失败计数尚未落账」的窗口；成功登录随后退还占位。
    let (attempts, counter_source) = reserve_login_attempt(db, ip).await;
    if attempts > LOGIN_RATE_LIMIT_PER_MINUTE {
        // 限流命中同样记失败审计（user_id 未知，记 None），但仅在本窗口
        // **首次超额**时落一条（round-7 A-1：被拒请求逐条 INSERT 会让
        // sys_action_log 随请求速率无限膨胀）。INCR 的原子性保证恰好一个
        // 请求看到 limit+1；Java 对被拒尝试不落日志，此处保留单条审计信号。
        if attempts == LOGIN_RATE_LIMIT_PER_MINUTE + 1 {
            let _ = record_login_log(db, None, ip, &user_agent, true, &[]).await;
        }
        return Err(DomainError::Business(
            "Too many failed login attempts; try again in a minute".into(),
        )
        .into());
    }

    let item = models::system::sys_user::Entity::find()
        .filter(models::system::sys_user::Column::DelFlag.eq(false))
        .filter(models::system::sys_user::Column::Username.eq(username))
        .one(&db.pg_conn)
        .await
        .map_err(internal_error)?;
    let Some(item) = item else {
        // 时序对齐（round-8 P3-06）：真实用户在下方要跑一次 bcrypt-12（约
        // 250ms CPU），未知用户若直接返回，「用户不存在」与「密码错误」在响应
        // 时间上可区分，用户名可被枚举。这里对一个固定的哑哈希做一次等价
        // 验证抹平差异；哈希首次使用时生成一次（同 cost），之后复用。
        let _ = verify_password_async(password_raw, dummy_password_hash().await).await;
        // 与“密码错误”返回同一文案；额度已占用，不退还。
        // 用户不存在同样写失败审计日志（user_id 未知，记 None）
        let _ = record_login_log(db, None, ip, &user_agent, true, &[]).await;
        return Err(DomainError::Business("Invalid username or password".into()).into());
    };
    let user_id = item.id;

    let ret = oauth_password_login_inner(db, item, password_raw, ip, &user_agent).await;

    match &ret {
        Ok(outcome) => {
            refund_login_attempt(db, ip, counter_source).await;
            // 登录成功：is_error = !isDeviceAccessible（Java
            // AuthorizationServerConfiguration.java:84），accessPaths 填逐策略结果。
            // 审计落库失败不得让已签发令牌的登录翻成 500（round-8 P3-07）：
            // 令牌已发放、登录已经成功，这里只记错误日志。
            if let Err(error) = record_login_log(
                db,
                Some(user_id),
                ip,
                &user_agent,
                !outcome.device_accessible,
                &outcome.access_paths,
            )
            .await
            {
                tracing::error!(
                    "login audit log failed (token already issued, login kept): {error:#}"
                );
            }
        },
        Err(_) => {
            // 密码错误 / 内部故障：额度已占用；Rust 审计加固（Java 不落日志），
            // 恒 is_error = true、accessPaths = []。审计故障同样不传播：登录
            // 失败的响应形态（业务错误）优先于审计故障（round-8 P3-07）。
            if let Err(error) =
                record_login_log(db, Some(user_id), ip, &user_agent, true, &[]).await
            {
                tracing::error!("login audit log failed (login refused): {error:#}");
            }
        },
    }

    ret.map(|outcome| outcome.resp)
}

// ── OAuth 客户端鉴权（`/oauth/token` 的调用方凭据）────────────────────────
//
// Java 的令牌端点要求**每一类 grant** 都先过客户端鉴权：凭据来自
// `Authorization: Basic base64(client_id:client_secret)` 或请求参数
// `client_id` / `client_secret`（`allowFormAuthenticationForClients()`），对照
// `oauth_client_details` 表校验。下面的类型与函数是这条链路里不含 HTTP 的部分；
// 解析请求、按通道映射响应在 `routes::system::oauth`。

/// 客户端凭据的来源通道。Java 对两个通道的鉴权失败给出**不同响应**（Basic →
/// `BasicAuthenticationEntryPoint`，参数 → `OAuth2AuthenticationEntryPoint`），
/// 因此鉴权结果之外还要把通道带回给路由层。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientCredentialsChannel {
    /// `Authorization: Basic base64(client_id:client_secret)`
    Basic,
    /// 请求参数 `client_id` / `client_secret`（query / 表单 / multipart）
    RequestParameter,
}

/// 请求携带的客户端凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCredentials {
    pub client_id: String,
    pub client_secret: String,
    pub channel: ClientCredentialsChannel,
}

/// 客户端鉴权失败。两种失败都**拒绝签发**（fail-closed），区别只在运维语义：
/// 凭据问题是普通的客户端错误，查询失败是需要告警的基础设施故障。
#[derive(Debug)]
pub enum OauthClientAuthError {
    /// `oauth_client_details` 里没有这个 `client_id`（或该行已逻辑删除）。
    /// Java 的参数通道把它与「密钥错误」分成两条文案（`客户端不存在` /
    /// `Bad client credentials`），路由层据此给出不同的响应体与 challenge。
    UnknownClient,
    /// 客户端存在，但密钥错误，或存储的密钥不是本实现支持的编码。
    InvalidCredentials,
    /// `oauth_client_details` 查询失败（表不存在、连接错误、行无法反序列化……）。
    /// 绝不能退化成「放行」：表缺失 / 空表意味着没人能登录，而不是人人都能登录。
    Lookup(anyhow::Error),
}

/// 通过客户端鉴权的调用方。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedClient {
    pub client_id: String,
    /// Java `OauthClientDetailsDto.getAuthorizedGrantTypes()` 的原始逗号串；
    /// 未配置（NULL / 空白）拒绝一切 grant（见 [`client_may_use_grant`]）。
    authorized_grant_types: Option<String>,
    /// 客户端登记的 scope 原始串（Java `BaseClientDetails.getScope()` 的来源）。
    scope: Option<String>,
}

impl AuthenticatedClient {
    /// 该客户端是否被允许使用 `grant_type`（见 [`client_may_use_grant`]）。
    pub fn authorize_grant(&self, grant_type: &str) -> Result<(), String> {
        if client_may_use_grant(self.authorized_grant_types.as_deref(), grant_type) {
            Ok(())
        } else {
            // Java `AbstractOAuth2TokenGranter.validateGrantType` 的异常文案
            Err(format!("Unauthorized grant type: {grant_type}"))
        }
    }

    /// 客户端登记的 scope 原始串（`invalid_scope` 响应体的 `scope` 字段原样回传）。
    pub fn registered_scope(&self) -> &str {
        self.scope.as_deref().unwrap_or("")
    }

    /// 请求的 scope 里客户端未登记的那些项，按出现顺序、去重。
    ///
    /// Java 实测口径：请求串按 `String.split(" ")` 切分（逗号不是分隔符，`"all,nope"`
    /// 是一个整体；末尾的空串被丢弃，开头的空串保留——`" all"` 里就有一个空名
    /// 的未知项），逐项对照客户端登记的 scope（逗号 / 空白分隔），未登记的项以
    /// 逗号拼接进 `Invalid scope: …` 文案。请求未带 scope 时为空（取客户端默认）。
    pub fn unknown_scopes<'a>(&self, requested: Option<&'a str>) -> Vec<&'a str> {
        let Some(requested) = requested else {
            return Vec::new();
        };
        let registered: std::collections::HashSet<&str> = self
            .registered_scope()
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let mut unknown: Vec<&str> = Vec::new();
        for token in java_split_on_space(requested) {
            if !registered.contains(token) && !unknown.contains(&token) {
                unknown.push(token);
            }
        }
        unknown
    }
}

/// Java `String.split(" ")` 的结果：按单个空格切分，末尾的空串丢弃，其余（含开头
/// 与中间的空串）保留。
fn java_split_on_space(value: &str) -> Vec<&str> {
    let mut tokens: Vec<&str> = value.split(' ').collect();
    while tokens.last().is_some_and(|token| token.is_empty()) {
        tokens.pop();
    }
    tokens
}

/// `authorized_grant_types` 是否放行 `grant_type`。
///
/// Java `AbstractOAuth2TokenGranter.validateGrantType`：`authorizedGrantTypes`
/// 非空且不含 `grantType` 才拒绝——但本仓库的 `OauthClientDetailsDto` 对 NULL
/// 列直接 NPE（500），对空串 `split(",")` 得到 `[""]` 而拒绝一切 grant；
/// 也就是说在 Java 上未配置的客户端行**发不出任何 token**。这里对 NULL /
/// 空白同样按拒绝处理（fail-closed），而不是套用 Spring `BaseClientDetails`
/// 的「未配置 = 不限制」——放行会让一行没配 grant 的客户端拿到所有 grant。
///
/// 配置后按逗号拆分，逐项去空白后精确比对。逗号后的空白 Java 不剔除
/// （`"password, refresh_token"` 里的 `" refresh_token"` 永远匹配不上），
/// 这里剔除。
pub fn client_may_use_grant(authorized_grant_types: Option<&str>, grant_type: &str) -> bool {
    let Some(list) = authorized_grant_types
        .map(str::trim)
        .filter(|l| !l.is_empty())
    else {
        return false;
    };
    list.split(',')
        .map(str::trim)
        .any(|granted| granted == grant_type)
}

/// 拆出 Spring 委托式 PasswordEncoder 的 `{id}encoded` 两段。前缀必须位于串首
/// （Spring `DelegatingPasswordEncoder.extractId` 取第一个 `{`）。
fn delegating_encoder_parts(stored: &str) -> Option<(&str, &str)> {
    if !stored.starts_with('{') {
        return None;
    }
    let end = stored.find('}')?;
    Some((&stored[1..end], &stored[end + 1..]))
}

/// 常数时间相等比较：长度差异并入累加器而不是提前返回，逐字节比较不短路。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff: usize = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = usize::from(a.get(i).copied().unwrap_or(0));
        let y = usize::from(b.get(i).copied().unwrap_or(0));
        diff |= x ^ y;
    }
    diff == 0
}

/// 校验客户端密钥，语义对齐 Spring
/// `PasswordEncoderFactories.createDelegatingPasswordEncoder()`（Java
/// `WebSecurityConfiguration` 的 `PasswordEncoder` bean，客户端密钥与用户口令
/// 同一套编码）：
///
/// - `{noop}`：`NoOpPasswordEncoder`，密钥原文相等（这里用常数时间比较加固）；
/// - `{bcrypt}`：`BCryptPasswordEncoder`，接受 `$2a$` / `$2b$` / `$2y$`；
/// - 其余（无前缀、未知前缀、空串）一律判负。
///
/// 只支持这两种是有意的收敛：Spring 另登记了 sha256 / pbkdf2 / scrypt / argon2
/// 等前缀，用到它们的客户端行在此处会被判为无效客户端（Java 对无前缀 /
/// 未知前缀则是抛 `IllegalArgumentException` → 500）。部署前请确认客户端行的
/// 密钥前缀是 `{noop}` 或 `{bcrypt}`（见 `deploy/README.md`）。
///
/// **阻塞**：`{bcrypt}` 分支是一次完整的 bcrypt 运算（默认 cost 12 约数百毫秒
/// CPU），异步调用方须经 `spawn_blocking`，见 [`authenticate_oauth_client`]。
pub fn verify_client_secret(raw_secret: &str, stored_secret: &str) -> bool {
    let Some((scheme, encoded)) = delegating_encoder_parts(stored_secret) else {
        return false;
    };
    match scheme {
        "noop" => constant_time_eq(raw_secret.as_bytes(), encoded.as_bytes()),
        "bcrypt" => bcrypt::verify(raw_secret, encoded).unwrap_or(false),
        _ => false,
    }
}

/// 按 `client_id` 读取客户端鉴权所需的列（`ClientAuthRow` 投影）。
///
/// 软删除的行视为不存在——Java `BaseEntity.delFlag` 带 `@TableLogic`，
/// MyBatis-Plus 的 `selectOne` 自动追加 `del_flag = false`，对应本仓库的
/// `find_safety()`。查询错误原样上抛（保留原始 `DbErr`，只进服务端日志、
/// 绝不回传客户端），由调用方 fail-closed。
pub async fn load_oauth_client(
    db: &DatabaseConnectionMap,
    client_id: &str,
) -> Result<Option<models::system::oauth_client_details::ClientAuthRow>> {
    use _utils::db_operations::SafeEntityTrait;

    use models::system::oauth_client_details::{ClientAuthRow, Column, Entity};

    Entity::find_safety()
        .filter(Column::ClientId.eq(client_id))
        .into_partial_model::<ClientAuthRow>()
        .one(&db.pg_conn)
        .await
        .map_err(anyhow::Error::new)
}

/// `/oauth/token` 的客户端鉴权：查行 → 校验密钥。失败一律返回
/// [`OauthClientAuthError`]，绝不产出 [`AuthenticatedClient`]。
///
/// 密钥校验放进 `spawn_blocking`：bcrypt 是同步 CPU 运算，直接在 executor 线程
/// 上跑会在并发登录时占住 worker。任务 panic / 被取消同样判负。
pub async fn authenticate_oauth_client(
    db: &DatabaseConnectionMap,
    credentials: &ClientCredentials,
) -> std::result::Result<AuthenticatedClient, OauthClientAuthError> {
    let row = load_oauth_client(db, &credentials.client_id)
        .await
        .map_err(OauthClientAuthError::Lookup)?
        .ok_or(OauthClientAuthError::UnknownClient)?;

    let raw_secret = credentials.client_secret.clone();
    let stored_secret = row.client_secret;
    let verified =
        tokio::task::spawn_blocking(move || verify_client_secret(&raw_secret, &stored_secret))
            .await
            .unwrap_or(false);
    if !verified {
        return Err(OauthClientAuthError::InvalidCredentials);
    }
    Ok(AuthenticatedClient {
        client_id: row.client_id,
        authorized_grant_types: row.authorized_grant_types,
        scope: row.scope,
    })
}

/// 把请求中的 scope 字符串映射为 `OauthScopeType`。
/// 当前仅支持 `all`（默认，大小写不敏感）；未知 scope 直接拒绝，避免
/// 静默降级为全局权限。
pub fn map_scope(scope: &str) -> Result<OauthScopeType> {
    let normalized = scope.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "" | "all" => Ok(OauthScopeType::All),
        other => Err(DomainError::Business(format!("Unsupported scope: {other}")).into()),
    }
}

pub async fn oauth_client_credentials(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
    scope: String,
) -> Result<OauthAnonymousResponse> {
    // 公开端点限流：每 IP 每分钟最多 60 次匿名发牌（签发含 JWT 生成，
    // 不限量时是公开的 CPU 消耗面）。
    super::rate_limit::enforce_ip_rate_limit(db, "oauth_cc", ip, 60, 60).await?;
    // 使用系统匿名用户 id = 0 表示客户端凭据/匿名访问
    let id: i64 = 0;

    let scope_enum = map_scope(&scope)?;

    // access/refresh 用不同 jti 并带 token_type 声明（与 issue_token 一致）
    let access_jti = Uuid::now_v7();
    let refresh_jti = Uuid::now_v7();
    let now = chrono::Utc::now();
    let access_token =
        generate_token(now, id, access_jti, "access", chrono::Duration::days(15)).await?;
    let _refresh_token =
        generate_token(now, id, refresh_jti, "refresh", chrono::Duration::days(30)).await?;

    // 对于匿名/客户端凭据，存储一个简单的标记。
    let payload = serde_json::to_string(&serde_json::json!({"anon": true}))?;
    let access_key = format!("jwt:access:{}:{}", id, access_jti);
    let refresh_key = format!("jwt:refresh:{}:{}", id, refresh_jti);
    store_session_pair(db, access_key, payload, refresh_key, access_jti.to_string()).await?;

    Ok(OauthAnonymousResponse {
        access_token,
        token_type: OauthTokenType::Bearer,
        expires_in: EXPIRED_APPEND_DURATION.as_seconds_f32() as i64,
        scope: scope_enum,
        jti: access_jti,
    })
}

/// 生成 JWKS（JSON Web Key Set），向第三方分发当前 JWT 密钥的公钥信息。
///
/// 签名算法由 `JWT_RSA_PRIVATE_KEY_PEM` 决定：配置了 RSA 私钥时签发 RS256
/// 并以 `kty: RSA` 公布公钥；否则维持 HS256，以 `kty: oct` 公布 HMAC 密钥
/// （RFC 7517 §6.4）。
pub async fn do_jwks() -> Result<serde_json::Value> {
    _utils::jwt::jwks()
}

pub async fn oauth_refresh(
    db: &DatabaseConnectionMap,
    refresh_token: String,
    ip: SocketAddr,
    user_agent: String,
) -> Result<OauthLoginResponse> {
    // 公开端点限流：每 IP 每分钟最多 60 次刷新尝试（refresh_token 是
    // 可猜测凭据，先于任何 JWT 验签/DB 工作拒绝滥用）。
    super::rate_limit::enforce_ip_rate_limit(db, "oauth_refresh", ip, 60, 60).await?;
    // 验证传入的 refresh token 并获取 claims
    let claims = verify_token(&refresh_token).await?;

    // S2：只接受 refresh 类型令牌。access token 直接拒绝；旧格式令牌
    // （无 token_type 声明）一律拒绝，强制重新登录（旧格式即本漏洞来源）。
    if claims.token_type.as_deref() != Some("refresh") {
        return Err(DomainError::Business("Not a refresh token".into()).into());
    }

    // 匿名身份（sub=0）从不签发 refresh token（OauthAnonymousResponse 无
    // refresh_token 字段），提前拒绝，避免查询不存在的用户行。
    if claims.sub == 0 {
        return Err(DomainError::Business("Anonymous identity cannot be refreshed".into()).into());
    }

    let user = models::system::sys_user::Entity::find_safety_by_id(claims.sub)
        .one(&db.pg_conn)
        .await
        .map_err(internal_error)?
        .ok_or_else(|| DomainError::Business("User not found".into()))?;
    let vo: SysUserVO = user.clone().into();

    // 与登录一致地校验 access_policy（IP / 设备绑定策略）：对齐 Java
    // `checkDeviceAccess`（token enhancer 对所有签发路径生效）—— 策略违规
    // 只影响审计日志与提示信息，登录/刷新仍然成功（「警告放行」）。
    // 无策略用户（空 policy）天然放行；SKIP_ACCESS_POLICY=true 时跳过。
    // refresh 路径维持现状：只做只读判定（影响 message），不写设备行、
    // 不写日志——Java refresh 是否也走 token enhancer 待线上双端动态确认。
    let policy: Vec<_> = user.access_policy.clone().map(|a| a.0).unwrap_or_default();
    let (device_accessible, _access_paths) =
        judge_access_policy(db, user.id, &policy, ip, &user_agent).await;

    // 降级策略（与 oauth_parse_token 一致，补齐与密码登录 issue_token 的
    // 对齐，M1）：
    // - Redis 可达：原子 GETDEL 轮换（旧 refresh 立即作废，吊销旧 access）；
    // - REDIS_REQUIRED=true 且 Redis 不可达：fail-closed，拒绝刷新；
    // - REDIS_REQUIRED=false 且 Redis 不可达：降级为「只验 JWT 签名 +
    //   token_type + 用户存在」，**不轮换**（旧 refresh token 仍有效），
    //   直接签发新 token 对（issue_token 内部同样静默跳过 Redis 存储）。
    let redis_required = env_flag("REDIS_REQUIRED");
    let redis_conn = match &db.redis_conn {
        Some(pool) => match pool.connection().await {
            Some(conn) => Some(conn),
            None if redis_required => {
                return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
            },
            None => None,
        },
        None if redis_required => {
            return Err(anyhow!("Redis unavailable (REDIS_REQUIRED=true)"));
        },
        None => None,
    };
    let Some(mut redis_conn) = redis_conn else {
        return issue_token(db, &user, device_accessible).await;
    };

    // 原子 claim 旧 refresh key（GETDEL）：返回 None 说明 key 已不存在
    // （已被轮换/吊销/登出），拒绝重放；同时取出配对 access_jti。
    let refresh_key = format!("jwt:refresh:{}:{}", claims.sub, claims.jti);
    let old_access_jti: Option<String> = redis_conn
        .get_del(&refresh_key)
        .await
        .map_err(internal_error)?;
    if old_access_jti.is_none() {
        return Err(DomainError::Business("Refresh token not found or already used".into()).into());
    }

    // 吊销旧 access token（其 jti 记录在 refresh key 的 value 中）
    if let Some(old_access_jti) = old_access_jti.as_deref()
        && !old_access_jti.is_empty()
    {
        let _deleted: usize = redis_conn
            .del(format!("jwt:access:{}:{}", claims.sub, old_access_jti))
            .await
            .map_err(internal_error)?;
    }

    // 生成新的 jti 和 token（旧 refresh 已作废：轮换后立即失效）
    let new_access_jti = Uuid::now_v7();
    let new_refresh_jti = Uuid::now_v7();
    let now = chrono::Utc::now();
    let access_token = generate_token(
        now,
        claims.sub,
        new_access_jti,
        "access",
        chrono::Duration::days(15),
    )
    .await?;
    let refresh_token_new = generate_token(
        now,
        claims.sub,
        new_refresh_jti,
        "refresh",
        chrono::Duration::days(30),
    )
    .await?;

    // 写入新的 access/refresh 条目（payload 取 DB 最新用户信息，
    // 不再依赖旧 access key 的缓存内容）
    let access_key = format!("jwt:access:{}:{}", claims.sub, new_access_jti);
    let refresh_key_new = format!("jwt:refresh:{}:{}", claims.sub, new_refresh_jti);

    redis_conn
        .set_options(
            &access_key,
            serde_json::to_string(&vo)?,
            SetOptions::default()
                .conditional_set(redis::ExistenceCheck::NX)
                .with_expiration(redis::SetExpiry::EX(
                    EXPIRED_APPEND_DURATION.as_seconds_f32() as u64,
                )),
        )
        .await
        .map_err(internal_error)?;

    redis_conn
        .set_options(
            &refresh_key_new,
            new_access_jti.to_string(),
            SetOptions::default()
                .conditional_set(redis::ExistenceCheck::NX)
                .with_expiration(redis::SetExpiry::EX(
                    REFRESH_APPEND_DURATION.as_seconds_f32() as u64,
                )),
        )
        .await
        .map_err(internal_error)?;

    Ok(OauthLoginResponse {
        access_token,
        refresh_token: refresh_token_new,
        token_type: OauthTokenType::Bearer,
        expires_in: EXPIRED_APPEND_DURATION.as_seconds_f32() as i64,
        scope: OauthScopeType::All,
        jti: new_access_jti,
        user_id: claims.sub,
        user_roles: vec![role_code(user.role_id)],
        env: Some(environment_id()),
        message: Some(device_access_message(device_accessible)),
    })
}

#[cfg(test)]
mod client_auth_tests {
    use super::*;

    #[test]
    fn device_access_message_matches_java_branches() {
        assert_eq!(device_access_message(true), "");
        assert_eq!(
            device_access_message(false),
            "账户登录设备或IP存在波动，请注意账号安全"
        );
    }

    /// `bcrypt` crate 自带的公开测试向量（cost 4 / 5，跨实现可验）：不是任何
    /// 环境的真实凭据。
    const BCRYPT_PASSWORD: &str = "$2a$04$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96";
    const BCRYPT_HORSE: &str = "$2b$04$EGdrhbKUv8Oc9vGiXX0HQOxSg445d458Muh7DAHskb6QbtCvdxcie";
    const BCRYPT_2B05: &str = "$2b$05$HlFShUxTu4ZHHfOLJwfmCeDj/kuKFKboanXtDJXxCC7aIPTUgxNDe";

    /// `{noop}`：原文相等即通过（NoOpPasswordEncoder），大小写与空白均敏感。
    #[test]
    fn noop_secret_requires_exact_match() {
        assert!(verify_client_secret("test-secret", "{noop}test-secret"));
        assert!(!verify_client_secret("Test-secret", "{noop}test-secret"));
        assert!(!verify_client_secret("test-secret ", "{noop}test-secret"));
        assert!(!verify_client_secret("wrong", "{noop}test-secret"));
        // 密钥里带 `{` `}` `:` 等字符不被误拆：只认串首的第一个 `{id}`。
        assert!(verify_client_secret("a{b}:c", "{noop}a{b}:c"));
    }

    /// `{bcrypt}`：三种 Spring 接受的版本前缀都能验，错口令判负。
    #[test]
    fn bcrypt_secret_verifies_all_spring_accepted_versions() {
        assert!(verify_client_secret(
            "password",
            &format!("{{bcrypt}}{BCRYPT_PASSWORD}")
        ));
        assert!(verify_client_secret(
            "correctbatteryhorsestapler",
            &format!("{{bcrypt}}{BCRYPT_HORSE}")
        ));
        assert!(verify_client_secret(
            "My S3cre7 P@55w0rd!",
            &format!("{{bcrypt}}{BCRYPT_2B05}")
        ));
        assert!(!verify_client_secret(
            "wrong",
            &format!("{{bcrypt}}{BCRYPT_HORSE}")
        ));
    }

    /// 无前缀 / 未知前缀 / 畸形编码一律判负（fail-closed）：Spring 对无前缀与
    /// 未知 id 是抛异常（500），这里统一为「无效客户端」。
    #[test]
    fn unsupported_or_malformed_encoding_is_rejected() {
        for stored in [
            "",
            "plain-secret",
            "{noop",
            "noop}test-secret",
            "xx{noop}test-secret",
            "{NOOP}test-secret",
            "{sha256}abc",
            "{argon2}abc",
            "{bcrypt}",
            "{bcrypt}not-a-bcrypt-hash",
            "{bcrypt}$2a$04$truncated",
        ] {
            assert!(
                !verify_client_secret("test-secret", stored),
                "{stored:?} 必须被判负"
            );
        }
    }

    /// 委托式编码的 `{id}` 拆分：只认串首，到第一个 `}` 为止。
    #[test]
    fn delegating_encoder_parts_only_accepts_leading_id() {
        assert_eq!(
            delegating_encoder_parts("{noop}s{e}c"),
            Some(("noop", "s{e}c"))
        );
        assert_eq!(delegating_encoder_parts("a{noop}c"), None);
        assert_eq!(delegating_encoder_parts("{"), None);
        assert_eq!(delegating_encoder_parts(""), None);
    }

    #[test]
    fn constant_time_eq_compares_bytes() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(!constant_time_eq(b"", b"a"));
        assert!(constant_time_eq(b"", b""));
    }

    /// 未配置 `authorized_grant_types`（NULL / 空 / 空白）= 拒绝一切 grant
    /// （Java `OauthClientDetailsDto` 对 NULL 是 NPE、对空串是空集合，两种
    /// 情况都发不出 token；这里 fail-closed）。
    #[test]
    fn grant_is_denied_when_not_configured() {
        for list in [None, Some(""), Some("   "), Some("\t")] {
            for grant in ["password", "client_credentials", "refresh_token"] {
                assert!(!client_may_use_grant(list, grant), "{list:?} / {grant}");
            }
        }
    }

    /// 已配置：逗号列表逐项比对（大小写敏感、非子串匹配），不在列表里的 grant 拒绝。
    #[test]
    fn grant_must_be_listed_when_configured() {
        let list = Some("client_credentials,password,refresh_token");
        assert!(client_may_use_grant(list, "password"));
        assert!(client_may_use_grant(list, "client_credentials"));
        assert!(client_may_use_grant(list, "refresh_token"));
        assert!(!client_may_use_grant(list, "authorization_code"));
        assert!(!client_may_use_grant(list, "Password"));
        assert!(!client_may_use_grant(list, "pass"));

        let refresh_only = Some("refresh_token");
        assert!(client_may_use_grant(refresh_only, "refresh_token"));
        assert!(!client_may_use_grant(refresh_only, "password"));
        assert!(!client_may_use_grant(refresh_only, "client_credentials"));
    }

    /// 逗号后的空白被剔除（与 Java DTO 的 `split(",")` 不剔除相反，见函数文档）。
    #[test]
    fn grant_list_tolerates_whitespace_around_commas() {
        assert!(client_may_use_grant(
            Some(" password , refresh_token "),
            "refresh_token"
        ));
        assert!(client_may_use_grant(
            Some(" password , refresh_token "),
            "password"
        ));
        assert!(!client_may_use_grant(
            Some(" password , "),
            "client_credentials"
        ));
    }

    /// `authorize_grant` 的错误文案与 Java `UnauthorizedClientException` 一致。
    #[test]
    fn authorize_grant_carries_java_error_text() {
        let client = AuthenticatedClient {
            client_id: "web".into(),
            authorized_grant_types: Some("refresh_token".into()),
            scope: Some("all".into()),
        };
        assert_eq!(
            client.authorize_grant("password"),
            Err("Unauthorized grant type: password".into())
        );
        assert_eq!(client.authorize_grant("refresh_token"), Ok(()));
    }

    /// scope 校验对齐 Java 实测口径（`String.split(" ")` + 客户端登记 scope 的逗号/
    /// 空白分隔），未登记项按出现顺序去重：
    /// - 未带 scope → 无未登记项（取客户端默认）；
    /// - `"all"` / `"all "` → 无（末尾空串被 Java 丢弃）；
    /// - `"all read"` → `read`；`"all,nope"` → 整体 `all,nope`（逗号不是分隔符）；
    /// - `" all"` → 开头空串算一个未登记项。
    #[test]
    fn unknown_scopes_follow_java_split_and_registered_scope() {
        let client = AuthenticatedClient {
            client_id: "client".into(),
            authorized_grant_types: Some("password".into()),
            scope: Some("all".into()),
        };
        assert!(client.unknown_scopes(None).is_empty());
        assert!(client.unknown_scopes(Some("all")).is_empty());
        assert!(client.unknown_scopes(Some("all ")).is_empty());
        assert_eq!(client.unknown_scopes(Some("all read")), vec!["read"]);
        assert_eq!(client.unknown_scopes(Some("all,nope")), vec!["all,nope"]);
        assert_eq!(client.unknown_scopes(Some(" all")), vec![""]);
        assert_eq!(
            client.unknown_scopes(Some("all read read nope")),
            vec!["read", "nope"]
        );

        // 客户端登记多个 scope：逗号 / 空白都算分隔。
        let multi = AuthenticatedClient {
            client_id: "client".into(),
            authorized_grant_types: Some("password".into()),
            scope: Some("all,read".into()),
        };
        assert!(multi.unknown_scopes(Some("all read")).is_empty());
        assert_eq!(multi.unknown_scopes(Some("all write")), vec!["write"]);
    }
}

#[cfg(test)]
mod role_code_tests {
    use strum::IntoEnumIterator as _;

    use super::*;
    use _utils::types::SystemUserRole;

    /// `role_code` 与 Java `RoleEnum` 的 code 逐一对应。逐一枚举而不是抽样：
    /// 任何一个 code 漂移都会让该角色在前端拿到 `undefined` 权限掩码。
    #[test]
    fn role_codes_match_java_role_enum() {
        let cases = [
            (SystemUserRole::Admin, "ADMIN"),
            (SystemUserRole::MapManager, "MAP_MANAGER"),
            (SystemUserRole::MapBeta, "MAP_BETA"),
            (SystemUserRole::MapPunctuate, "MAP_PUNCTUATE"),
            (SystemUserRole::MapUser, "MAP_USER"),
            (SystemUserRole::Visitor, "VISITOR"),
        ];
        // 六个角色全部覆盖，没有漏掉的变体。
        assert_eq!(cases.len(), SystemUserRole::iter().count());
        for (role, expected) in cases {
            assert_eq!(role_code(role), expected, "{role:?}");
        }
    }

    /// `issue_token` 的响应以 `role_code` 填 `userRoles`：MapBeta 用户拿到
    /// `["MAP_BETA"]`（不是历史名 `MAP_NEIGUI`）。登录与刷新两条签发路径都经
    /// `role_code`，这里锁定签发端的最终输出。
    #[tokio::test]
    async fn issued_token_carries_map_beta_role_code() {
        // JWT_SECRET 无默认值（Lazy 密钥在首次签发时读取）；本 crate 的单元测试
        // 里只有本用例签发令牌，不存在并发读写该变量的用例。
        // SAFETY: see above.
        unsafe { std::env::set_var("JWT_SECRET", "functions-unit-test-secret-0123456789abcdef") };
        // Redis 缺省：`issue_token` 跳过会话键写入；`pg_conn` 是未连接的占位连接
        // （`DatabaseConnection::default()`），签发路径不触碰它。
        let db = DatabaseConnectionMap {
            pg_conn: sea_orm::DatabaseConnection::default(),
            redis_conn: None,
            minio_conn: None,
        };
        let user = models::system::sys_user::Model {
            version: 1,
            id: 7,
            create_time: chrono::Utc::now().naive_utc(),
            update_time: None,
            creator_id: None,
            updater_id: None,
            del_flag: false,
            username: "role-code-tester".into(),
            password: String::new(),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: SystemUserRole::MapBeta,
            access_policy: None,
            remark: None,
        };

        let issued = issue_token(&db, &user, true).await.expect("issue token");
        assert_eq!(issued.user_roles, vec!["MAP_BETA".to_owned()]);
        assert_eq!(issued.user_id, 7);
        assert_eq!(issued.message.as_deref(), Some(""));
        assert!(!issued.access_token.is_empty());
        assert!(!issued.refresh_token.is_empty());

        let warned = issue_token(&db, &user, false)
            .await
            .expect("issue token warned");
        assert_eq!(
            warned.message.as_deref(),
            Some("账户登录设备或IP存在波动，请注意账号安全")
        );
    }
}

#[cfg(test)]
mod judge_tests {
    use super::*;
    use _database::models::system::sys_user_device as device_model;
    // 反序列化策略 code 走 serde 的 trait 方法，需要把 trait 引入作用域。
    use serde::Deserialize as _;

    /// 构造一行设备（id / status / ipv4 / device_id / last_login_time 可定制，
    /// 其余字段与判定无关）。
    fn device(id: i64, status: i32, ipv4: &str, device_id: &str) -> device_model::Model {
        device_model::Model {
            version: 1,
            id,
            create_time: chrono::Utc::now().naive_utc(),
            update_time: None,
            creator_id: None,
            updater_id: None,
            del_flag: false,
            user_id: Some(42),
            device_id: device_id.into(),
            ipv4: Some(ipv4.into()),
            status,
            last_login_time: None,
        }
    }

    fn policies(codes: &[&str]) -> Vec<AccessPolicyItemEnum> {
        codes
            .iter()
            .map(|code| {
                AccessPolicyItemEnum::deserialize(serde_json::Value::String((*code).into()))
                    .expect("policy code")
            })
            .collect()
    }

    /// 判定测试用的第三个状态别名（生产代码在设备登记时才用到 0）。
    const DEVICE_STATUS_UNKNOWN: i32 = 0;
    const IP_A: &str = "203.0.113.10";
    const IP_B: &str = "203.0.113.20";
    const UA_X: &str = "ua-x";
    const UA_Y: &str = "ua-y";

    /// 无策略（或只有未实现的策略）→ 通过；空列表是 Java `CollUtil.isEmpty` 的
    /// 提前返回。
    #[test]
    fn empty_or_unimplemented_policy_list_passes() {
        let (accessible, paths) = judge_device_access(&[], Some(IP_A), UA_X, &[]);
        assert!(accessible);
        assert!(paths.is_empty(), "empty policy list appends no accessPaths");
        // 只有未实现的地区策略：跳过全部判定后按放行处理，且不产出条目
        //（对齐 Java 对无 tester 策略的跳过）
        let (accessible, paths) = judge_device_access(
            &[],
            Some(IP_A),
            UA_X,
            &policies(&["ip:same_last_region", "ip:pass_allow_region"]),
        );
        assert!(accessible);
        assert!(paths.is_empty());
    }

    /// A1：`block_disallow_*` 只拦 BLOCKED(2)。VALID(1)（管理端「允许」）与
    /// UNKNOWN(0)（默认登记态）都不命中——修复前 `status != 0` 把三态全部
    /// 当禁用，给管理员标「允许」的用户误弹警告。
    #[test]
    fn block_disallow_only_hits_blocked_rows() {
        for status in [DEVICE_STATUS_UNKNOWN, DEVICE_STATUS_VALID] {
            let list = vec![device(1, status, IP_A, UA_X)];
            let (accessible, _) = judge_device_access(
                &list,
                Some(IP_A),
                UA_X,
                &policies(&["ip:block_disallow_ip", "dev:block_disallow_device"]),
            );
            assert!(accessible, "status={status} must not hit the block set");
        }
        // BLOCKED 行命中：IP 与设备两条 AND 策略分别判负，且失败截断。
        let blocked_ip = vec![device(1, DEVICE_STATUS_BLOCKED, IP_A, UA_X)];
        let (accessible, paths) = judge_device_access(
            &blocked_ip,
            Some(IP_A),
            UA_Y,
            &policies(&["ip:block_disallow_ip"]),
        );
        assert!(!accessible);
        assert_eq!(
            paths,
            vec![AccessPathVo {
                policy: "ip:block_disallow_ip".into(),
                passed: false,
            }],
            "AND 失败的条目仍追加（Java :113-120），passed=false"
        );
        let (accessible, _) = judge_device_access(
            &blocked_ip,
            Some(IP_B),
            UA_X,
            &policies(&["dev:block_disallow_device"]),
        );
        assert!(!accessible);
    }

    /// A3：`pass_allow_*` 对全部 VALID 行的白名单集判定；UNVALID 行不提供白名单。
    #[test]
    fn pass_allow_uses_valid_rows_as_whitelist() {
        let list = vec![
            device(1, DEVICE_STATUS_VALID, IP_A, UA_X),
            device(2, DEVICE_STATUS_UNKNOWN, IP_B, UA_Y),
        ];
        let _ = &list;
        let (accessible, paths) = judge_device_access(
            &list,
            Some(IP_A),
            UA_X,
            &policies(&["ip:pass_allow_ip", "dev:pass_allow_device"]),
        );
        assert!(accessible);
        // 通过的条目也逐策略追加，passed=true（Java :113-120）
        assert_eq!(
            paths,
            vec![
                AccessPathVo {
                    policy: "ip:pass_allow_ip".into(),
                    passed: true,
                },
                AccessPathVo {
                    policy: "dev:pass_allow_device".into(),
                    passed: true,
                },
            ]
        );
        let (accessible, _) =
            judge_device_access(&list, Some(IP_B), UA_X, &policies(&["ip:pass_allow_ip"]));
        assert!(!accessible);
        let (accessible, _) = judge_device_access(
            &list,
            Some(IP_A),
            UA_Y,
            &policies(&["dev:pass_allow_device"]),
        );
        assert!(!accessible);
    }

    /// A2：OR 组任一通过即通过——换了 IP 但同设备（或反之）都不再误告警。
    #[test]
    fn or_group_passes_when_any_policy_passes() {
        let list = vec![device(1, DEVICE_STATUS_UNKNOWN, IP_A, UA_X)];
        let list = {
            let mut l = list;
            l[0].last_login_time = Some(chrono::Utc::now().naive_utc());
            l
        };
        // 换 IP、同设备：ip 策略 false，dev 策略 true → OR 通过
        let (accessible, paths) = judge_device_access(
            &list,
            Some(IP_B),
            UA_X,
            &policies(&["ip:same_last_ip", "dev:same_last_device"]),
        );
        assert!(accessible);
        assert_eq!(
            paths,
            vec![
                AccessPathVo {
                    policy: "ip:same_last_ip".into(),
                    passed: false,
                },
                AccessPathVo {
                    policy: "dev:same_last_device".into(),
                    passed: true,
                },
            ]
        );
        // 同 IP、换设备：同理通过
        let (accessible, _) = judge_device_access(
            &list,
            Some(IP_A),
            UA_Y,
            &policies(&["ip:same_last_ip", "dev:same_last_device"]),
        );
        assert!(accessible);
        // 两者都换 → OR 全 false → 不通过
        let (accessible, _) = judge_device_access(
            &list,
            Some(IP_B),
            UA_Y,
            &policies(&["ip:same_last_ip", "dev:same_last_device"]),
        );
        assert!(!accessible);
    }

    /// A2：AND 失败即截断；折叠是 Java 的顺序敏感单变量——
    /// `[AND 通过, OR 失败]` 折出 `true | false = true`（照抄 Java）。
    #[test]
    fn and_truncates_and_fold_follows_java_order() {
        let list = vec![
            device(1, DEVICE_STATUS_BLOCKED, IP_A, UA_X),
            device(2, DEVICE_STATUS_VALID, IP_B, UA_Y),
        ];
        // AND 失败：即使后面还有 OR 也不再判定（截断），条目停在截断处
        let (accessible, paths) = judge_device_access(
            &list,
            Some(IP_A),
            UA_Y,
            &policies(&["ip:block_disallow_ip", "dev:pass_allow_device"]),
        );
        assert!(!accessible);
        assert_eq!(
            paths,
            vec![AccessPathVo {
                policy: "ip:block_disallow_ip".into(),
                passed: false,
            }],
            "截断后后续策略不产出条目（对齐 Java :123-125 提前返回）"
        );
        // AND 通过 + OR 失败（AND 在前）：Java 折出 true
        let (accessible, _) = judge_device_access(
            &list,
            Some(IP_B),
            UA_X,
            &policies(&["ip:block_disallow_ip", "dev:pass_allow_device"]),
        );
        assert!(accessible);
        // OR 失败 + AND 通过（OR 在前）：false & true = false
        let (accessible, _) = judge_device_access(
            &list,
            Some(IP_B),
            UA_X,
            &policies(&["dev:pass_allow_device", "ip:block_disallow_ip"]),
        );
        assert!(!accessible);
    }

    /// `lastLoginDevice` 的选取：last_login_time 最大者；并列取 id 较小者；
    /// last_login_time 为 NULL 的行不参与（Java tester 的 filter）。
    #[test]
    fn last_login_device_prefers_latest_time_then_smallest_id() {
        let now = chrono::Utc::now().naive_utc();
        let mut list = vec![
            device(3, 0, IP_A, UA_X),
            device(1, 0, IP_B, UA_Y),
            device(2, 0, IP_A, UA_Y),
        ];
        list[0].last_login_time = Some(now);
        list[1].last_login_time = Some(now - chrono::Duration::hours(1));
        // id=3 的时间最大 → 命中 IP_A
        assert_eq!(last_login_device(&list).map(|d| d.id), Some(3));
        // 并列时间：id 较小者胜出
        list[2].last_login_time = Some(now);
        assert_eq!(last_login_device(&list).map(|d| d.id), Some(2));
        // 全部 NULL → None（same_last 类策略放行）
        for d in &mut list {
            d.last_login_time = None;
        }
        assert!(last_login_device(&list).is_none());
    }
}
