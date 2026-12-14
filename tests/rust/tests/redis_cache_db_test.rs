//! Redis second-level BinaryMD5 cache test (PLAN.md M4 / F10).
//!
//! Gated on `GCS_TEST_DB` (Postgres required / fail-closed when set; skips when
//! unset) and `GCS_TEST_REDIS` (Redis required / fail-closed when set; degrades
//! with an `eprintln!` notice when unset and Redis is unreachable). CI's
//! `DB integration` job provisions Postgres + Redis and sets both
//! `GCS_TEST_DB=1` and `GCS_TEST_REDIS=1`.
//!
//! Verifies the marker-doc result flows through Redis: a compute stores a
//! versioned `binmd5:result:{epoch}:marker:result` key, `invalidate_all`
//! bumps the epoch, and the next compute stores under the new epoch.

use std::sync::Arc;

use redis::AsyncCommands;
use tokio::sync::OnceCell;

use _database::DatabaseConnectionMap;
use _functions::functions::api::{binary_doc, marker_doc};
use _utils::{
    jwt::AuthInfo,
    models::SysUserVO,
    types::{AccessPolicyList, SystemUserRole},
};
use sea_orm::{ConnectionTrait, Schema, sea_query::TableCreateStatement};

/// 自持连接映射：不写 `DB_CONN` 全局（连接注入重构的可测性验收点）。
/// `GCS_TEST_DB` 已设置时连库失败直接 panic（fail-closed），不再静默跳过。
static MAP: OnceCell<Arc<DatabaseConnectionMap>> = OnceCell::const_new();

async fn map() -> Option<&'static DatabaseConnectionMap> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!(
            "skipped: set GCS_TEST_DB=1 (and GCS_TEST_REDIS=1 to require Redis) with \
             Postgres+Redis running (tests/docker/docker-compose.e2e.yml) to run"
        );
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

/// 返回自持映射与一条活 Redis 连接。
///
/// `GCS_TEST_REDIS` 已设置时 Redis 缺失或不可达（连接 / PING 失败）直接 panic
/// （fail-closed）；未设置时打印跳过说明并降级跳过。A PING probe is required
/// because `redis_conn` is `Some` whenever the URL parses, even without a live
/// server behind it.
async fn redis() -> Option<(
    &'static DatabaseConnectionMap,
    redis::aio::MultiplexedConnection,
)> {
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
    Some((map, conn))
}

fn stub_auth() -> AuthInfo {
    let now = chrono::Utc::now();
    AuthInfo {
        info: SysUserVO {
            id: 1,
            username: "stub".into(),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: SystemUserRole::Admin,
            access_policy: AccessPolicyList(vec![]),
            remark: None,
        },
        created_at: now,
        expires_at: now + chrono::Duration::days(1),
    }
}

/// Create the `marker` table (FKs stripped) so the marker-doc pipeline has
/// something to scan. Mirrors `api_db_test::ddl_without_foreign_keys`.
async fn ensure_marker_table(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    use _database::models::marker::marker as marker_model;
    let schema = Schema::new(sea_orm::DbBackend::Postgres);
    let stmt: TableCreateStatement = schema.create_table_from_entity(marker_model::Entity);
    let sql = stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder);
    let stripped = regex_lite::Regex::new(
        r#",(?:\s)*CONSTRAINT "fk-[^"]+" FOREIGN KEY \([^)]+\) REFERENCES (?:"[^"]+"\.)?"[^"]+" \([^)]+\)"#,
    )
    .expect("static regex")
    .replace_all(&sql, "");
    db.execute_unprepared("DROP TABLE IF EXISTS marker CASCADE")
        .await?;
    db.execute_unprepared(&stripped).await?;
    Ok(())
}

#[tokio::test]
async fn marker_result_flows_through_redis_and_invalidate_bumps_epoch() {
    let Some((map, mut r)) = redis().await else {
        return;
    };
    let db = &map.pg_conn;
    ensure_marker_table(db).await.expect("create marker table");

    let auth = stub_auth();

    // 1) First compute stores a versioned key under epoch 1.
    let _: Result<i64, redis::RedisError> = r.del("binmd5:epoch").await;
    let entries1 = marker_doc::do_list_page_bin_md5(map, auth.clone(), serde_json::Value::Null)
        .await
        .expect("first marker md5 list");
    let epoch1: i64 = r.get("binmd5:epoch").await.expect("epoch key exists");
    assert_eq!(epoch1, 1);
    let raw1: Option<String> = r.get("binmd5:result:1:marker:result").await.expect("get");
    assert!(raw1.is_some(), "epoch-1 result must be stored in Redis");
    let stored: serde_json::Value = serde_json::from_str(raw1.as_deref().unwrap()).unwrap();
    let expected_len = entries1.data.as_ref().map_or(0, Vec::len);
    assert_eq!(stored.as_array().map_or(0, Vec::len), expected_len);

    // 2) invalidate_all bumps the epoch; the old key is no longer consulted.
    binary_doc::invalidate_all(map).await;
    let epoch2: i64 = r.get("binmd5:epoch").await.expect("epoch bumped");
    assert_eq!(epoch2, 2, "invalidate_all must bump the Redis epoch");

    // 3) The next request computes + stores under the new epoch.
    let _ = marker_doc::do_list_page_bin_md5(map, auth, serde_json::Value::Null)
        .await
        .expect("second marker md5 list after invalidate");
    let raw2: Option<String> = r.get("binmd5:result:2:marker:result").await.expect("get");
    assert!(
        raw2.is_some(),
        "epoch-2 result must be stored after invalidate"
    );
}
