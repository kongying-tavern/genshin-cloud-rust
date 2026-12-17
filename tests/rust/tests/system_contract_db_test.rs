//! DB-backed system-domain contract tests — the wave-1 authz/system fixes (S2).
//!
//! Gated on `GCS_TEST_DB` (skips cleanly without a reachable Postgres, same as
//! `user_db` / `api_db`). Covers, against the real database:
//!
//! 1. **B4** `sys_action_log.extra_data` accepts ANY JSON object (Java
//!    `SysActionLog.extraData` is `Map<String, Object>`): a Java-gateway
//!    `DSP_ISSUE`-shaped row (`{"sign","exp","traceTag"}`) must list-decode and
//!    echo verbatim instead of failing the whole page.
//! 2. **B5** `do_get_info` authorization (Java `SysUserController.getUserInfo`):
//!    a MAP_USER reading another user gets the business error
//!    「权限不足，无法查看其他用户信息」；self / MAP_MANAGER get the full
//!    12-field `SysUserVo` shape; a missing user is 「用户不存在」.
//! 3. History list `createTimeStart/End` parse as **milliseconds** (Java
//!    `Timestamp`), including ISO-8601 strings and fractional milliseconds.
//! 4. Notice contract: channel-empty rejection on add/update, partial-update
//!    semantics (unspecified fields keep their stored values), `updater_id`
//!    stamped with the caller, `delete` of a missing notice → `data:false`,
//!    `createTime` always null and unknown `transformer` ignored in the list.
//! 5. Archive slot messages (Java `SysUserArchiveService`): last/history of a
//!    missing slot → 「存档不存在」；PUT onto an occupied slot →
//!    「槽位下标冲突，请重新选择下标」.
//!
//! The domain tests share one process-wide Postgres and recreate their tables,
//! so they serialize on a mutex; each recreates only the tables it owns.

use std::sync::Arc;

use sea_orm::{
    ActiveValue::Set, ConnectionTrait, EntityTrait, Schema, sea_query::TableCreateStatement,
};
use tokio::sync::Mutex;

use _database::DatabaseConnectionMap;
use _database::models::system::{sys_action_log, sys_user, sys_user_archive};
use _database::models::{
    area::area as area_model,
    common::{history as history_model, notice as notice_model},
    item::item as item_model,
};
use _functions::functions::api::{history as history_fns, item as item_fns, notice as notice_fns};
use _functions::functions::system::{
    action_log as action_log_fns, archive as archive_fns, user as user_fns,
};
use _utils::{
    db_operations::SafeEntityTrait,
    jwt::AuthInfo,
    models::{
        Pagination,
        history::{HistoryListRequest, HistoryTimestampMs},
        notice::{NoticeAddRequest, NoticeChannel, NoticeListRequest, NoticeUpdateRequest},
    },
    types::{AccessPolicyList, SystemUserRole},
};

/// The domain tests recreate their tables, so they must not interleave.
static DB_LOCK: Mutex<()> = Mutex::const_new(());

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

/// JWT_SECRET is required by the workspace before any bcrypt/JWT touch; the
/// business functions under test do not verify tokens, but the lazy key
/// material must still be constructible. Single process, set once.
fn setup_env() {
    // SAFETY: single process-wide value, no concurrent writers (mutex below).
    unsafe {
        std::env::set_var("JWT_SECRET", "system-contract-db-test-secret-0123456789");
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

/// `recreate_table` 的无外键变体（api_db 的 `ddl_without_foreign_keys` 同款）：
/// sea-orm 会按 Relation 生成 FK 约束，而生产 schema（Java 侧）根本不声明
/// 这些约束 —— `area.parent_id → area.id` 的自引用更是无法按任意顺序建表 /
/// 灌数据。`item`（creator/updater/area 三个 FK）必须走本变体。
async fn recreate_table_without_fks<E>(db: &sea_orm::DatabaseConnection, entity: E, table: &str)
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
    let sql = stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder);
    let stripped = regex_lite::Regex::new(
        r#",(?:\s)*CONSTRAINT "fk-[^"]+" FOREIGN KEY \([^)]+\) REFERENCES (?:"[^"]+"\.)?"[^"]+" \([^)]+\)"#,
    )
    .expect("static regex")
    .replace_all(&sql, "")
    .into_owned();
    db.execute_unprepared(&stripped)
        .await
        .expect("create table without foreign keys");
}

fn auth(id: i64, role: SystemUserRole) -> AuthInfo {
    let now = chrono::Utc::now();
    AuthInfo {
        info: _utils::models::SysUserVO {
            id,
            username: format!("contract-user-{id}"),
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

/// Seed a `sys_user` row directly and return the assigned id.
async fn seed_user(db: &sea_orm::DatabaseConnection, role: SystemUserRole) -> anyhow::Result<i64> {
    let am = sys_user::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        version: Set(1),
        create_time: Set(chrono::Utc::now().naive_utc()),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(format!("contract-{}", role_name(role))),
        password: Set(_utils::bcrypt::generate_storage_password("init_pw_123")?),
        nickname: Set(Some("契约测试".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(role),
        access_policy: Set(None),
        remark: Set(Some("seeded".into())),
    };
    let res = sys_user::Entity::insert(am).exec(db).await?;
    Ok(res.last_insert_id)
}

/// 种子用户名用的角色代号（自由函数：外部 crate 类型不能加固有 impl）。
fn role_name(role: SystemUserRole) -> &'static str {
    match role {
        SystemUserRole::Admin => "admin",
        SystemUserRole::MapManager => "manager",
        SystemUserRole::MapBeta => "beta",
        SystemUserRole::MapPunctuate => "punctuate",
        SystemUserRole::MapUser => "mapuser",
        SystemUserRole::Visitor => "visitor",
    }
}

/// ── B4：`extra_data` 任意 JSON 对象解码 + 原样回显 ──────────────────────────
#[tokio::test]
async fn action_log_lists_arbitrary_extra_data() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_table(db, sys_user::Entity, "sys_user").await;
    recreate_table(db, sys_action_log::Entity, "sys_action_log").await;

    let uid = seed_user(db, SystemUserRole::MapUser)
        .await
        .expect("seed user");
    let now = chrono::Utc::now().naive_utc();
    let cases = [
        // Java 网关 DSP_ISSUE 记录的实测键集（修复前强类型解码整页失败）
        serde_json::json!({"sign": "abc123", "exp": 1893456000000i64, "traceTag": "trace-1"}),
        serde_json::json!({}),
        serde_json::json!({"accessPaths": [{"policy": "ip:same_last_ip", "passed": true}]}),
    ];
    // 行由「外部系统」（Java 网关）写入：用裸 SQL 落库，extra_data 以原文 JSON
    // 进入列，不经 Rust 侧的模型编码 —— 与生产共享库的实际形态一致。
    let schema = _database::default_schema();
    for (i, extra) in cases.iter().enumerate() {
        let action = if i == 0 { "DSP_ISSUE" } else { "LOGIN" };
        let extra_text = extra.to_string().replace('\'', "''");
        db.execute_unprepared(&format!(
            r#"INSERT INTO "{schema}"."sys_action_log"
               ("version", "create_time", "update_time", "creator_id", "updater_id",
                "del_flag", "user_id", "ipv4", "device_id", "action", "is_error", "extra_data")
               VALUES (1, '{now}', '{now}', {uid}, {uid}, false, {uid},
                       '203.0.113.10', 'device-{i}', '{action}', false, '{extra_text}')"#,
            now = now.format("%Y-%m-%d %H:%M:%S"),
        ))
        .await
        .expect("seed action log row via raw SQL");
    }
    // NULL extra_data 的行同样可读（Java 实体缺省写 {}，历史行可能为 NULL）
    db.execute_unprepared(&format!(
        r#"INSERT INTO "{schema}"."sys_action_log"
           ("version", "create_time", "update_time", "creator_id", "updater_id",
            "del_flag", "user_id", "ipv4", "device_id", "action", "is_error", "extra_data")
           VALUES (1, '{now}', '{now}', {uid}, {uid}, false, {uid},
                   '203.0.113.10', 'device-null', 'LOGIN', false, NULL)"#,
        now = now.format("%Y-%m-%d %H:%M:%S"),
    ))
    .await
    .expect("seed action log with null extra_data");

    let resp = action_log_fns::do_list(
        &map,
        auth(uid, SystemUserRole::Admin),
        None,
        None,
        None,
        None,
        None,
        None,
        _utils::models::Pagination::default().resolve(),
    )
    .await
    .expect("extra_data of any shape must decode; the whole page must not fail");
    let wire = serde_json::to_value(&resp).expect("serialize");
    assert_eq!(wire["data"]["total"], 4);
    let record = wire["data"]["record"].as_array().expect("record array");
    let echoed: Vec<&serde_json::Value> = record.iter().map(|r| &r["extraData"]).collect();
    for case in &cases {
        assert!(
            echoed.contains(&&serde_json::Value::Object(
                case.as_object().expect("object").clone()
            )),
            "extra_data must echo verbatim: {case} not in {echoed:?}"
        );
    }
    // 无 extraData 的行回 null（Java `SysActionLogVo.extraData` 同为 null 键）
    assert!(
        echoed.iter().any(|v| v.is_null()),
        "null extra_data echoes null: {echoed:?}"
    );
}

/// ── B5：`GET /system/user/info/{id}` 的越权拒绝与完整 VO ───────────────────
#[tokio::test]
async fn user_info_enforces_java_authorization() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_table(db, sys_user::Entity, "sys_user").await;

    let plain = seed_user(db, SystemUserRole::MapUser)
        .await
        .expect("seed plain");
    let manager = seed_user(db, SystemUserRole::MapManager)
        .await
        .expect("seed manager");
    let punctuate = seed_user(db, SystemUserRole::MapPunctuate)
        .await
        .expect("seed punctuate");

    // 1. 非本人且角色低于 MAP_MANAGER → 业务错误「权限不足，无法查看其他用户信息」
    //（修复前：200 + 脱敏资料照常下发）
    let err = user_fns::do_get_info(&map, auth(plain, SystemUserRole::MapUser), manager)
        .await
        .expect_err("reading another user must be rejected below MAP_MANAGER");
    assert_eq!(err.to_string(), "权限不足，无法查看其他用户信息");
    // 打点员（角色 3）同样被拒
    let err = user_fns::do_get_info(&map, auth(punctuate, SystemUserRole::MapPunctuate), plain)
        .await
        .expect_err("punctuate reading another user must be rejected");
    assert_eq!(err.to_string(), "权限不足，无法查看其他用户信息");

    // 2. 本人 → 完整 12 字段 VO（Java `SysUserVo` 字段集）
    let own = user_fns::do_get_info(&map, auth(plain, SystemUserRole::MapUser), plain)
        .await
        .expect("self read passes");
    let wire = serde_json::to_value(&own).expect("serialize");
    let mut keys: Vec<&str> = wire
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "accessPolicy",
            "id",
            "logo",
            "nickname",
            "phone",
            "qq",
            "remark",
            "roleId",
            "updateTime",
            "updaterId",
            "username",
            "version",
        ],
        "self-info returns the full Java SysUserVo field set: {wire}"
    );
    assert_eq!(
        wire["remark"], "seeded",
        "no field masking on the authorized path"
    );

    // 3. MAP_MANAGER 读他人 → 同样是完整 VO
    let viewed = user_fns::do_get_info(&map, auth(manager, SystemUserRole::MapManager), plain)
        .await
        .expect("manager reads another user");
    assert_eq!(viewed.user.id, plain);
    assert_eq!(viewed.user.username, "contract-mapuser");

    // 4. 用户不存在 → 「用户不存在」（Java SysUserDao.getUserNotNull 文案）
    let err = user_fns::do_get_info(&map, auth(manager, SystemUserRole::MapManager), 987654321)
        .await
        .expect_err("missing user must be reported");
    assert_eq!(err.to_string(), "用户不存在");

    // 4b. 同一句文案也覆盖写路径：Java updateUser / updatePassword /
    //     updatePasswordByAdmin 都经 getUserNotNull。
    let missing = 987654321;
    // 判定顺序与 Java 一致：控制器先判权限（SysUserController.java:82-83），
    // 服务层才 getUserNotNull——越权请求看不到「用户不存在」。
    let err = user_fns::do_update(
        &map,
        auth(manager, SystemUserRole::MapManager),
        missing,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect_err("a manager must not update another user");
    assert_eq!(err.to_string(), "权限不足，无法更新其他用户信息");
    let err = user_fns::do_update(
        &map,
        auth(1, SystemUserRole::Admin),
        missing,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect_err("updating a missing user must be reported");
    assert_eq!(err.to_string(), "用户不存在");
    let err = user_fns::do_update_password(
        &map,
        // 本人改密（越过权限判定）才会走到 getUserNotNull
        auth(missing, SystemUserRole::MapUser),
        missing,
        Some("old_password_1".into()),
        Some("new_password_1".into()),
    )
    .await
    .expect_err("changing the password of a missing user must be reported");
    assert_eq!(err.to_string(), "用户不存在");
    let err = user_fns::do_update_password_by_admin(
        &map,
        auth(manager, SystemUserRole::MapManager),
        Some("new_password_1".into()),
        missing,
    )
    .await
    .expect_err("resetting the password of a missing user must be reported");
    assert_eq!(err.to_string(), "用户不存在");

    // 5. 同文件的越权写也按 Java 业务异常文案返回（不再是真实 403）：
    //    updateUser（SysUserController.java:82-83）与 updateUserPassword
    //   （SysUserController.java:93-94，无 Admin 例外）。
    let err = user_fns::do_update(
        &map,
        auth(punctuate, SystemUserRole::MapPunctuate),
        manager,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
    )
    .await
    .expect_err("punctuate must not update another user");
    assert_eq!(err.to_string(), "权限不足，无法更新其他用户信息");
    let err = user_fns::do_update_password(
        &map,
        auth(manager, SystemUserRole::MapManager),
        plain,
        Some("old_password_1".into()),
        Some("new_password_1".into()),
    )
    .await
    .expect_err("even an admin cannot change another user's password here");
    assert_eq!(err.to_string(), "无法更改其他用户的密码！");
}

/// ── 用户列表的 updateTime 排序键（Java SysUserDao.searchPage 注册了它）──────
/// `UserSort::UpdateTime` 的 wire 形态是 `"updateTime+" / "updateTime-"`：
/// 修复前反序列化直接失败（Jackson 400 形态），修复后按列排序。
#[tokio::test]
async fn user_list_supports_the_update_time_sort_key() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_table(db, sys_user::Entity, "sys_user").await;

    let older = seed_user(db, SystemUserRole::MapUser)
        .await
        .expect("seed older");
    let newer = seed_user(db, SystemUserRole::MapUser)
        .await
        .expect("seed newer");
    // 人为拉开 update_time：older < newer
    use sea_orm::{ColumnTrait, QueryFilter};
    sys_user::Entity::update_many()
        .col_expr(
            sys_user::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(
                chrono::Utc::now().naive_utc() - chrono::Duration::hours(2),
            ),
        )
        .filter(sys_user::Column::Id.eq(older))
        .exec(db)
        .await
        .expect("backdate older user");
    sys_user::Entity::update_many()
        .col_expr(
            sys_user::Column::UpdateTime,
            sea_orm::sea_query::Expr::value(chrono::Utc::now().naive_utc()),
        )
        .filter(sys_user::Column::Id.eq(newer))
        .exec(db)
        .await
        .expect("stamp newer user");

    // The wire layer parses the sort array like Java `List<String>`: numeric
    // scalars become text, unknown keys are ignored by the business layer.
    #[derive(serde::Deserialize)]
    struct SortProbe(
        #[serde(deserialize_with = "_utils::models::wrapper::optional_string_list")]
        Option<Vec<String>>,
    );
    let sort: Vec<String> =
        serde_json::from_str::<SortProbe>(r#"["updateTime-", 7, "role+", "createTime"]"#)
            .expect("sort array accepts numeric scalars and unknown keys (Java List<String>)")
            .0
            .expect("sort array");
    let resp = user_fns::do_list(
        &map,
        auth(older, SystemUserRole::Admin),
        Pagination {
            current: Some(1),
            size: Some(10),
        },
        None,
        None,
        Some(sort),
        None,
    )
    .await
    .expect(
        "user list with updateTime- sort; unknown keys / numeric scalars are ignored \
         like Java instead of failing (修复前未知键与数字元素反序列化即 400)",
    );
    let wire = serde_json::to_value(&resp).expect("serialize");
    assert_eq!(
        wire["data"]["record"][0]["id"], newer,
        "newest update_time first"
    );
    assert_eq!(wire["data"]["record"][1]["id"], older);
}

/// ── 历史列表时间区间：毫秒语义（Java `Timestamp`）───────────────────────────
#[tokio::test]
async fn history_list_time_filters_are_milliseconds() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_table(db, sys_user::Entity, "sys_user").await;
    recreate_table(db, history_model::Entity, "history").await;

    let uid = seed_user(db, SystemUserRole::MapUser)
        .await
        .expect("seed user");
    // Java 实测区间：1700000000000–1900000000000 毫秒（2023-11-14 ~ 2030-03-16）
    let base = chrono::DateTime::from_timestamp_millis(1_700_000_000_000)
        .expect("valid ms")
        .naive_utc();
    for i in 0..3 {
        let am = history_model::ActiveModel {
            id: sea_orm::ActiveValue::NotSet,
            version: Set(1),
            create_time: Set(base + chrono::Duration::hours(i)),
            update_time: Set(Some(base + chrono::Duration::hours(i))),
            creator_id: Set(Some(uid)),
            updater_id: Set(Some(uid)),
            del_flag: Set(false),
            content: Set(format!(r#"{{"i":{i}}}"#)),
            md5: Set(None),
            t_id: Set(900_000 + i),
            // 物品类历史：本用例只验证毫秒区间语义，点位类历史还会过「生效可见性」
            //（round-9 P1-02），那会需要真实 marker 行。
            history_type: Set(Some(_utils::types::HistoryOperationType::Item)),
            ipv4: Set(None),
            edit_type: Set(_utils::types::HistoryEditType::Added),
        };
        history_model::Entity::insert(am)
            .exec(db)
            .await
            .expect("seed history");
    }

    let request =
        |start: Option<HistoryTimestampMs>, end: Option<HistoryTimestampMs>| HistoryListRequest {
            create_time_end: end,
            create_time_start: start,
            creator_id: None,
            edit_type: None,
            id: None,
            sort: None,
            request_type: None,
            page: Pagination {
                current: Some(1),
                size: Some(10),
            },
        };

    // 修复前把毫秒当秒解析：同样区间 total=0；修复后命中全部 3 行
    let resp = history_fns::do_get_list(
        &map,
        auth(uid, SystemUserRole::MapUser),
        request(
            Some(HistoryTimestampMs(1_700_000_000_000)),
            Some(HistoryTimestampMs(1_900_000_000_000)),
        ),
    )
    .await
    .expect("ms-range query must match");
    assert_eq!(resp.data.as_ref().expect("payload").total, 3);

    // 半开区间：只命中 1700000000000 之后的 2 行（end 早于第 3 行）
    let resp = history_fns::do_get_list(
        &map,
        auth(uid, SystemUserRole::MapUser),
        request(
            Some(HistoryTimestampMs(1_700_000_000_000)),
            Some(HistoryTimestampMs(1_700_003_600_000)),
        ),
    )
    .await
    .expect("ms-range query 2");
    assert_eq!(resp.data.as_ref().expect("payload").total, 2);

    // 超出 chrono / Postgres 表示范围但在 int64 内的值：Java 侧是 SQL datetime
    // 溢出 → 500「请求失败」，Rust 同样以内部错误收敛（反序列化期不拦）
    let err = history_fns::do_get_list(
        &map,
        auth(uid, SystemUserRole::MapUser),
        request(Some(HistoryTimestampMs(i64::MAX)), None),
    )
    .await
    .expect_err("out-of-range timestamp must fail like Java's SQL overflow");
    assert!(err.to_string().contains("out of range"), "{err}");
}

/// `HistoryTimestampMs` 的反序列化口径（Jackson `StdDeserializer._parseDate`）：
/// 整数毫秒、全数字字符串、ISO-8601 / 常见日期时间字符串；浮点数、带小数点或
/// 指数的数字字符串、超出 int64 的数字都是反序列化期 400。
#[test]
fn history_timestamp_deserializes_ms_numbers_and_iso_strings() {
    let ok = |value: serde_json::Value| -> i64 {
        serde_json::from_value::<HistoryTimestampMs>(value)
            .expect("accepted timestamp")
            .0
    };
    assert_eq!(
        ok(serde_json::json!(1_700_000_000_000i64)),
        1_700_000_000_000
    );
    assert_eq!(ok(serde_json::json!("1700000000000")), 1_700_000_000_000);
    assert_eq!(ok(serde_json::json!("-1000")), -1000);
    assert_eq!(
        ok(serde_json::json!("2023-11-14T22:13:20Z")),
        1_700_000_000_000
    );
    assert_eq!(
        ok(serde_json::json!("2023-11-15T06:13:20+08:00")),
        1_700_000_000_000
    );
    assert_eq!(
        ok(serde_json::json!("2023-11-14T22:13:20")),
        1_700_000_000_000,
        "no zone means UTC"
    );
    assert_eq!(
        ok(serde_json::json!("2023-11-14 22:13:20")),
        1_700_000_000_000
    );
    assert_eq!(
        ok(serde_json::json!("2023-11-14")),
        1_699_920_000_000,
        "date only means midnight UTC"
    );

    // Jackson：VALUE_NUMBER_FLOAT 与超 long 的整数都在反序列化期 400
    for rejected in [
        serde_json::json!(1_700_000_000_000.5),
        serde_json::json!(1_700_000_000_000.0),
        serde_json::json!(1e3),
        serde_json::json!(1e20),
        serde_json::json!(u64::MAX),
        serde_json::json!("1700000000000.5"),
        serde_json::json!("1e20"),
        serde_json::json!(" 1700000000000"),
        serde_json::json!("99999999999999999999"),
        serde_json::json!("not-a-date"),
        serde_json::json!(true),
        serde_json::json!([1_700_000_000_000i64]),
    ] {
        assert!(
            serde_json::from_value::<HistoryTimestampMs>(rejected.clone()).is_err(),
            "{rejected} must be rejected like Jackson (400)"
        );
    }
}

/// ── 公告契约：频道门槛 / 部分更新 / updater_id / 删除缺行 / 列表字段 ────────
#[tokio::test]
async fn notice_contract_follows_java_service() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_table(db, sys_user::Entity, "sys_user").await;
    recreate_table(db, notice_model::Entity, "notice").await;

    let manager = seed_user(db, SystemUserRole::MapManager)
        .await
        .expect("seed manager");
    // 第二个管理员：部分更新用它操作，updater_id 的断言才能区分修复前后
    //（修复前 updater_id 停留在创建者，修复后写当前操作者）
    let updater = seed_user(db, SystemUserRole::MapManager)
        .await
        .expect("seed second manager");
    // 两条 AuthInfo 都先于局部 `auth` 绑定构造（否则函数名被遮蔽）
    let updater_auth = auth(updater, SystemUserRole::MapManager);
    let auth = auth(manager, SystemUserRole::MapManager);

    // 1. add：channel 缺省 / 空列表 → 「公告频道不能为空」（修复前创建成功）
    for channel in [None, Some(vec![])] {
        let payload = NoticeAddRequest {
            channel: channel.clone(),
            content: Some("<p>x</p>".into()),
            sort_index: Some(3),
            title: Some("标题".into()),
            valid_time_end: None,
            valid_time_start: None,
        };
        let err = notice_fns::do_add_notice(&map, auth.clone(), payload)
            .await
            .expect_err("empty channel must be rejected on add");
        assert_eq!(err.to_string(), "公告频道不能为空");
    }

    // 2. add 正常路径
    let payload = NoticeAddRequest {
        channel: Some(vec![NoticeChannel::from("WEB")]),
        content: Some("<p>内容</p>".into()),
        sort_index: Some(7),
        title: Some("原标题".into()),
        valid_time_end: Some(serde_json::json!(1_900_000_000_000i64)),
        valid_time_start: Some(serde_json::json!(1_700_000_000_000i64)),
    };
    let id = notice_fns::do_add_notice(&map, auth.clone(), payload)
        .await
        .expect("add notice")
        .data
        .expect("id");

    // 3. update 部分更新：只带 channel —— 其余字段保持库中原值，updater_id 写当前
    // 操作者（修复前 updater_id 不写、必填字段缺省 400）
    let partial = NoticeUpdateRequest {
        channel: Some(vec![NoticeChannel::from("CLIENT_APP")]),
        content: None,
        id,
        sort_index: None,
        title: None,
        valid_time_end: None,
        valid_time_start: None,
        version: None,
    };
    notice_fns::do_update_notice(&map, updater_auth.clone(), partial)
        .await
        .expect("partial update");
    let row = notice_model::Entity::find_safety_by_id(id)
        .one(db)
        .await
        .expect("fetch row")
        .expect("row exists");
    assert_eq!(
        row.title, "原标题",
        "unspecified title keeps its stored value"
    );
    assert_eq!(row.content.as_deref(), Some("<p>内容</p>"));
    assert_eq!(
        row.sort_index, 7,
        "unspecified sortIndex keeps its stored value"
    );
    assert_eq!(
        row.channel.0,
        vec!["CLIENT_APP".to_string()],
        "channel is the only forced field"
    );
    assert_eq!(
        row.updater_id,
        Some(updater),
        "updater_id stamps the updating caller (Java Notice.updaterId fill = INSERT_UPDATE)"
    );
    // validTimeStart / validTimeEnd 显式 `.set`：不带值即清空（Java 传 null 可清空）
    assert_eq!(row.valid_time_start, None, "validTimeStart cleared by null");
    assert_eq!(row.valid_time_end, None, "validTimeEnd cleared by null");

    // 3b. 乐观锁：请求里的 version 是 Java `OptimisticLockerInnerInterceptor`
    //     的 WHERE 条件（前端回传整个 NoticeVo）。过期版本 → data:false 且行不变；
    //     匹配的版本 → true 并递增；不带 version 不比较（Java 同样不比较）。
    let stored_version = row.version;
    let with_version = |version: Option<i64>| NoticeUpdateRequest {
        channel: Some(vec![NoticeChannel::from("CLIENT_APP")]),
        content: None,
        id,
        sort_index: None,
        title: Some("stale write".into()),
        valid_time_end: None,
        valid_time_start: None,
        version,
    };
    let stale = notice_fns::do_update_notice(
        &map,
        updater_auth.clone(),
        with_version(Some(stored_version + 5)),
    )
    .await
    .expect("stale update answers instead of failing");
    assert_eq!(stale.data, Some(false), "a stale version updates nothing");
    let row_after = notice_model::Entity::find_safety_by_id(id)
        .one(db)
        .await
        .expect("fetch row")
        .expect("row exists");
    assert_eq!(row_after.title, "原标题", "stale write must not land");
    assert_eq!(
        row_after.version, stored_version,
        "stale write must not bump"
    );

    let fresh = notice_fns::do_update_notice(
        &map,
        updater_auth.clone(),
        with_version(Some(stored_version)),
    )
    .await
    .expect("matching version updates");
    assert_eq!(fresh.data, Some(true));
    let row_after = notice_model::Entity::find_safety_by_id(id)
        .one(db)
        .await
        .expect("fetch row")
        .expect("row exists");
    assert_eq!(row_after.title, "stale write", "matching version writes");
    assert_eq!(row_after.version, stored_version + 1, "version bumps once");

    // 还原标题，后面的断言沿用「原标题」
    let mut restore = with_version(None);
    restore.title = Some("原标题".into());
    let restored = notice_fns::do_update_notice(&map, updater_auth.clone(), restore)
        .await
        .expect("update without a version");
    assert_eq!(restored.data, Some(true), "no version means no comparison");

    // 4. update 的 channel 门槛：缺省 / 空列表同样报「公告频道不能为空」
    for channel in [None, Some(vec![])] {
        let payload = NoticeUpdateRequest {
            channel: channel.clone(),
            content: None,
            id,
            sort_index: None,
            title: None,
            valid_time_end: None,
            valid_time_start: None,
            version: None,
        };
        let err = notice_fns::do_update_notice(&map, auth.clone(), payload)
            .await
            .expect_err("empty channel must be rejected on update");
        assert_eq!(err.to_string(), "公告频道不能为空");
    }

    // 5. update / delete 不存在的公告 → data:false（Java `1 == mapper.update/deleteById`）
    let payload = NoticeUpdateRequest {
        channel: Some(vec![NoticeChannel::from("WEB")]),
        content: None,
        id: 987654,
        sort_index: None,
        title: None,
        valid_time_end: None,
        valid_time_start: None,
        version: None,
    };
    let deleted = notice_fns::do_update_notice(&map, auth.clone(), payload)
        .await
        .expect("update of a missing notice returns false");
    assert_eq!(deleted.data, Some(false));
    let deleted = notice_fns::do_delete_notice(&map, auth.clone(), 987654)
        .await
        .expect("delete of a missing notice returns false");
    assert_eq!(deleted.data, Some(false));

    // 6. delete 存在的公告 → true
    let deleted = notice_fns::do_delete_notice(&map, auth.clone(), id)
        .await
        .expect("delete existing");
    assert_eq!(deleted.data, Some(true));

    // 7. 列表：createTime 恒为 null（Java NoticeDto 无该字段）、未知 transformer
    // 忽略、`"Unity"` 未实装时内容原样返回（与 Java 未命中转换器一致）
    let add2 = NoticeAddRequest {
        channel: Some(vec![NoticeChannel::from("WEB")]),
        content: Some("<p>keep</p>".into()),
        sort_index: Some(1),
        title: Some("列表契约".into()),
        valid_time_end: None,
        valid_time_start: None,
    };
    notice_fns::do_add_notice(&map, auth.clone(), add2)
        .await
        .expect("add for list");
    for transformer in [None, Some("other".to_string()), Some("Unity".to_string())] {
        let request = NoticeListRequest {
            channels: None,
            get_valid: None,
            sort: None,
            title: Some("列表契约".into()),
            transformer,
            page: Pagination {
                current: Some(1),
                size: Some(10),
            },
        };
        let resp = notice_fns::do_get_notice_list(&map, auth.clone(), request)
            .await
            .expect("list with any transformer value");
        let wire = serde_json::to_value(&resp).expect("serialize");
        let record = wire["data"]["record"].as_array().expect("record");
        assert_eq!(record.len(), 1);
        assert_eq!(record[0]["content"], "<p>keep</p>", "content unchanged");
        assert!(
            record[0]
                .as_object()
                .expect("obj")
                .contains_key("createTime"),
            "createTime key present"
        );
        assert_eq!(
            record[0]["createTime"],
            serde_json::Value::Null,
            "createTime is always null like the Java list (NoticeDto has no such field)"
        );
        assert!(record[0]["creatorId"].is_null());
    }
}

/// ── 物品新增的 Jackson null 语义（Java ItemService.createItem）─────────────
/// 评测 P2（report2.txt #255）：`"defaultContent": null` 修复前被提取器 400，
/// Java 同请求 200——`ItemVo.defaultContent` 为 null 时 MyBatis-Plus 不把该列
/// 放进 INSERT（FieldStrategy.NOT_NULL），`item.default_content` 列无默认值，
/// 落库 NULL；`defaultCount` 缺省 / null 落库列默认值 1（DEFAULT 1）；
/// `typeIdList` 缺省 / null 跳过类型关联（`if (typeIdList != null)`）。
#[tokio::test]
async fn item_add_accepts_null_fields_like_java() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_table(db, sys_user::Entity, "sys_user").await;
    // area.parent_id 是自引用 FK，根分类用 -1 哨兵（生产 schema 不声明该约束），
    // 因此同样走无外键变体，否则插入根地区会被 FK 拒绝。
    recreate_table_without_fks(db, area_model::Entity, "area").await;
    // item 的 sea-orm DDL 带 creator/updater/area 三个 FK（生产 schema 并不声明
    // 这些约束，且 area.parent_id 自引用无法直接建表）——走无外键变体。
    recreate_table_without_fks(db, item_model::Entity, "item").await;
    let uid = seed_user(db, SystemUserRole::MapManager)
        .await
        .expect("seed user");
    let auth = auth(uid, SystemUserRole::MapManager);
    // 新增要求 area 必须存在（round-9 P2：库层无外键后，查不到就静默放行会写出
    // 不可达的孤儿物品），这里播种用例引用的全部地区（1、2、3）。
    for area_id in [1i64, 2, 3] {
        area_model::Entity::insert(area_model::ActiveModel {
            version: Set(1),
            id: Set(area_id),
            create_time: Set(chrono::Utc::now().naive_utc()),
            update_time: Set(None),
            creator_id: Set(Some(uid)),
            updater_id: Set(Some(uid)),
            del_flag: Set(false),
            name: Set(format!("mkadd_area_{area_id}")),
            code: Set(Some(format!("C:MKT{area_id}"))),
            content: Set(Some(String::new())),
            icon_id: Set(0),
            parent_id: Set(-1),
            is_final: Set(true),
            hidden_flag: Set(_utils::types::HiddenFlag::Visible),
            sort_index: Set(0),
            special_flag: Set(0),
        })
        .exec(db)
        .await
        .expect("seed area");
    }

    let parse_add = |body: serde_json::Value| -> _utils::models::item::ItemAddRequest {
        serde_json::from_value(body).expect("item add body must parse")
    };

    // 1. 评测复现体：显式 null 的 defaultContent / defaultCount / typeIdList
    let new_id = item_fns::do_add(
        &map,
        auth.clone(),
        parse_add(serde_json::json!({
            "areaId": 1,
            "name": "mkadd_nulls",
            "defaultContent": null,
            "defaultCount": null,
            "typeIdList": null,
        })),
    )
    .await
    .expect("null fields must be accepted like Java")
    .data
    .expect("new item id");
    let row = item_model::Entity::find_by_id(new_id)
        .one(db)
        .await
        .expect("load row")
        .expect("row exists");
    assert_eq!(
        row.default_content, None,
        "null defaultContent stores NULL like Java (column has no default)"
    );
    assert_eq!(
        row.default_count, 1,
        "null defaultCount falls to the column default 1"
    );

    // 2. 字段缺省与显式 null 等价（Jackson）；显式值照常落库
    let missing_id = item_fns::do_add(
        &map,
        auth.clone(),
        parse_add(serde_json::json!({"areaId": 2, "name": "mkadd_missing"})),
    )
    .await
    .expect("missing fields accepted")
    .data
    .expect("new item id");
    let row = item_model::Entity::find_by_id(missing_id)
        .one(db)
        .await
        .expect("load row")
        .expect("row exists");
    assert_eq!(row.default_content, None);
    assert_eq!(row.default_count, 1);

    let explicit_id = item_fns::do_add(
        &map,
        auth.clone(),
        parse_add(serde_json::json!({
            "areaId": 2, "name": "mkadd_explicit",
            "defaultContent": "模板", "defaultCount": 5,
        })),
    )
    .await
    .expect("explicit values accepted")
    .data
    .expect("new item id");
    let row = item_model::Entity::find_by_id(explicit_id)
        .one(db)
        .await
        .expect("load row")
        .expect("row exists");
    assert_eq!(row.default_content.as_deref(), Some("模板"));
    assert_eq!(row.default_count, 5);

    // 3. numeric-string 强转（Jackson）：defaultCount "3" → 3
    let coerced_id = item_fns::do_add(
        &map,
        auth.clone(),
        parse_add(serde_json::json!({
            "areaId": 2, "name": "mkadd_coerced", "defaultCount": "3",
        })),
    )
    .await
    .expect("coerced values accepted")
    .data
    .expect("new item id");
    let row = item_model::Entity::find_by_id(coerced_id)
        .one(db)
        .await
        .expect("load row")
        .expect("row exists");
    assert_eq!(row.default_count, 3);
}

/// ── 存档槽位文案（Java SysUserArchiveService）───────────────────────────────
#[tokio::test]
async fn archive_slot_messages_match_java_service() {
    let Some(map) = map().await else { return };
    let _guard = DB_LOCK.lock().await;
    setup_env();
    let db = &map.pg_conn;
    recreate_table(db, sys_user::Entity, "sys_user").await;
    recreate_table(db, sys_user_archive::Entity, "sys_user_archive").await;

    let uid = seed_user(db, SystemUserRole::MapUser)
        .await
        .expect("seed user");
    let auth = auth(uid, SystemUserRole::MapUser);

    // 1. 空槽位 last/history → 「存档不存在」（修复前：last 成功 data:null，
    // history 报「槽位不存在」）
    let err = archive_fns::do_get_last(&map, auth.clone(), uid, 0)
        .await
        .expect_err("last of a missing slot must fail like Java getLastArchive");
    assert_eq!(err.to_string(), "存档不存在");
    let err = archive_fns::do_get_history(&map, auth.clone(), uid, 0)
        .await
        .expect_err("history of a missing slot must fail like Java getSlot");
    assert_eq!(err.to_string(), "存档不存在");

    // 2. PUT 建槽（带 name）→ 成功；再次 PUT 同槽 → 「槽位下标冲突，请重新选择下标」
    //（修复前静默追加历史）
    archive_fns::do_save(
        &map,
        auth.clone(),
        uid,
        0,
        Some("槽位名".into()),
        serde_json::json!({"Data_KYJG": 1}),
    )
    .await
    .expect("first PUT creates the slot");
    let err = archive_fns::do_save(
        &map,
        auth.clone(),
        uid,
        0,
        Some("另一个名字".into()),
        serde_json::json!({"Data_KYJG": 2}),
    )
    .await
    .expect_err("PUT onto an occupied slot must conflict like Java createSlotAndSaveArchive");
    assert_eq!(err.to_string(), "槽位下标冲突，请重新选择下标");

    // 3. POST save（不带 name）照旧追加：最新在前、重复返回 false
    let saved = archive_fns::do_save(
        &map,
        auth.clone(),
        uid,
        0,
        None,
        serde_json::json!({"Data_KYJG": 2}),
    )
    .await
    .expect("POST save appends");
    assert_eq!(saved.data, Some(serde_json::json!(true)));
    let dup = archive_fns::do_save(
        &map,
        auth.clone(),
        uid,
        0,
        None,
        serde_json::json!({"Data_KYJG": 2}),
    )
    .await
    .expect("duplicate POST save");
    assert_eq!(dup.data, Some(serde_json::json!(false)));
    let last = archive_fns::do_get_last(&map, auth.clone(), uid, 0)
        .await
        .expect("get last")
        .data
        .expect("entry");
    assert_eq!(
        last.archive,
        serde_json::json!({"Data_KYJG": 2}).to_string()
    );

    // 4. rename / delete 的缺失槽位文案（Java renameSlot / removeArchive 同文案）
    let err = archive_fns::do_rename_by_slot(&map, auth.clone(), uid, 4, "x".into())
        .await
        .expect_err("rename of a missing slot");
    assert_eq!(err.to_string(), "槽位不存在");
    let err = archive_fns::do_delete_slot(&map, auth.clone(), uid, 4)
        .await
        .expect_err("delete of a missing slot");
    assert_eq!(err.to_string(), "槽位不存在");
}
