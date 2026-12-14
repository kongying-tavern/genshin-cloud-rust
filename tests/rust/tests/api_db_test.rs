//! DB-backed business-assertion test for the area + item_doc domains (M1 third
//! item, PLAN.md §4).
//!
//! Also covers the OAuth session chain end-to-end: login issuance (token_type/
//! jti payload contract + Java userId/userRoles response fields), refresh
//! rotation (GETDEL replay protection), anonymous client-credentials tokens,
//! and revocation (do_kick_out). Redis-semantic assertions are gated through
//! `oauth_redis_conn`: CI's `DB integration` job provisions Postgres + Redis
//! and sets `GCS_TEST_DB=1` and `GCS_TEST_REDIS=1`, so missing/unreachable
//! Redis fails closed there. When `GCS_TEST_REDIS` is unset and Redis is
//! unreachable, `oauth_redis_conn` logs a skip notice and falls back to the
//! soft-degradation branches (DB-fallback parse, non-rotating refresh, no-op
//! kick).
//!
//! Same `GCS_TEST_DB` gate as `user_db_test` (fail-closed when set, skips when
//! unset). Upgrades the e2e smoke checks
//! (which treated 401/403 as "route exists ✓") into real data assertions:
//! seeds rows and verifies the business-layer functions return them. Exercises
//! the `SafeEntityTrait` query path and the BinaryMD5 pipeline end-to-end.
//!
//! Tables are created with foreign-key constraints stripped (regex on the
//! generated DDL) so each table is independent — no need to build the full
//! dependency graph (sys_user → icon → icon_type → area → item → ...) just to
//! test one domain. Future domain tests can reuse `recreate_tables_fklless`.

use std::sync::Arc;

use tokio::sync::OnceCell;

use _database::DatabaseConnectionMap;
use _database::models::{
    area::area as area_model, area::item_area_public as iap_model,
    common::history as history_model, common::score_stat as score_stat_model,
    icon::icon as icon_model, icon::icon_type_link as itl_model, item::item as item_model,
    item::item_type_link as item_type_link_model, marker::marker as marker_model,
    marker::marker_item_link as mil_model, marker::marker_linkage as linkage_model,
    system::sys_action_log as action_log_model, system::sys_user as sys_user_model,
    system::sys_user_device as device_model, tag::tag as tag_model,
    tag::tag_type as tag_type_model,
};
use _functions::functions::api::{
    area as area_fns, binary_doc, cache as cache_fns, icon_doc, item_common as item_common_fns,
    item_doc, marker as marker_fns, marker_doc as marker_doc_fns, score as score_fns,
};
use _functions::functions::system::{device as device_fns, oauth as oauth_fns, user as user_fns};
use _utils::{
    db_operations::SafeEntityTrait,
    jwt::{AuthInfo, verify_token},
    models::{
        SysUserVO,
        area::{AreaAddRequest, AreaListRequest},
        marker::{
            MarkerTweakConfig, MarkerTweakConfigPropEnum, MarkerTweakConfigTypeEnum,
            MarkerTweakRequest, TweakMeta,
        },
    },
    types::{
        AccessPolicyItemEnum, AccessPolicyList, HiddenFlag, HistoryEditType, HistoryOperationType,
        IconStyleType, SystemUserRole, auth::OauthScopeType,
    },
};
use redis::AsyncCommands;
use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, Schema,
    sea_query::TableCreateStatement,
};

/// 自持连接映射：本 binary 只构建一次，**不写 `DB_CONN` 全局单例**——
/// 连接注入重构的可测性验收点（测试隔离不依赖全局状态；下方测试开头的
/// `DB_CONN.get().is_none()` 断言即 connect_db_map 不碰全局的证据）。
/// `GCS_TEST_DB` 已设置时连库失败直接 panic（fail-closed），不再缓存
/// `None` 静默跳过。
static MAP: OnceCell<Arc<DatabaseConnectionMap>> = OnceCell::const_new();

async fn map() -> Option<&'static DatabaseConnectionMap> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!("skipped: set GCS_TEST_DB=1 with a reachable Postgres to run");
        return None;
    }
    let arc = MAP
        .get_or_init(|| async {
            Arc::new(
                _database::connect_db_map()
                    .await
                    .expect("GCS_TEST_DB is set, but connect_db_map failed"),
            )
        })
        .await;
    Some(arc)
}

/// Build a CREATE TABLE statement for an entity with all FOREIGN KEY
/// constraints stripped, so the table can be created in isolation without its
/// dependency tables existing.
fn ddl_without_foreign_keys<E>(entity: E) -> String
where
    E: sea_orm::EntityTrait,
{
    let schema = Schema::new(sea_orm::DbBackend::Postgres);
    let stmt: TableCreateStatement = schema.create_table_from_entity(entity);
    let sql = stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder);
    // Remove `, CONSTRAINT "fk-..." FOREIGN KEY (...) REFERENCES "schema"."t" (...)`
    let stripped = regex_lite::Regex::new(
        r#",(?:\s)*CONSTRAINT "fk-[^"]+" FOREIGN KEY \([^)]+\) REFERENCES (?:"[^"]+"\.)?"[^"]+" \([^)]+\)"#,
    )
    .expect("static regex")
    .replace_all(&sql, "");
    stripped.into_owned()
}

/// Drop (if present) and recreate the given entities' tables, FK-free, in the
/// configured schema (default `genshin_map`, see `DB_SCHEMA`). Order matters
/// only for DROP CASCADE, not for CREATE (no FKs).
async fn recreate_tables_fklless(
    db: &sea_orm::DatabaseConnection,
    table_names: &[&str],
    ddls: &[String],
) -> anyhow::Result<()> {
    let schema = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await?;
    for name in table_names {
        db.execute_unprepared(&format!(
            r#"DROP TABLE IF EXISTS "{schema}"."{name}" CASCADE"#
        ))
        .await?;
    }
    for ddl in ddls {
        db.execute_unprepared(ddl).await?;
    }
    Ok(())
}

async fn link_count(db: &sea_orm::DatabaseConnection, marker_id: i64) -> anyhow::Result<u64> {
    Ok(mil_model::Entity::find_safety()
        .filter(mil_model::Column::MarkerId.eq(marker_id))
        .count(db)
        .await?)
}

async fn seed_common_item(
    db: &sea_orm::DatabaseConnection,
    now: chrono::NaiveDateTime,
    name: &str,
) -> anyhow::Result<i64> {
    let am = item_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        name: Set(name.to_string()),
        area_id: Set(1),
        default_refresh_time: Set(0),
        default_content: Set(None),
        default_count: Set(1),
        icon_id: Set(0),
        icon_style_type: Set(IconStyleType::Default),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(0),
        special_flag: Set(None),
    };
    Ok(item_model::Entity::insert(am)
        .exec(db)
        .await?
        .last_insert_id)
}

/// Seed an icon row with an explicit id (used by the icon_doc assertions):
/// ids can be handed out in an order other than the physical (insertion) one.
async fn seed_icon(
    db: &sea_orm::DatabaseConnection,
    now: chrono::NaiveDateTime,
    name: &str,
    id: i64,
) -> anyhow::Result<i64> {
    let am = icon_model::ActiveModel {
        version: Set(1),
        id: Set(id),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        tag: Set(name.to_string()),
        description: Set("".into()),
        url: Set(format!("https://example.test/{name}.png")),
        url_variants: Set(None),
    };
    icon_model::Entity::insert(am).exec(db).await?;
    Ok(id)
}

/// Seed one icon → type link with an explicit row id.
async fn seed_icon_type_link(
    db: &sea_orm::DatabaseConnection,
    now: chrono::NaiveDateTime,
    id: i64,
    icon_id: i64,
    type_id: i64,
) -> anyhow::Result<()> {
    itl_model::Entity::insert(itl_model::ActiveModel {
        version: Set(1),
        id: Set(id),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        type_id: Set(type_id),
        icon_id: Set(icon_id),
    })
    .exec(db)
    .await
    .map(|_| ())
    .map_err(Into::into)
}

async fn seed_user(
    db: &sea_orm::DatabaseConnection,
    username: &str,
    policy: Vec<AccessPolicyItemEnum>,
    qq: Option<String>,
    now: chrono::NaiveDateTime,
) -> anyhow::Result<i64> {
    let am = sys_user_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(username.to_string()),
        password: Set(_utils::bcrypt::generate_storage_password("pw123").unwrap()),
        nickname: Set(None),
        qq: Set(qq),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::MapUser),
        access_policy: Set(Some(AccessPolicyList(policy))),
        remark: Set(None),
    };
    Ok(sys_user_model::Entity::insert(am)
        .exec(db)
        .await?
        .last_insert_id)
}

fn stub_auth() -> AuthInfo {
    stub_auth_with_role(SystemUserRole::Admin)
}

fn stub_auth_with_role(role: SystemUserRole) -> AuthInfo {
    let now = chrono::Utc::now();
    AuthInfo {
        info: SysUserVO {
            id: 1,
            username: "stub".into(),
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

/// The anonymous client-credentials identity (user id 0): read-only.
fn stub_anonymous_auth() -> AuthInfo {
    let mut auth = stub_auth_with_role(SystemUserRole::Visitor);
    auth.info.id = 0;
    auth
}

/// Obtain a live Redis connection for the OAuth session assertions.
///
/// When `GCS_TEST_REDIS` is set (as in CI's `DB integration` job, which
/// provisions Postgres + Redis), a missing or unreachable Redis panics
/// (fail-closed) so Redis-semantic assertions cannot silently degrade. When
/// `GCS_TEST_REDIS` is unset, logs a notice and returns `None` so local runs
/// without Redis can still exercise the degraded branches. A PING probe is
/// needed because `get_multiplexed_async_connection` hands back a
/// lazily-connected multiplexer: `redis_conn` is `Some` as long as the URL
/// parses, even with no server behind it.
async fn oauth_redis_conn() -> Option<redis::aio::MultiplexedConnection> {
    let map = map().await?;
    let require_redis = std::env::var("GCS_TEST_REDIS").is_ok();
    let client = match map.redis_conn.as_ref() {
        Some(c) => c,
        None if require_redis => {
            panic!("GCS_TEST_REDIS is set, but Redis client is not configured (redis_conn is None)")
        },
        None => {
            eprintln!(
                "skipped: Redis is not configured (set GCS_TEST_REDIS=1 with a reachable Redis to require it)"
            );
            return None;
        },
    };
    let mut conn = match client.get_multiplexed_async_connection().await {
        Ok(c) => c,
        Err(e) if require_redis => {
            panic!("GCS_TEST_REDIS is set, but Redis connection failed: {e}")
        },
        Err(e) => {
            eprintln!(
                "skipped: Redis connection failed ({e}); set GCS_TEST_REDIS=1 to require Redis"
            );
            return None;
        },
    };
    if let Err(e) = redis::cmd("PING").query_async::<String>(&mut conn).await {
        if require_redis {
            panic!("GCS_TEST_REDIS is set, but Redis PING failed: {e}");
        }
        eprintln!("skipped: Redis PING failed ({e}); set GCS_TEST_REDIS=1 to require Redis");
        return None;
    }
    Some(conn)
}

/// 独立 Redis 客户端：与 `_database::connect_db_map` 同一 URL 形态（db 1 +
/// 可选凭据），但不经过共享 [`MAP`]。
///
/// 共享 `MAP` 的连接池归属「首个使用它的测试」的 tokio runtime：那个测试
/// 先结束、runtime 被拆除后，另一个测试再取连接就会撞 `A Tokio 1.x context
/// was found, but it is being shutdown`。集成测试的每个 `#[tokio::test]` 各
/// 起一个 runtime，所以不共用 `MAP` 的探针测试必须自持连接，才能与主测试
/// 并行排队时保持确定。
fn standalone_redis_client() -> Option<redis::Client> {
    let require_redis = std::env::var("GCS_TEST_REDIS").is_ok();
    let host = std::env::var("REDIS_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port = std::env::var("REDIS_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(6379);
    let username = std::env::var("REDIS_USERNAME").unwrap_or_default();
    let auth = match std::env::var("REDIS_PASSWORD") {
        Ok(p) => format!("{username}:{p}@"),
        Err(_) => format!("{username}@"),
    };
    match redis::Client::open(format!("redis://{auth}{host}:{port}/1")) {
        Ok(c) => Some(c),
        Err(e) if require_redis => {
            panic!("GCS_TEST_REDIS is set, but the Redis URL is invalid: {e}")
        },
        Err(e) => {
            eprintln!("skipped: invalid Redis URL ({e}); set GCS_TEST_REDIS=1 to require Redis");
            None
        },
    }
}

/// 独立 Redis 连接 + PING 校验，错误语义与 [`oauth_redis_conn`] 一致
/// （`GCS_TEST_REDIS` 设置时 fail-closed，否则 skip）。
async fn standalone_redis_conn() -> Option<(redis::Client, redis::aio::MultiplexedConnection)> {
    let require_redis = std::env::var("GCS_TEST_REDIS").is_ok();
    let client = standalone_redis_client()?;
    let mut conn = match client.get_multiplexed_async_connection().await {
        Ok(c) => c,
        Err(e) if require_redis => {
            panic!("GCS_TEST_REDIS is set, but Redis connection failed: {e}")
        },
        Err(e) => {
            eprintln!(
                "skipped: Redis connection failed ({e}); set GCS_TEST_REDIS=1 to require Redis"
            );
            return None;
        },
    };
    if let Err(e) = redis::cmd("PING").query_async::<String>(&mut conn).await {
        if require_redis {
            panic!("GCS_TEST_REDIS is set, but Redis PING failed: {e}");
        }
        eprintln!("skipped: Redis PING failed ({e}); set GCS_TEST_REDIS=1 to require Redis");
        return None;
    }
    Some((client, conn))
}

#[tokio::test]
async fn area_and_item_doc_business_assertions() {
    // Gate before generating the 2048-bit RSA key so skipped runs (GCS_TEST_DB
    // unset) and fail-closed DB errors do not pay the keygen cost first.
    let Some(map) = map().await else {
        return;
    };

    // 可测性验收（连接注入重构）：本 binary 全程自持连接映射，绝无任何
    // 代码路径写 DB_CONN 全局——此断言即 connect_db_map 不碰全局的证据。
    // 若未来有人把测试（或被测代码）改回全局初始化，这里会当场失败。
    assert!(
        _database::DB_CONN.get().is_none(),
        "self-held test connections must leave the global DB_CONN uninitialized"
    );

    // Enable RS256 signing for the whole test process: generate an ephemeral
    // RSA key and set JWT_RSA_PRIVATE_KEY_PEM BEFORE any JWT operation touches
    // the lazy key material. Every login/token flow below then exercises the
    // RS256 sign/verify path end-to-end (and the JWKS assertions check the
    // RSA key shape).
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    let rsa_key =
        rsa::RsaPrivateKey::new(&mut rand_core::OsRng, 2048).expect("generate ephemeral RSA key");
    let rsa_pem = rsa_key
        .to_pkcs8_pem(LineEnding::LF)
        .expect("encode RSA private key")
        .to_string();
    // SAFETY: single-threaded test process; the env var is set once before any
    // JWT operation reads the lazy key material (edition 2024 marks set_var
    // unsafe because concurrent readers could race).
    unsafe {
        std::env::set_var("JWT_RSA_PRIVATE_KEY_PEM", rsa_pem);
        std::env::set_var("JWT_SECRET", "integration-test-secret");
        // Pin OAuth degradation to soft mode: with Redis down, login/parse/
        // refresh must keep working via the fallback branches, which is what
        // the no-Redis assertion branches below exercise. (Without this pin,
        // a host running with REDIS_REQUIRED=true + no Redis would fail-closed
        // and break the degraded-branch assertions.)
        std::env::set_var("REDIS_REQUIRED", "false");
    }

    let db = &map.pg_conn;
    // ── Setup: FK-free tables for area + item ────────────────────────────────
    let ddls = [
        ddl_without_foreign_keys(sys_user_model::Entity),
        ddl_without_foreign_keys(device_model::Entity),
        ddl_without_foreign_keys(action_log_model::Entity),
        ddl_without_foreign_keys(history_model::Entity),
        ddl_without_foreign_keys(score_stat_model::Entity),
        ddl_without_foreign_keys(area_model::Entity),
        ddl_without_foreign_keys(item_model::Entity),
        ddl_without_foreign_keys(iap_model::Entity),
        ddl_without_foreign_keys(item_type_link_model::Entity),
        ddl_without_foreign_keys(icon_model::Entity),
        ddl_without_foreign_keys(itl_model::Entity),
        ddl_without_foreign_keys(marker_model::Entity),
        ddl_without_foreign_keys(mil_model::Entity),
        ddl_without_foreign_keys(linkage_model::Entity),
        ddl_without_foreign_keys(tag_model::Entity),
        ddl_without_foreign_keys(tag_type_model::Entity),
    ];
    recreate_tables_fklless(
        db,
        &[
            "sys_user",
            "sys_user_device",
            "sys_action_log",
            "history",
            "score_stat",
            "area",
            "item",
            "item_area_public",
            "item_type_link",
            "icon",
            "icon_type_link",
            "marker",
            "marker_item_link",
            "marker_linkage",
            "marker_punctuate",
            "tag",
            "tag_type",
        ],
        &ddls,
    )
    .await
    .expect("recreate area + item + marker + punctuate tables");
    // The tables were just rebuilt, so any archive page set left in Redis by an
    // earlier run (a persistent local Redis keeps `binmd5:result:*` for an hour)
    // describes data that no longer exists. Bump the epoch once here so the
    // first md5 assertion below computes from this run's fixtures.
    binary_doc::invalidate_all(map).await;

    // ── Seed one area + two items (different hidden_flag → 2 MD5 groups) ─────
    let now = chrono::Utc::now().naive_utc();

    let area_am = area_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        name: Set("Test Area".into()),
        code: Set(None),
        content: Set(None),
        icon_id: Set(0),
        parent_id: Set(-1),
        is_final: Set(true),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(0),
        special_flag: Set(0),
    };
    let seeded_area_id = area_model::Entity::insert(area_am)
        .exec(db)
        .await
        .expect("seed area")
        .last_insert_id;

    for hidden in [HiddenFlag::Visible, HiddenFlag::Hidden] {
        let item_am = item_model::ActiveModel {
            id: NotSet,
            version: Set(1),
            create_time: Set(now),
            update_time: Set(None),
            creator_id: Set(None),
            updater_id: Set(None),
            del_flag: Set(false),
            name: Set(format!("Test Item {hidden:?}")),
            area_id: Set(seeded_area_id),
            default_refresh_time: Set(0),
            default_content: Set(None),
            default_count: Set(1),
            icon_id: Set(0),
            icon_style_type: Set(IconStyleType::Default),
            hidden_flag: Set(hidden),
            sort_index: Set(0),
            special_flag: Set(Some(0)),
        };
        item_model::Entity::insert(item_am)
            .exec(db)
            .await
            .expect("seed item");
    }

    let auth = stub_auth();

    // ── Assertion 1: area do_list returns the seeded area ────────────────────
    let list_resp = area_fns::do_list(
        map,
        auth.clone(),
        AreaListRequest {
            is_traverse: None,
            parent_id: None,
            hidden_flag: None,
        },
    )
    .await
    .expect("area do_list")
    .data
    .expect("area list payload");
    let areas = &list_resp.0;
    assert_eq!(areas.len(), 1, "exactly one seeded area");
    assert_eq!(areas[0].name, "Test Area");
    assert_eq!(areas[0].id, seeded_area_id);

    // ── Assertion 2: area do_add inserts a second area ───────────────────────
    let add_resp = area_fns::do_add(
        map,
        auth.clone(),
        AreaAddRequest {
            id: None,
            version: None,
            name: Some("Second Area".into()),
            code: Some("A2".into()),
            content: None,
            icon_id: Some(0),
            icon_tag: None,
            parent_id: Some(seeded_area_id),
            is_final: None,
            hidden_flag: Some(HiddenFlag::Hidden),
            sort_index: Some(1),
            special_flag: Some(0),
        },
    )
    .await
    .expect("area do_add")
    .data
    .expect("area add payload");
    let new_id = add_resp;
    assert!(new_id != seeded_area_id, "new area gets a distinct id");

    // Java 契约：isFinal 由后端计算——新地区恒为末端（客户端不传/传任意值
    // 均被忽略），父级因新增子级不再是末端（回归：isFinal 曾是必填字段，
    // 前端不传直接 422）。
    let seeded_after = area_fns::do_get(map, auth.clone(), seeded_area_id)
        .await
        .expect("area do_get seeded after add")
        .data
        .expect("area get payload");
    assert!(
        !seeded_after.is_final,
        "parent is no longer a leaf once a child is added"
    );
    let new_area = area_fns::do_get(map, auth.clone(), new_id)
        .await
        .expect("area do_get new after add")
        .data
        .expect("area get payload");
    assert!(
        new_area.is_final,
        "newly added area is always a leaf regardless of the client field"
    );

    let after = area_fns::do_list(
        map,
        auth.clone(),
        AreaListRequest {
            is_traverse: None,
            parent_id: None,
            hidden_flag: None,
        },
    )
    .await
    .expect("area do_list after add")
    .data
    .expect("area list payload");
    assert_eq!(after.0.len(), 2, "two areas after add");

    // A second business-layer insert must not collide on the identity column
    // (regression for the id: Set(0) bug — identity columns must be NotSet).
    area_fns::do_add(
        map,
        auth.clone(),
        AreaAddRequest {
            id: None,
            version: None,
            name: Some("Third Area".into()),
            code: Some("A3".into()),
            content: None,
            icon_id: Some(0),
            icon_tag: None,
            parent_id: Some(seeded_area_id),
            is_final: None,
            hidden_flag: Some(HiddenFlag::Visible),
            sort_index: Some(2),
            special_flag: Some(0),
        },
    )
    .await
    .expect("second do_add must not collide on the identity column")
    .data
    .expect("area add payload");
    let after_third = area_fns::do_list(
        map,
        auth.clone(),
        AreaListRequest {
            is_traverse: None,
            parent_id: None,
            hidden_flag: None,
        },
    )
    .await
    .expect("area do_list after third add")
    .data
    .expect("area list payload");
    assert_eq!(after_third.0.len(), 3, "three areas after repeated adds");

    // Anonymous (client-credentials, id=0) tokens must be rejected on writes.
    assert!(
        area_fns::do_add(
            map,
            stub_anonymous_auth(),
            AreaAddRequest {
                id: None,
                version: None,
                name: Some("Anonymous Rejected".into()),
                code: None,
                content: None,
                icon_id: Some(0),
                icon_tag: None,
                parent_id: Some(-1),
                is_final: None,
                hidden_flag: Some(HiddenFlag::Visible),
                sort_index: Some(0),
                special_flag: Some(0),
            },
        )
        .await
        .is_err(),
        "anonymous token must be rejected for area writes"
    );

    // ── Assertion 3: item_doc do_list_page_bin_md5 returns one MD5 per
    //    hidden_flag group (2 items, 2 distinct flags → 2 entries), each a
    //    32-char hex MD5. ────────────────────────────────────────────────────
    let md5_resp = item_doc::do_list_page_bin_md5(map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("item_doc do_list_page_bin_md5")
        .data
        .expect("item_doc md5 payload");
    assert_eq!(
        md5_resp.len(),
        2,
        "two hidden_flag groups → two MD5 entries"
    );
    for vo in &md5_resp {
        assert_eq!(
            vo.md5.len(),
            32,
            "MD5 must be 32 hex chars, got: {}",
            vo.md5
        );
        assert!(
            vo.md5.chars().all(|c| c.is_ascii_hexdigit()),
            "MD5 must be hex: {}",
            vo.md5
        );
    }

    // The BinaryMD5 pages are cached in-process: a second call must return the
    // same md5 AND the same stable `time` (not a fresh request timestamp).
    let md5_resp_2 = item_doc::do_list_page_bin_md5(map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("item_doc md5 second call")
        .data
        .expect("item_doc md5 payload");
    assert_eq!(
        md5_resp_2.len(),
        md5_resp.len(),
        "same page count on second call"
    );
    for (first, second) in md5_resp.iter().zip(md5_resp_2.iter()) {
        assert_eq!(first.md5, second.md5, "md5 must be stable across calls");
        assert_eq!(
            first.time, second.time,
            "time must be stable while the page is cached"
        );
    }

    // The refresh endpoint must invalidate the cache: the next md5 list is
    // regenerated (fresh time), proving the flush is wired.
    cache_fns::do_delete_item_cache(map, auth.clone())
        .await
        .expect("delete item cache")
        .data
        .expect("cache delete ok");
    let md5_resp_3 = item_doc::do_list_page_bin_md5(map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("item_doc md5 after refresh")
        .data
        .expect("item_doc md5 payload");
    assert_eq!(
        md5_resp_3.len(),
        md5_resp.len(),
        "same page count after refresh"
    );
    for (before, after) in md5_resp_2.iter().zip(md5_resp_3.iter()) {
        assert_eq!(before.md5, after.md5, "md5 must be deterministic");
        assert_ne!(
            before.time, after.time,
            "refresh must regenerate the page (fresh time)"
        );
    }

    // ── Assertion 4: marker ItemList tweak maintains marker_item_link ────────
    // Seed one marker, then exercise Append / InsertIfAbsent / Replace /
    // RemoveLeft against its item links.
    let marker_am = marker_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        marker_stamp: Set(None),
        marker_title: Set(Some("Test Marker".into())),
        position: Set("1.0,2.0".into()),
        content: Set(Some(String::new())),
        picture: Set(None),
        marker_creator_id: Set(1),
        picture_creator_id: Set(None),
        video_path: Set(None),
        refresh_time: Set(0),
        hidden_flag: Set(HiddenFlag::Visible),
        extra: Set(None),
    };
    let marker_id = marker_model::Entity::insert(marker_am)
        .exec(db)
        .await
        .expect("seed marker")
        .last_insert_id;

    // Append item 1001 + 1002
    marker_fns::do_tweak(
        map,
        auth.clone(),
        vec![MarkerTweakRequest {
            marker_ids: vec![marker_id],
            tweaks: vec![MarkerTweakConfig {
                meta: TweakMeta {
                    item_list: Some(vec![
                        Some(serde_json::json!(1001)),
                        Some(serde_json::json!(1002)),
                    ]),
                    map: None,
                    replace: None,
                    test: None,
                    value: None,
                },
                prop: MarkerTweakConfigPropEnum::ItemList,
                marker_tweak_config_type: MarkerTweakConfigTypeEnum::Append,
            }],
        }],
    )
    .await
    .expect("append item links")
    .data
    .expect("tweak ok");
    assert_eq!(
        link_count(db, marker_id).await.expect("count"),
        2,
        "append creates two links"
    );

    // InsertIfAbsent with an existing id must not duplicate
    marker_fns::do_tweak(
        map,
        auth.clone(),
        vec![MarkerTweakRequest {
            marker_ids: vec![marker_id],
            tweaks: vec![MarkerTweakConfig {
                meta: TweakMeta {
                    item_list: Some(vec![Some(serde_json::json!(1001))]),
                    map: None,
                    replace: None,
                    test: None,
                    value: None,
                },
                prop: MarkerTweakConfigPropEnum::ItemList,
                marker_tweak_config_type: MarkerTweakConfigTypeEnum::InsertIfAbsent,
            }],
        }],
    )
    .await
    .expect("insert-if-absent tweak")
    .data
    .expect("tweak ok");
    assert_eq!(
        link_count(db, marker_id).await.expect("count"),
        2,
        "InsertIfAbsent must not duplicate an existing link"
    );

    // Replace with a single item 1003
    marker_fns::do_tweak(
        map,
        auth.clone(),
        vec![MarkerTweakRequest {
            marker_ids: vec![marker_id],
            tweaks: vec![MarkerTweakConfig {
                meta: TweakMeta {
                    item_list: Some(vec![Some(serde_json::json!(1003))]),
                    map: None,
                    replace: None,
                    test: None,
                    value: None,
                },
                prop: MarkerTweakConfigPropEnum::ItemList,
                marker_tweak_config_type: MarkerTweakConfigTypeEnum::Replace,
            }],
        }],
    )
    .await
    .expect("replace tweak")
    .data
    .expect("tweak ok");
    assert_eq!(
        link_count(db, marker_id).await.expect("count"),
        1,
        "replace collapses to a single link"
    );

    // RemoveLeft removes 1003
    marker_fns::do_tweak(
        map,
        auth.clone(),
        vec![MarkerTweakRequest {
            marker_ids: vec![marker_id],
            tweaks: vec![MarkerTweakConfig {
                meta: TweakMeta {
                    item_list: Some(vec![Some(serde_json::json!(1003))]),
                    map: None,
                    replace: None,
                    test: None,
                    value: None,
                },
                prop: MarkerTweakConfigPropEnum::ItemList,
                marker_tweak_config_type: MarkerTweakConfigTypeEnum::RemoveLeft,
            }],
        }],
    )
    .await
    .expect("remove tweak")
    .data
    .expect("tweak ok");
    assert_eq!(
        link_count(db, marker_id).await.expect("count"),
        0,
        "RemoveLeft removes the link"
    );

    // ── Assertion 6: oauth access_policy checks + device registration ────────
    let ip_a = "1.2.3.4:5678".parse::<std::net::SocketAddr>().unwrap();
    let ip_b = "9.9.9.9:5678".parse::<std::net::SocketAddr>().unwrap();
    let ua = "test-agent/1.0";

    // 1) same_last_ip: first login from ip_a succeeds and registers the device;
    //    a second login from ip_b also succeeds — Java checkDeviceAccess only
    //    flags the audit log / token message, it never rejects the login.
    seed_user(
        db,
        "policy_same_ip",
        vec![AccessPolicyItemEnum::IpSameLastIp],
        None,
        now,
    )
    .await
    .expect("seed policy user");
    oauth_fns::oauth_password_login(
        map,
        "policy_same_ip".into(),
        "pw123".into(),
        ip_a,
        ua.into(),
    )
    .await
    .expect("first login from ip_a succeeds");
    let device = device_model::Entity::find_safety()
        .filter(device_model::Column::DeviceId.eq(ua))
        .one(db)
        .await
        .expect("fetch registered device")
        .expect("device registered after login");
    assert_eq!(device.ipv4.as_deref(), Some("1.2.3.4"));
    assert!(
        oauth_fns::oauth_password_login(
            map,
            "policy_same_ip".into(),
            "pw123".into(),
            ip_b,
            ua.into()
        )
        .await
        .is_ok(),
        "same_last_ip violation is a warning (Java-compatible), login still succeeds"
    );

    // 2) dev:block_disallow_device: a disabled device entry flags the login
    //    (audit log / token message) but does not reject it, matching Java.
    let seed_user2 = seed_user(
        db,
        "policy_block_dev",
        vec![AccessPolicyItemEnum::DevBlockDisallowDevice],
        None,
        now,
    )
    .await
    .expect("seed blocked-device user");
    let blocked_am = device_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        user_id: Set(Some(seed_user2)),
        device_id: Set("evil-agent".into()),
        ipv4: Set(None),
        status: Set(1),
        last_login_time: Set(None),
    };
    device_model::Entity::insert(blocked_am)
        .exec(db)
        .await
        .expect("seed disabled device");
    assert!(
        oauth_fns::oauth_password_login(
            map,
            "policy_block_dev".into(),
            "pw123".into(),
            ip_a,
            "evil-agent".into(),
        )
        .await
        .is_ok(),
        "dev:block_disallow_device violation is a warning (Java-compatible), login still succeeds"
    );

    // 3) scope mapping: "all"/"" → All, unknown → error.
    assert!(matches!(
        oauth_fns::map_scope("all").expect("all"),
        _utils::types::auth::OauthScopeType::All
    ));
    assert!(matches!(
        oauth_fns::map_scope("").expect("empty"),
        _utils::types::auth::OauthScopeType::All
    ));
    assert!(
        oauth_fns::map_scope("write").is_err(),
        "unknown scope must be rejected"
    );

    // ── Assertion 7: JWKS publishes the active signing key. With the
    //    ephemeral RSA key configured above, this is the RSA public key
    //    (kty=RSA with base64url n/e); the module also supports the HS256
    //    oct form when no RSA key is configured. ──────────────────────────────
    let jwks = oauth_fns::do_jwks().await.expect("do_jwks");
    let key = &jwks["keys"][0];
    assert_eq!(key["kty"], "RSA", "RS256 mode publishes an RSA key");
    assert_eq!(key["alg"], "RS256");
    assert_eq!(key["use"], "sig");
    let n = key["n"].as_str().expect("n is a string");
    let e = key["e"].as_str().expect("e is a string");
    use base64::Engine;
    assert!(
        !base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(n)
            .expect("n is valid base64url")
            .is_empty(),
        "n must decode to the modulus"
    );
    assert!(
        !base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(e)
            .expect("e is valid base64url")
            .is_empty(),
        "e must decode to the exponent"
    );
    // The RSA round-trip is proven by every login above (password + QQ):
    // tokens were RS256-signed and verified through the same key material.

    // ==== Assertion 8: QQ registration stores the QQ number ====
    // Java 契约：`/user/register/qq` 的 username 即 QQ 号，注入假 QQ 核验器
    // 避免测试期发起真实网络请求。密码须满足最小长度策略（≥8 字符）。
    struct FakeQqFetcher;
    impl user_fns::QqPortraitFetcher for FakeQqFetcher {
        fn fetch<'a>(
            &'a self,
            qq: &'a str,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<user_fns::QqPortraitResponse, String>>
                    + Send
                    + 'a,
            >,
        > {
            let body = format!(
                r#"portraitCallBack({{"{qq}":["https://q1.qlogo.cn/g",0,0,0,0,0,"TestQQ",0]}})"#
            );
            Box::pin(async move {
                Ok(user_fns::QqPortraitResponse {
                    status: 200,
                    body_bytes: body.into_bytes(),
                })
            })
        }
    }
    let qq_ip = "127.0.0.1:55555".parse::<std::net::SocketAddr>().unwrap();
    let qq_id = user_fns::do_register_qq_with_fetcher(
        map,
        qq_ip,
        None,
        None,
        None,
        Some("10001".into()),
        Some("pw12345678".into()),
        None,
        &FakeQqFetcher,
    )
    .await
    .expect("qq register succeeds")
    .data
    .expect("qq register returns id");
    let qq_row = sys_user_model::Entity::find_by_id(qq_id)
        .one(db)
        .await
        .expect("find qq user");
    let qq_row = qq_row.expect("qq user exists");
    assert_eq!(qq_row.username, "10001");
    assert_eq!(
        qq_row.qq.as_deref(),
        Some("10001"),
        "qq field defaults to username"
    );
    assert_eq!(qq_row.nickname.as_deref(), Some("TestQQ"));
    assert_eq!(
        qq_row.logo.as_deref(),
        Some("https://q1.qlogo.cn/g?b=qq&nk=10001&s=640")
    );

    // 重复注册同 QQ 号：username 占用被拒
    assert!(
        user_fns::do_register_qq_with_fetcher(
            map,
            qq_ip,
            None,
            None,
            None,
            Some("10001".into()),
            Some("pw12345678".into()),
            None,
            &FakeQqFetcher,
        )
        .await
        .is_err(),
        "duplicate qq register must fail"
    );
    // ── Assertion 9: score generation uses the Java pair-diff algorithm ────
    let now_naive = now;
    // 同一点位（t_id=5001）的两条连续历史：字段差异计入 fields，
    // markerTitle/content 的 Levenshtein 距离计入 chars；Area 类型的历史
    // 被过滤。贡献归属「前一条记录的创建者 × 日桶」（Java ScoreKey）。
    let score_uid: i64 = 990077;
    for (i, (content, history_type, edit_type, t_id)) in [
        (
            r#"{"markerTitle":"abc","content":"xyz","hiddenFlag":0,"refreshTime":100}"#,
            HistoryOperationType::Position,
            HistoryEditType::Added,
            5001_i64,
        ),
        (
            r#"{"markerTitle":"abd","content":"xy","hiddenFlag":1,"refreshTime":100}"#,
            HistoryOperationType::Position,
            HistoryEditType::Modified,
            5001_i64,
        ),
        (
            r#"{"name":"area-x"}"#,
            HistoryOperationType::Area,
            HistoryEditType::Added,
            5002_i64,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let am = history_model::ActiveModel {
            id: NotSet,
            version: Set(1),
            create_time: Set(now_naive + chrono::Duration::seconds(i as i64)),
            update_time: Set(None),
            creator_id: Set(Some(score_uid)),
            updater_id: Set(None),
            del_flag: Set(false),
            content: Set(content.to_string()),
            md5: Set(None),
            t_id: Set(t_id),
            history_type: Set(Some(history_type)),
            ipv4: Set(None),
            edit_type: Set(edit_type),
        };
        history_model::Entity::insert(am)
            .exec(db)
            .await
            .expect("seed history");
    }

    let start_ms = (now_naive - chrono::Duration::days(1))
        .and_utc()
        .timestamp_millis() as f64;
    let end_ms = (now_naive + chrono::Duration::days(1))
        .and_utc()
        .timestamp_millis() as f64;

    score_fns::do_generate_score(
        map,
        auth.clone(),
        Some(start_ms),
        Some(end_ms),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("generate score")
    .data
    .expect("generate score ok");

    // 仅相邻对 (h1 → h2) 计分：markerTitle/content/hiddenFlag 三个字段变化；
    // refreshTime 未变不计。chars = Levenshtein("abc","abd") + ("xyz","xy")。
    let stats = score_stat_model::Entity::find_safety()
        .filter(score_stat_model::Column::UserId.eq(Some(score_uid)))
        .all(db)
        .await
        .expect("fetch score stats");
    assert_eq!(stats.len(), 1, "one score_stat row for the contributor");
    let content = stats[0].content.as_ref().expect("score content set");
    assert_eq!(
        content["fields"]["markerTitle"], 1,
        "markerTitle field diff counted"
    );
    assert_eq!(
        content["fields"]["content"], 1,
        "content field diff counted"
    );
    assert_eq!(
        content["fields"]["hiddenFlag"], 1,
        "hiddenFlag diff counted"
    );
    assert!(
        content["fields"].get("refreshTime").is_none(),
        "unchanged refreshTime not counted"
    );
    assert_eq!(content["chars"]["markerTitle"], 1, "title levenshtein = 1");
    assert_eq!(content["chars"]["content"], 1, "content levenshtein = 1");

    // do_get_score_data merges the generated rows per user.
    let data = score_fns::do_get_score_data(
        map,
        auth.clone(),
        Some(start_ms),
        Some(end_ms),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("get score data")
    .data
    .expect("get score data ok");
    let samples = data.as_array().expect("samples array");
    let mine = samples
        .iter()
        .find(|s| s["userId"].as_i64() == Some(score_uid))
        .expect("contributor sample returned");
    assert_eq!(
        mine["data"]["chars"]["content"].as_i64(),
        Some(1),
        "score read back from content"
    );

    // ── Java-written score_stat rows must be merged verbatim by
    //    do_get_score_data. Java only ever reads and writes scope PUNCTUATE
    //    (`ScoreGenerateService.java:36`, `ScoreDataService.java:34`), so the
    //    Java-shaped row is seeded under that scope.
    // Audit sample: `{"chars":{"markerTitle":0,"content":5},
    // "fields":{"updaterId":1,"updateTime":1,"content":1}}` (Java-written row).
    let java_user: i64 = 78;
    score_stat_model::Entity::insert(score_stat_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(Some(java_user)),
        updater_id: Set(None),
        del_flag: Set(false),
        scope: Set("PUNCTUATE".into()),
        span: Set("DAY".into()),
        span_start_time: Set(now_naive - chrono::Duration::days(1)),
        span_end_time: Set(now_naive + chrono::Duration::days(1)),
        user_id: Set(Some(java_user)),
        content: Set(Some(serde_json::json!({
            "chars": { "markerTitle": 0, "content": 5 },
            "fields": { "updaterId": 1, "updateTime": 1, "content": 1 },
        }))),
    })
    .exec(db)
    .await
    .expect("seed java-form score_stat");

    let data = score_fns::do_get_score_data(
        map,
        auth.clone(),
        Some(start_ms),
        Some(end_ms),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("get score data (java-form)")
    .data
    .expect("get score data ok (java-form)");
    let samples = data.as_array().expect("samples array");
    assert!(!samples.is_empty(), "score rows returned");
    let java_sample = samples
        .iter()
        .find(|s| s["userId"].as_i64() == Some(java_user))
        .expect("java-written row is returned under scope PUNCTUATE");
    assert_eq!(
        java_sample["data"]["chars"]["content"], 5,
        "java-form chars are merged verbatim"
    );
    assert_eq!(
        java_sample["data"]["fields"]["updaterId"], 1,
        "java-form fields are merged verbatim"
    );
    assert_eq!(java_sample["scope"], "PUNCTUATE");
    assert_eq!(java_sample["span"], "DAY");
    // The generated row from the previous assertion is merged as well.
    assert!(
        samples
            .iter()
            .any(|s| s["userId"].as_i64() == Some(score_uid)),
        "generated row is returned alongside the java-written one"
    );

    // ── item_common: the add/delete/list pipeline operates on the
    //    item_area_public link table (Java parity), NOT on the item table ──
    // 3 items: a and a' share a name, c is unique.
    let item_a = seed_common_item(db, now, "紫晶矿").await.expect("seed a");
    let item_a_dup = seed_common_item(db, now, "紫晶矿").await.expect("seed a'");
    let item_c = seed_common_item(db, now, "日落果").await.expect("seed c");

    // add([a, c]) → true; list shows exactly those two (link rows, not all items).
    let added = item_common_fns::do_add(map, stub_auth(), vec![item_a, item_c])
        .await
        .expect("item_common add")
        .data
        .expect("add ok");
    assert!(added, "new names must be marked as common items");
    let list = item_common_fns::do_get_list(
        map,
        stub_auth(),
        _utils::models::Pagination {
            current: Some(1),
            size: Some(10),
        },
    )
    .await
    .expect("item_common list")
    .data
    .expect("list ok");
    assert_eq!(list.total, 2, "two common items linked");
    // Java ItemAreaPublicVo: `itemId` names the item (`id` is the link row —
    // the mock-backed response_envelope test pins that mapping; here the two
    // id sequences overlap numerically, so only itemId is asserted).
    let item_ids: Vec<i64> = list.items.iter().map(|i| i.item_id).collect();
    assert!(
        item_ids.contains(&item_a) && item_ids.contains(&item_c),
        "records are keyed by itemId, got {item_ids:?}"
    );
    let names: Vec<&str> = list.items.iter().map(|i| i.name.as_str()).collect();
    assert!(names.contains(&"紫晶矿") && names.contains(&"日落果"));
    // The item table itself must be untouched by the add (no new rows created).
    let item_rows = item_model::Entity::find_safety()
        .filter(item_model::Column::Id.is_in(vec![item_a, item_a_dup, item_c]))
        .count(db)
        .await
        .expect("count seeded items");
    assert_eq!(item_rows, 3, "add must not insert item rows");

    // add([a_dup, c]) → a_dup shares a name already common, c already linked → false.
    let added = item_common_fns::do_add(map, stub_auth(), vec![item_a_dup, item_c])
        .await
        .expect("item_common add dup")
        .data
        .expect("add dup ok");
    assert!(!added, "duplicate names / existing links must be skipped");
    let list = item_common_fns::do_get_list(
        map,
        stub_auth(),
        _utils::models::Pagination {
            current: Some(1),
            size: Some(10),
        },
    )
    .await
    .expect("item_common list after dup add")
    .data
    .expect("list ok");
    assert_eq!(list.total, 2, "dup add must not grow the list");

    // delete(a) → the link row is soft-deleted (item rows remain), returns true;
    // deleting it a second time or deleting an unknown item_id must return false
    // (Java ItemCommonService.deleteCommonItem:128-131 `delete(...) == 1`).
    let del_first = item_common_fns::do_delete(map, stub_auth(), item_a)
        .await
        .expect("item_common delete")
        .data;
    assert_eq!(
        del_first,
        Some(true),
        "deleting an existing link returns true"
    );
    let del_again = item_common_fns::do_delete(map, stub_auth(), item_a)
        .await
        .expect("item_common delete second time")
        .data;
    assert_eq!(
        del_again,
        Some(false),
        "deleting an already soft-deleted link must return false"
    );
    let del_missing = item_common_fns::do_delete(map, stub_auth(), 987_654_321)
        .await
        .expect("item_common delete missing")
        .data;
    assert_eq!(
        del_missing,
        Some(false),
        "deleting a non-existent common item must return false"
    );
    let list = item_common_fns::do_get_list(
        map,
        stub_auth(),
        _utils::models::Pagination {
            current: Some(1),
            size: Some(10),
        },
    )
    .await
    .expect("item_common list after delete")
    .data
    .expect("list ok");
    assert_eq!(list.total, 1, "delete must drop the link");
    assert_eq!(list.items[0].item_id, item_c, "the surviving item is c");
    assert_eq!(
        item_model::Entity::find_safety_by_id(item_a)
            .one(db)
            .await
            .expect("item a still exists")
            .expect("item a row present")
            .name,
        "紫晶矿",
        "delete must not touch the item row"
    );

    // ── Wire-contract assertions: BinaryMD5 blob content must use the Java
    //    camelCase field naming (frontend parses the decompressed JSON by the
    //    Java `ItemVo`/`MarkerVo`/`IconVo` names) ───────────────────────────
    // item_doc page: decompress and check camelCase keys.
    // Re-fetch the md5 list: the write operations above invalidated the doc cache.
    let fresh_md5 = item_doc::do_list_page_bin_md5(map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("item_doc md5 refresh")
        .data
        .expect("item_doc md5 payload");
    assert!(!fresh_md5.is_empty(), "fresh item pages exist");
    let item_bin = item_doc::do_list_page_bin(map, auth.clone(), fresh_md5[0].md5.clone())
        .await
        .expect("fetch item page bin");
    let mut decoder = flate2::read::GzDecoder::new(item_bin.as_slice());
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).expect("gunzip item page");
    let page: serde_json::Value = serde_json::from_slice(&decoded).expect("item page json");
    let first = page[0].as_object().expect("page is an array of objects");
    assert!(
        first.contains_key("areaId") && !first.contains_key("area_id"),
        "item page fields must be camelCase (Java ItemVo): {:?}",
        first.keys().collect::<Vec<_>>()
    );

    // icon_doc: seed icons + type links, then all_bin_md5 / all_bin. Rows are
    // inserted in an order other than id order (icons 30 then 20; links 30
    // then 10), so a blob that follows the physical order instead of an
    // explicit ORDER BY is caught: the md5 must not depend on the physical
    // layout.
    let icon_1 = seed_icon(db, now, "icon-a", 30).await.expect("seed icon a");
    let icon_2 = seed_icon(db, now, "icon-b", 20).await.expect("seed icon b");
    seed_icon_type_link(db, now, 30, icon_1, 7)
        .await
        .expect("seed link 30");
    seed_icon_type_link(db, now, 10, icon_1, 9)
        .await
        .expect("seed link 10");

    let icon_md5 = icon_doc::do_all_bin_md5(map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("icon_doc md5")
        .data
        .expect("icon_doc md5 payload");
    assert_eq!(icon_md5.md5.len(), 32, "icon blob md5");
    let icon_bin = icon_doc::do_all_bin(map, auth.clone())
        .await
        .expect("fetch icon bin");
    let mut decoder = flate2::read::GzDecoder::new(icon_bin.as_slice());
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).expect("gunzip icon blob");
    let icons: Vec<serde_json::Value> = serde_json::from_slice(&decoded).expect("icon json");
    assert_eq!(icons.len(), 2, "both icons in the blob");
    let icon_ids: Vec<i64> = icons.iter().filter_map(|i| i["id"].as_i64()).collect();
    assert_eq!(
        icon_ids,
        vec![icon_2, icon_1],
        "icons ascend by id (20 before 30), not by insertion order"
    );
    let with_link = icons
        .iter()
        .find(|i| i["id"] == icon_1)
        .expect("icon 1 present");
    assert_eq!(
        with_link["typeIdList"],
        serde_json::json!([9, 7]),
        "icon carries its typeIdList (camelCase, Java IconVo), links by row id          (10 before 30), not by insertion order"
    );
    assert!(
        with_link.get("type_id_list").is_none(),
        "no snake_case leak in the icon blob"
    );

    // ── ItemVo.typeIdList (Java parity): items carry their item_type_link
    //    type ids, and the item_doc blob includes them (the frontend filters
    //    the item panel by typeIdList). ────────────────────────────────────
    let itl = item_type_link_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        type_id: Set(9),
        item_id: Set(item_a),
    };
    item_type_link_model::Entity::insert(itl)
        .exec(db)
        .await
        .expect("seed item type link");
    // The item page cached earlier predates item_a — flush and recompute.
    cache_fns::do_delete_item_cache(map, auth.clone())
        .await
        .expect("flush item doc cache");
    let fresh_md5 = item_doc::do_list_page_bin_md5(map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("item_doc md5 (fresh)")
        .data
        .expect("item_doc md5 payload (fresh)");
    let fresh_hash = fresh_md5
        .iter()
        .find(|v| !v.md5.is_empty())
        .map(|v| v.md5.clone())
        .expect("at least one md5");
    let item_bin = item_doc::do_list_page_bin(map, auth.clone(), fresh_hash)
        .await
        .expect("fetch item page bin (2)");
    let mut decoder = flate2::read::GzDecoder::new(item_bin.as_slice());
    let mut decoded = Vec::new();
    std::io::Read::read_to_end(&mut decoder, &mut decoded).expect("gunzip item page (2)");
    let page: Vec<serde_json::Value> =
        serde_json::from_slice(&decoded).expect("item page json (2)");
    let item_a_json = page
        .iter()
        .find(|i| i["id"] == item_a)
        .expect("item a in page");
    assert_eq!(
        item_a_json["typeIdList"][0], 9,
        "item carries its typeIdList (Java ItemVo)"
    );

    // ── Assertion 10: oauth login issuance ──────────────────────────────────
    // JWT payload contract: access/refresh carry distinct jti + token_type
    // claims, the response exposes the Java-contract userId/userRoles, and
    // Redis (when reachable) holds the paired session keys. Each group uses
    // its own IP: the login rate limiter is global per IP (5 failures/min/IP,
    // Redis-backed with an in-process fallback) and shared with the policy
    // assertions above.
    let ip_issue = "203.0.113.11:5678".parse::<std::net::SocketAddr>().unwrap();
    let uid_issue = seed_user(db, "oauth_issue", vec![], None, now)
        .await
        .expect("seed oauth_issue user");
    let issue = oauth_fns::oauth_password_login(
        map,
        "oauth_issue".into(),
        "pw123".into(),
        ip_issue,
        "oauth-issue/1.0".into(),
    )
    .await
    .expect("password login issues a token pair");
    assert!(!issue.access_token.is_empty(), "access token present");
    assert!(!issue.refresh_token.is_empty(), "refresh token present");
    assert_eq!(
        issue.user_id, uid_issue,
        "response userId is the seeded user"
    );
    assert_eq!(
        issue.user_roles,
        vec!["MAP_USER".to_string()],
        "response userRoles carries the role code"
    );
    assert_eq!(
        issue.expires_in,
        15_i64 * 24 * 3600,
        "expires_in is the 15-day TTL in seconds"
    );
    assert_ne!(issue.jti, uuid::Uuid::nil(), "jti is issued");
    // Java 契约：env / message 必为字符串（测试进程未设 APP_ENV → 默认 dev），
    // 序列化为 null 会破坏前端 SysToken 契约（回归：两者曾为 None → null）。
    assert_eq!(
        issue.env,
        Some("dev".to_string()),
        "response env defaults to dev when APP_ENV is unset"
    );
    assert_eq!(
        issue.message,
        Some(String::new()),
        "response message is an empty string, not null"
    );

    // Wire contract: serialized response uses the Java field names the
    // frontend SysToken consumes (userId/userRoles camelCase).
    let issue_json = serde_json::to_value(&issue).expect("serialize login response");
    assert_eq!(issue_json["access_token"], issue.access_token);
    assert_eq!(issue_json["refresh_token"], issue.refresh_token);
    assert_eq!(issue_json["userId"], serde_json::json!(uid_issue));
    assert_eq!(issue_json["userRoles"][0], "MAP_USER");
    assert_eq!(issue_json["env"], "dev");
    assert_eq!(issue_json["message"], "");
    assert_eq!(issue_json["jti"], issue.jti.to_string());

    // Decoded payload contract (S2): token_type claims, distinct jti, sub =
    // user id; the response jti is the access jti.
    let issue_access_claims = verify_token(&issue.access_token)
        .await
        .expect("verify access token");
    let issue_refresh_claims = verify_token(&issue.refresh_token)
        .await
        .expect("verify refresh token");
    assert_eq!(
        issue_access_claims.token_type.as_deref(),
        Some("access"),
        "access token carries token_type=access"
    );
    assert_eq!(
        issue_refresh_claims.token_type.as_deref(),
        Some("refresh"),
        "refresh token carries token_type=refresh"
    );
    assert_eq!(
        issue_access_claims.jti, issue.jti,
        "response jti equals the access jti"
    );
    assert_ne!(
        issue_access_claims.jti, issue_refresh_claims.jti,
        "access and refresh use distinct jti"
    );
    assert_eq!(issue_access_claims.sub, uid_issue);
    assert_eq!(issue_refresh_claims.sub, uid_issue);

    // Parse round-trip: the access token resolves to the seeded user VO.
    let (issue_vo, _) = oauth_fns::oauth_parse_token(map, issue.access_token.clone())
        .await
        .expect("access token parses to a user VO");
    assert_eq!(issue_vo.id, uid_issue);

    // Redis session keys. Under GCS_TEST_REDIS the shared connection helper
    // panics when Redis is unreachable, so this branch is exercised in CI's DB
    // integration job; the else branch only runs in an ungated local run.
    if let Some(mut r) = oauth_redis_conn().await {
        let access_key = format!("jwt:access:{}:{}", uid_issue, issue.jti);
        let refresh_key = format!("jwt:refresh:{}:{}", uid_issue, issue_refresh_claims.jti);
        let access_val: Option<String> = r.get(&access_key).await.expect("redis get access key");
        let vo_val: SysUserVO = serde_json::from_str(
            access_val
                .as_deref()
                .expect("access key stores the user VO JSON"),
        )
        .expect("stored VO json parses");
        assert_eq!(vo_val.id, uid_issue, "cached VO is the seeded user");
        let refresh_val: Option<String> = r.get(&refresh_key).await.expect("redis get refresh key");
        assert_eq!(
            refresh_val.as_deref(),
            Some(issue.jti.to_string().as_str()),
            "refresh key stores the paired access jti"
        );
        let ttl: i64 = r.ttl(&access_key).await.expect("redis ttl");
        assert!(
            ttl > 0 && ttl <= 15_i64 * 24 * 3600,
            "session key TTL within the 15-day window"
        );
        let _: i64 = r.del(&access_key).await.expect("cleanup access key");
        let _: i64 = r.del(&refresh_key).await.expect("cleanup refresh key");
    } else {
        eprintln!("skipping Redis session-key assertions (no reachable Redis)");
    }

    // ── Assertion 11: refresh rotation (GETDEL atomic consume) ───────────────
    let ip_refresh = "203.0.113.21:5678".parse::<std::net::SocketAddr>().unwrap();
    let uid_refresh = seed_user(db, "oauth_refresh", vec![], None, now)
        .await
        .expect("seed oauth_refresh user");
    let r1 = oauth_fns::oauth_password_login(
        map,
        "oauth_refresh".into(),
        "pw123".into(),
        ip_refresh,
        "oauth-refresh/1.0".into(),
    )
    .await
    .expect("initial login");
    let r1_refresh_claims = verify_token(&r1.refresh_token)
        .await
        .expect("verify initial refresh token");

    // An access token must never be accepted for refresh (S2) — this check
    // runs before any Redis logic, so it holds in both environments.
    let err = oauth_fns::oauth_refresh(
        map,
        r1.access_token.clone(),
        ip_refresh,
        "oauth-refresh/1.0".into(),
    )
    .await
    .expect_err("access token is not a refresh token");
    assert!(
        err.to_string().contains("Not a refresh token"),
        "got: {err}"
    );

    // First refresh rotates: new pair, new jti, same user.
    let r2 = oauth_fns::oauth_refresh(
        map,
        r1.refresh_token.clone(),
        ip_refresh,
        "oauth-refresh/1.0".into(),
    )
    .await
    .expect("refresh rotates the token pair");
    assert_ne!(r2.access_token, r1.access_token, "new access token");
    assert_ne!(r2.refresh_token, r1.refresh_token, "new refresh token");
    assert_ne!(r2.jti, r1.jti, "new jti");
    assert_eq!(r2.user_id, uid_refresh);
    assert_eq!(r2.user_roles, vec!["MAP_USER".to_string()]);
    // 与登录响应同一 Java 契约：refresh 签发的响应 env / message 也是字符串。
    assert_eq!(r2.env, Some("dev".to_string()));
    assert_eq!(r2.message, Some(String::new()));
    let r2_access_claims = verify_token(&r2.access_token)
        .await
        .expect("verify rotated access");
    let r2_refresh_claims = verify_token(&r2.refresh_token)
        .await
        .expect("verify rotated refresh");
    assert_eq!(r2_access_claims.token_type.as_deref(), Some("access"));
    assert_eq!(r2_refresh_claims.token_type.as_deref(), Some("refresh"));
    assert_eq!(r2_access_claims.jti, r2.jti);
    let (vo2, _) = oauth_fns::oauth_parse_token(map, r2.access_token.clone())
        .await
        .expect("rotated access token parses");
    assert_eq!(vo2.id, uid_refresh);

    if let Some(mut r) = oauth_redis_conn().await {
        // Replay of the consumed refresh token is rejected (GETDEL atomicity).
        let err = oauth_fns::oauth_refresh(
            map,
            r1.refresh_token.clone(),
            ip_refresh,
            "oauth-refresh/1.0".into(),
        )
        .await
        .expect_err("replayed refresh token must be rejected");
        assert!(
            err.to_string()
                .contains("Refresh token not found or already used"),
            "got: {err}"
        );
        // The old access token was revoked by the rotation.
        let err = oauth_fns::oauth_parse_token(map, r1.access_token.clone())
            .await
            .expect_err("old access token revoked by rotation");
        assert!(err.to_string().contains("Token revoked"), "got: {err}");

        // Redis state: old refresh key consumed, new pair stored.
        let old_refresh_key: Option<String> = r
            .get(format!(
                "jwt:refresh:{}:{}",
                uid_refresh, r1_refresh_claims.jti
            ))
            .await
            .expect("redis get old refresh key");
        assert!(old_refresh_key.is_none(), "old refresh key consumed");
        let new_access_val: Option<String> = r
            .get(format!("jwt:access:{}:{}", uid_refresh, r2.jti))
            .await
            .expect("redis get new access key");
        assert!(new_access_val.is_some(), "new access key stored");
        let new_refresh_val: Option<String> = r
            .get(format!(
                "jwt:refresh:{}:{}",
                uid_refresh, r2_refresh_claims.jti
            ))
            .await
            .expect("redis get new refresh key");
        assert!(new_refresh_val.is_some(), "new refresh key stored");
        let _: i64 = r
            .del(format!("jwt:access:{}:{}", uid_refresh, r2.jti))
            .await
            .expect("cleanup new access key");
        let _: i64 = r
            .del(format!(
                "jwt:refresh:{}:{}",
                uid_refresh, r2_refresh_claims.jti
            ))
            .await
            .expect("cleanup new refresh key");
    } else {
        // Degraded branch (no Redis): refresh falls back to issue_token — no
        // rotation happens, so the old refresh token stays valid (documented
        // degradation in oauth.rs oauth_refresh). Signature/token_type and
        // the response contract are still verified above.
        let r3 = oauth_fns::oauth_refresh(
            map,
            r1.refresh_token.clone(),
            ip_refresh,
            "oauth-refresh/1.0".into(),
        )
        .await
        .expect("degraded refresh re-issues without rotation");
        assert!(!r3.access_token.is_empty());
        assert_eq!(r3.user_id, uid_refresh);
        eprintln!(
            "skipping rotation/replay assertions (no reachable Redis): degraded refresh does not rotate"
        );
    }

    // ── Assertion 12: anonymous client-credentials chain ─────────────────────
    let anon_ip = "127.0.0.1:55556".parse::<std::net::SocketAddr>().unwrap();
    let anon = oauth_fns::oauth_client_credentials(map, anon_ip, "all".into())
        .await
        .expect("client credentials issues an anonymous token");
    assert!(!anon.access_token.is_empty());
    assert_eq!(anon.scope, OauthScopeType::All);
    let anon_claims = verify_token(&anon.access_token)
        .await
        .expect("verify anon token");
    assert_eq!(anon_claims.sub, 0, "anonymous subject is user id 0");
    assert_eq!(anon_claims.token_type.as_deref(), Some("access"));
    assert_eq!(anon_claims.jti, anon.jti);

    let (anon_vo, anon_parsed_claims) =
        oauth_fns::oauth_parse_token(map, anon.access_token.clone())
            .await
            .expect("anonymous token parses to the anonymous VO");
    assert_eq!(anon_vo.id, 0, "anonymous VO id is 0");
    assert_eq!(anon_parsed_claims.sub, 0);

    // AuthInfo semantics: is_anonymous() = true, writes rejected.
    let anon_auth = AuthInfo {
        info: anon_vo,
        created_at: anon_parsed_claims.iat,
        expires_at: anon_parsed_claims.exp,
    };
    assert!(anon_auth.is_anonymous(), "anonymous identity detected");
    assert!(
        anon_auth.require_non_anonymous().is_err(),
        "write operations reject anonymous tokens"
    );

    if let Some(mut r) = oauth_redis_conn().await {
        let anon_val: Option<String> = r
            .get(format!("jwt:access:0:{}", anon.jti))
            .await
            .expect("redis get anon key");
        assert_eq!(
            anon_val.as_deref(),
            Some(r#"{"anon":true}"#),
            "anon access key stores the marker payload"
        );
        let _: i64 = r
            .del(format!("jwt:access:0:{}", anon.jti))
            .await
            .expect("cleanup anon key");
    } else {
        eprintln!("skipping anonymous Redis-key assertion (no reachable Redis)");
    }

    // ── Assertion 13: revocation (do_kick_out → revoke_user_sessions) ────────
    let ip_kick_a = "203.0.113.31:5678".parse::<std::net::SocketAddr>().unwrap();
    let ip_kick_b = "203.0.113.32:5678".parse::<std::net::SocketAddr>().unwrap();
    let ip_kick_c = "203.0.113.33:5678".parse::<std::net::SocketAddr>().unwrap();
    let ip_kick_d = "203.0.113.34:5678".parse::<std::net::SocketAddr>().unwrap();
    let uid_kick = seed_user(db, "oauth_kick", vec![], None, now)
        .await
        .expect("seed oauth_kick user");
    let k1 = oauth_fns::oauth_password_login(
        map,
        "oauth_kick".into(),
        "pw123".into(),
        ip_kick_a,
        "oauth-kick/1.0".into(),
    )
    .await
    .expect("login before kick");
    oauth_fns::oauth_parse_token(map, k1.access_token.clone())
        .await
        .expect("token valid before kick");

    user_fns::do_kick_out(map, stub_auth(), uid_kick.to_string())
        .await
        .expect("kick out revokes the user's sessions");

    if let Some(mut r) = oauth_redis_conn().await {
        // All session keys for the user are gone (SCAN + pipeline delete).
        let left: Vec<String> = redis::cmd("KEYS")
            .arg(format!("jwt:*:{uid_kick}:*"))
            .query_async(&mut r)
            .await
            .expect("redis keys after kick");
        assert!(left.is_empty(), "no jwt:* keys left after kick: {left:?}");

        // The kicked access token is rejected with the explicit revocation
        // error (not a DB-fallback pass-through).
        let err = oauth_fns::oauth_parse_token(map, k1.access_token.clone())
            .await
            .expect_err("kicked access token rejected");
        assert!(err.to_string().contains("Token revoked"), "got: {err}");
        let err = oauth_fns::oauth_refresh(
            map,
            k1.refresh_token.clone(),
            ip_kick_a,
            "oauth-kick/1.0".into(),
        )
        .await
        .expect_err("kicked refresh token rejected");
        assert!(
            err.to_string()
                .contains("Refresh token not found or already used"),
            "got: {err}"
        );

        // Multi-session batch: 3 logins → 6 keys → one kick → all gone.
        let sessions = [
            ("oauth-kick/2.0", ip_kick_b),
            ("oauth-kick/3.0", ip_kick_c),
            ("oauth-kick/4.0", ip_kick_d),
        ];
        for (ua, ip) in sessions {
            oauth_fns::oauth_password_login(
                map,
                "oauth_kick".into(),
                "pw123".into(),
                ip,
                ua.into(),
            )
            .await
            .expect("repeated login");
        }
        let all: Vec<String> = redis::cmd("KEYS")
            .arg(format!("jwt:*:{uid_kick}:*"))
            .query_async(&mut r)
            .await
            .expect("redis keys before batch kick");
        assert_eq!(all.len(), 6, "three logins leave six session keys");
        user_fns::do_kick_out(map, stub_auth(), uid_kick.to_string())
            .await
            .expect("batch kick");
        let left: Vec<String> = redis::cmd("KEYS")
            .arg(format!("jwt:*:{uid_kick}:*"))
            .query_async(&mut r)
            .await
            .expect("redis keys after batch kick");
        assert!(left.is_empty(), "batch kick clears all six keys: {left:?}");
        let err = oauth_fns::oauth_parse_token(map, k1.access_token.clone())
            .await
            .expect_err("first-session token also rejected after batch kick");
        assert!(err.to_string().contains("Token revoked"), "got: {err}");
    } else {
        // Degraded branch (no Redis): revoke is a documented no-op and the
        // token survives via the DB-fallback parse path (design, user.rs
        // revoke_user_sessions).
        let (vo, _) = oauth_fns::oauth_parse_token(map, k1.access_token.clone())
            .await
            .expect("no-Redis revoke is a no-op; token still parses via DB");
        assert_eq!(vo.id, uid_kick);
        eprintln!("skipping revocation assertions (no reachable Redis): kick is a no-op");
    }

    // ── Assertion 14: refresh evaluates access_policy like Java — a violation
    //    from a different IP only warns, the refresh still succeeds and the
    //    returned pair stays usable (in-place rotation on the next refresh). ──
    let ip_pa = "203.0.113.51:5678".parse::<std::net::SocketAddr>().unwrap();
    let ip_pb = "203.0.113.52:5678".parse::<std::net::SocketAddr>().unwrap();
    seed_user(
        db,
        "policy_refresh",
        vec![AccessPolicyItemEnum::IpSameLastIp],
        None,
        now,
    )
    .await
    .expect("seed policy_refresh user");
    let pr1 = oauth_fns::oauth_password_login(
        map,
        "policy_refresh".into(),
        "pw123".into(),
        ip_pa,
        "policy-refresh/1.0".into(),
    )
    .await
    .expect("policy-bound login from ip_pa");
    let pr2 = oauth_fns::oauth_refresh(
        map,
        pr1.refresh_token.clone(),
        ip_pb,
        "policy-refresh/1.0".into(),
    )
    .await
    .expect("policy violation on refresh warns through (Java-compatible)");
    // The rotated pair keeps working: a follow-up refresh from the bound IP
    // succeeds (in both Redis rotation and degraded no-rotation modes).
    oauth_fns::oauth_refresh(
        map,
        pr2.refresh_token.clone(),
        ip_pa,
        "policy-refresh/1.0".into(),
    )
    .await
    .expect("rotated refresh token stays usable in-place");

    // ── Assertion 15: device block revokes the user's sessions (coarse-
    //    grained, all devices). Blocking a device must kill the already-issued
    //    access/refresh pairs, not just gate future logins. ────────────────
    let ip_bk = "203.0.113.61:5678".parse::<std::net::SocketAddr>().unwrap();
    let uid_bk = seed_user(db, "oauth_device_block", vec![], None, now)
        .await
        .expect("seed oauth_device_block user");
    let bk = oauth_fns::oauth_password_login(
        map,
        "oauth_device_block".into(),
        "pw123".into(),
        ip_bk,
        "oauth-device-block/1.0".into(),
    )
    .await
    .expect("login before device block");
    oauth_fns::oauth_parse_token(map, bk.access_token.clone())
        .await
        .expect("token valid before device block");
    let dev = device_model::Entity::find_safety()
        .filter(device_model::Column::UserId.eq(Some(uid_bk)))
        .one(db)
        .await
        .expect("fetch device row")
        .expect("device registered by login");
    device_fns::do_update(map, stub_auth(), Some(dev.id), Some(1))
        .await
        .expect("block the device");

    if let Some(mut r) = oauth_redis_conn().await {
        let left: Vec<String> = redis::cmd("KEYS")
            .arg(format!("jwt:*:{uid_bk}:*"))
            .query_async(&mut r)
            .await
            .expect("redis keys after device block");
        assert!(
            left.is_empty(),
            "device block revokes all sessions for the user: {left:?}"
        );
        let err = oauth_fns::oauth_parse_token(map, bk.access_token.clone())
            .await
            .expect_err("blocked user's access token rejected");
        assert!(err.to_string().contains("Token revoked"), "got: {err}");
    } else {
        // Degraded branch (no Redis): revoke is a documented no-op; the token
        // survives via the DB-fallback parse path (same as do_kick_out).
        let (vo, _) = oauth_fns::oauth_parse_token(map, bk.access_token.clone())
            .await
            .expect("no-Redis device-block revoke is a no-op; token still parses");
        assert_eq!(vo.id, uid_bk);
        eprintln!("skipping device-block revocation assertions (no reachable Redis)");
    }

    // ── Assertion 16: login rate limit — Redis-backed when reachable, with
    //    the in-process HashMap fallback otherwise. 5 failed attempts from a
    //    fresh IP within the 60s window block the 6th. ─────────────────────
    let ip_lim = "203.0.113.71:5678".parse::<std::net::SocketAddr>().unwrap();
    for _ in 0..5 {
        let err = oauth_fns::oauth_password_login(
            map,
            "oauth_issue".into(),
            "wrong-password".into(),
            ip_lim,
            "rate-limit/1.0".into(),
        )
        .await
        .expect_err("wrong password is rejected");
        assert!(
            err.to_string().contains("Invalid username or password"),
            "got: {err}"
        );
    }
    let err = oauth_fns::oauth_password_login(
        map,
        "oauth_issue".into(),
        "pw123".into(),
        ip_lim,
        "rate-limit/1.0".into(),
    )
    .await
    .expect_err("6th attempt within the window is rate-limited");
    assert!(
        err.to_string().contains("Too many failed login attempts"),
        "got: {err}"
    );
    // Cleanup the Redis counter so a re-run within the 60s window is not
    // blocked (in-process fallback dies with the process anyway).
    if let Some(mut r) = oauth_redis_conn().await {
        let _: i64 = r
            .del(format!("login_fail:{}", ip_lim.ip()))
            .await
            .ok()
            .unwrap_or(0);
    }

    // ── marker_doc::list_diff_snapshot：高频差异快照端点 ─────────────────────
    //
    // 三表 JOIN（marker ⋈ marker_item_link ⋈ item）+ 连线组扫描必须与旧的
    // 分块 IN 链语义一致 —— 物品/点位双侧 hidden_flag 过滤、软删链路排除、
    // 一点多链去重、ORDER BY id 稳定输出、linkage_id 首组回填（首插即定），
    // 以及 get_result_cached 缓存命中与失效重建。

    recreate_tables_fklless(
        db,
        &["item", "marker", "marker_item_link", "marker_linkage"],
        &[
            ddl_without_foreign_keys(item_model::Entity),
            ddl_without_foreign_keys(marker_model::Entity),
            ddl_without_foreign_keys(mil_model::Entity),
            ddl_without_foreign_keys(linkage_model::Entity),
        ],
    )
    .await
    .expect("recreate snapshot tables");

    // 物品：两个可见 + 一个 Beta（对访客不可见）。
    let item_v1 = seed_common_item(db, now, "snapshot-item-v1")
        .await
        .expect("seed item v1");
    let item_v2 = seed_common_item(db, now, "snapshot-item-v2")
        .await
        .expect("seed item v2");
    let beta_item = item_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        name: Set("snapshot-item-beta".into()),
        area_id: Set(1),
        default_refresh_time: Set(0),
        default_content: Set(None),
        default_count: Set(1),
        icon_id: Set(0),
        icon_style_type: Set(IconStyleType::Default),
        hidden_flag: Set(HiddenFlag::Beta),
        sort_index: Set(0),
        special_flag: Set(None),
    };
    let beta_item_id = item_model::Entity::insert(beta_item)
        .exec(db)
        .await
        .expect("seed beta item")
        .last_insert_id;

    // 点位矩阵（每个恰好排除/保留一种语义分支）：
    //   m1 v7 可见 ← item_v1（保留，命中连线组 grp-1）
    //   m2 v3 可见 ← beta_item（访客不可见：物品侧 flag 过滤）
    //   m3 v1 Beta ← item_v1（访客不可见：点位侧 flag 过滤）
    //   m4 v1 可见 ← item_v1（软删链路 → 排除）
    //   m5 v1 可见 ← item_v1 ×2 + item_v2（保留；多链去重为一条）
    seed_snapshot_marker(db, now, 1, 7, HiddenFlag::Visible)
        .await
        .expect("seed m1");
    seed_snapshot_marker(db, now, 2, 3, HiddenFlag::Visible)
        .await
        .expect("seed m2");
    seed_snapshot_marker(db, now, 3, 1, HiddenFlag::Beta)
        .await
        .expect("seed m3");
    seed_snapshot_marker(db, now, 4, 1, HiddenFlag::Visible)
        .await
        .expect("seed m4");
    seed_snapshot_marker(db, now, 5, 1, HiddenFlag::Visible)
        .await
        .expect("seed m5");
    seed_snapshot_mil(db, now, item_v1, 1, false)
        .await
        .expect("seed mil m1");
    seed_snapshot_mil(db, now, beta_item_id, 2, false)
        .await
        .expect("seed mil m2");
    seed_snapshot_mil(db, now, item_v1, 3, false)
        .await
        .expect("seed mil m3");
    seed_snapshot_mil(db, now, item_v1, 4, true)
        .await
        .expect("seed mil m4 (deleted)");
    seed_snapshot_mil(db, now, item_v1, 5, false)
        .await
        .expect("seed mil m5 #1");
    seed_snapshot_mil(db, now, item_v2, 5, false)
        .await
        .expect("seed mil m5 #2");

    // 连线组：m1 → 一个不存在于可见集的点位（to_id 过滤分支），组 id
    // 仅回填给 m1。
    let linkage_am = linkage_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        group_id: Set("grp-1".into()),
        from_id: Set(1),
        to_id: Set(999_999),
        link_action: Set(Some("TRIGGER".to_string())),
        link_reverse: Set(false),
        path: Set(None),
        extra: Set(None),
    };
    linkage_model::Entity::insert(linkage_am)
        .exec(db)
        .await
        .expect("seed linkage");

    // 先整体失效一次，避免同进程先前测试留下的快照缓存串味。
    binary_doc::invalidate_doc_cache(map).await;

    // 访客可见集 [Visible, Suprise]：只剩 m1（grp-1）与 m5，按 id 升序。
    // 手工展开的 wire 字节：m1 = {v:7, id:1, linkage:"grp-1"}（11 字节
    // 消息体）、m5 = {v:1, id:5}（4 字节消息体），每条外面包 field1。
    let expected_visitor: Vec<u8> = [
        &[
            0x0a, 0x0b, // field1 LEN 11
            0x08, 0x07, // version = 7
            0x10, 0x01, // id = 1
            0x7a, 0x05, b'g', b'r', b'p', b'-', b'1', // linkage_id = "grp-1"
        ][..],
        &[
            0x0a, 0x04, // field1 LEN 4
            0x08, 0x01, // version = 1
            0x10, 0x05, // id = 5
        ][..],
    ]
    .concat();
    let bytes =
        marker_doc_fns::do_list_diff_snapshot(map, stub_auth_with_role(SystemUserRole::Visitor))
            .await
            .expect("visitor diff snapshot");
    assert_eq!(&*bytes, expected_visitor.as_slice(), "visitor wire bytes");

    // 缓存命中路径：同角色再次请求，字节保持一致。
    let bytes_again =
        marker_doc_fns::do_list_diff_snapshot(map, stub_auth_with_role(SystemUserRole::Visitor))
            .await
            .expect("visitor diff snapshot (cached)");
    assert_eq!(&*bytes_again, expected_visitor.as_slice(), "cached bytes");

    // 管理员可见集 [0,1,2,3]：m2（Beta 物品）与 m3（Beta 点位）也出现。
    // m1 一条 entry 共 13 字节（2 字节头 + 11 字节消息体）。
    let expected_admin: Vec<u8> = [
        &expected_visitor[..13], // m1
        &[
            0x0a, 0x04, 0x08, 0x03, 0x10, 0x02, // m2 {v:3, id:2}
        ][..],
        &[
            0x0a, 0x04, 0x08, 0x01, 0x10, 0x03, // m3 {v:1, id:3}
        ][..],
        &expected_visitor[13..], // m5
    ]
    .concat();
    let admin_bytes = marker_doc_fns::do_list_diff_snapshot(map, stub_auth())
        .await
        .expect("admin diff snapshot");
    assert_eq!(&*admin_bytes, expected_admin.as_slice(), "admin wire bytes");

    // 写入新点位 + 失效后重建：快照按新数据重算（缓存未失效则仍是旧值，
    // 这里显式走 invalidate_doc_cache 的失效路径）。
    seed_snapshot_marker(db, now, 6, 2, HiddenFlag::Visible)
        .await
        .expect("seed m6");
    seed_snapshot_mil(db, now, item_v2, 6, false)
        .await
        .expect("seed mil m6");
    binary_doc::invalidate_doc_cache(map).await;
    let rebuilt =
        marker_doc_fns::do_list_diff_snapshot(map, stub_auth_with_role(SystemUserRole::Visitor))
            .await
            .expect("rebuilt diff snapshot");
    let mut expected_rebuilt = expected_visitor.clone();
    expected_rebuilt.extend_from_slice(&[
        0x0a, 0x04, 0x08, 0x02, 0x10, 0x06, // m6 {v:2, id:6}
    ]);
    assert_eq!(&*rebuilt, expected_rebuilt.as_slice(), "rebuilt bytes");

    // ── S3: marker_doc / item_doc / icon_doc / score 对齐 Java 断言 ──────────
    recreate_tables_fklless(
        db,
        &[
            "area",
            "item",
            "item_type_link",
            "marker",
            "marker_item_link",
            "marker_linkage",
            "icon",
            "icon_type_link",
            "score_stat",
            "sys_user",
        ],
        &[
            ddl_without_foreign_keys(area_model::Entity),
            ddl_without_foreign_keys(item_model::Entity),
            ddl_without_foreign_keys(item_type_link_model::Entity),
            ddl_without_foreign_keys(marker_model::Entity),
            ddl_without_foreign_keys(mil_model::Entity),
            ddl_without_foreign_keys(linkage_model::Entity),
            ddl_without_foreign_keys(icon_model::Entity),
            ddl_without_foreign_keys(itl_model::Entity),
            ddl_without_foreign_keys(score_stat_model::Entity),
            ddl_without_foreign_keys(sys_user_model::Entity),
        ],
    )
    .await
    .expect("recreate tables for S3 archive/score assertions");
    binary_doc::invalidate_doc_cache(map).await;

    // 1. marker_doc + item_doc 夹具：
    //    - area 10: NORMAL 最终地区
    //    - item 100, 200: NORMAL 未删；item 300: 彩蛋已软删
    //    - marker 1: 无有效物品关联（必须排除）
    //    - marker 2: 关联 item 100(未删) + item 300(已软删彩蛋) → 必须留在 NORMAL 页
    //    - marker 3: 先关联 item 200 再关联 item 100 → itemList 必须按 itemId 升序 [100, 200]
    //    - marker 4: Hidden 点位关联 item 100 (count=7) → item 100 的 NORMAL 组 count 必须只计 NORMAL 桶 (=2)
    let area_am = area_model::ActiveModel {
        id: Set(10),
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        name: Set("S3Area".into()),
        code: Set(None),
        content: Set(None),
        icon_id: Set(0),
        parent_id: Set(-1),
        is_final: Set(true),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(0),
        special_flag: Set(0),
    };
    area_model::Entity::insert(area_am)
        .exec(db)
        .await
        .expect("seed s3 area");

    for (id, flag, del_flag) in [
        (100i64, HiddenFlag::Visible, false),
        (200i64, HiddenFlag::Visible, false),
        (300i64, HiddenFlag::Suprise, true),
    ] {
        let am = item_model::ActiveModel {
            id: Set(id),
            version: Set(1),
            create_time: Set(now),
            update_time: Set(None),
            creator_id: Set(None),
            updater_id: Set(None),
            del_flag: Set(del_flag),
            name: Set(format!("S3Item{id}")),
            area_id: Set(10),
            default_refresh_time: Set(0),
            default_content: Set(None),
            default_count: Set(1),
            icon_id: Set(1),
            icon_style_type: Set(IconStyleType::Default),
            hidden_flag: Set(flag),
            sort_index: Set(0),
            special_flag: Set(Some(0)),
        };
        item_model::Entity::insert(am)
            .exec(db)
            .await
            .expect("seed s3 item");
    }

    // item 100 的 typeIdList 按乱序插入 (50, 10)，期望档案输出 [10, 50]
    for type_id in [50i64, 10i64] {
        let am = item_type_link_model::ActiveModel {
            id: NotSet,
            version: Set(1),
            create_time: Set(now),
            update_time: Set(None),
            creator_id: Set(None),
            updater_id: Set(None),
            del_flag: Set(false),
            item_id: Set(100),
            type_id: Set(type_id),
        };
        item_type_link_model::Entity::insert(am)
            .exec(db)
            .await
            .expect("seed item_type_link");
    }

    // 按 id 倒序插入：没有 ORDER BY 的全表扫描通常按物理顺序返回，夹具若按
    // 1..4 的顺序写入，档案顺序断言分不出「排过序」和「碰巧按插入序」。
    seed_snapshot_marker(db, now, 4, 1, HiddenFlag::Hidden)
        .await
        .expect("seed m4 (hidden marker for item count)");
    seed_snapshot_marker(db, now, 3, 1, HiddenFlag::Visible)
        .await
        .expect("seed m3 (unsorted items)");
    seed_snapshot_marker(db, now, 2, 1, HiddenFlag::Visible)
        .await
        .expect("seed m2 (soft-deleted egg item)");
    seed_snapshot_marker(db, now, 1, 1, HiddenFlag::Visible)
        .await
        .expect("seed m1 (no items)");

    // m2 -> item 100 (active) & item 300 (soft-deleted EasterEgg)
    seed_snapshot_mil(db, now, 100, 2, false)
        .await
        .expect("mil m2->100");
    seed_snapshot_mil(db, now, 300, 2, false)
        .await
        .expect("mil m2->300");
    // m3 -> item 200 first, then item 100 (reverse itemId order)
    seed_snapshot_mil(db, now, 200, 3, false)
        .await
        .expect("mil m3->200");
    seed_snapshot_mil(db, now, 100, 3, false)
        .await
        .expect("mil m3->100");
    // m4 (Hidden) -> item 100 with count=7
    let mil_m4 = mil_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        item_id: Set(100),
        marker_id: Set(4),
        count: Set(7),
    };
    mil_model::Entity::insert(mil_m4)
        .exec(db)
        .await
        .expect("mil m4->100");

    // 验证 marker_doc 分页档案
    let marker_md5s = marker_doc_fns::do_list_page_bin_md5(map, stub_auth(), serde_json::json!({}))
        .await
        .expect("marker_doc md5 list")
        .data
        .expect("marker_doc md5 data");
    // 只有 NORMAL (m2, m3) 与 Hidden (m4) 两页，不能出现 EasterEgg 页
    assert_eq!(marker_md5s.len(), 2, "expected NORMAL + Hidden pages only");
    let normal_bin = marker_doc_fns::do_list_page_bin(map, stub_auth(), marker_md5s[0].md5.clone())
        .await
        .expect("marker_doc normal bin");
    let mut normal_json = String::new();
    std::io::Read::read_to_string(
        &mut flate2::read::GzDecoder::new(&normal_bin[..]),
        &mut normal_json,
    )
    .expect("gunzip marker_doc");
    let normal_markers: Vec<serde_json::Value> =
        serde_json::from_str(&normal_json).expect("parse marker_doc json");
    let normal_ids: Vec<i64> = normal_markers
        .iter()
        .filter_map(|m| m["id"].as_i64())
        .collect();
    // m1（无关联）被排除，m2（关联已软删彩蛋物品）留在 NORMAL 页，按 id 升序
    assert_eq!(normal_ids, vec![2, 3]);
    let m3_item_ids: Vec<i64> = normal_markers[1]["itemList"]
        .as_array()
        .expect("m3 itemList")
        .iter()
        .filter_map(|it| it["itemId"].as_i64())
        .collect();
    assert_eq!(
        m3_item_ids,
        vec![100, 200],
        "marker_doc itemList must be sorted by itemId asc"
    );

    // 验证 item_doc 档案
    let item_md5s = item_doc::do_list_page_bin_md5(map, stub_auth(), serde_json::json!({}))
        .await
        .expect("item_doc md5 list")
        .data
        .expect("item_doc md5 data");
    assert_eq!(item_md5s.len(), 1, "only NORMAL item group exists");
    let item_bin = item_doc::do_list_page_bin(map, stub_auth(), item_md5s[0].md5.clone())
        .await
        .expect("item_doc normal bin");
    let mut item_json = String::new();
    std::io::Read::read_to_string(
        &mut flate2::read::GzDecoder::new(&item_bin[..]),
        &mut item_json,
    )
    .expect("gunzip item_doc");
    let item_vos: Vec<serde_json::Value> =
        serde_json::from_str(&item_json).expect("parse item_doc json");
    let item100 = item_vos
        .iter()
        .find(|v| v["id"].as_i64() == Some(100))
        .expect("item 100 in item_doc");
    assert_eq!(
        item100["count"].as_i64(),
        Some(2),
        "NORMAL item count must only sum NORMAL bucket (2), not Hidden (7)"
    );
    let type_ids: Vec<i64> = item100["typeIdList"]
        .as_array()
        .expect("typeIdList")
        .iter()
        .filter_map(|v| v.as_i64())
        .collect();
    assert_eq!(
        type_ids,
        vec![10, 50],
        "item_doc typeIdList must be sorted asc"
    );

    // 2. icon_doc 11 字段 schema 断言
    let icon_am = icon_model::ActiveModel {
        id: Set(501),
        version: Set(2),
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(1)),
        updater_id: Set(Some(2)),
        del_flag: Set(false),
        tag: Set("S3IconTag".into()),
        description: Set("S3IconDesc".into()),
        url: Set("https://example.com/s3.png".into()),
        url_variants: Set(Some(
            serde_json::json!({"1x": "https://example.com/s3.png"}),
        )),
    };
    icon_model::Entity::insert(icon_am)
        .exec(db)
        .await
        .expect("seed s3 icon");
    let icon_bin = icon_doc::do_all_bin(map, stub_auth())
        .await
        .expect("icon_doc all_bin");
    let mut icon_json = String::new();
    std::io::Read::read_to_string(
        &mut flate2::read::GzDecoder::new(&icon_bin[..]),
        &mut icon_json,
    )
    .expect("gunzip icon_doc");
    let icon_vos: Vec<serde_json::Value> =
        serde_json::from_str(&icon_json).expect("parse icon_doc json");
    assert_eq!(icon_vos.len(), 1);
    let icon_obj = icon_vos[0].as_object().expect("icon object");
    assert!(icon_obj.get("name").is_none(), "must not emit legacy name");
    assert_eq!(
        icon_obj.get("tag").and_then(|v| v.as_str()),
        Some("S3IconTag")
    );
    assert_eq!(
        icon_obj.len(),
        11,
        "IconDocVo must have 11 Java IconVo fields"
    );

    // 3. score scope 校验 + 6 字段 SysUserSmallVo（含已软删用户）断言
    // 查询窗口与夹具都钉在固定的历史日（2026-06-15，+08:00 日历日），不依赖
    // 运行时刻：若用 now-1h 之类的相对时间，在本地时间 00:00–01:00 之间运行
    // 时夹具会落到前一天的桶里，被窗口过滤掉。
    use chrono::TimeZone;
    let shanghai = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let day_ms = shanghai
        .with_ymd_and_hms(2026, 6, 15, 12, 0, 0)
        .unwrap()
        .timestamp_millis() as f64;
    // 桶边界与 Java 一致：该日的 00:00:00 与 23:59:59（+08:00），存为 UTC。
    let span_start = shanghai
        .with_ymd_and_hms(2026, 6, 15, 0, 0, 0)
        .unwrap()
        .naive_utc();
    let span_end = shanghai
        .with_ymd_and_hms(2026, 6, 15, 23, 59, 59)
        .unwrap()
        .naive_utc();

    // 给「未知 scope 不生成」配上可失败的前置数据：窗口内的一条点位历史、一个
    // 新建点位，以及该 scope 下已存在的一行统计。没有它们，generate 会在查不到
    // 任何点位时提前返回，把 scope 守卫删掉这条断言也不会变红。
    let window_time = shanghai
        .with_ymd_and_hms(2026, 6, 15, 8, 0, 0)
        .unwrap()
        .naive_utc();
    seed_snapshot_marker(db, window_time, 5, 1, HiddenFlag::Visible)
        .await
        .expect("seed marker inside the score window");
    history_model::Entity::insert(history_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(window_time),
        update_time: Set(None),
        creator_id: Set(Some(901)),
        updater_id: Set(None),
        del_flag: Set(false),
        content: Set(r#"{"markerTitle":"a","content":"b"}"#.to_string()),
        md5: Set(None),
        t_id: Set(5),
        history_type: Set(Some(HistoryOperationType::Position)),
        ipv4: Set(None),
        edit_type: Set(HistoryEditType::Modified),
    })
    .exec(db)
    .await
    .expect("seed history inside the score window");
    score_stat_model::Entity::insert(score_stat_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(Some(1)),
        updater_id: Set(None),
        del_flag: Set(false),
        scope: Set("UNKNOWN_SCOPE".into()),
        span: Set("DAY".into()),
        span_start_time: Set(span_start),
        span_end_time: Set(span_end),
        user_id: Set(Some(999)),
        content: Set(Some(serde_json::json!({"fields": {}, "chars": {}}))),
    })
    .exec(db)
    .await
    .expect("seed unknown-scope score_stat");

    score_fns::do_generate_score(
        map,
        stub_auth(),
        Some(day_ms),
        Some(day_ms),
        Some("UNKNOWN_SCOPE".into()),
        Some("DAY"),
    )
    .await
    .expect("generate with unknown scope should be no-op");
    let stat_rows = score_stat_model::Entity::find_safety()
        .all(db)
        .await
        .expect("query score_stat");
    assert_eq!(
        stat_rows.len(),
        1,
        "unknown scope must neither clear the stored rows nor write new ones"
    );
    assert_eq!(stat_rows[0].scope, "UNKNOWN_SCOPE");
    assert_eq!(stat_rows[0].user_id, Some(999));

    // 写入活跃用户 (901) 与已软删用户 (902)
    for (uid, uname, del_flag, qq, remark) in [
        (901i64, "active_u", false, "111", "active_remark"),
        (902i64, "deleted_u", true, "222", "deleted_remark"),
    ] {
        let am = sys_user_model::ActiveModel {
            id: Set(uid),
            version: Set(1),
            create_time: Set(now),
            update_time: Set(None),
            creator_id: Set(None),
            updater_id: Set(None),
            del_flag: Set(del_flag),
            username: Set(uname.into()),
            password: Set("test-password".into()),
            nickname: Set(Some(format!("nick_{uname}"))),
            qq: Set(Some(qq.into())),
            phone: Set(Some("13800000000".into())),
            logo: Set(Some("https://example.com/a.png".into())),
            role_id: Set(SystemUserRole::MapUser),
            remark: Set(Some(remark.into())),
            access_policy: Set(None),
        };
        sys_user_model::Entity::insert(am)
            .exec(db)
            .await
            .expect("seed score user");
    }

    // 写入 3 条 score_stat（活跃用户 901、已软删用户 902、不存在用户 999）。
    for uid in [901i64, 902i64, 999i64] {
        let am = score_stat_model::ActiveModel {
            id: NotSet,
            version: Set(1),
            create_time: Set(now),
            update_time: Set(None),
            creator_id: Set(Some(1)),
            updater_id: Set(None),
            del_flag: Set(false),
            scope: Set("PUNCTUATE".into()),
            span: Set("DAY".into()),
            span_start_time: Set(span_start),
            span_end_time: Set(span_end),
            user_id: Set(Some(uid)),
            content: Set(Some(serde_json::json!({
                "fields": {"markerTitle": 1},
                "chars": {"markerTitle": 3}
            }))),
        };
        score_stat_model::Entity::insert(am)
            .exec(db)
            .await
            .expect("seed score_stat");
    }

    // 未知 scope 查询直接返回空数组
    let unknown_data = score_fns::do_get_score_data(
        map,
        stub_auth(),
        Some(day_ms),
        Some(day_ms),
        Some("UNKNOWN_SCOPE".into()),
        Some("DAY"),
    )
    .await
    .expect("score data unknown scope")
    .data
    .expect("score data payload");
    assert_eq!(unknown_data.as_array().unwrap().len(), 0);

    // PUNCTUATE 查询：返回 3 行，每行 user 为 6 字段 SysUserSmallVo
    let score_data = score_fns::do_get_score_data(
        map,
        stub_auth(),
        Some(day_ms),
        Some(day_ms),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("score data punctuate")
    .data
    .expect("score data payload");
    let rows = score_data.as_array().expect("score rows array");
    assert_eq!(rows.len(), 3);
    for row in rows {
        let u = row["user"].as_object().expect("user object");
        assert_eq!(u.len(), 6, "SysUserSmallVo must have 6 fields");
        for k in ["username", "nickname", "qq", "phone", "logo", "remark"] {
            assert!(u.contains_key(k), "missing key {k} in score user");
        }
    }
    let row_902 = rows
        .iter()
        .find(|r| r["userId"].as_i64() == Some(902))
        .expect("row for soft-deleted user 902");
    assert_eq!(
        row_902["user"]["username"].as_str(),
        Some("deleted_u"),
        "soft-deleted user must still be resolved"
    );
    assert_eq!(row_902["user"]["remark"].as_str(), Some("deleted_remark"));
    let row_999 = rows
        .iter()
        .find(|r| r["userId"].as_i64() == Some(999))
        .expect("row for missing user 999");
    assert!(row_999["user"]["username"].is_null());

    // ── score_stat 的审计字段与真实外键 ──────────────────────────────────────
    // 上面的夹具都建在去掉外键的表上；这里把 score_stat 按实体原样重建（带
    // `fk-score_stat-creator_id` / `fk-score_stat-updater_id`）。生成时审计字段
    // 记的是生成者（Java `getScoreData` 的 operatorId），`user_id` 才是贡献者：
    // 窗口里有 creator 为空的点位（归到用户 0），把贡献者写进 creator_id 会撞外键。
    let ddl = {
        let schema = Schema::new(sea_orm::DbBackend::Postgres);
        let stmt: TableCreateStatement = schema.create_table_from_entity(score_stat_model::Entity);
        stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder)
    };
    assert!(
        ddl.contains("fk-score_stat-creator_id"),
        "score_stat DDL must carry the creator foreign key: {ddl}"
    );
    db.execute_unprepared("DROP TABLE IF EXISTS score_stat CASCADE")
        .await
        .expect("drop score_stat");
    db.execute_unprepared(&ddl)
        .await
        .expect("create score_stat with its foreign keys");
    // 生成者（stub_auth 的 id = 1）必须是 sys_user 里真实存在的用户。
    sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        id: Set(1),
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set("score_generator".into()),
        password: Set("test-password".into()),
        nickname: Set(None),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::Admin),
        remark: Set(None),
        access_policy: Set(None),
    })
    .exec(db)
    .await
    .expect("seed the generator user");

    score_fns::do_generate_score(
        map,
        stub_auth(),
        Some(start_ms),
        Some(end_ms),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("score generation must satisfy the score_stat foreign keys");
    let generated = score_stat_model::Entity::find_safety()
        .all(db)
        .await
        .expect("fetch generated score_stat");
    assert!(
        !generated.is_empty(),
        "the markers and histories inside the window produce rows"
    );
    assert!(
        generated
            .iter()
            .all(|r| r.scope == "PUNCTUATE" && r.creator_id == Some(1) && r.updater_id == Some(1)),
        "audit columns record the generator, got {:?}",
        generated
            .iter()
            .map(|r| (r.scope.clone(), r.creator_id, r.updater_id, r.user_id))
            .collect::<Vec<_>>()
    );
    assert!(
        generated.iter().any(|r| r.user_id == Some(0)),
        "contributions without a creator are attributed to user 0, got {:?}",
        generated.iter().map(|r| r.user_id).collect::<Vec<_>>()
    );
}

// ────────────────────────────────────────────────────────────────────────────
// marker_doc::list_diff_snapshot —— 高频差异快照端点的 DB 断言
// ────────────────────────────────────────────────────────────────────────────

/// Seed one snapshot marker row with an explicit id (wire bytes depend on it).
async fn seed_snapshot_marker(
    db: &sea_orm::DatabaseConnection,
    now: chrono::NaiveDateTime,
    id: i64,
    version: i64,
    hidden_flag: HiddenFlag,
) -> anyhow::Result<()> {
    let am = marker_model::ActiveModel {
        id: Set(id),
        version: Set(version),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        marker_stamp: Set(None),
        marker_title: Set(None),
        position: Set("1.0,2.0".into()),
        content: Set(None),
        picture: Set(None),
        marker_creator_id: Set(1),
        picture_creator_id: Set(None),
        video_path: Set(None),
        refresh_time: Set(0),
        hidden_flag: Set(hidden_flag),
        extra: Set(None),
    };
    marker_model::Entity::insert(am).exec(db).await?;
    Ok(())
}

/// Seed one marker_item_link row (optionally soft-deleted).
async fn seed_snapshot_mil(
    db: &sea_orm::DatabaseConnection,
    now: chrono::NaiveDateTime,
    item_id: i64,
    marker_id: i64,
    del_flag: bool,
) -> anyhow::Result<()> {
    let am = mil_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(del_flag),
        item_id: Set(item_id),
        marker_id: Set(marker_id),
        count: Set(1),
    };
    mil_model::Entity::insert(am).exec(db).await?;
    Ok(())
}

/// 地区写路径必须让档案缓存失效。
///
/// `item_doc` / `marker_doc` 的分组键是「area 覆盖后的生效 flag」，而
/// `areaFinalFlagMap` / `areaNonFinalFlagMap` 直接取自地区的 `is_final` /
/// `hidden_flag`。地区新增、更新、级联删除都会改变分组，但 `area.rs` 此前
/// 一次 `invalidate_doc_cache` 都没调，其它副本只能在 TTL（3600s）到期后
/// 才看到新分组。
///
/// 失效的跨副本可见副作用是 Redis 的 `binmd5:epoch` 自增，这里就断言它。
///
/// 隔离：本测试**自建连接映射**，指向一个专用 schema，并把 area / item /
/// marker 等表就地建好。它不读写共享的 `map()`，因此既不依赖另一个测试的
/// 建表顺序，也不会把自己的探针行留在别人的断言里（`item_doc` 的分页数量
/// 断言对地区集合敏感）。
#[tokio::test]
async fn area_writes_invalidate_binary_doc_cache() {
    // 本测试不碰共享 `MAP`：PG 与 Redis 均自持连接（见 `standalone_redis_conn`
    // 的注释——共享池绑定在首个使用者的 tokio runtime 上，跨 runtime 复用
    // 在并行调度下会撞「Tokio context is being shutdown」）。
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!("skipped: set GCS_TEST_DB=1 with a reachable Postgres to run");
        return;
    }
    let Some((redis_client, mut redis)) = standalone_redis_conn().await else {
        return;
    };

    // 专用 schema：与共享 schema 完全隔离。
    let schema = "gcs_invalidate_probe";
    let map = {
        let mut opt =
            sea_orm::ConnectOptions::new(std::env::var("GCS_TEST_URL").unwrap_or_else(|_| {
                let host = std::env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".into());
                let port = std::env::var("DB_PORT").unwrap_or_else(|_| "5432".into());
                let user = std::env::var("DB_USERNAME").unwrap_or_else(|_| "genshin_map".into());
                let pass = std::env::var("DB_PASSWORD").unwrap_or_default();
                let name = std::env::var("DB_DATABASE").unwrap_or_else(|_| "genshin_map".into());
                format!("postgres://{user}:{pass}@{host}:{port}/{name}")
            }));
        opt.set_schema_search_path(schema);
        let db = sea_orm::Database::connect(opt)
            .await
            .expect("connect isolated schema");
        // 先删再建：上一轮中断的运行可能留下同名 schema 与残留表。
        db.execute_unprepared(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
            .await
            .expect("drop stale isolated schema");
        db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
            .await
            .expect("create isolated schema");
        // 同一 Redis（同 host/port/db1，epoch 是跨副本的必须与生产同一份），
        // 但用本测试自己的 client —— 不借用共享 MAP 里绑在别的 runtime 上的池。
        _database::DatabaseConnectionMap {
            pg_conn: db,
            redis_conn: Some(redis_client.clone()),
            minio_conn: None,
        }
    };

    // 只建 area 与其级联涉及的三张表。
    // do_add 会连带写 item_area_public（复制公共物品）与 marker_item_link，
    // 四张表都要就位。
    for stmt in [
        ddl_without_foreign_keys(area_model::Entity),
        ddl_without_foreign_keys(item_model::Entity),
        ddl_without_foreign_keys(iap_model::Entity),
        ddl_without_foreign_keys(mil_model::Entity),
        ddl_without_foreign_keys(marker_model::Entity),
    ] {
        map.pg_conn
            .execute_unprepared(&stmt)
            .await
            .expect("create probe tables");
    }

    let auth = stub_auth_with_role(SystemUserRole::MapManager);
    let epoch_before: Option<i64> = redis::cmd("GET")
        .arg("binmd5:epoch")
        .query_async(&mut redis)
        .await
        .expect("read epoch before area write");

    area_fns::do_add(
        &map,
        auth,
        AreaAddRequest {
            id: None,
            version: None,
            name: Some("Epoch Probe Area".into()),
            code: Some("EPOCH-PROBE".into()),
            content: None,
            icon_id: Some(0),
            icon_tag: None,
            parent_id: Some(-1),
            is_final: None,
            hidden_flag: Some(HiddenFlag::Hidden),
            sort_index: Some(0),
            special_flag: Some(0),
        },
    )
    .await
    .expect("area do_add for epoch probe")
    .data
    .expect("area add payload");

    let epoch_after: Option<i64> = redis::cmd("GET")
        .arg("binmd5:epoch")
        .query_async(&mut redis)
        .await
        .expect("read epoch after area write");
    assert!(
        epoch_after.unwrap_or(0) > epoch_before.unwrap_or(0),
        "area do_add must bump binmd5:epoch ({epoch_before:?} -> {epoch_after:?});          without it every replica keeps serving stale item_doc/marker_doc groups"
    );

    // 收尾：删掉专用 schema（本测试只碰它）。
    map.pg_conn
        .execute_unprepared(&format!(r#"DROP SCHEMA IF EXISTS "{schema}" CASCADE"#))
        .await
        .expect("drop isolated schema");
}
