//! 登录访问策略 / 登录日志 / 改密注册的真库回归测试（T9 流）。
//!
//! Gated on `GCS_TEST_DB`（与 `user_db` / `system_contract_db` 同款）：未设置时
//! 干净跳过；设置后连不上库直接 panic（fail-closed）。Redis 也要用（`GCS_TEST_REDIS`），
//! 因为登录失败限流与刷新轮换会走 Redis；未设置时这些路径降级为进程内实现。
//!
//! 覆盖 T9 验收清单的 10 个场景（对应 Java `SysUserDeviceService.checkDeviceAccess`
//! / `AccessPolicyTester` / `AuthorizationServerConfiguration`）：
//!
//! 1. `block_disallow_*` 只命中 BLOCKED(2)，VALID(1) 不命中（A1）；
//! 2. `[ip:same_last_ip, dev:same_last_device]` 的 OR 语义（换 IP / 换设备单边通过，
//!    两边都换才失败）（A2）；
//! 3. `dev:pass_allow_device` / `ip:pass_allow_ip` 的 VALID 白名单（A3）；
//! 4. `[ip:block_disallow_ip]` 命中 → 不通过，`accessPaths` 截断在命中处；
//! 5. 设备按 (IP, UA) 建行：同 UA 换 IP 得两行；新行 `last_login_time` 为 NULL，
//!    策略通过后才刷新；已有行 IP 不被覆写（A4）；
//! 6. 管理员封禁 (IP=A, UA=x) 后从 A 登录 → 不通过（修复前因 IP 被覆写而失效）；
//! 7. 登录日志 `is_error = !accessible`、`extraData.accessPaths` 为逐策略结果（A5）；
//! 8. `SKIP_ACCESS_POLICY` → 通过、`accessPaths = []`、设备行照常登记并刷时间；
//! 9. 改密：空串 / null / 缺字段 → 「密码不允许为空」；弱密码仍是真实 400；顺序同 Java（C2）；
//! 10. 注册：带 `accessPolicy` / `logo` / `remark` → 三者不落库、`remark` 为 NULL、
//!     `creatorId` 是管理员（C3）。
//!
//! 每条用例都注明「修复前为什么失败」，用于区分修复前后。

use std::sync::Arc;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Schema,
    sea_query::TableCreateStatement,
};
use tokio::sync::Mutex;

use _database::DatabaseConnectionMap;
use _database::models::system::{sys_action_log, sys_user, sys_user_device};
use _functions::functions::system::{oauth as oauth_fns, user as user_fns};
use _utils::{
    db_operations::SafeEntityTrait,
    jwt::AuthInfo,
    models::SysUserVO,
    types::{AccessPolicyItemEnum, AccessPolicyList, SystemUserRole},
};

/// 本 binary 的用例共用一个 schema 并各自重建表，必须串行。
static DB_LOCK: Mutex<()> = Mutex::const_new(());

/// 测试用户口令（低 cost 哈希、仅本套件使用；不含任何环境凭据）。
const SEED_PASSWORD: &str = "init_pw_123";
/// 一个满足 Rust 弱密码策略（≥8 字符）的新口令。
const NEW_PASSWORD: &str = "new_pw_123456";

/// 每个测试自建一个连接池：连接池绑定在创建它的 tokio runtime 上，而
/// `#[tokio::test]` 每个用例各起一个 runtime —— 共享静态池会在先结束的
/// runtime 被拆除后报 `A Tokio 1.x context was found, but it is being
/// shutdown`。改为每次调用新建（与 tag_domain / write_validation 同模式）。
async fn map() -> Option<Arc<DatabaseConnectionMap>> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!("skipped: set GCS_TEST_DB=1 with a reachable Postgres to run");
        return None;
    }
    Some(Arc::new(
        _database::connect_db_map()
            .await
            .expect("GCS_TEST_DB is set, but connect_db_map failed"),
    ))
}

fn setup_env() {
    // SAFETY: 单进程内只设置一次，且值固定；锁由 DB_LOCK 串行化。
    unsafe {
        std::env::set_var("JWT_SECRET", "login-policy-db-test-secret-0123456789");
    }
    // 显式关掉策略跳过开关：本套件的核心就是让策略真实判定。
    // SAFETY: 同上；每个用例开头都调用，值一致。
    unsafe {
        std::env::set_var("SKIP_ACCESS_POLICY", "false");
    }
}

async fn recreate_table<E>(db: &sea_orm::DatabaseConnection, entity: E, table: &str)
where
    E: sea_orm::EntityTrait,
{
    let schema_name = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema_name}""#))
        .await
        .expect("create schema");
    db.execute_unprepared(&format!(
        r#"DROP TABLE IF EXISTS "{schema_name}"."{table}" CASCADE"#
    ))
    .await
    .expect("drop table");
    let schema = Schema::new(sea_orm::DbBackend::Postgres);
    let stmt: TableCreateStatement = schema.create_table_from_entity(entity);
    db.execute_unprepared(&stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder))
        .await
        .expect("create table from entity");
}

/// 重建本套件用到的三张表（`sys_user` / `sys_user_device` / `sys_action_log`）。
async fn recreate_all(db: &sea_orm::DatabaseConnection) {
    recreate_table(db, sys_user::Entity, "sys_user").await;
    recreate_table(db, sys_user_device::Entity, "sys_user_device").await;
    recreate_table(db, sys_action_log::Entity, "sys_action_log").await;
}

fn auth(id: i64, role: SystemUserRole) -> AuthInfo {
    let now = chrono::Utc::now();
    AuthInfo {
        info: SysUserVO {
            id,
            username: format!("login-policy-user-{id}"),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: role,
            access_policy: AccessPolicyList(vec![]),
            remark: None,
        },
        created_at: now,
        expires_at: now + chrono::Duration::days(1),
    }
}

/// 种子一个用户（口令 = [`SEED_PASSWORD`]），`access_policy` 原样落库。
async fn seed_user(
    db: &sea_orm::DatabaseConnection,
    username: &str,
    policy: Option<Vec<AccessPolicyItemEnum>>,
) -> anyhow::Result<i64> {
    let am = sys_user::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(chrono::Utc::now().naive_utc()),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(username.to_string()),
        password: Set(_utils::bcrypt::generate_storage_password(SEED_PASSWORD)?),
        nickname: Set(None),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::MapUser),
        access_policy: Set(policy.map(AccessPolicyList)),
        remark: Set(None),
    };
    let res = sys_user::Entity::insert(am).exec(db).await?;
    Ok(res.last_insert_id)
}

/// 直接插入一行设备（绕过登录路径，用于预置封禁 / 白名单行）。
#[allow(clippy::too_many_arguments)]
async fn seed_device(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
    ipv4: &str,
    device_id: &str,
    status: i32,
    last_login_time: Option<chrono::NaiveDateTime>,
) -> anyhow::Result<i64> {
    let am = sys_user_device::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(chrono::Utc::now().naive_utc()),
        update_time: Set(None),
        creator_id: Set(Some(user_id)),
        updater_id: Set(Some(user_id)),
        del_flag: Set(false),
        user_id: Set(Some(user_id)),
        device_id: Set(device_id.to_string()),
        ipv4: Set(Some(ipv4.to_string())),
        status: Set(status),
        last_login_time: Set(last_login_time),
    };
    let res = sys_user_device::Entity::insert(am).exec(db).await?;
    Ok(res.last_insert_id)
}

fn sockaddr(ip: &str) -> std::net::SocketAddr {
    std::net::SocketAddr::new(ip.parse().expect("test IP literal"), 38000)
}

/// 该用户的全部设备行（按 id 升序，便于断言行序）。
async fn devices_of(db: &sea_orm::DatabaseConnection, user_id: i64) -> Vec<sys_user_device::Model> {
    sys_user_device::Entity::find_safety()
        .filter(sys_user_device::Column::UserId.eq(Some(user_id)))
        .order_by_asc(sys_user_device::Column::Id)
        .all(db)
        .await
        .expect("fetch device rows")
}

/// 该用户最近一条 LOGIN 审计日志（本套件每步登录只写一条成功行；失败尝试另有行）。
async fn last_login_log(db: &sea_orm::DatabaseConnection, user_id: i64) -> sys_action_log::Model {
    sys_action_log::Entity::find_safety()
        .filter(sys_action_log::Column::UserId.eq(Some(user_id)))
        .filter(sys_action_log::Column::Action.eq("LOGIN"))
        .order_by_desc(sys_action_log::Column::Id)
        .one(db)
        .await
        .expect("query action log")
        .expect("login audit row exists")
}

/// 登录结果里我们关心的部分：`message` 为空 = 策略通过（无障碍），非空 = 警告文案。
fn is_warned(resp: &_utils::types::auth::OauthLoginResponse) -> bool {
    resp.message.as_deref().is_some_and(|m| !m.is_empty())
}

/// 从登录日志的 `extra_data` 取 `[{"policy","passed"}, …]`。
fn access_paths(log: &sys_action_log::Model) -> Vec<(String, bool)> {
    let value = log.extra_data.as_ref().expect("extraData present");
    let list = value
        .get("accessPaths")
        .and_then(|v| v.as_array())
        .expect("accessPaths array");
    list.iter()
        .map(|item| {
            (
                item.get("policy")
                    .and_then(|v| v.as_str())
                    .expect("policy")
                    .to_string(),
                item.get("passed")
                    .and_then(|v| v.as_bool())
                    .expect("passed"),
            )
        })
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. A1：block_disallow_* 只拦 BLOCKED(2)
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：`Status.ne(0i32)` 让 VALID(1) 的行也被当成封禁 → 管理员把设备标
// 「允许」后登录反而弹警告；这里 status=1 的那次登录断言「无警告」会失败。
#[tokio::test]
async fn block_disallow_only_hits_blocked_rows() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    // 两次独立登录：一次面对 VALID 行，一次面对 BLOCKED 行。
    for (status, expect_warn) in [(1i32, false), (2i32, true)] {
        recreate_all(db).await;
        let uid = seed_user(
            db,
            "block-matrix-user",
            Some(vec![
                AccessPolicyItemEnum::IpBlockDisallowIp,
                AccessPolicyItemEnum::DevBlockDisallowDevice,
            ]),
        )
        .await
        .expect("seed user");
        seed_device(db, uid, "203.0.113.10", "ua-blocked", status, None)
            .await
            .expect("seed device");

        let resp = oauth_fns::oauth_password_login(
            &map,
            "block-matrix-user".into(),
            SEED_PASSWORD.into(),
            sockaddr("203.0.113.10"),
            "ua-blocked".into(),
        )
        .await
        .expect("login succeeds (policies only warn)");
        assert_eq!(
            is_warned(&resp),
            expect_warn,
            "status={status} must {} the block set",
            if expect_warn { "hit" } else { "not hit" }
        );

        let log = last_login_log(db, uid).await;
        assert_eq!(log.is_error, expect_warn, "is_error = !accessible");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. A2：same_last_* 之间的 OR
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：任一策略失败即整体失败（全 AND），换 IP 但同一设备也弹警告；
// 「两者都换才失败」那个断言能通过，但前两个「单边变化应通过」会失败。
#[tokio::test]
async fn same_last_policies_fold_with_or() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let uid = seed_user(
        db,
        "or-group-user",
        Some(vec![
            AccessPolicyItemEnum::IpSameLastIp,
            AccessPolicyItemEnum::DevSameLastDevice,
        ]),
    )
    .await
    .expect("seed user");
    // 预置一条「上次登录」(IP=A, UA=x) 的历史行
    let last = chrono::Utc::now().naive_utc() - chrono::Duration::hours(1);
    seed_device(db, uid, "203.0.113.10", "ua-x", 0, Some(last))
        .await
        .expect("seed last device");

    // (a) 换 IP、同设备 → OR 通过
    let resp = oauth_fns::oauth_password_login(
        &map,
        "or-group-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.20"),
        "ua-x".into(),
    )
    .await
    .expect("login");
    assert!(
        !is_warned(&resp),
        "changed IP with the same device must pass"
    );

    // 回到原 IP 再走一次（让「上次登录」重新落回 (A, x)）
    let resp = oauth_fns::oauth_password_login(
        &map,
        "or-group-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("login");
    assert!(!is_warned(&resp), "same IP with the same device passes");

    // (b) 同 IP、换设备 → OR 通过
    let resp = oauth_fns::oauth_password_login(
        &map,
        "or-group-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-y".into(),
    )
    .await
    .expect("login");
    assert!(
        !is_warned(&resp),
        "changed device with the same IP must pass"
    );

    // (c) IP 与设备都换 → 两条都 false → 不通过（警告）
    let resp = oauth_fns::oauth_password_login(
        &map,
        "or-group-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.30"),
        "ua-z".into(),
    )
    .await
    .expect("login");
    assert!(is_warned(&resp), "both changed must warn");

    // 日志里的 accessPaths 是两条 false
    let log = last_login_log(db, uid).await;
    assert_eq!(
        access_paths(&log),
        vec![
            ("ip:same_last_ip".to_string(), false),
            ("dev:same_last_device".to_string(), false),
        ]
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. A3：pass_allow_* 的 VALID 白名单
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：这两条策略落在 `_ => {}` 直接放行，白名单不生效 → 「不在白名单应警告」
// 的两次断言失败。
#[tokio::test]
async fn pass_allow_uses_the_valid_whitelist() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let uid = seed_user(
        db,
        "pass-allow-user",
        Some(vec![
            AccessPolicyItemEnum::IpPassAllowIp,
            AccessPolicyItemEnum::DevPassAllowDevice,
        ]),
    )
    .await
    .expect("seed user");
    seed_device(db, uid, "203.0.113.10", "ua-allowed", 1, None)
        .await
        .expect("seed VALID allow row");

    // 白名单内（IP + UA 都在 VALID 行）→ 通过
    let resp = oauth_fns::oauth_password_login(
        &map,
        "pass-allow-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-allowed".into(),
    )
    .await
    .expect("login");
    assert!(!is_warned(&resp), "whitelisted IP and UA pass");

    // UA 不在白名单（IP 在）→ dev 策略失败；OR 组只剩 ip 一条 true → 仍通过
    let resp = oauth_fns::oauth_password_login(
        &map,
        "pass-allow-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-other".into(),
    )
    .await
    .expect("login");
    assert!(!is_warned(&resp), "OR: IP whitelisted keeps it passing");

    // IP 与 UA 都不在白名单 → 两条 false → 警告
    let resp = oauth_fns::oauth_password_login(
        &map,
        "pass-allow-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.99"),
        "ua-other".into(),
    )
    .await
    .expect("login");
    assert!(is_warned(&resp), "outside the whitelist must warn");

    let log = last_login_log(db, uid).await;
    assert_eq!(
        access_paths(&log),
        vec![
            ("ip:pass_allow_ip".to_string(), false),
            ("dev:pass_allow_device".to_string(), false),
        ]
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. A2：AND 失败截断 accessPaths
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：策略链是全 AND 且不写 accessPaths（恒 `[]`），既不会产生截断后的
// 单条记录，也不会在命中时把 `dev:pass_allow_device` 排除；断言「只有一条」
// 会失败。
#[tokio::test]
async fn block_policy_truncates_access_paths() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let uid = seed_user(
        db,
        "truncate-user",
        Some(vec![
            AccessPolicyItemEnum::IpBlockDisallowIp,
            AccessPolicyItemEnum::DevPassAllowDevice,
        ]),
    )
    .await
    .expect("seed user");
    seed_device(db, uid, "203.0.113.10", "ua-x", 2, None)
        .await
        .expect("seed BLOCKED row for the IP");

    let resp = oauth_fns::oauth_password_login(
        &map,
        "truncate-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("login");
    assert!(is_warned(&resp), "blocked IP warns");

    let log = last_login_log(db, uid).await;
    assert!(log.is_error);
    assert_eq!(
        access_paths(&log),
        vec![("ip:block_disallow_ip".to_string(), false)],
        "AND 失败即截断，后续策略不产生条目（Java :123-125）"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. A4：设备按 (IP, UA) 建行、新行 last_login_time 为 NULL、已有行 IP 不覆写
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：按 (user, UA) upsert 并覆写 IP —— 换 IP 后仍是 1 行、IP 被改写、
// `last_login_time` 一定非空。三条断言（2 行 / 新行 NULL / 旧行 IP 不变）都会失败。
#[tokio::test]
async fn device_rows_are_keyed_by_ip_and_ua() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    // 无策略用户：登录不应被策略左右，只验证登记行为
    let uid = seed_user(db, "device-key-user", None)
        .await
        .expect("seed user");

    // 第一次登录 (A, x)：新行，status=0，last_login_time 由「策略通过」刷新
    oauth_fns::oauth_password_login(
        &map,
        "device-key-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("first login");
    let rows = devices_of(db, uid).await;
    assert_eq!(rows.len(), 1, "first (IP, UA) pair creates one row");
    assert_eq!(rows[0].ipv4.as_deref(), Some("203.0.113.10"));
    assert_eq!(rows[0].status, 0, "new rows start UNKNOWN");
    assert!(
        rows[0].last_login_time.is_some(),
        "empty policy list passes, so the time is refreshed"
    );

    // 第二次登录 (B, x)：同 UA 换 IP → 第二行；第一行 IP 不被覆写
    oauth_fns::oauth_password_login(
        &map,
        "device-key-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.20"),
        "ua-x".into(),
    )
    .await
    .expect("second login");
    let rows = devices_of(db, uid).await;
    assert_eq!(rows.len(), 2, "a new (IP, UA) pair creates another row");
    assert_eq!(
        rows[0].ipv4.as_deref(),
        Some("203.0.113.10"),
        "the earlier row keeps its IP"
    );
    assert_eq!(rows[1].ipv4.as_deref(), Some("203.0.113.20"));

    // 策略不通过时新行不刷新 last_login_time：换一个用户走
    // `[ip:same_last_ip]`，从全新 IP 登录 → 建行但不通过 → 新行 NULL。
    let uid2 = seed_user(
        db,
        "device-null-time-user",
        Some(vec![AccessPolicyItemEnum::IpSameLastIp]),
    )
    .await
    .expect("seed user 2");
    oauth_fns::oauth_password_login(
        &map,
        "device-null-time-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("first login (no history, same_last passes)");
    // 第二次从新 IP 登录：same_last_ip 失败 → 行照建、时间不刷
    oauth_fns::oauth_password_login(
        &map,
        "device-null-time-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.40"),
        "ua-x".into(),
    )
    .await
    .expect("second login from a new IP");
    let rows2 = devices_of(db, uid2).await;
    assert_eq!(rows2.len(), 2);
    assert!(
        rows2[1].last_login_time.is_none(),
        "a policy-failing login creates the row but leaves last_login_time NULL"
    );
    assert!(
        rows2[0].last_login_time.is_some(),
        "the first (passing) login kept its timestamp"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// 6. A4：管理员封禁 (IP=A, UA=x) 后从 A 登录仍然被判定
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：登录会覆写该 UA 行的 IP，管理员按 (IP, UA) 封禁的行漂移成别的 IP，
// 从 A 登录时查不到封禁 → 不告警。修复后 (A, x) 行保持原 IP（并保持 BLOCKED），
// 登录确实命中封禁。
#[tokio::test]
async fn block_on_ip_pair_survives_later_logins() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    // 实体 DDL 会为 sys_user_device.creator_id / updater_id 建外键，管理端写行记的
    // 是操作者 id——必须有一个真实的管理员行。
    let admin_id = seed_user(db, "block-pair-admin", None)
        .await
        .expect("seed admin row");
    let uid = seed_user(
        db,
        "block-pair-user",
        Some(vec![AccessPolicyItemEnum::IpBlockDisallowIp]),
    )
    .await
    .expect("seed user");

    // 先正常登录一次，登记 (A, x)
    oauth_fns::oauth_password_login(
        &map,
        "block-pair-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("first login");
    let row = devices_of(db, uid)
        .await
        .into_iter()
        .find(|d| d.ipv4.as_deref() == Some("203.0.113.10") && d.device_id == "ua-x")
        .expect("(A, x) row registered");

    // 管理员经 /system/device/update 把该行标禁用
    let updated = _functions::functions::system::device::do_update(
        &map,
        auth(admin_id, SystemUserRole::Admin),
        Some(row.id),
        Some(2),
    )
    .await
    .expect("admin blocks the device")
    .data
    .expect("bool payload");
    assert!(updated);

    // 关键序列：封禁后先换到 IP B 登录一次（修复前会把那一行的 IP 覆写成 B），
    // 再回到 A 登录。
    oauth_fns::oauth_password_login(
        &map,
        "block-pair-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.20"),
        "ua-x".into(),
    )
    .await
    .expect("login from a different IP");

    // 回到 A：修复后 (A, x) 行仍是 BLOCKED → 警告；修复前那一行已被漂移到 B，
    // 按 IP 查封禁查不到 → 不警告（这正是本用例要区分的点）。
    let resp = oauth_fns::oauth_password_login(
        &map,
        "block-pair-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("login");
    assert!(
        is_warned(&resp),
        "the admin block on (A, x) must still hit after a detour through another IP"
    );

    // 该行仍是 (A, x) 且仍是 BLOCKED（登录不覆写 IP、不改 status）
    let after = devices_of(db, uid)
        .await
        .into_iter()
        .find(|d| d.id == row.id)
        .expect("row still present");
    assert_eq!(after.ipv4.as_deref(), Some("203.0.113.10"));
    assert_eq!(after.status, 2);
}

// ─────────────────────────────────────────────────────────────────────────────
// 7. A5：登录日志 is_error / accessPaths
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：is_error 传的是「密码是否错误」（策略不通过也记 false），accessPaths
// 恒 `[]`。这里断言策略未通过 → is_error=true + 逐策略 false，全通过 → false，
// 两个方向都能区分。
#[tokio::test]
async fn login_log_records_policy_outcome() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let uid = seed_user(
        db,
        "login-log-user",
        Some(vec![
            AccessPolicyItemEnum::IpSameLastIp,
            AccessPolicyItemEnum::DevSameLastDevice,
        ]),
    )
    .await
    .expect("seed user");

    // 首次登录（无历史）：两条 same_last 都通过 → is_error=false，两条 passed=true
    oauth_fns::oauth_password_login(
        &map,
        "login-log-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("first login");
    let log = last_login_log(db, uid).await;
    assert!(!log.is_error);
    assert_eq!(
        access_paths(&log),
        vec![
            ("ip:same_last_ip".to_string(), true),
            ("dev:same_last_device".to_string(), true),
        ]
    );

    // 两者都换：两条 false → is_error=true（Java 语义：不是密码错）
    oauth_fns::oauth_password_login(
        &map,
        "login-log-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.30"),
        "ua-z".into(),
    )
    .await
    .expect("second login");
    let log = last_login_log(db, uid).await;
    assert!(log.is_error, "policy miss is logged as is_error = true");
    assert_eq!(
        access_paths(&log),
        vec![
            ("ip:same_last_ip".to_string(), false),
            ("dev:same_last_device".to_string(), false),
        ]
    );

    // 密码错误：单独一行 is_error=true、accessPaths=[]（Rust 审计加固，Java 无此
    // 行——这里锁定「加固行不冒充策略结果」）。
    let err = oauth_fns::oauth_password_login(
        &map,
        "login-log-user".into(),
        "wrong-password".into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect_err("wrong password fails");
    assert!(err.to_string().contains("Invalid username or password"));
    let log = last_login_log(db, uid).await;
    assert!(log.is_error);
    assert!(
        access_paths(&log).is_empty(),
        "failed attempts carry no accessPaths"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// 8. SKIP_ACCESS_POLICY：通过 + accessPaths=[]，设备照常登记并刷时间
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：SKIP 分支存在且设备登记照跑，但新行 last_login_time=now（旧实现插行即
// 写时间）——这条断言原本也能过；真正区分点在「accessPaths 恒 []」与「策略本应
// 失败却放行」。这里用一条必然失败的封禁策略，断言 SKIP 下不告警且仍登记。
#[tokio::test]
async fn skip_access_policy_passes_but_still_registers_devices() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let uid = seed_user(
        db,
        "skip-policy-user",
        Some(vec![AccessPolicyItemEnum::IpBlockDisallowIp]),
    )
    .await
    .expect("seed user");
    seed_device(db, uid, "203.0.113.10", "ua-x", 2, None)
        .await
        .expect("seed BLOCKED row");

    // 先证明这套数据在 SKIP=false 下确实会告警（否则下面的「不告警」不能说明
    // 是 SKIP 生效了）。
    let warned = oauth_fns::oauth_password_login(
        &map,
        "skip-policy-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("login without the skip switch");
    assert!(
        is_warned(&warned),
        "without SKIP the blocked row must warn (control case)"
    );

    // SAFETY: 本用例独占（DB_LOCK），结束后恢复。
    unsafe { std::env::set_var("SKIP_ACCESS_POLICY", "true") };
    let resp = oauth_fns::oauth_password_login(
        &map,
        "skip-policy-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("login");
    assert!(
        !is_warned(&resp),
        "SKIP_ACCESS_POLICY=true bypasses the block policy"
    );
    unsafe { std::env::set_var("SKIP_ACCESS_POLICY", "false") };

    // 设备行照常登记；SKIP 下判为通过 → 该行 last_login_time 被刷新
    let row = devices_of(db, uid)
        .await
        .into_iter()
        .find(|d| d.ipv4.as_deref() == Some("203.0.113.10") && d.device_id == "ua-x")
        .expect("device row");
    assert!(
        row.last_login_time.is_some(),
        "SKIP still refreshes last_login_time on the passing row"
    );

    let log = last_login_log(db, uid).await;
    assert!(!log.is_error);
    assert!(
        access_paths(&log).is_empty(),
        "SKIP short-circuits judging, so accessPaths is empty"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// 9. C2：改密的空密码文案与顺序
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：`oldPassword=""` 得到「密码错误」、`password=""` 得到真实 400
// "password must be at least 8 characters"、缺字段被反序列化层拒（这不是本测试的
// 覆盖面——本测试直调业务层）；三条都会失败。
#[tokio::test]
async fn update_password_rejects_empty_passwords_with_java_message() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let uid = seed_user(db, "password-empty-user", None)
        .await
        .expect("seed user");
    let as_self = auth(uid, SystemUserRole::MapUser);

    // (a) 两个都空
    let err = user_fns::do_update_password(
        &map,
        as_self.clone(),
        uid,
        Some(String::new()),
        Some(String::new()),
    )
    .await
    .expect_err("empty passwords are rejected");
    assert_eq!(err.to_string(), "密码不允许为空");

    // (b) 只有旧密码空
    let err = user_fns::do_update_password(
        &map,
        as_self.clone(),
        uid,
        Some(String::new()),
        Some(NEW_PASSWORD.into()),
    )
    .await
    .expect_err("an empty old password is rejected");
    assert_eq!(err.to_string(), "密码不允许为空");

    // (c) 只有新密码空
    let err = user_fns::do_update_password(
        &map,
        as_self.clone(),
        uid,
        Some(SEED_PASSWORD.into()),
        Some(String::new()),
    )
    .await
    .expect_err("an empty new password is rejected");
    assert_eq!(err.to_string(), "密码不允许为空");

    // (d) 缺字段（Jackson → null）
    let err = user_fns::do_update_password(&map, as_self.clone(), uid, None, None)
        .await
        .expect_err("missing password fields are rejected");
    assert_eq!(err.to_string(), "密码不允许为空");

    // (e) 空白串不算空（Java StrUtil.isEmpty），落到旧密码比对 → 「密码错误」
    let err = user_fns::do_update_password(
        &map,
        as_self.clone(),
        uid,
        Some("   ".into()),
        Some(NEW_PASSWORD.into()),
    )
    .await
    .expect_err("a blank old password reaches the comparison");
    assert_eq!(err.to_string(), "密码错误");

    // (f) 顺序：权限 → 空校验 → 用户不存在 → 旧密码 → 弱密码（400）
    //     - 权限先于空校验（他人 id + 空密码 → 权限文案）
    let err = user_fns::do_update_password(
        &map,
        as_self.clone(),
        uid + 1,
        Some(String::new()),
        Some(String::new()),
    )
    .await
    .expect_err("the permission check runs first");
    assert_eq!(err.to_string(), "无法更改其他用户的密码！");
    //     - 空校验先于「用户不存在」（缺密码 + 不存在的本人 → 空密码文案）
    let err = user_fns::do_update_password(
        &map,
        auth(uid + 100, SystemUserRole::MapUser),
        uid + 100,
        None,
        Some(NEW_PASSWORD.into()),
    )
    .await
    .expect_err("the empty check runs before the user lookup");
    assert_eq!(err.to_string(), "密码不允许为空");
    //     - 弱密码改走业务错误（HTTP 200 + errorStatus 500），不再回真实 400：
    //       真实 4xx 会让前端 alova 在解析响应体前按 statusText 抛出，把
    //       「密码至少 N 位」的具体原因吞成 "Bad Request"。
    let err = user_fns::do_update_password(
        &map,
        as_self.clone(),
        uid,
        Some(SEED_PASSWORD.into()),
        Some("short".into()),
    )
    .await
    .expect_err("a weak new password is rejected");
    let domain = err
        .chain()
        .find_map(|cause| cause.downcast_ref::<_utils::errors::DomainError>())
        .expect("weak password is a DomainError");
    assert!(
        matches!(domain, _utils::errors::DomainError::Business(_)),
        "weak password must surface as a business error so the reason reaches          the client: {domain:?}"
    );

    // (g) 正确的旧密码 + 合规新密码 → 成功；落库的新口令可验证
    user_fns::do_update_password(
        &map,
        as_self,
        uid,
        Some(SEED_PASSWORD.into()),
        Some(NEW_PASSWORD.into()),
    )
    .await
    .expect("a valid change succeeds");
    let updated = sys_user::Entity::find_safety_by_id(uid)
        .one(db)
        .await
        .expect("fetch user")
        .expect("user exists");
    assert!(
        _utils::bcrypt::verify_password(NEW_PASSWORD, updated.password).expect("verify"),
        "the new password verifies after the update"
    );
}

/// 管理员重置通道（Java `updateUserPasswordByAdmin`，checkOldPassword=false）：
/// 空串 / null 同样「密码不允许为空」，且先于用户查询；弱密码仍是业务错误
/// （该通道 ensure_password_policy 返回 Business，不是 400——与 Java 的差异见报告）。
#[tokio::test]
async fn admin_password_reset_rejects_empty_password_with_java_message() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let uid = seed_user(db, "admin-reset-user", None)
        .await
        .expect("seed user");
    let admin = auth(1, SystemUserRole::Admin);

    // 空串 →「密码不允许为空」
    let err = user_fns::do_update_password_by_admin(&map, admin.clone(), Some(String::new()), uid)
        .await
        .expect_err("an empty password is rejected");
    assert_eq!(err.to_string(), "密码不允许为空");

    // null（缺字段）→ 同文案
    let err = user_fns::do_update_password_by_admin(&map, admin.clone(), None, uid)
        .await
        .expect_err("a missing password is rejected");
    assert_eq!(err.to_string(), "密码不允许为空");

    // 空校验先于「用户不存在」
    let err = user_fns::do_update_password_by_admin(&map, admin.clone(), None, uid + 999)
        .await
        .expect_err("the empty check runs before the user lookup");
    assert_eq!(err.to_string(), "密码不允许为空");

    // 弱密码仍是业务错误（Rust 加固；该通道没有 400 契约）
    let err = user_fns::do_update_password_by_admin(&map, admin.clone(), Some("short".into()), uid)
        .await
        .expect_err("a weak password is rejected");
    assert_eq!(err.to_string(), "password must be at least 8 characters");

    // 合规口令 → 成功且可验证
    let ok = user_fns::do_update_password_by_admin(&map, admin, Some(NEW_PASSWORD.into()), uid)
        .await
        .expect("admin reset succeeds")
        .data
        .expect("bool payload");
    assert!(ok);
    let updated = sys_user::Entity::find_safety_by_id(uid)
        .one(db)
        .await
        .expect("fetch user")
        .expect("user exists");
    assert!(
        _utils::bcrypt::verify_password(NEW_PASSWORD, updated.password).expect("verify"),
        "the reset password verifies"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// 10. C3：注册的字段面与创建人
// ─────────────────────────────────────────────────────────────────────────────
//
// 修复前：accessPolicy / logo 落库、remark 落 ""、creatorId/updaterId 为 NULL。
// 四条断言全部失败。
#[tokio::test]
async fn register_ignores_policy_logo_remark_and_records_the_admin() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let admin_id = seed_user(db, "register-admin", None)
        .await
        .expect("seed admin row");

    let new_id = user_fns::do_register(
        &map,
        auth(admin_id, SystemUserRole::Admin),
        Some(vec![AccessPolicyItemEnum::IpBlockDisallowIp]),
        Some("https://cdn.example.test/logo.png".into()),
        Some("should be ignored".into()),
        Some("registered-user".into()),
        Some(NEW_PASSWORD.into()),
    )
    .await
    .expect("register succeeds")
    .data
    .expect("id payload");

    let user = sys_user::Entity::find_safety_by_id(new_id)
        .one(db)
        .await
        .expect("fetch registered user")
        .expect("user exists");
    assert_eq!(
        user.access_policy, None,
        "accessPolicy is ignored on the admin register channel (Java SysUserRegisterVo)"
    );
    assert_eq!(user.logo, None, "logo is ignored");
    assert_eq!(user.remark, None, "remark is ignored and stored as NULL");
    assert_eq!(
        user.role_id,
        SystemUserRole::MapUser,
        "roleId stays MAP_USER"
    );
    assert_eq!(
        user.creator_id,
        Some(admin_id),
        "creatorId records the calling admin (Java insertFill)"
    );
    assert_eq!(user.updater_id, Some(admin_id));
}

// ─────────────────────────────────────────────────────────────────────────────
// 附：refresh 路径维持只读判定（不发设备行、不写日志）
// ─────────────────────────────────────────────────────────────────────────────
//
// Java 的 refresh 是否也走 token enhancer 尚未在线确认（本波只登记）。这里锁定
// Rust 现状：refresh 只影响 message，不产生设备行 / 日志——将来若确认 Java 也写，
// 这条断言要随实现一起改。
#[tokio::test]
async fn refresh_only_judges_without_registering() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_all(db).await;

    let uid = seed_user(
        db,
        "refresh-judge-user",
        Some(vec![AccessPolicyItemEnum::IpSameLastIp]),
    )
    .await
    .expect("seed user");
    // 一条历史行把「上次登录」固定在 A
    let last = chrono::Utc::now().naive_utc() - chrono::Duration::hours(1);
    seed_device(db, uid, "203.0.113.10", "ua-x", 0, Some(last))
        .await
        .expect("seed device");
    let before_devices = devices_of(db, uid).await;
    let before_logs = sys_action_log::Entity::find_safety()
        .filter(sys_action_log::Column::UserId.eq(Some(uid)))
        .count(db)
        .await
        .expect("count logs");

    // 先登录拿一个 refresh token（从 A 登录：same_last 通过）
    let login = oauth_fns::oauth_password_login(
        &map,
        "refresh-judge-user".into(),
        SEED_PASSWORD.into(),
        sockaddr("203.0.113.10"),
        "ua-x".into(),
    )
    .await
    .expect("login");
    // 登录本身会登记/刷时间，所以以登录后的状态作为基线
    let baseline_devices = devices_of(db, uid).await;
    let baseline_logs = sys_action_log::Entity::find_safety()
        .filter(sys_action_log::Column::UserId.eq(Some(uid)))
        .count(db)
        .await
        .expect("count logs");

    // 从 B 刷新：策略不通过（message 非空），但不新增设备行 / 日志
    let refreshed = oauth_fns::oauth_refresh(
        &map,
        login.refresh_token.clone(),
        sockaddr("203.0.113.20"),
        "ua-y".into(),
    )
    .await
    .expect("refresh succeeds");
    assert!(
        is_warned(&refreshed),
        "refresh still surfaces the policy warning in message"
    );
    assert_eq!(
        devices_of(db, uid).await.len(),
        baseline_devices.len(),
        "refresh must not register device rows"
    );
    assert_eq!(
        sys_action_log::Entity::find_safety()
            .filter(sys_action_log::Column::UserId.eq(Some(uid)))
            .count(db)
            .await
            .expect("count logs"),
        baseline_logs,
        "refresh must not write login audit rows"
    );

    // 断言的另一半：登录前基线确实是更小的
    assert!(baseline_devices.len() >= before_devices.len());
    assert!(baseline_logs > before_logs);
}
