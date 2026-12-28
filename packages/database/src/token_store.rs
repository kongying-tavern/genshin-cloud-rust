//! 鉴权会话的服务端状态：[`TokenStore`] 端口与两个实现。
//!
//! 后端的 JWT 本身无状态；「登出 / 踢出 / 改密 / 刷新轮换立即生效」靠的是每个
//! access / refresh jti 在服务端有一行状态，**每次鉴权都要求它存在——行不存在
//! 即判定为已吊销**。这里把那组状态操作抽成端口，由 `SESSION_STORE` 选实现：
//!
//! - `pg`（默认）：Kirino 的 PostgreSQL 会话 / 单次凭证存储（`rbac-db-session` + `store-db`），
//!   复用 sea-orm 的 sqlx 连接池，表由本仓库迁移建在业务 schema。PG 本就是必需
//!   组件，所以恒 fail-closed；重启 / 发版不丢会话，多副本天然一致；
//! - `memory`：单进程参考实现（测试 / 本地开发），重启即全员下线。
//!
//! 语义契约（两个实现必须一致，调用方据此写 fail-closed 判定）：
//!
//! - `Ok(None)` **只**表示「确定不存在 / 已吊销」；
//! - `Err` 表示「无法判定存在性」（存储不可达、命令失败），调用方按
//!   [`TokenStore::required`] 决定拒绝还是降级查库；实现绝不能把存储故障折叠成
//!   `Ok(None)`——那会把活会话当成已吊销。

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use uuid::Uuid;

/// 共享的令牌存储句柄（`DatabaseConnectionMap::token_store`）。
pub type SharedTokenStore = Arc<dyn TokenStore>;

/// access / refresh jti 的服务端状态。
#[async_trait]
pub trait TokenStore: Send + Sync + std::fmt::Debug {
    /// 存储无法判定存在性时，调用方是否必须拒绝（fail-closed）。
    fn required(&self) -> bool;

    /// 实现名（日志 / 健康探针）。
    fn kind(&self) -> &'static str;

    /// 健康探针：能到达存储并完成一次最廉价的往返。
    async fn ping(&self) -> Result<()>;

    /// 写入 access 会话：`jti` → 缓存的用户 VO，`ttl` 后过期。
    /// 返回 `false` = 同一 jti 已存在（未覆盖）。
    async fn put_access(
        &self,
        subject_id: i64,
        jti: Uuid,
        payload: &serde_json::Value,
        ttl: Duration,
    ) -> Result<bool>;

    /// 写入 refresh 会话：`jti` → 配对的 access jti，`ttl` 后过期。
    /// 返回 `false` = 同一 jti 已存在（未覆盖）。
    async fn put_refresh(
        &self,
        subject_id: i64,
        jti: Uuid,
        access_jti: Uuid,
        ttl: Duration,
    ) -> Result<bool>;

    /// 读取 access 会话缓存的 VO；`Ok(None)` = 已吊销 / 不存在。
    async fn get_access(&self, subject_id: i64, jti: Uuid) -> Result<Option<serde_json::Value>>;

    /// 原子认领 refresh 会话：恰好一个并发调用者拿到配对的 access jti；
    /// `Ok(None)` = 不存在或已被用过（重放 / 已轮换 / 已吊销）。
    async fn claim_refresh(&self, subject_id: i64, jti: Uuid) -> Result<Option<Uuid>>;

    /// 删除单个 access 会话（登出当前令牌）。
    async fn delete_access(&self, subject_id: i64, jti: Uuid) -> Result<()>;

    /// 吊销该用户的全部会话（登出全部 / 踢人 / 降权 / 改密 / 删号）。
    async fn revoke_all(&self, subject_id: i64) -> Result<()>;

    /// 主体的当前会话版本锚点（从未吊销过 = 0；吊销全部 +1）。
    ///
    /// 用途：DSP 凭证签发时盖戳、校验时判旧（round-13：吊销通道对 CDN 凭证
    /// 生效——降权 / 踢人 / 改密前签发的票据在校验段按已吊销拒绝，不再活到
    /// exp）。
    async fn subject_version(&self, subject_id: i64) -> Result<u64>;

    /// 回收已过期的会话行，返回删除的行数（round-13 P2）。
    ///
    /// 会话行按发签增长（30 分钟节奏的 access + 每次 login/refresh 一条
    /// refresh 凭证），过期行**没有任何读路径会顺手删它**：`get_access` 只做
    /// 过期判断，`claim_refresh` 只在认领时删除；匿名的
    /// `client_credentials` 每次发签更是固定留下两行永不被认领的记录。
    /// 不回收的话 `rbac_sessions` / `oauth_refresh_tokens` 按流量单调增长，
    /// 膨胀最终拖慢鉴权热路径所在的表、vacuum 与备份。由组合根的周期任务
    /// 定期调用；实现走各自的过期索引。默认 no-op：不持有过期行的实现
    /// （测试替身）无需覆盖。
    async fn sweep_expired(&self) -> Result<u64> {
        Ok(0)
    }
}

// ── 进程内实现的键名 ──────────────────────────────────────────────────────
// 沿用历史的 Redis 键形态（`jwt:access:{uid}:{jti}`），撤销全部按前缀匹配。

fn access_key(subject_id: i64, jti: Uuid) -> String {
    format!("jwt:access:{subject_id}:{jti}")
}

fn refresh_key(subject_id: i64, jti: Uuid) -> String {
    format!("jwt:refresh:{subject_id}:{jti}")
}

/// 会话表 DDL（`rbac_sessions` / `kirino_subject_versions` / `oauth_refresh_tokens`
/// 三张表及其索引），`{schema}` 为占位符。迁移 `m20261224_000001` 与运行期预热
/// （[`ensure_session_tables`]）共用这一份，不可能漂移。
///
/// DDL 即 Kirino 的契约：`rbac_sessions` / `kirino_subject_versions` 逐列照抄
/// `kirino::database::db_session` 与其 `pg_test_support::setup_schema`；
/// `oauth_refresh_tokens` 照抄 `DbConsumableStore::ensure_schema`（表名经
/// `with_table` 指定，不与 Kirino 自带的 `kirino_consumables` 混用）。全部
/// `IF NOT EXISTS`，可重复执行。
pub const SESSION_TABLES_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "{schema}"."rbac_sessions" (
    "id"           uuid        NOT NULL,
    "subject_id"   text        NOT NULL,
    "active_roles" jsonb       NOT NULL,
    "context"      jsonb,
    "version"      int8        NOT NULL DEFAULT 0,
    "expires_at"   timestamptz NOT NULL,
    "created_at"   timestamptz NOT NULL DEFAULT now(),
    "updated_at"   timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY ("id")
);
CREATE INDEX IF NOT EXISTS "idx_rbac_sessions_subject" ON "{schema}"."rbac_sessions" ("subject_id");
CREATE INDEX IF NOT EXISTS "idx_rbac_sessions_expires" ON "{schema}"."rbac_sessions" ("expires_at");
CREATE TABLE IF NOT EXISTS "{schema}"."kirino_subject_versions" (
    "subject_id" text        NOT NULL,
    "version"    int8        NOT NULL,
    "updated_at" timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY ("subject_id")
);
CREATE TABLE IF NOT EXISTS "{schema}"."oauth_refresh_tokens" (
    "fingerprint" text        NOT NULL,
    "payload"     jsonb       NOT NULL,
    "expires_at"  int8        NOT NULL,
    "created_at"  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY ("fingerprint")
);
CREATE INDEX IF NOT EXISTS "idx_oauth_refresh_tokens_expires" ON "{schema}"."oauth_refresh_tokens" ("expires_at");
"#;

/// 把 schema 名填进 [`SESSION_TABLES_DDL`]。
pub fn session_tables_ddl(schema: &str) -> String {
    SESSION_TABLES_DDL.replace("{schema}", schema)
}

/// 三张会话表（探测用）。
const SESSION_TABLES: [&str; 3] = [
    "rbac_sessions",
    "kirino_subject_versions",
    "oauth_refresh_tokens",
];

/// 确保三张会话表在业务 schema 里存在（幂等）：
///
/// - 先探测 `information_schema.tables`：三张都在 → 什么都不做。生产路径：
///   表由迁移建好，应用角色可以**不持有 DDL 权限**。
/// - 缺表 → `CREATE SCHEMA IF NOT EXISTS` + 逐条执行 DDL（需要 DDL 权限；
///   CI 真库测试直接 `connect_db_map()` 而不跑迁移、测试 schema 由本函数补建）。
///   Kirino 自带的 `ensure_schema` 不再调用——它无条件发 `CREATE TABLE`，在
///   没有 DDL 权限的生产角色下会失败。
pub async fn ensure_session_tables(pg_conn: &sea_orm::DatabaseConnection) -> Result<()> {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let schema = crate::default_schema();
    // schema 名已经过 default_schema() 的标识符校验，拼进 SQL 字面量是安全的。
    let listed = SESSION_TABLES
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let probe = format!(
        "SELECT count(*)::bigint AS n FROM information_schema.tables \
         WHERE table_schema = '{schema}' AND table_name IN ({listed})"
    );
    let present: i64 = pg_conn
        .query_one_raw(Statement::from_string(DbBackend::Postgres, probe))
        .await
        .context("probe session tables")?
        .ok_or_else(|| anyhow::anyhow!("session table probe returned no row"))?
        .try_get("", "n")
        .context("read session table probe")?;
    if present == SESSION_TABLES.len() as i64 {
        return Ok(());
    }
    let create_schema = format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#);
    pg_conn
        .execute_unprepared(&create_schema)
        .await
        .context("create session schema")?;
    for statement in session_tables_ddl(&schema)
        .split(';')
        .map(str::trim)
        .filter(|statement| !statement.is_empty())
    {
        pg_conn
            .execute_unprepared(statement)
            .await
            .with_context(|| format!("session table DDL failed: {statement}"))?;
    }
    Ok(())
}

// ── PostgreSQL（Kirino）────────────────────────────────────────────────────

/// refresh 会话的表名：`DbConsumableStore` 一个凭证家族一张表，不与 Kirino
/// 自带的 `kirino_consumables` 混用。
pub const REFRESH_TOKENS_TABLE: &str = "oauth_refresh_tokens";

/// refresh 会话停放的载荷：配对的 access jti + 签发时 subject 的会话版本。
/// 版本用于「撤销全部」后拒绝旧 refresh：`end_sessions_and_bump_version` 把
/// subject 版本加一，此后任何带着更旧版本号的 refresh 认领一律视为已吊销——
/// 否则被偷的 refresh token 能在改密后换出一对新 token。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct RefreshPayload {
    access_jti: Uuid,
    version: u64,
}

/// Kirino 的 PostgreSQL 实现。access 会话是 `rbac_sessions` 的一行
/// （`id = jti`、`subject_id = uid`、`context` 放缓存的 VO），refresh 会话是
/// [`REFRESH_TOKENS_TABLE`] 里的一条单次凭证（原子认领 = 一次
/// `DELETE … RETURNING`）。三张表由本仓库迁移建在业务 schema；这里的
/// `ensure_schema` 是幂等预热（咨询锁，多副本同时启动安全），给迁移还没
/// 跑到的部署兜底。
pub struct PgTokenStore {
    sessions: kirino::database::db_session::DbSessionStore,
    refresh: kirino::database::db_consumable::DbConsumableStore<RefreshPayload>,
}

impl std::fmt::Debug for PgTokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PgTokenStore")
            .field("sessions", &self.sessions)
            .field("refresh", &self.refresh)
            .finish()
    }
}

impl PgTokenStore {
    /// 复用业务连接池（sea-orm 的 sqlx `PgPool`），不另开池。建表不在构造函数里：
    /// 由 [`ensure_session_tables`]（迁移已建则只探测、缺表才补建）在构造前完成，
    /// 这样生产应用角色不必持有 DDL 权限。
    pub fn new(pg_conn: &sea_orm::DatabaseConnection) -> Result<Self> {
        use kirino::database::{db_consumable::DbConsumableStore, db_session::DbSessionStore};

        let executor =
            lacrymira_pg::PgExecutor::new(pg_conn.get_postgres_connection_pool().clone());
        let sessions = DbSessionStore::new(executor.clone());
        let refresh = DbConsumableStore::with_table(executor.clone(), REFRESH_TOKENS_TABLE)
            .context("refresh token table name rejected")?;
        Ok(Self { sessions, refresh })
    }

    /// subject 当前的会话版本（`kirino_subject_versions` 锚点；从未撤销过 = 0）。
    async fn current_version(&self, subject_id: i64) -> Result<u64> {
        use kirino::rbac::store::persistence::PersistentSessionStore;

        Ok(self
            .sessions
            .load_session_metadata(&subject_id.to_string())
            .await
            .context("read session version anchor failed")?
            .map(|row| row.version)
            .unwrap_or(0))
    }
}

#[async_trait]
impl TokenStore for PgTokenStore {
    fn required(&self) -> bool {
        // PG 是必需组件：存储不可达 = 无法鉴权，没有降级空间。
        true
    }

    fn kind(&self) -> &'static str {
        "pg"
    }

    async fn ping(&self) -> Result<()> {
        self.current_version(0).await.map(|_| ())
    }

    async fn put_access(
        &self,
        subject_id: i64,
        jti: Uuid,
        payload: &serde_json::Value,
        ttl: Duration,
    ) -> Result<bool> {
        use kirino::rbac::store::persistence::{PersistentSessionStore, SessionRow};

        if self
            .sessions
            .load_session(jti)
            .await
            .context("probe existing session failed")?
            .is_some()
        {
            return Ok(false);
        }
        let now = chrono::Utc::now();
        let version = self.current_version(subject_id).await?;
        let row = SessionRow {
            id: jti,
            subject_id: subject_id.to_string(),
            active_roles: Vec::new(),
            context: Some(serde_json::json!({ "kind": "access", "vo": payload })),
            version,
            expires_at: now + chrono::Duration::from_std(ttl).context("ttl out of range")?,
            created_at: now,
        };
        self.sessions
            .save_session(&row)
            .await
            .context("save access session failed")?;
        // TOCTOU 收紧（round-13）：读到旧锚点 → 吊销事务提交 → 本行带着旧版本
        // 落库的窗口。保存后复检锚点；已推进则删掉本行并报错——签发路径按
        // fail-closed 把本次签发整单判负（宁可让用户重登，也不留一张带着
        // 旧版本、`get_access` 又不校验版本的活会话）。
        if self.current_version(subject_id).await? > version {
            use kirino::rbac::store::persistence::PersistentSessionStore as _;
            let _ = self.sessions.delete_session(jti).await;
            return Err(anyhow::anyhow!(
                "subject version advanced during session save; issuance aborted"
            ));
        }
        Ok(true)
    }

    async fn put_refresh(
        &self,
        subject_id: i64,
        jti: Uuid,
        access_jti: Uuid,
        ttl: Duration,
    ) -> Result<bool> {
        use kirino::auth::store::ConsumableStore;

        let now = chrono::Utc::now();
        let fingerprint = kirino::auth::store::fingerprint(&jti.to_string());
        let payload = RefreshPayload {
            access_jti,
            version: self.current_version(subject_id).await?,
        };
        let expires_at = now + chrono::Duration::from_std(ttl).context("ttl out of range")?;
        match self
            .refresh
            .put(&fingerprint, payload, expires_at, now)
            .await
        {
            Ok(()) => Ok(true),
            // 同一 jti 仍存活：Kirino 按契约拒绝（Validation），对应「未覆盖」。
            Err(error)
                if matches!(
                    error.downcast_ref::<kirino::error::KirinoError>(),
                    Some(kirino::error::KirinoError::Validation(_))
                ) =>
            {
                Ok(false)
            },
            Err(error) => Err(error).context("park refresh session failed"),
        }
    }

    async fn get_access(&self, subject_id: i64, jti: Uuid) -> Result<Option<serde_json::Value>> {
        use kirino::rbac::store::persistence::PersistentSessionStore;

        let Some(row) = self
            .sessions
            .load_session(jti)
            .await
            .context("load access session failed")?
        else {
            return Ok(None);
        };
        // jti 属于别的用户 / 已过期 / 不是 access 行：一律按已吊销处理，
        // 不给调用方区分（避免探测口径）。
        if row.subject_id != subject_id.to_string() || row.expires_at <= chrono::Utc::now() {
            return Ok(None);
        }
        let is_access = row
            .context
            .as_ref()
            .and_then(|c| c.get("kind"))
            .and_then(serde_json::Value::as_str)
            == Some("access");
        if !is_access {
            return Ok(None);
        }
        Ok(row.context.and_then(|c| c.get("vo").cloned()))
    }

    async fn claim_refresh(&self, subject_id: i64, jti: Uuid) -> Result<Option<Uuid>> {
        use kirino::auth::store::{Claim, ConsumableStore};

        let fingerprint = kirino::auth::store::fingerprint(&jti.to_string());
        match self
            .refresh
            .claim(&fingerprint, chrono::Utc::now())
            .await
            .context("claim refresh session failed")?
        {
            Claim::Won(payload) => {
                // 签发后发生过「撤销全部」（版本已推进）：这次认领按已吊销
                // 处理，凭证已在认领时消耗，不会留下重放窗口。
                if payload.version < self.current_version(subject_id).await? {
                    return Ok(None);
                }
                Ok(Some(payload.access_jti))
            },
            _ => Ok(None),
        }
    }

    async fn delete_access(&self, _subject_id: i64, jti: Uuid) -> Result<()> {
        use kirino::rbac::store::persistence::PersistentSessionStore;

        self.sessions
            .delete_session(jti)
            .await
            .context("delete access session failed")
    }

    async fn revoke_all(&self, subject_id: i64) -> Result<()> {
        use kirino::rbac::store::persistence::PersistentSessionStore;

        let subject = subject_id.to_string();
        let next = self.current_version(subject_id).await? + 1;
        self.sessions
            .end_sessions_and_bump_version(&subject, next)
            .await
            .context("end sessions for subject failed")?;
        Ok(())
    }

    async fn subject_version(&self, subject_id: i64) -> Result<u64> {
        self.current_version(subject_id).await
    }

    async fn sweep_expired(&self) -> Result<u64> {
        use kirino::auth::store::ConsumableStore;
        use kirino::rbac::store::persistence::PersistentSessionStore;

        // 两条 DELETE 都走建表时就位的过期索引（idx_rbac_sessions_expires /
        // idx_oauth_refresh_tokens_expires）；会话表的 SQL 不带 schema 限定，
        // 与其余 kirino 会话操作一致地落在连接的 search_path 上。
        let sessions = self
            .sessions
            .cleanup_expired()
            .await
            .context("sweep expired access sessions failed")? as u64;
        let refresh = self
            .refresh
            .sweep(chrono::Utc::now())
            .await
            .context("sweep expired refresh tokens failed")?;
        Ok(sessions.saturating_add(refresh))
    }
}

// ── 未配置（测试专用）─────────────────────────────────────────────────────

/// 「没有配置任何后端」的存储：所有操作返回 `Err`（无法判定存在性）且非
/// `required`，调用方因此走降级分支（`oauth_parse_token` 退回 JWT 签名 +
/// 库内用户；刷新不轮换）。**仅供测试**复现「存储未配置」的历史降级语义——
/// 生产下 `SESSION_STORE` 恒为 `pg`，没有未配置状态。
#[derive(Debug, Clone, Copy, Default)]
pub struct UnconfiguredTokenStore;

#[async_trait]
impl TokenStore for UnconfiguredTokenStore {
    fn required(&self) -> bool {
        false
    }

    fn kind(&self) -> &'static str {
        "unconfigured"
    }

    async fn ping(&self) -> Result<()> {
        Err(anyhow::anyhow!("session store is not configured"))
    }

    async fn put_access(
        &self,
        _subject_id: i64,
        _jti: Uuid,
        _payload: &serde_json::Value,
        _ttl: Duration,
    ) -> Result<bool> {
        Err(anyhow::anyhow!("session store is not configured"))
    }

    async fn put_refresh(
        &self,
        _subject_id: i64,
        _jti: Uuid,
        _access_jti: Uuid,
        _ttl: Duration,
    ) -> Result<bool> {
        Err(anyhow::anyhow!("session store is not configured"))
    }

    async fn get_access(&self, _subject_id: i64, _jti: Uuid) -> Result<Option<serde_json::Value>> {
        Err(anyhow::anyhow!("session store is not configured"))
    }

    async fn claim_refresh(&self, _subject_id: i64, _jti: Uuid) -> Result<Option<Uuid>> {
        Err(anyhow::anyhow!("session store is not configured"))
    }

    async fn delete_access(&self, _subject_id: i64, _jti: Uuid) -> Result<()> {
        Err(anyhow::anyhow!("session store is not configured"))
    }

    async fn revoke_all(&self, _subject_id: i64) -> Result<()> {
        Err(anyhow::anyhow!("session store is not configured"))
    }

    async fn subject_version(&self, _subject_id: i64) -> Result<u64> {
        Err(anyhow::anyhow!("session store is not configured"))
    }
}
// ── 进程内参考实现 ─────────────────────────────────────────────────────────

/// 条目上限：过期即删，到顶先清扫，仍满则拒绝**新**写入（不淘汰活凭证——
/// 淘汰活会话等于随机吊销）。只用于测试 / 单进程开发。
const MEMORY_CAP: usize = 10_000;

struct MemoryEntry {
    value: serde_json::Value,
    expires_at: Instant,
}

/// 单进程实现：`HashMap` + 互斥锁，`claim_refresh` 在锁内取走，天然原子。
pub struct InMemoryTokenStore {
    entries: Mutex<HashMap<String, MemoryEntry>>,
    /// 会话版本锚点：revoke_all 递增，与 PG 的 `kirino_subject_versions` 同语义
    /// （粒度是全局而非按主体，但吊销判定语义一致：旧版本凭证一律拒绝）。
    version_anchor: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for InMemoryTokenStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InMemoryTokenStore")
            .field("entries", &self.lock().len())
            .finish()
    }
}

impl Default for InMemoryTokenStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryTokenStore {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            version_anchor: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, MemoryEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn put(&self, key: String, value: serde_json::Value, ttl: Duration) -> bool {
        let mut map = self.lock();
        let now = Instant::now();
        map.retain(|_, entry| entry.expires_at > now);
        if map.contains_key(&key) {
            return false;
        }
        if map.len() >= MEMORY_CAP {
            tracing::warn!(target: "token_store::memory", "session store is full; refusing a new entry");
            return false;
        }
        map.insert(
            key,
            MemoryEntry {
                value,
                expires_at: now + ttl,
            },
        );
        true
    }
}

#[async_trait]
impl TokenStore for InMemoryTokenStore {
    fn required(&self) -> bool {
        false
    }

    fn kind(&self) -> &'static str {
        "memory"
    }

    async fn ping(&self) -> Result<()> {
        Ok(())
    }

    async fn put_access(
        &self,
        subject_id: i64,
        jti: Uuid,
        payload: &serde_json::Value,
        ttl: Duration,
    ) -> Result<bool> {
        Ok(self.put(access_key(subject_id, jti), payload.clone(), ttl))
    }

    async fn put_refresh(
        &self,
        subject_id: i64,
        jti: Uuid,
        access_jti: Uuid,
        ttl: Duration,
    ) -> Result<bool> {
        Ok(self.put(
            refresh_key(subject_id, jti),
            serde_json::Value::String(access_jti.to_string()),
            ttl,
        ))
    }

    async fn get_access(&self, subject_id: i64, jti: Uuid) -> Result<Option<serde_json::Value>> {
        let map = self.lock();
        Ok(map
            .get(&access_key(subject_id, jti))
            .filter(|entry| entry.expires_at > Instant::now())
            .map(|entry| entry.value.clone()))
    }

    async fn claim_refresh(&self, subject_id: i64, jti: Uuid) -> Result<Option<Uuid>> {
        let mut map = self.lock();
        let key = refresh_key(subject_id, jti);
        let live = map
            .get(&key)
            .is_some_and(|entry| entry.expires_at > Instant::now());
        if !live {
            map.remove(&key);
            return Ok(None);
        }
        let Some(entry) = map.remove(&key) else {
            return Ok(None);
        };
        Ok(entry
            .value
            .as_str()
            .and_then(|raw| raw.parse::<Uuid>().ok()))
    }

    async fn delete_access(&self, subject_id: i64, jti: Uuid) -> Result<()> {
        self.lock().remove(&access_key(subject_id, jti));
        Ok(())
    }

    async fn revoke_all(&self, subject_id: i64) -> Result<()> {
        let access_prefix = format!("jwt:access:{subject_id}:");
        let refresh_prefix = format!("jwt:refresh:{subject_id}:");
        self.lock()
            .retain(|key, _| !key.starts_with(&access_prefix) && !key.starts_with(&refresh_prefix));
        // 版本锚点推进（与 PG 的 end_sessions_and_bump_version 同语义）：
        // 旧版本签发的 DSP 凭证在校验段按已吊销处理。
        self.version_anchor
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(())
    }

    async fn subject_version(&self, _subject_id: i64) -> Result<u64> {
        Ok(self
            .version_anchor
            .load(std::sync::atomic::Ordering::Acquire))
    }

    async fn sweep_expired(&self) -> Result<u64> {
        let now = Instant::now();
        let mut map = self.lock();
        let before = map.len();
        map.retain(|_, entry| entry.expires_at > now);
        Ok((before - map.len()) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vo() -> serde_json::Value {
        serde_json::json!({"id": 7, "username": "stub"})
    }

    fn ttl() -> Duration {
        Duration::from_secs(600)
    }

    /// 端口契约的参考实现：写入 / 读取 / 认领 / 删除 / 撤销全部，与 Redis
    /// 键值语义逐条对应。`memory` 实现让这套契约无需外部服务即可锁定。
    #[tokio::test]
    async fn memory_store_honours_the_token_store_contract() {
        let store = InMemoryTokenStore::new();
        let (sub, other) = (42, 43);
        let access = Uuid::now_v7();
        let refresh = Uuid::now_v7();

        assert!(store.put_access(sub, access, &vo(), ttl()).await.unwrap());
        // 同一 jti 不覆盖。
        assert!(
            !store
                .put_access(sub, access, &serde_json::json!({}), ttl())
                .await
                .unwrap()
        );
        assert_eq!(store.get_access(sub, access).await.unwrap(), Some(vo()));
        // jti 属于别的 subject：按不存在处理。
        assert_eq!(store.get_access(other, access).await.unwrap(), None);

        assert!(
            store
                .put_refresh(sub, refresh, access, ttl())
                .await
                .unwrap()
        );
        // 原子认领：恰好一次拿到配对的 access jti，再认领即 None。
        assert_eq!(
            store.claim_refresh(sub, refresh).await.unwrap(),
            Some(access)
        );
        assert_eq!(store.claim_refresh(sub, refresh).await.unwrap(), None);

        // 撤销全部：access / refresh 两个前缀一起清，别的用户不受影响。
        let access2 = Uuid::now_v7();
        let refresh2 = Uuid::now_v7();
        let keep = Uuid::now_v7();
        store.put_access(sub, access2, &vo(), ttl()).await.unwrap();
        store
            .put_refresh(sub, refresh2, access2, ttl())
            .await
            .unwrap();
        store.put_access(other, keep, &vo(), ttl()).await.unwrap();
        store.revoke_all(sub).await.unwrap();
        assert_eq!(store.get_access(sub, access2).await.unwrap(), None);
        assert_eq!(store.claim_refresh(sub, refresh2).await.unwrap(), None);
        assert_eq!(store.get_access(other, keep).await.unwrap(), Some(vo()));

        // 单条删除。
        store.delete_access(other, keep).await.unwrap();
        assert_eq!(store.get_access(other, keep).await.unwrap(), None);
    }

    /// 过期即不可见：过期 access 读不到，过期 refresh 认领为 None 且被清掉。
    #[tokio::test]
    async fn memory_store_expires_entries() {
        let store = InMemoryTokenStore::new();
        let (sub, access, refresh) = (1, Uuid::now_v7(), Uuid::now_v7());
        store
            .put_access(sub, access, &vo(), Duration::ZERO)
            .await
            .unwrap();
        store
            .put_refresh(sub, refresh, access, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(store.get_access(sub, access).await.unwrap(), None);
        assert_eq!(store.claim_refresh(sub, refresh).await.unwrap(), None);
        assert!(store.lock().is_empty());
    }
}
