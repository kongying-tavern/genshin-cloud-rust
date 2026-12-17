// sea-orm entity modules follow the `<domain>/<domain>.rs` convention, which
// triggers clippy::module_inception. It is intentional and matches the Java
// package layout, so allow it crate-wide.
#![allow(clippy::module_inception)]

pub mod models;

use anyhow::{Context, Result, anyhow};
use log::{info, warn};
use std::{sync::Arc, time::Duration};

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, TransactionTrait};

#[derive(Debug, Clone)]
pub struct DatabaseConnectionMap {
    pub pg_conn: DatabaseConnection,
    pub redis_conn: Option<RedisPool>,
    pub minio_conn: Option<minio::s3::MinioClient>,
}

/// Redis 连接池（round-7 R-1：连接复用 + 命令超时）。
///
/// 正常路径（启动期可达）持有 [`redis::aio::ConnectionManager`]：进程级复用
/// 同一条多路复用连接（`clone` 只涨引用计数），连接中断后台自动重连；且
/// 管理器对**每条命令**施加 `response_timeout`，黑洞/挂起的对端不再能把
/// 请求线程拖到 60s TimeoutLayer（旧实现每次命令新建裸 TCP 连接、无任何
/// 超时，降级模式永不生效）。
///
/// 降级路径（`REDIS_REQUIRED=false` 且启动期不可达）保留裸
/// [`redis::Client`]：保持旧的「每次命令现连、Redis 恢复后自愈」语义
/// （ConnectionManager 首连失败即无法构造，无法跨过宕机窗口）。
#[derive(Clone)]
pub enum RedisPool {
    Manager(redis::aio::ConnectionManager),
    Client(redis::Client),
}

/// 管理器路径下每条命令的死限（黑洞/慢查询防护上限）。
pub const REDIS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);
/// 管理器建立连接的死限。
pub const REDIS_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// 统一的连接管理器配置：命令响应 3s、建连 2s。
fn redis_pool_config() -> redis::aio::ConnectionManagerConfig {
    redis::aio::ConnectionManagerConfig::new()
        .set_response_timeout(Some(REDIS_RESPONSE_TIMEOUT))
        .set_connection_timeout(Some(REDIS_CONNECT_TIMEOUT))
}

impl RedisPool {
    /// 取一条可执行命令的连接：Manager 路径为廉价的 clone 复用（永不失败）；
    /// Client 路径现建一个连接管理器（Redis 不可达时返回 `None`，由调用方
    /// 走各自的降级分支——语义与旧实现完全一致，Redis 恢复后自愈）。
    pub async fn connection(&self) -> Option<redis::aio::ConnectionManager> {
        match self {
            RedisPool::Manager(manager) => Some(manager.clone()),
            RedisPool::Client(client) => client
                .get_connection_manager_with_config(redis_pool_config())
                .await
                .ok(),
        }
    }
}

impl std::fmt::Debug for RedisPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RedisPool::Manager(_) => f.write_str("RedisPool::Manager"),
            RedisPool::Client(_) => f.write_str("RedisPool::Client"),
        }
    }
}

use once_cell::sync::OnceCell;

pub static DB_CONN: OnceCell<Arc<DatabaseConnectionMap>> = OnceCell::new();

/// 连接 + 写入全局单例，并返回**同一** Arc 供组合根注入 axum State。
///
/// 返回值与 `DB_CONN` 里的实例共享同一连接池（clone 只涨引用计数）：main
/// 把返回的 Arc 喂给 `routes::router(db)`（handler 业务调用经 State 注入），
/// 全局那份供鉴权中间件的非阻塞读取——两条路径不会各建一套连接。纯构造
/// （不写全局）走 [`connect_db_map`]。
pub async fn init_db_conn() -> anyhow::Result<Arc<DatabaseConnectionMap>> {
    let conn_map = Arc::new(connect_db_map().await?);
    DB_CONN
        .set(conn_map.clone())
        .map_err(|_| anyhow!("DB_CONN already initialized"))?;
    Ok(conn_map)
}

/// Resolve the PostgreSQL schema name from the `DB_SCHEMA` env var
/// (default: `genshin_map`). The value must be a bare SQL identifier —
/// anything else falls back to the default with a warning so a hostile
/// env value can never smuggle SQL through the connection `search_path`.
pub fn default_schema() -> String {
    let schema = match std::env::var("DB_SCHEMA") {
        Ok(s) if is_valid_schema_name(&s) => s,
        Ok(s) => {
            warn!("DB_SCHEMA '{s}' is not a valid SQL identifier, falling back to 'genshin_map'");
            "genshin_map".into()
        },
        Err(_) => "genshin_map".into(),
    };
    assert_safe_test_schema(&schema);
    schema
}

/// 测试库门禁（round-9 P2，round-10 N-07 收口）：`*_db` 测试会
/// `DROP TABLE … CASCADE` 再重建表，而它们只认 `GCS_TEST_DB` 这个开关（任意值
/// 都算开）——于是 `DB_SCHEMA=public`、或把库指向共享 schema 时，测试会直接删
/// 真实表。这里在解析 schema 的统一入口加三道保护，仅在 `GCS_TEST_DB` 已设置
///（即测试进程）时生效：
///
/// - 拒绝 `public`（PG 默认 schema，几乎不可能是专用测试库）；
/// - **要求 schema 前缀是 `gcs_test` 或 `migchain`**（round-10 N-07）：只挡
///   `public` 是不够的——`DB_SCHEMA` 缺省回退 `genshin_map`，而那是线上共享
///   schema 的名字，本地回环库上跑测试会照删不误。前缀约定把「测试库」变成
///   一个显式声明，而不是靠运气；
/// - 拒绝非回环 `DB_HOST`，除非显式设置 `GCS_TEST_ALLOW_REMOTE=true`。
///
/// 正常生产进程不会设置 `GCS_TEST_DB`，因此不受影响。
fn assert_safe_test_schema(schema: &str) {
    if std::env::var("GCS_TEST_DB").is_err() {
        return;
    }
    let host = std::env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let allow_remote = std::env::var("GCS_TEST_ALLOW_REMOTE")
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if let Err(message) = check_test_database_target(schema, &host, allow_remote) {
        panic!("{message}");
    }
}

/// [`assert_safe_test_schema`] 的纯判定部分（可单测）：返回 `Err(文案)` 表示
/// 目标库不安全。三条规则见 [`assert_safe_test_schema`] 的文档。
fn check_test_database_target(schema: &str, host: &str, allow_remote: bool) -> Result<(), String> {
    if schema == "public" {
        return Err(
            "refusing to run DB tests against the `public` schema: tests DROP and recreate tables; set DB_SCHEMA to a dedicated test schema".into(),
        );
    }
    // 前缀白名单：CI 与本地约定好的专用 schema 前缀。`migchain` 给迁移链测试
    // 用（它需要建一个临时 schema 跑 up/down），`gcs_test` 给其余 `*_db` 测试。
    if !(schema.starts_with("gcs_test") || schema.starts_with("migchain")) {
        return Err(format!(
            "refusing to run DB tests against schema {schema:?}: the schema name must start with `gcs_test` or `migchain` so a mis-set DB_SCHEMA cannot DROP a real schema"
        ));
    }
    if !(is_loopback_host(host) || allow_remote) {
        return Err(format!(
            "refusing to run DB tests against non-loopback DB_HOST {host:?}: tests DROP and recreate tables (set GCS_TEST_ALLOW_REMOTE=true to override)"
        ));
    }
    Ok(())
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn is_valid_schema_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {},
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Percent-encode a URL component (username / password / database name) so
/// credentials containing reserved characters (`@`, `:`, `/`, `#`, `?`,
/// `%`, spaces …) can't break — or smuggle extra components into — the
/// connection URL built from env vars. Both sqlx and the redis crate
/// percent-decode these components while parsing, and every unreserved
/// character encodes to itself, so already-safe values are unchanged.
pub fn encode_url_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            },
            _ => {
                out.push('%');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            },
        }
    }
    out
}

/// `DB_HOST` 的缺省值。
///
/// 用 `127.0.0.1` 而不是 `localhost`：Windows 上 `localhost` 先解析成 `::1`，
/// 而 Docker Desktop 发布的端口常常只监听 IPv4，连 `[::1]:5432` 不是被拒绝
/// 而是一直挂起；sqlx 的 `connect_timeout` 是整次建连的总预算，等不到回退到
/// IPv4 就超时失败。
fn default_db_host() -> String {
    std::env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".into())
}

/// `REDIS_HOST` 的缺省值，理由同 [`default_db_host`]。
fn default_redis_host() -> String {
    std::env::var("REDIS_HOST").unwrap_or_else(|_| "127.0.0.1".into())
}

/// 面向 CLI 工具（init_db / _migration CLI）的单用途 Postgres 连接。
///
/// 与 [`connect_db_map`] 的差异：不做连接池调优、不碰 Redis/MinIO——初始化
/// 与迁移工具只需要一条能执行 DDL 的连接。URL 组装（`DB_*` env、凭据
/// percent-encode）与 `search_path` 绑定（schema 名经 [`default_schema`]
/// 校验回退）和主服务/init_db 完全同源，此前 init_db 自建连接的那份逻辑
/// 收拢到这里，不再两处抄写。连接成功后立即 `CREATE SCHEMA IF NOT
/// EXISTS`——两个调用方都需要 schema 先于建表存在，全新实例可一次跑到
/// 底。
pub async fn connect_standalone_pg() -> Result<DatabaseConnection> {
    let db_port = std::env::var("DB_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(5432);
    let url = format!(
        "postgres://{}:{}@{}:{}/{}",
        encode_url_component(&std::env::var("DB_USERNAME").unwrap_or("genshin_map".into())),
        encode_url_component(&std::env::var("DB_PASSWORD").unwrap_or_default()),
        default_db_host(),
        db_port,
        encode_url_component(
            &std::env::var("DB_DATABASE").unwrap_or_else(|_| "genshin_map".into())
        ),
    );
    // 实体不带 schema 限定；未限定的 DDL/查询经连接 `search_path` 落进
    // 配置的 schema（与主服务一致）。
    let mut opt = ConnectOptions::new(url);
    opt.set_schema_search_path(default_schema());
    let db = Database::connect(opt).await.with_context(|| {
        // Never put `url` (which carries the percent-encoded password) into an
        // error context that may be printed to stdout/CI/deploy logs.
        format!(
            "connect to Postgres {}:{}/{}",
            default_db_host(),
            db_port,
            std::env::var("DB_DATABASE").unwrap_or_else(|_| "genshin_map".into())
        )
    })?;

    let schema = default_schema();
    // `CREATE SCHEMA IF NOT EXISTS` is still racy: two sessions can both miss
    // the catalog lookup and one then trips `pg_namespace_nspname_index`.
    // Take a transaction-scoped advisory lock keyed on the schema name so
    // concurrent test binaries (and concurrent tests in one binary) serialise.
    let txn = db.begin().await.context("begin schema txn")?;
    txn.execute_unprepared(&format!(
        "SELECT pg_advisory_xact_lock(hashtext('gcs:create_schema:{schema}'))"
    ))
    .await
    .context("advisory lock for schema creation")?;
    txn.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await
        .context("create schema")?;
    txn.commit().await.context("commit schema txn")?;
    Ok(db)
}

/// 构建一份自持的连接映射（Postgres 必需，Redis / MinIO 可选降级）。
///
/// 纯构造器：只读环境变量并建立连接，**不写入全局 `DB_CONN`**——供测试与
/// 工具自持实例（测试隔离 / 故障注入不依赖全局单例）。需要全局单例语义的
/// 启动路径走 [`init_db_conn`]（连接 + 写入全局），二者共用本实现。
/// 返回裸 [`DatabaseConnectionMap`]，是否包 `Arc` 由调用方决定。
pub async fn connect_db_map() -> Result<DatabaseConnectionMap> {
    // ── Postgres (required — startup fails if unreachable) ─────────────────
    let pg_conn = {
        let db_port = match std::env::var("DB_PORT") {
            Ok(v) => v
                .parse::<u16>()
                .map_err(|e| anyhow!("Invalid DB_PORT '{v}': {e}"))?,
            Err(_) => 5432,
        };
        // Credentials are percent-encoded so reserved characters in the
        // password can't break the URL; sqlx decodes them while parsing.
        let mut opt = ConnectOptions::new(format!(
            "postgres://{}:{}@{}:{}/{}",
            encode_url_component(&std::env::var("DB_USERNAME").unwrap_or("genshin_map".into())),
            encode_url_component(&std::env::var("DB_PASSWORD").unwrap_or("".into())),
            default_db_host(),
            db_port,
            encode_url_component(&std::env::var("DB_DATABASE").unwrap_or("genshin_map".into())),
        ));
        opt.max_connections(100)
            .min_connections(5)
            .connect_timeout(Duration::from_secs(8))
            .acquire_timeout(Duration::from_secs(8))
            // idle/lifetime in minutes, not seconds — an 8s max_lifetime would
            // recycle every connection constantly under any load.
            .idle_timeout(Duration::from_secs(60))
            .max_lifetime(Duration::from_secs(30 * 60))
            // SQL 日志（round-8 P2-04）：逐条语句日志默认关闭；显式开启
            // （`SQLX_STATE_LOGGING=1`）时也只到 Debug——绝不回到 Info，语句
            // 摘要连同绑定参数会把账号 / 存档等表的数据镜像进容器日志。慢语句
            // （≥ 1s）固定在 Warn：这是生产唯一值得保留的 SQL 信号，且只在
            // 真正慢时出现。
            .sqlx_logging(true)
            .sqlx_logging_level(if _utils::env_flags::env_flag("SQLX_STATE_LOGGING") {
                log::LevelFilter::Debug
            } else {
                log::LevelFilter::Off
            })
            .sqlx_slow_statements_logging_settings(log::LevelFilter::Warn, Duration::from_secs(1))
            // Entities carry no schema qualifier; the schema is resolved at
            // runtime through the Postgres `search_path` (DB_SCHEMA env var,
            // default `genshin_map`), applied per pooled connection.
            .set_schema_search_path(default_schema());
        Database::connect(opt).await?
    };
    info!("Postgres is ready");

    // ── Redis (optional — graceful degradation for e2e mode) ──────────────
    let redis_required = _utils::env_flags::env_flag("REDIS_REQUIRED");
    let redis_conn = match redis::Client::open(format!(
        "redis://{}{}@{}:{}/{}",
        encode_url_component(&std::env::var("REDIS_USERNAME").unwrap_or("".into())),
        std::env::var("REDIS_PASSWORD")
            .map(|p| format!(":{}", encode_url_component(&p)))
            .unwrap_or_default(),
        default_redis_host(),
        std::env::var("REDIS_PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(6379),
        1,
    )) {
        Ok(client) => {
            // ConnectionManager：首连成功 → 命令级 response_timeout + 后台自动
            // 重连；首连失败（超时/拒连）→ REDIS_REQUIRED=true fail-closed，
            // 否则降级为裸 Client（每次命令现连，Redis 恢复后自愈）。
            let manager = tokio::time::timeout(
                REDIS_CONNECT_TIMEOUT + Duration::from_secs(2),
                client.get_connection_manager_with_config(redis_pool_config()),
            )
            .await;
            match manager {
                Ok(Ok(m)) => {
                    info!("Redis is ready");
                    Some(RedisPool::Manager(m))
                },
                Ok(Err(e)) if redis_required => {
                    return Err(anyhow!(
                        "Redis is unreachable but REDIS_REQUIRED=true (fail-closed at startup): {e}"
                    ));
                },
                Ok(Err(e)) => {
                    warn!("Redis unreachable; running in degraded mode (per-request connect): {e}");
                    Some(RedisPool::Client(client))
                },
                Err(_) if redis_required => {
                    return Err(anyhow!(
                        "Redis is unreachable but REDIS_REQUIRED=true (fail-closed at startup)"
                    ));
                },
                Err(_) => {
                    warn!("Redis unreachable; running in degraded mode (per-request connect)");
                    Some(RedisPool::Client(client))
                },
            }
        },
        Err(e) => {
            if redis_required {
                return Err(anyhow!("Invalid Redis configuration: {e}"));
            }
            warn!("Redis client configuration failed, running in degraded mode: {e}");
            None
        },
    };

    // ── MinIO (optional — graceful degradation for e2e mode) ───────────────
    let minio_conn = build_minio_conn().await;

    Ok(DatabaseConnectionMap {
        pg_conn,
        redis_conn,
        minio_conn,
    })
}

/// Attempt to build a MinIO client and provision buckets. Returns `None` on
/// any failure (missing env vars, unreachable host, auth error) so the backend
/// can still start for e2e testing without a running MinIO instance.
async fn build_minio_conn() -> Option<minio::s3::MinioClient> {
    use minio::s3::types::S3Api;

    /// MinIO 单次调用的死限（round-7 R-2）：minio crate 内部 reqwest 只设
    /// `pool_idle_timeout`、没有任何请求/连接超时，对端 accepts-but-hangs 时
    /// 启动期建桶会被无限挂起，击穿「MinIO 可跳过」的优雅设计。所有
    /// `send()` 都经由 [`minio_send`] 包一层超时；请求路径（res 上传/探测）
    /// 各自用同一常量包裹。
    const MINIO_CALL_TIMEOUT: Duration = Duration::from_secs(10);

    async fn minio_send<T, E>(
        fut: impl std::future::Future<Output = Result<T, E>>,
    ) -> Result<T, String>
    where
        E: std::fmt::Display,
    {
        match tokio::time::timeout(MINIO_CALL_TIMEOUT, fut).await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!("timed out after {}s", MINIO_CALL_TIMEOUT.as_secs())),
        }
    }

    let access_key = match std::env::var("MINIO_ACCESS_KEY") {
        Ok(v) => v,
        Err(_) => {
            warn!("MINIO_ACCESS_KEY not set, skipping MinIO");
            return None;
        },
    };
    let secret_key = match std::env::var("MINIO_SECRET_KEY") {
        Ok(v) => v,
        Err(_) => {
            warn!("MINIO_SECRET_KEY not set, skipping MinIO");
            return None;
        },
    };

    let base_url = match std::env::var("MINIO_BASE_URL")
        .unwrap_or("http://localhost:9000".into())
        .parse()
    {
        Ok(url) => url,
        Err(e) => {
            warn!("MINIO_BASE_URL parse failed, skipping MinIO: {e}");
            return None;
        },
    };

    let client = match minio::s3::MinioClientBuilder::new(base_url)
        .provider(Some(minio::s3::creds::StaticProvider::new(
            &access_key,
            &secret_key,
            None,
        )))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("MinIO client build failed, skipping MinIO: {e}");
            return None;
        },
    };

    // Ensure buckets exist and set policy.
    for bucket in ["images", "bz2doc"] {
        let exists = match client.bucket_exists(bucket) {
            Ok(builder) => match minio_send(builder.build().send()).await {
                Ok(resp) => resp.exists(),
                Err(e) => {
                    warn!("MinIO bucket_exists failed for '{bucket}', skipping MinIO: {e}");
                    return None;
                },
            },
            Err(e) => {
                warn!("MinIO bucket_exists builder failed for '{bucket}': {e}");
                return None;
            },
        };
        if !exists {
            // The bucket can appear between the existence check and this call
            // (two replicas starting together, or the parallel cases of
            // res_db): once it exists it is provisioned, and the anonymous
            // read policy below is an idempotent PUT.
            let created = match client.create_bucket(bucket) {
                Ok(builder) => minio_send(builder.build().send()).await,
                Err(e) => Err(e.to_string()),
            };
            if let Err(e) = created {
                let exists_now = match client.bucket_exists(bucket) {
                    Ok(builder) => {
                        matches!(minio_send(builder.build().send()).await, Ok(resp) if resp.exists())
                    },
                    Err(_) => false,
                };
                if !exists_now {
                    warn!("MinIO create_bucket '{bucket}' failed: {e}");
                    return None;
                }
                warn!("MinIO bucket '{bucket}' appeared while being created: {e}");
            }
            let config = serde_json::json!({
                "Version": "2012-10-17",
                "Statement": [{
                    "Effect": "Allow",
                    "Principal": {"AWS": ["*"]},
                    "Action": ["s3:GetObject"],
                    "Resource": [format!("arn:aws:s3:::{}/*", bucket)]
                }]
            })
            .to_string();
            match client.put_bucket_policy(bucket) {
                Ok(builder) => {
                    if let Err(e) = minio_send(builder.config(config).build().send()).await {
                        warn!("MinIO put_bucket_policy '{bucket}' failed: {e}");
                        return None;
                    }
                },
                Err(e) => {
                    warn!("MinIO put_bucket_policy builder failed for '{bucket}': {e}");
                    return None;
                },
            }
        }
    }
    info!("MinIO is ready");
    Some(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// round-10 N-07 / N-24：测试库门禁的三条规则。
    #[test]
    fn test_database_guard_rejects_public_shared_and_remote_targets() {
        assert!(check_test_database_target("gcs_test_local", "127.0.0.1", false).is_ok());
        assert!(check_test_database_target("migchain_1_2", "localhost", false).is_ok());
        assert!(check_test_database_target("gcs_test_ci", "10.1.2.3", true).is_ok());

        assert!(check_test_database_target("public", "127.0.0.1", false).is_err());
        assert!(
            check_test_database_target("genshin_map", "127.0.0.1", false).is_err(),
            "the production schema name must never pass the test guard"
        );
        assert!(
            check_test_database_target("gcs_test_local", "10.1.2.3", false).is_err(),
            "non-loopback hosts need an explicit opt-in"
        );
    }

    #[test]
    fn encode_url_component_encodes_reserved_and_keeps_unreserved() {
        assert_eq!(encode_url_component("genshin_map"), "genshin_map");
        assert_eq!(
            encode_url_component("p@ss:w/rd#1?x=%"),
            "p%40ss%3Aw%2Frd%231%3Fx%3D%25"
        );
        assert_eq!(encode_url_component(""), "");
        // Unicode passwords are encoded byte-wise and decode back unchanged.
        assert_eq!(encode_url_component("密码"), "%E5%AF%86%E7%A0%81");
    }
}
