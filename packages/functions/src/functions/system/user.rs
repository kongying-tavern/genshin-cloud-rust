use anyhow::{Result, anyhow};
use chrono::Utc;
use once_cell::sync::Lazy;
use std::net::SocketAddr;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    QueryFilter, QuerySelect,
    prelude::*,
};

use _database::DatabaseConnectionMap;
use _database::models::system::sys_user as sys_user_model;
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    // SysUserListVo = Java `SysUserVo` 的完整 12 字段（列表端点与 do_get_info
    // 共用）；`SysUserVO` 仍作为 JWT/Redis 会话载荷在别处使用。
    models::{CommonResponse, PageWindow, Pagination, SysUserListVo},
    text::escape_like,
    types::{AccessPolicyItemEnum, SystemUserRole},
};

// 业务处理函数
/// 密码最小强度策略：至少 8 个字符（按字符数计）且非纯空白。注册/改密
/// 入口共用，防止空/极短密码进入 bcrypt 落库（短密码可被离线秒级爆破）。
/// 弱密码文案对客户端可见：注册流程按 Business（200）返回；改密流程在
/// 调用点转写为 BadRequest（真实 400，见 do_update_password）。
pub(crate) fn ensure_password_policy(password: &str) -> Result<()> {
    if password.chars().count() < 8 || password.trim().is_empty() {
        return Err(DomainError::Business("password must be at least 8 characters".into()).into());
    }
    Ok(())
}

/// Java `StrUtil.isBlank`：null / 空串 / 全空白 → None，否则返回原文。
fn non_blank(text: Option<String>) -> Option<String> {
    text.filter(|v| !v.trim().is_empty())
}

/// Java `StrUtil.isEmpty`（UserUtils.checkPasswordParamEmpty 用它）：null /
/// 空串 → None。注意与 [`non_blank`] 不同：纯空白串不是「空」，照 Java 一样
/// 放行到后续校验（旧密码比对 / 弱密码策略）。
fn non_empty(text: Option<String>) -> Option<String> {
    text.filter(|v| !v.is_empty())
}

/// Java `UserUtils.checkRegisterQQParam`：`[1-9]\d{4,10}`（纯 ASCII 数字，
/// 5–11 位，首位非 0）。
fn is_valid_qq(qq: &str) -> bool {
    let bytes = qq.as_bytes();
    (5..=11).contains(&bytes.len())
        && matches!(bytes[0], b'1'..=b'9')
        && bytes[1..].iter().all(|b| b.is_ascii_digit())
}

/// QQ 头像/昵称接口响应（供 `do_register_qq_with_fetcher` 注入假实现做单测，
/// 避免测试期发起真实网络请求）。
#[derive(Debug, Clone)]
pub struct QqPortraitResponse {
    pub status: u16,
    pub body_bytes: Vec<u8>,
}

/// 可注入的 QQ 信息拉取器。
pub trait QqPortraitFetcher: Send + Sync {
    fn fetch<'a>(
        &'a self,
        qq: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = std::result::Result<QqPortraitResponse, String>>
                + Send
                + 'a,
        >,
    >;
}

/// QQ 号核验共用的 HTTP 客户端（5 秒超时，进程内只建一次）：工作区的 reqwest
/// 启用了 `rustls-native-certs`，每次请求新建客户端都要重新加载系统根证书，
/// 也拿不到连接池。
static QQ_PORTRAIT_CLIENT: Lazy<Result<reqwest::Client, String>> = Lazy::new(|| {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())
});

/// 生产默认实现：调用腾讯 `cgi_get_portrait.fcg`（5 秒超时）。
pub struct ReqwestQqPortraitFetcher;

impl QqPortraitFetcher for ReqwestQqPortraitFetcher {
    fn fetch<'a>(
        &'a self,
        qq: &'a str,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = std::result::Result<QqPortraitResponse, String>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let client = QQ_PORTRAIT_CLIENT.as_ref().map_err(|e| e.clone())?;
            let url = format!("https://r.qzone.qq.com/fcg-bin/cgi_get_portrait.fcg?uins={qq}");
            let resp = client.get(&url).send().await.map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let body_bytes = resp.bytes().await.map_err(|e| e.to_string())?.to_vec();
            Ok(QqPortraitResponse { status, body_bytes })
        })
    }
}

const ERR_QQ_SERVER_UNREACHABLE: &str = "服务器无法连接qq服务器，请先检查使用的qq号是否正确";
const ERR_QQ_INVALID_NUMBER: &str = "QQ号有误，请使用真实的QQ号进行注册";

/// 对齐 Java `SysUserService.registerByQQ` 的 QQ 号核验与昵称解析：
/// - 非 200 / 网络失败 / 响应体不含 `portraitCallBack` → `ERR_QQ_SERVER_UNREACHABLE`；
/// - 截去 `portraitCallBack(`（17 字节）与末尾 `)` 后按 JSON 解析，取 `obj[qq][6]`
///   作为昵称；任意解析异常 → `ERR_QQ_INVALID_NUMBER`。
pub async fn verify_qq_portrait(fetcher: &dyn QqPortraitFetcher, qq: &str) -> Result<String> {
    let resp = fetcher
        .fetch(qq)
        .await
        .map_err(|_| DomainError::Business(ERR_QQ_SERVER_UNREACHABLE.into()))?;
    if resp.status != 200 {
        return Err(DomainError::Business(ERR_QQ_SERVER_UNREACHABLE.into()).into());
    }
    let (body, _, _) = encoding_rs::GBK.decode(&resp.body_bytes);
    if !body.contains("portraitCallBack") {
        return Err(DomainError::Business(ERR_QQ_SERVER_UNREACHABLE.into()).into());
    }
    let Some(json_slice) = body.get(17..body.len().saturating_sub(1)) else {
        return Err(DomainError::Business(ERR_QQ_INVALID_NUMBER.into()).into());
    };
    let parsed: serde_json::Value = serde_json::from_str(json_slice)
        .map_err(|_| DomainError::Business(ERR_QQ_INVALID_NUMBER.into()))?;
    let nickname = parsed
        .as_object()
        .and_then(|obj| obj.get(qq))
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.get(6))
        .and_then(|v| v.as_str())
        .ok_or_else(|| DomainError::Business(ERR_QQ_INVALID_NUMBER.into()))?;
    Ok(nickname.to_string())
}

/// 管理员注册（`POST /system/user/register`，Java `SysUserController.registerUser`
/// → `SysUserService.register`）。
///
/// 请求字段面对齐 Java `SysUserRegisterVo`（只有 `username` / `password`，
/// SysUserRegisterVo.java:13-25；Jackson 忽略未知字段）：`accessPolicy` /
/// `logo` / `remark` 一律**忽略**——注册通道不能给人预置风控策略或资料；
/// `remark` 落 NULL（Java 插入时该列没有值）。`roleId` 同样忽略、恒 MAP_USER。
/// `creatorId` / `updaterId` 记调用者（Java `MybatisPlusMetaObjectHandler`
/// insertFill 把 header `userId` 填入，MybatisPlusMetaObjectHandler.java:30-38）。
/// 口令长度校验（round-9 P3）：bcrypt 只编码前 72 字节，超出部分被静默丢弃，
/// 于是「A」与「A+任意后缀」会被判为同一个口令。这里在哈希前按业务错误拒绝，
/// 给用户可读文案而不是底层的 bcrypt 报错。
pub(super) fn ensure_password_length(password: &str) -> Result<(), DomainError> {
    if _utils::bcrypt::exceeds_bcrypt_limit(password) {
        return Err(DomainError::Business(format!(
            "密码过长（上限 {} 字节），请缩短后再试",
            _utils::bcrypt::BCRYPT_MAX_PASSWORD_BYTES
        )));
    }
    Ok(())
}

/// [`ensure_password_length`] 的跨模块入口（邀请码注册在 `invitation` 域）。
pub(super) fn ensure_password_length_public(password: &str) -> Result<(), DomainError> {
    ensure_password_length(password)
}

pub async fn do_register(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    _access_policy: Option<Vec<AccessPolicyItemEnum>>,
    _logo: Option<String>,
    _remark: Option<String>,
    username: Option<String>,
    password: Option<String>,
) -> Result<CommonResponse<i64>> {
    // Java UserUtils.checkRegisterParamEmpty：用户名或密码空白即拒绝
    let (Some(username), Some(password)) = (non_blank(username), non_blank(password)) else {
        return Err(
            DomainError::Business("请检查注册参数，不允许空用户名或者空密码".into()).into(),
        );
    };
    // 密码最小强度（Rust 独有安全加固，置于空白校验之后）：先于查重 / bcrypt 拒绝弱密码
    ensure_password_policy(&password)?;
    let db = &db.pg_conn;

    // 注册前查重（应用层）：username 已被占用（未软删）则拒绝，对齐 Java 文案
    let username_taken = sys_user_model::Entity::find_safety()
        .filter(sys_user_model::Column::Username.eq(&username))
        .count(db)
        .await?
        > 0;
    if username_taken {
        return Err(DomainError::Business("用户已存在，请检查是否输入正确".into()).into());
    }

    ensure_password_length(&password)?;
    let password_hash = _utils::bcrypt::generate_storage_password_async(password).await?;
    let now = Utc::now().naive_utc();
    let am = sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：新增时 create/update 两组全部设置。操作者是调用本接口的
        // 管理员（Java insertFill 用 header userId）。
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(auth.info.id)),
        updater_id: Set(Some(auth.info.id)),
        del_flag: Set(false),

        username: Set(username),
        password: Set(password_hash),
        nickname: Set(None),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        // Java SysUserService.register 恒以 MAP_USER 落库（:54-57）：注册接口虽归
        // MAP_MANAGER 使用，但管理员也不能借注册直接造出高权账号（越权面）。
        // 请求中的 roleId 一律忽略；提权只能走 /system/user/update（仅 Admin）。
        role_id: Set(SystemUserRole::MapUser),
        access_policy: Set(None),
        remark: Set(None),
    };

    let res = sys_user_model::Entity::insert(am).exec(db).await?;
    Ok(CommonResponse::new(Ok(res.last_insert_id)))
}

#[allow(clippy::too_many_arguments)]
pub async fn do_register_qq(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
    access_policy: Option<Vec<AccessPolicyItemEnum>>,
    logo: Option<String>,
    remark: Option<String>,
    username: Option<String>,
    password: Option<String>,
    qq: Option<String>,
) -> Result<CommonResponse<i64>> {
    do_register_qq_with_fetcher(
        db,
        ip,
        access_policy,
        logo,
        remark,
        username,
        password,
        qq,
        &ReqwestQqPortraitFetcher,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn do_register_qq_with_fetcher(
    db: &DatabaseConnectionMap,
    ip: SocketAddr,
    _access_policy: Option<Vec<AccessPolicyItemEnum>>,
    _logo: Option<String>,
    _remark: Option<String>,
    username: Option<String>,
    password: Option<String>,
    _qq: Option<String>,
    fetcher: &dyn QqPortraitFetcher,
) -> Result<CommonResponse<i64>> {
    // 公开端点限流：每 IP 每小时最多 10 次注册。注册路径含外部请求 +
    // bcrypt cost-12（~250ms CPU），无限流时是公开的 CPU 放大面，先于
    // 任何 DB/网络工作拒绝滥用。
    super::rate_limit::enforce_ip_rate_limit(db, "register_qq", ip, 10, 3600).await?;

    // (1) Java UserUtils.checkRegisterParamEmpty：username 或 password 空白即拒绝
    let (Some(qq), Some(password)) = (non_blank(username), non_blank(password)) else {
        return Err(DomainError::Business("请检查注册参数，不允许空qq号或者空密码".into()).into());
    };
    // (2) Java UserUtils.checkRegisterQQParam：`[1-9]\d{4,10}`
    if !is_valid_qq(&qq) {
        return Err(DomainError::Business("qq号为空或格式不匹配".into()).into());
    }
    // 密码最小强度（Rust 独有安全加固，置于 Java 参数/格式校验之后）
    ensure_password_policy(&password)?;

    let db = &db.pg_conn;

    // (3) 查重（未软删用户）
    let username_taken = sys_user_model::Entity::find_safety()
        .filter(sys_user_model::Column::Username.eq(&qq))
        .count(db)
        .await?
        > 0;
    if username_taken {
        return Err(DomainError::Business("qq号已被注册，请联系管理员".into()).into());
    }

    // (4) 调用 QQ 头像接口核验 QQ 号并拉取昵称
    let qq_name = verify_qq_portrait(fetcher, &qq).await?;

    // (5) 落库：username = qq，nickname = qqName，logo = q1.qlogo.cn，
    // role = MAP_USER；请求中的 logo / remark / accessPolicy 在此接口中忽略。
    ensure_password_length(&password)?;
    let password_hash = _utils::bcrypt::generate_storage_password_async(password).await?;
    let now = Utc::now().naive_utc();
    let am = sys_user_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),

        username: Set(qq.clone()),
        password: Set(password_hash),
        nickname: Set(Some(qq_name)),
        qq: Set(Some(qq.clone())),
        phone: Set(None),
        logo: Set(Some(format!("https://q1.qlogo.cn/g?b=qq&nk={qq}&s=640"))),
        role_id: Set(SystemUserRole::MapUser),
        access_policy: Set(None),
        remark: Set(Some(String::new())),
    };

    let res = sys_user_model::Entity::insert(am).exec(db).await?;
    Ok(CommonResponse::new(Ok(res.last_insert_id)))
}

pub async fn do_get_info(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    user_id: i64,
) -> Result<SysUserListVo> {
    // 匿名（client_credentials）身份一律拒绝：防止未登录枚举任意用户公开字段
    //（路由层 `ExtractMapUser` 已按 Java 网关门槛拒绝 VISITOR，这里是纵深防御）
    auth.require_non_anonymous()?;
    // Java SysUserController.getUserInfo（SysUserController.java:64-65）：非本人
    // 且角色低于 MAP_MANAGER → 业务错误「权限不足，无法查看其他用户信息」
    //（HTTP 200 + errorStatus:500，前端不登出）。角色序：数值越小权限越大。
    if auth.info.id != user_id && (auth.info.role_id as i32) > (SystemUserRole::MapManager as i32) {
        return Err(DomainError::Business("权限不足，无法查看其他用户信息".into()).into());
    }
    let db = &db.pg_conn;
    let m = sys_user_model::Entity::find_safety_by_id(user_id)
        .one(db)
        .await?;
    // Java SysUserDao.getUserNotNull（SysUserDao.java:53）的文案
    let m = m.ok_or_else(|| DomainError::Business("用户不存在".into()))?;

    // Java 通过校验后返回完整 `SysUserVo`（12 字段，含 version/updaterId/
    // updateTime/qq/phone/accessPolicy）——控制器层不做字段脱敏。`accessPolicy`
    // 的「归一成带前缀的名字」是已登记行为，随 AccessPolicyList 序列化保留。
    let update_time = m.update_time;
    let updater_id = m.updater_id;
    let version = m.version;
    Ok(SysUserListVo {
        user: m.into(),
        version,
        updater_id,
        update_time: update_time.map(|dt| dt.and_utc().timestamp_millis() as f64),
    })
}

#[allow(clippy::too_many_arguments)]
// 错误统一走 anyhow：业务/输入/权限拒绝用 DomainError 分类（router 层
// internal_error 按变体映射），DB 等内部错误保持原始类型由内部类型判定
// 收敛为「请求失败」——不再使用 (u16, String) 透传状态码。
pub async fn do_update(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    id: i64,
    access_policy: Option<Vec<AccessPolicyItemEnum>>,
    logo: Option<String>,
    nickname: Option<String>,
    phone: Option<String>,
    qq: Option<String>,
    remark: Option<String>,
    role_id: Option<SystemUserRole>,
) -> Result<CommonResponse<bool>> {
    // 权限校验：仅 Admin 可修改他人资料；普通用户只能改自己。Java
    // SysUserController.updateUser（SysUserController.java:82-83）对越权写
    // 抛业务异常「权限不足，无法更新其他用户信息」（HTTP 200 + errorStatus
    // 500）—— 不用真实 403，前端对 403 直接登出。
    let is_admin = auth.info.role_id == SystemUserRole::Admin;
    if !is_admin && auth.info.id != id {
        return Err(DomainError::Business("权限不足，无法更新其他用户信息".into()).into());
    }
    let m = sys_user_model::Entity::find_safety_by_id(id)
        .one(&db.pg_conn)
        .await?;
    // Java `SysUserDao.getUserNotNull`：目标不存在报「用户不存在」（业务错误）
    let m = m.ok_or_else(|| DomainError::Business("用户不存在".into()))?;
    let old_role = m.role_id;
    let mut am: sys_user_model::ActiveModel = m.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(auth.info.id));

    if let Some(ap) = access_policy {
        // access_policy 是风控/运营管控字段：仅 Admin 可修改。非 Admin（含本人
        // 整包提交 InfoEditor）一律忽略该字段，防止普通用户自行解除风控封锁。
        if is_admin {
            am.access_policy = Set(Some(_utils::types::AccessPolicyList(ap)));
        }
    }
    if let Some(l) = logo {
        am.logo = Set(Some(l));
    }
    if let Some(n) = nickname {
        am.nickname = Set(Some(n));
    }
    if let Some(p) = phone {
        am.phone = Set(Some(p));
    }
    if let Some(q) = qq {
        // qq 唯一性（应用层）：改绑前查重，其他未软删用户已占用则拒绝。
        // 与 do_register 的「username exists / qq exists」同类业务文案，
        // 统一按 Business（200 + 原文案）返回。
        let qq_taken = sys_user_model::Entity::find_safety()
            .filter(sys_user_model::Column::Qq.eq(&q))
            .filter(sys_user_model::Column::Id.ne(id))
            .count(&db.pg_conn)
            .await?
            > 0;
        if qq_taken {
            return Err(DomainError::Business("qq already exists".into()).into());
        }
        am.qq = Set(Some(q));
    }
    if let Some(r) = remark {
        am.remark = Set(Some(r));
    }
    if let Some(rid) = role_id {
        // 角色变更仅 Admin 可操作；普通用户改自己时忽略传入的 role_id（防自提权限）
        if is_admin {
            am.role_id = Set(rid);
        }
    }

    sys_user_model::Entity::update_safety_strict(am, &db.pg_conn).await?;
    // 角色变更（仅 Admin 操作生效）后吊销该用户全部会话：被降权/换角的
    // 用户不得继续持有旧角色权限（Redis VO 快照最长 15 天）。
    //
    // 失败语义（round-9 P2 / round-10 N-06/N-15）：`revoke_user_sessions` 在
    // `REDIS_REQUIRED` 开启（部署默认）时把 Redis 故障作为错误向上传播——
    // 先落库后吊销，接口因此会「报错但角色已改」。**重试并不能补吊销**：
    // 第二次调用时 `old_role == rid`，不会再次进入这里。所以这里报错的意义
    // 是让运维在 Redis 恢复后手工执行一次吊销（`revoke_user_sessions`），
    // 而不是假装成功。真正的原子化需要把会话存储并入 DB 事务，属后续改造。
    if is_admin
        && let Some(rid) = role_id
        && old_role != rid
    {
        revoke_user_sessions(db, id).await?;
    }
    Ok(CommonResponse::new(Ok(true)))
}

pub async fn do_update_password(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    user_id: i64,
    old_password: Option<String>,
    new_password: Option<String>,
) -> Result<CommonResponse<bool>> {
    // 权限校验先行：仅本人可凭旧密码改密（Java SysUserController.updatePassword
    // SysUserController.java:93-94：`!updateVo.getUserId().equals(headerUserId)`
    // 即抛业务异常「无法更改其他用户的密码！」——没有 Admin 例外，管理员改密
    // 走 update_password_by_admin）。判定顺序与 Java 一致：先权限，再入参。
    if auth.info.id != user_id {
        return Err(DomainError::Business("无法更改其他用户的密码！".into()).into());
    }
    // Java checkPasswordParamEmpty(updateVo, true)（UserUtils.java:48-54，控制器
    // SysUserController.java:96-98）：password 或 oldPassword 任一为 null / 空串
    // → 业务错误「密码不允许为空」（HTTP 200 + errorStatus 500）。请求缺字段
    //（Jackson → null）与空串同文案；置于用户查询（「用户不存在」）与弱密码
    // 策略之前。
    let Some(old_password) = non_empty(old_password) else {
        return Err(DomainError::Business("密码不允许为空".into()).into());
    };
    let Some(new_password) = non_empty(new_password) else {
        return Err(DomainError::Business("密码不允许为空".into()).into());
    };
    // 密码最小强度：按业务错误返回（HTTP 200 + errorStatus 500 + 原因文案）。
    // 此前这里转写成真实 400，前端 alova 在解析响应体前就按 statusText 抛出，
    // 用户只看到 "Bad Request"、拿不到「密码至少 N 位」这类具体原因；Java 侧
    // 没有强度策略，这一条属 Rust 的有意加固，按要求走业务信封而非 4xx。
    ensure_password_policy(&new_password)?;
    let m = sys_user_model::Entity::find_safety_by_id(user_id)
        .one(&db.pg_conn)
        .await?;
    // Java `SysUserDao.getUserNotNull`：「用户不存在」（业务错误）
    let m = m.ok_or_else(|| DomainError::Business("用户不存在".into()))?;

    // 校验旧密码：Java `SysUserService.updatePassword`（:143-145）抛业务异常
    // 「密码错误」（HTTP 200 + errorStatus 500），不是真实 400。
    if !_utils::bcrypt::verify_password_async(old_password, m.password.clone())
        .await
        .map_err(|_| anyhow!("Internal server error"))?
    {
        return Err(DomainError::Business("密码错误".into()).into());
    }

    ensure_password_length(&new_password)?;
    let new_password_hash = _utils::bcrypt::generate_storage_password_async(new_password)
        .await
        .map_err(|_| anyhow!("Internal server error"))?;
    let mut am: sys_user_model::ActiveModel = m.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(user_id));
    am.password = Set(new_password_hash);
    sys_user_model::Entity::update_safety_strict(am, &db.pg_conn).await?;
    // 改密成功后吊销该用户全部会话（含其他设备）：已签发 token 一律失效。
    // 失败语义同 `do_update`：`REDIS_REQUIRED` 开启时 Redis 故障向上传播
    //（报错但库内已改），关闭时降级并在日志里记 ERROR。
    revoke_user_sessions(db, user_id).await?;
    Ok(CommonResponse::new(Ok(true)))
}

pub async fn do_update_password_by_admin(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    password: Option<String>,
    user_id: i64,
) -> Result<CommonResponse<bool>> {
    // Java checkPasswordParamEmpty(updateVo, false)（UserUtils.java:48-54，控制器
    // SysUserController.java:105-107）：password 为 null / 空串 → 业务错误
    // 「密码不允许为空」，先于用户查询（「用户不存在」）。该通道不校验旧密码
    //（checkOldPassword=false），与 Java 一致。
    let Some(password) = non_empty(password) else {
        return Err(DomainError::Business("密码不允许为空".into()).into());
    };
    // 密码最小强度：管理员重置同样不得落库弱密码（该通道无旧密码校验，
    // 弱密码会直接成为该账号的唯一凭据）
    ensure_password_policy(&password)?;
    let m = sys_user_model::Entity::find_safety_by_id(user_id)
        .one(&db.pg_conn)
        .await?;
    // Java `SysUserDao.getUserNotNull`：「用户不存在」（业务错误）
    let m = m.ok_or_else(|| DomainError::Business("用户不存在".into()))?;
    ensure_password_length(&password)?;
    let password_hash = _utils::bcrypt::generate_storage_password_async(password).await?;
    let mut am: sys_user_model::ActiveModel = m.into();
    // 审计字段：修改时设置 update 组（update_time 由 update_safety 刷新）
    am.updater_id = Set(Some(_auth.info.id));
    am.password = Set(password_hash);
    sys_user_model::Entity::update_safety_strict(am, &db.pg_conn).await?;
    // 管理员重置密码后吊销该用户全部会话，旧 token 一律失效（无旧密码
    // 校验的管理员通道同样生效）。失败语义同 `do_update_password`。
    revoke_user_sessions(db, user_id).await?;
    Ok(CommonResponse::new(Ok(true)))
}

pub async fn do_delete(db: &DatabaseConnectionMap, _auth: AuthInfo, work_id: i64) -> Result<()> {
    // 管理员删除用户：使用软删除 by id
    sys_user_model::Entity::delete_safety_by_id(work_id)?
        .exec(&db.pg_conn)
        .await?;
    // 删除后吊销该用户全部 Redis 会话：软删用户的 token 靠缓存 VO 仍能
    // 最长有效 15 天，必须立即失效。失败语义同上：`REDIS_REQUIRED` 开启时
    // 向上传播（报错但库内已删），关闭时降级并记 ERROR。
    revoke_user_sessions(db, work_id).await?;
    Ok(())
}

pub async fn do_list(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    pagination: Pagination,
    nickname: Option<String>,
    role_ids: Option<Vec<SystemUserRole>>,
    sort: Option<Vec<String>>,
    username: Option<String>,
) -> Result<CommonResponse<serde_json::Value>> {
    let db = &db.pg_conn;

    // 对齐 Java `SysUserDao.searchPage`：nickname / username 按 `isNotBlank` 做
    // 子串模糊匹配（`LIKE '%值%'`，转义 LIKE 通配符）；`roleIds` 为 null 或空列表
    // （`CollUtil.isNotEmpty`）均不施加过滤。
    let mut query = sys_user_model::Entity::find_safety();
    if let Some(nickname) = nickname
        && !nickname.trim().is_empty()
    {
        query = query
            .filter(sys_user_model::Column::Nickname.like(format!("%{}%", escape_like(&nickname))));
    }
    if let Some(username) = username
        && !username.trim().is_empty()
    {
        query = query
            .filter(sys_user_model::Column::Username.like(format!("%{}%", escape_like(&username))));
    }
    if let Some(rids) = role_ids
        && !rids.is_empty()
    {
        query = query.filter(sys_user_model::Column::RoleId.is_in(rids));
    }

    // 排序（Java SysUserDao.searchPage 的 SortConfig 注册了 id / nickname /
    // createTime / updateTime 四组，SysUserDao.java:88-91；NULL 视序由数据库
    // 决定，与 Java 一致）。wire 形态为 "字段+" / "字段-"：`PgsqlUtils
    // .toSortConfigurations` 对未知键、无 +/- 后缀的串一律忽略（不报错），
    // 这里同样 continue —— 数字字符串排序（Jackson 强转为文本后查表未命中）
    // 不再 400。
    if let Some(sorts) = sort {
        use sea_orm::QueryOrder;
        for s in sorts {
            let (column, desc) = match s.as_str() {
                "createTime+" => (sys_user_model::Column::CreateTime, false),
                "createTime-" => (sys_user_model::Column::CreateTime, true),
                "id+" => (sys_user_model::Column::Id, false),
                "id-" => (sys_user_model::Column::Id, true),
                "nickname+" => (sys_user_model::Column::Nickname, false),
                "nickname-" => (sys_user_model::Column::Nickname, true),
                "updateTime+" => (sys_user_model::Column::UpdateTime, false),
                "updateTime-" => (sys_user_model::Column::UpdateTime, true),
                _ => continue,
            };
            query = if desc {
                query.order_by(column, sea_orm::Order::Desc)
            } else {
                query.order_by(column, sea_orm::Order::Asc)
            };
        }
    }

    // 分页（Java SysUserSearchDto：current=0、size=10；MyBatis-Plus `size<0`
    // 不拼 LIMIT —— Rust 用 MAX_PAGE_SIZE 防护上限封顶，登记偏离）。
    let win: PageWindow = pagination.resolve();

    let total = query.clone().count(db).await?;
    let items = query.limit(win.limit).offset(win.offset).all(db).await?;

    // 记录形态 = Java `SysUserVo` 全字段（含 version / updaterId / updateTime）。
    // Java `SysUserController.getUserList` 不追加 `users`。
    let vos: Vec<SysUserListVo> = items
        .into_iter()
        .map(|m| {
            let update_time = m.update_time;
            let updater_id = m.updater_id;
            let version = m.version;
            SysUserListVo {
                user: m.into(),
                version,
                updater_id,
                update_time: update_time.map(|dt| dt.and_utc().timestamp_millis() as f64),
            }
        })
        .collect();
    Ok(CommonResponse::new(Ok(
        serde_json::json!({"total": total, "size": win.size, "record": vos}),
    )))
}

/// 吊销指定用户的全部 Redis 会话（jwt:access:{uid}:* / jwt:refresh:{uid}:*）。
///
/// 供 do_kick_out / 删号 / 降权 / 改密共用：这些操作之后旧会话必须立即失效，
/// 否则 Redis 中缓存的用户 VO 快照最长还能续命 15 天（被删/降权用户继续持有
/// 旧权限、改密后旧设备仍可访问）。用 SCAN + pipeline 而非 KEYS：KEYS 会阻塞
/// Redis 主线程（大 key 空间下长时间阻塞），SCAN 按游标分批遍历，收集后一次
/// pipeline 删除。
///
/// Redis 不可用时**不再静默成功**（round-9 P2）：吊销是「降权 / 改密 / 删号 /
/// 踢出」这几条安全路径的唯一生效手段，调用方据此判断操作是否真的落地。
/// `REDIS_REQUIRED=true` 时连不上 Redis 直接返回错误（调用方随之上抛，管理端
/// 看到失败而不是假的成功）；未强制时降级但打 ERROR 日志，让运维能在日志里
/// 发现「这次吊销没生效」，而不是无声无息。
pub(crate) async fn revoke_user_sessions(db: &DatabaseConnectionMap, user_id: i64) -> Result<()> {
    let redis_required = _utils::env_flags::env_flag("REDIS_REQUIRED");
    let Some(pool) = &db.redis_conn else {
        return revoke_unavailable(user_id, redis_required, "no Redis connection configured");
    };
    let Some(mut redis_conn) = pool.connection().await else {
        return revoke_unavailable(user_id, redis_required, "Redis connection failed");
    };

    let access_prefix = format!("jwt:access:{user_id}:*");
    let refresh_prefix = format!("jwt:refresh:{user_id}:*");
    // round-12 F12-07：命令级失败（SCAN 被拒 / DEL 管道失败）与「连不上 Redis」
    // 同样对待（round-10 N-15）：`REDIS_REQUIRED` 开启时最后上抛，否则降级并记
    // ERROR。失败**不提前 return**——降级分支下还要继续清第二个 prefix，否则
    // access 失败会连带跳过 refresh 前缀。
    let mut failure: Option<String> = None;
    for prefix in [access_prefix, refresh_prefix] {
        let keys = match scan_keys(&mut redis_conn, &prefix).await {
            Ok(keys) => keys,
            Err(error) => {
                failure = Some(format!("SCAN {prefix} failed: {error}"));
                continue;
            },
        };
        if keys.is_empty() {
            continue;
        }
        let mut pipe = redis::pipe();
        for k in &keys {
            pipe.cmd("DEL").arg(k);
        }
        if let Err(error) = pipe.query_async::<()>(&mut redis_conn).await {
            failure = Some(format!("DEL failed: {error}"));
        }
    }
    if let Some(reason) = failure {
        return revoke_unavailable(user_id, redis_required, &reason);
    }
    Ok(())
}

/// 吊销无法执行时的统一处置：`REDIS_REQUIRED=true` → 返回错误（让上层操作失败，
/// 避免「改密成功但旧令牌仍有效」）；否则降级并打 ERROR 日志。
fn revoke_unavailable(user_id: i64, redis_required: bool, reason: &str) -> Result<()> {
    if redis_required {
        return Err(anyhow!(
            "cannot revoke sessions for user {user_id}: {reason}"
        ));
    }
    tracing::error!(
        user_id,
        reason,
        "session revocation could not reach Redis; stale tokens stay valid until expiry"
    );
    Ok(())
}

pub async fn do_kick_out(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    work_id: String,
) -> Result<()> {
    // 踢出用户：删除该用户在 Redis 中的全部会话令牌。
    // JWT 本身无状态，登出/踢出依赖 Redis 会话（jwt:access:{uid}:{jti}）。
    let user_id = work_id
        .parse::<i64>()
        .map_err(|_| DomainError::Business("Invalid user id".into()))?;
    revoke_user_sessions(db, user_id).await?;
    // 通知该用户的在线连接立即下线（对齐 Java SysUserController）
    super::super::ws::ws_send_to_users(&[work_id], "UserKickedOut", serde_json::Value::Null);
    Ok(())
}

/// 用 SCAN 游标分批收集匹配 pattern 的 key（不阻塞 Redis 主线程）。
async fn scan_keys(
    redis_conn: &mut redis::aio::ConnectionManager,
    pattern: &str,
) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    let mut cursor: u64 = 0;
    loop {
        let (next, batch): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(pattern)
            .arg("COUNT")
            .arg(500)
            .query_async(redis_conn)
            .await?;
        keys.extend(batch);
        cursor = next;
        if cursor == 0 {
            break;
        }
    }
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeFetcher {
        result: std::result::Result<QqPortraitResponse, String>,
    }

    impl QqPortraitFetcher for FakeFetcher {
        fn fetch<'a>(
            &'a self,
            _qq: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = std::result::Result<QqPortraitResponse, String>>
                    + Send
                    + 'a,
            >,
        > {
            let res = self.result.clone();
            Box::pin(async move { res })
        }
    }

    #[test]
    fn qq_format_accepts_ascii_5_to_11_digits_without_leading_zero() {
        assert!(is_valid_qq("10000"));
        assert!(is_valid_qq("123456789"));
        assert!(is_valid_qq("99999999999"));
        assert!(!is_valid_qq("01234"));
        assert!(!is_valid_qq("1234"));
        assert!(!is_valid_qq("123456789012"));
        assert!(!is_valid_qq("abcde"));
        // 非 ASCII 数字（全角/阿拉伯-印地数字）必须拒绝
        assert!(!is_valid_qq("１２３４５"));
        assert!(!is_valid_qq("١٢٣٤٥"));
    }

    #[tokio::test]
    async fn verify_qq_portrait_parses_gbk_success_payload() {
        let payload = r#"portraitCallBack({"123456789":["https://qzapp.qlogo.cn/qzapp/123456789/100",0,-1,0,0,0,"昵称",0]})"#;
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode(payload);
        let fetcher = FakeFetcher {
            result: Ok(QqPortraitResponse {
                status: 200,
                body_bytes: gbk_bytes.into_owned(),
            }),
        };
        let nick = verify_qq_portrait(&fetcher, "123456789").await.unwrap();
        assert_eq!(nick, "昵称");
    }

    #[tokio::test]
    async fn verify_qq_portrait_rejects_need_login_body() {
        let payload =
            "_Callback(\n{\"error\":{\n\"type\":\"need login\",\n\"msg\":\"请先登录\"\n}}\n);";
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode(payload);
        let fetcher = FakeFetcher {
            result: Ok(QqPortraitResponse {
                status: 200,
                body_bytes: gbk_bytes.into_owned(),
            }),
        };
        let err = verify_qq_portrait(&fetcher, "123456789").await.unwrap_err();
        assert_eq!(err.to_string(), ERR_QQ_SERVER_UNREACHABLE);
    }

    #[tokio::test]
    async fn verify_qq_portrait_rejects_non_200_status() {
        let fetcher = FakeFetcher {
            result: Ok(QqPortraitResponse {
                status: 503,
                body_bytes: b"portraitCallBack({})".to_vec(),
            }),
        };
        let err = verify_qq_portrait(&fetcher, "123456789").await.unwrap_err();
        assert_eq!(err.to_string(), ERR_QQ_SERVER_UNREACHABLE);
    }

    #[tokio::test]
    async fn verify_qq_portrait_rejects_network_error() {
        let fetcher = FakeFetcher {
            result: Err("connection timed out".into()),
        };
        let err = verify_qq_portrait(&fetcher, "123456789").await.unwrap_err();
        assert_eq!(err.to_string(), ERR_QQ_SERVER_UNREACHABLE);
    }

    #[tokio::test]
    async fn verify_qq_portrait_rejects_unparsable_callback_body() {
        let fetcher = FakeFetcher {
            result: Ok(QqPortraitResponse {
                status: 200,
                body_bytes: b"portraitCallBack({not-json})".to_vec(),
            }),
        };
        let err = verify_qq_portrait(&fetcher, "123456789").await.unwrap_err();
        assert_eq!(err.to_string(), ERR_QQ_INVALID_NUMBER);
    }
}
