// sea-orm entity modules follow the `<domain>/<domain>.rs` convention, which
// triggers clippy::module_inception. It is intentional and matches the Java
// package layout, so allow it crate-wide.
#![allow(clippy::module_inception)]

pub mod models;
pub mod token_store;

pub use token_store::{SharedTokenStore, TokenStore};

use anyhow::{Context, Result, anyhow};
use log::{info, warn};
use std::{sync::Arc, time::Duration};

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, TransactionTrait};

#[derive(Debug, Clone)]
pub struct DatabaseConnectionMap {
    pub pg_conn: DatabaseConnection,
    pub minio_conn: Option<minio::s3::MinioClient>,
    /// 鉴权会话的服务端状态（access / refresh jti），每次鉴权必查。
    /// 由 `SESSION_STORE` 选实现，见 [`token_store`]。
    pub token_store: SharedTokenStore,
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
/// connection URL built from env vars. sqlx percent-decodes these components
/// while parsing, and every unreserved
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

/// 面向 CLI 工具（init_db / _migration CLI）的单用途 Postgres 连接。
///
/// 与 [`connect_db_map`] 的差异：不做连接池调优、不碰 MinIO——初始化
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

/// 构建一份自持的连接映射（Postgres 必需，MinIO 可选降级）。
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

    // ── MinIO (optional — graceful degradation for e2e mode) ───────────────
    let minio_conn = build_minio_conn().await;

    // ── 会话存储 ───────────────────────────────────────────────────────────
    let token_store = build_token_store(&pg_conn).await?;

    Ok(DatabaseConnectionMap {
        pg_conn,
        minio_conn,
        token_store,
    })
}

/// `SESSION_STORE` 的取值：`pg`（Kirino 的 PostgreSQL 会话存储，默认）|
/// `memory`（单进程参考实现，测试 / 本地开发）。`redis` 已移除：会话状态只在
/// PostgreSQL，限流与档案缓存只有进程内实现。
pub fn session_store_kind_from_env() -> String {
    std::env::var("SESSION_STORE")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "pg".into())
}

/// 按 `SESSION_STORE` 构造会话存储。`pg` 的失败（会话表探测不到也建不起来、
/// 连接池不可用）直接上抛——PG 本就是必需组件，带着坏掉的会话存储启动等于放行
/// 一切。`pg` 先经 [`token_store::ensure_session_tables`]：迁移已建表时只探测
/// （应用角色无需 DDL 权限），缺表时幂等补建（CI 真库测试 / `init_db` 路径）。
async fn build_token_store(pg_conn: &DatabaseConnection) -> Result<SharedTokenStore> {
    use token_store::{InMemoryTokenStore, PgTokenStore};

    let kind = session_store_kind_from_env();
    let store: SharedTokenStore = match kind.as_str() {
        "pg" | "postgres" => {
            token_store::ensure_session_tables(pg_conn).await?;
            Arc::new(PgTokenStore::new(pg_conn)?)
        },
        "memory" => Arc::new(InMemoryTokenStore::new()),
        other => {
            return Err(anyhow!(
                "Invalid SESSION_STORE '{other}' (expected pg | memory)"
            ));
        },
    };
    info!("Session store is ready ({kind}: {})", store.kind());
    Ok(store)
}

/// 测试用：进程内会话存储——不依赖任何外部服务，端口契约与 PG 实现同语义
/// （`required()` 为 false，但 `memory` 从不「无法判定」，所以不会走降级分支）。
pub fn memory_token_store() -> SharedTokenStore {
    Arc::new(token_store::InMemoryTokenStore::new())
}

/// 测试用：「未配置任何后端」的存储——所有操作「无法判定」且非 required，
/// 调用方走降级分支（JWT 签名 + 库内用户、刷新不轮换）。只用于复现「存储未
/// 配置」的历史降级语义；需要真实会话语义的测试用 [`memory_token_store`] 或
/// 真库的 PG 实现。
pub fn unconfigured_token_store() -> SharedTokenStore {
    Arc::new(token_store::UnconfiguredTokenStore)
}
/// MinIO 单次调用的死限（round-7 R-2）：minio crate 内部 reqwest 只设
/// `pool_idle_timeout`、没有任何请求/连接超时，对端 accepts-but-hangs 时
/// 启动期建桶会被无限挂起，击穿「MinIO 可跳过」的优雅设计。所有
/// `send()` 都经由 [`minio_send`] 包一层超时；请求路径（res 上传/探测）
/// 在 functions 层按同一时长各自包裹。
const MINIO_CALL_TIMEOUT: Duration = Duration::from_secs(10);

async fn minio_send<T, E>(fut: impl std::future::Future<Output = Result<T, E>>) -> Result<T, String>
where
    E: std::fmt::Display,
{
    match tokio::time::timeout(MINIO_CALL_TIMEOUT, fut).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("timed out after {}s", MINIO_CALL_TIMEOUT.as_secs())),
    }
}

/// Attempt to build a MinIO client and provision buckets. Returns `None` on
/// any failure (missing env vars, unreachable host, auth error) so the backend
/// can still start for e2e testing without a running MinIO instance.
///
/// 桶的供给分两步：不存在则建桶并直接挂匿名读策略（失败即跳过 MinIO，
/// 与旧行为一致）；已存在的桶走 [`ensure_anonymous_read_policy`]——只补缺
/// 不覆盖，且任何失败只告警不禁用 MinIO。后一步是迁移场景的关键：按对象
/// 存储的迁移指南先 `mc mirror` 把对象搬到位时，桶在首次启动前就已建好，
/// 旧逻辑「只在建桶时挂策略」会让这类桶一直缺匿名读，图片直链一律 403。
async fn build_minio_conn() -> Option<minio::s3::MinioClient> {
    use minio::s3::types::S3Api;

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
            // 新桶还没有任何策略，直接挂匿名读。
            if let Err(e) = put_anonymous_read_policy(&client, bucket).await {
                warn!("MinIO put_bucket_policy '{bucket}' failed: {e}");
                return None;
            }
        } else {
            // 已存在的桶（含迁移前就建好的）：只补缺、不覆盖；策略层面的任何
            // 失败都只告警——旧逻辑从不触碰已存在桶，上传不能因此回归。
            ensure_anonymous_read_policy(&client, bucket).await;
        }
    }
    info!("MinIO is ready");
    Some(client)
}

/// 桶的匿名读策略：任意主体对桶内**全部**对象 `s3:GetObject`。图片直链
/// `{MINIO_PUBLIC_BASE_URL}/images/<key>` 的可访问性完全依赖它——对象键由
/// 客户端给定、落在桶内任意位置，所以不能收窄到某个前缀。形态与
/// `mc anonymous set download` 生成的策略一致。
fn anonymous_read_policy(bucket: &str) -> serde_json::Value {
    serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Effect": "Allow",
            "Principal": {"AWS": ["*"]},
            "Action": ["s3:GetObject"],
            "Resource": [format!("arn:aws:s3:::{}/*", bucket)]
        }]
    })
}

/// 现有策略是否已授予「任意主体对桶内全部对象的 `s3:GetObject`」。
///
/// 判定口径就是图片直链的真实需求，只认：`Allow` + 通配 Principal
/// （`"*"` / `{"AWS": "*"}` / `{"AWS": ["*"]}`）+ Action 含
/// `s3:GetObject` 或 `s3:*` + Resource 含 `arn:aws:s3:::<bucket>/*`，且
/// **无 Condition**（带条件的放行只对满足条件的请求生效，不是对任意匿名
/// 访客）。满足即视为已就绪；已有策略从不被覆盖，本判定只决定「要不要
/// 补挂 / 要不要告警」，所以不评估显式 `Deny`（Allow + Deny 并存时读会被
/// 拒，但那已是运维写进策略的意图，至多少一条告警）。`Sid` 有无、字段
/// 顺序、字符串/数组形态都不影响。
fn policy_grants_anonymous_get(policy: &serde_json::Value, bucket: &str) -> bool {
    /// 策略字段按「字符串或字符串数组」两种形态展开（S3 两者都允许）。
    fn as_strings(value: Option<&serde_json::Value>) -> Vec<&str> {
        match value {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(items)) => {
                items.iter().filter_map(|v| v.as_str()).collect()
            },
            _ => Vec::new(),
        }
    }

    let statements: Vec<&serde_json::Value> = match policy.get("Statement") {
        Some(serde_json::Value::Array(items)) => items.iter().collect(),
        Some(stmt @ serde_json::Value::Object(_)) => vec![stmt],
        _ => return false,
    };
    let object_arn = format!("arn:aws:s3:::{bucket}/*");
    statements.iter().any(|stmt| {
        let effect_ok = stmt.get("Effect").and_then(|v| v.as_str()) == Some("Allow");
        let principal_ok = match stmt.get("Principal") {
            Some(serde_json::Value::String(p)) => p == "*",
            Some(serde_json::Value::Object(p)) => as_strings(p.get("AWS")).contains(&"*"),
            _ => false,
        };
        let action_ok = as_strings(stmt.get("Action"))
            .iter()
            .any(|a| a.eq_ignore_ascii_case("s3:GetObject") || a.eq_ignore_ascii_case("s3:*"));
        let resource_ok = as_strings(stmt.get("Resource")).contains(&object_arn.as_str());
        let unconditional = stmt.get("Condition").is_none();
        effect_ok && principal_ok && action_ok && resource_ok && unconditional
    })
}

/// 挂匿名读策略（`PutBucketPolicy`，整体替换现有策略）。
async fn put_anonymous_read_policy(
    client: &minio::s3::MinioClient,
    bucket: &str,
) -> Result<(), String> {
    use minio::s3::types::S3Api;

    let config = anonymous_read_policy(bucket).to_string();
    match client.put_bucket_policy(bucket) {
        Ok(builder) => minio_send(builder.config(config).build().send())
            .await
            .map(|_| ()),
        Err(e) => Err(e.to_string()),
    }
}

/// 读现有桶策略：`Ok(None)` = 无策略（含 crate 对 `NoSuchBucketPolicy` 的
/// `{}` 响应体映射），`Ok(Some(policy))` = 非空策略，`Err` = 读不到（凭据没有
/// `s3:GetBucketPolicy`、网络、非法 body）。
async fn read_bucket_policy(
    client: &minio::s3::MinioClient,
    bucket: &str,
) -> Result<Option<serde_json::Value>, String> {
    use minio::s3::types::S3Api;

    let builder = client
        .get_bucket_policy(bucket)
        .map_err(|e| format!("build request: {e}"))?;
    let resp = minio_send(builder.build().send()).await?;
    let text = resp.config().map_err(|e| format!("read body: {e}"))?;
    let policy: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("invalid JSON policy body: {e}"))?;
    Ok(match &policy {
        serde_json::Value::Object(fields) if !fields.is_empty() => Some(policy),
        _ => None,
    })
}

/// 确保已存在的桶上挂着匿名读策略——**只补缺，不覆盖**。
///
/// - 无策略 → 挂上 [`anonymous_read_policy`]（迁移场景：`mc mirror` 先建好的桶）；
/// - 已授予匿名读（[`policy_grants_anonymous_get`]）→ 不动，静默；
/// - 现有策略不授予匿名读（只放行某个前缀、带 Condition、CDN 专用……）→
///   **不覆盖**，`warn!` 提示：那是运维有意设置的访问限制，换成全桶匿名读
///   是安全回归；
/// - 读取失败 → 不盲写（可能覆盖掉看不见的策略），`warn!` 提示。
///
/// 任何失败都只告警、不禁用 MinIO：旧逻辑从不触碰已存在桶，上传不应因策略
/// 权限回归；图片直链若因此 403，告警里写明桶名与原因。
async fn ensure_anonymous_read_policy(client: &minio::s3::MinioClient, bucket: &str) {
    match read_bucket_policy(client, bucket).await {
        Ok(Some(policy)) if policy_grants_anonymous_get(&policy, bucket) => {},
        Ok(Some(_)) => warn!(
            "MinIO bucket {bucket} policy does not grant anonymous object reads; it is left untouched to respect the operator configuration (public image URLs may answer 403); adjust or remove it to let the backend apply the anonymous-read policy"
        ),
        Ok(None) => {
            info!("MinIO bucket {bucket} has no policy; applying the anonymous-read policy");
            if let Err(e) = put_anonymous_read_policy(client, bucket).await {
                warn!("MinIO put_bucket_policy {bucket} failed, leaving the bucket as is: {e}");
            }
        },
        Err(e) => {
            warn!("MinIO bucket {bucket} policy unreadable, leaving it as is: {e}")
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 匿名读策略的形态：与 `mc anonymous set download` 生成的一致，且对本
    /// 桶成立、对别的桶不成立（ARN 带桶名）。
    #[test]
    fn anonymous_read_policy_grants_get_object_on_every_object() {
        let policy = super::anonymous_read_policy("images");
        assert_eq!(
            policy["Statement"][0]["Action"],
            serde_json::json!(["s3:GetObject"])
        );
        assert_eq!(
            policy["Statement"][0]["Resource"],
            serde_json::json!(["arn:aws:s3:::images/*"])
        );
        assert_eq!(
            policy["Statement"][0]["Principal"],
            serde_json::json!({"AWS": ["*"]})
        );
        assert!(super::policy_grants_anonymous_get(&policy, "images"));
        assert!(!super::policy_grants_anonymous_get(&policy, "bz2doc"));
    }

    /// 与匿名读策略语义等价的形态都认可——不覆盖运维手写的等价策略。
    #[test]
    fn policy_grants_anonymous_get_accepts_equivalent_shapes() {
        // 带 Sid、Principal 为 string "*"、Action / Resource 为单字符串。
        let flat = serde_json::json!({
            "Version": "2012-10-17",
            "Statement": [{
                "Sid": "PublicRead",
                "Effect": "Allow",
                "Principal": "*",
                "Action": "s3:GetObject",
                "Resource": "arn:aws:s3:::images/*"
            }]
        });
        assert!(super::policy_grants_anonymous_get(&flat, "images"));
        // Statement 为单对象而非数组；AWS 主体为 "*" 字符串；Action 为 s3:*。
        let single = serde_json::json!({
            "Statement": {
                "Effect": "Allow",
                "Principal": {"AWS": "*"},
                "Action": ["s3:*"],
                "Resource": ["arn:aws:s3:::images/*"]
            }
        });
        assert!(super::policy_grants_anonymous_get(&single, "images"));
        // 多条语句：只要有一条满足即可，其余 Deny / 无关语句不影响判定。
        let multi = serde_json::json!({"Statement": [
            {
                "Effect": "Deny",
                "Principal": "*",
                "Action": "s3:PutObject",
                "Resource": "arn:aws:s3:::images/*"
            },
            {
                "Effect": "Allow",
                "Principal": {"AWS": ["*"]},
                "Action": ["s3:GetObject"],
                "Resource": ["arn:aws:s3:::images/*"]
            }
        ]});
        assert!(super::policy_grants_anonymous_get(&multi, "images"));
    }

    /// 不满足匿名读的策略：只放行某个前缀、带 Condition、Deny、缺字段、非 JSON
    /// ——都视为「未就绪」（会告警，但已有策略从不被覆盖）。
    #[test]
    fn policy_grants_anonymous_get_rejects_insufficient_policies() {
        let prefix_only = serde_json::json!({"Statement": [{
            "Effect": "Allow",
            "Principal": {"AWS": ["*"]},
            "Action": ["s3:GetObject"],
            "Resource": ["arn:aws:s3:::images/public/*"]
        }]});
        assert!(!super::policy_grants_anonymous_get(&prefix_only, "images"));
        let conditional = serde_json::json!({"Statement": [{
            "Effect": "Allow",
            "Principal": {"AWS": ["*"]},
            "Action": ["s3:GetObject"],
            "Resource": ["arn:aws:s3:::images/*"],
            "Condition": {"IpAddress": {"aws:SourceIp": "203.0.113.0/24"}}
        }]});
        assert!(!super::policy_grants_anonymous_get(&conditional, "images"));
        let deny = serde_json::json!({"Statement": [{
            "Effect": "Deny",
            "Principal": {"AWS": ["*"]},
            "Action": ["s3:GetObject"],
            "Resource": ["arn:aws:s3:::images/*"]
        }]});
        assert!(!super::policy_grants_anonymous_get(&deny, "images"));
        // 只放行个别对象（不带 /*）也不算全桶可读。
        let one_object = serde_json::json!({"Statement": [{
            "Effect": "Allow",
            "Principal": {"AWS": ["*"]},
            "Action": ["s3:GetObject"],
            "Resource": ["arn:aws:s3:::images/a.png"]
        }]});
        assert!(!super::policy_grants_anonymous_get(&one_object, "images"));
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"Statement": "x"}),
            serde_json::Value::Null,
        ] {
            assert!(!super::policy_grants_anonymous_get(&bad, "images"));
        }
    }

    /// crate 对 `NoSuchBucketPolicy` 返回 `{}` 响应体；`null` / 空对象同样视为
    /// 无策略。钉住「JSON 形态 → 是否非空」的判定，网络路径由集成测试覆盖。
    #[test]
    fn empty_policy_object_counts_as_no_policy() {
        fn non_empty(policy: &serde_json::Value) -> bool {
            matches!(policy, serde_json::Value::Object(f) if !f.is_empty())
        }
        for body in ["{}", "{ }", "null"] {
            let policy: serde_json::Value = serde_json::from_str(body).expect("valid JSON");
            assert!(!non_empty(&policy), "{body} must read as no policy");
        }
        let policy: serde_json::Value =
            serde_json::from_str(r#"{"Statement":[]}"#).expect("valid JSON");
        assert!(non_empty(&policy));
    }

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
