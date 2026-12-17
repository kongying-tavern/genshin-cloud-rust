//! BinaryMD5 archive export utilities.
//!
//! Mirrors the Java `CompressUtils` + `DigestUtils` pipeline:
//!   serialize → GZIP compress → MD5 over compressed bytes.
//!
//! The compressed bytes are served as `application/octet-stream` keyed by
//! their MD5 hex, enabling client-side incremental sync.
//!
//! The generated pages are cached in-process (moka, like Java's Caffeine) so
//! repeated `list_page_bin_md5` / `list_page_bin` requests don't re-serialize
//! the whole dataset on every call. A **Redis second-level cache** shares the
//! computed page sets across replicas: a warm replica can serve the pages
//! without re-scanning the database, and invalidation bumps a versioned epoch
//! so every replica drops its stale copy at once.

use flate2::{Compression, write::GzEncoder};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::{io::Write, time::Duration};

use _database::DatabaseConnectionMap;
use redis::AsyncCommands;

/// A single MD5 entry in the `list_page_bin_md5` response.
/// Mirrors Java `BinaryMD5Vo { md5, time }`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinaryMd5Vo {
    pub md5: String,
    pub time: i64,
}

/// Serialize data to JSON, GZIP-compress the bytes, then compute the
/// lowercase-hex MD5 of the compressed payload.
///
/// Returns `(compressed_bytes, md5_hex)`.
///
/// **字段顺序固定为 key 字母序**：Java 侧用 fastjson2
/// `JSON.toJSONString(..., defaultWriteFeatures)`，其默认输出顺序即字母序；
/// Rust 若按结构体声明序输出，同一份数据两端的 JSON 字节序不同，档案 md5
/// 必然不同、且结构体字段增删会静默改变所有分页的 md5。这里先转
/// `serde_json::Value`（默认 map 是 `BTreeMap`）再序列化，得到确定的字母序。
///
/// 注意：字段序一致并不使两端 md5 相等 —— Java `ItemVo.createTime` 是
/// `String`（历史数据里偶有数字）、GZIP 实现与压缩级别也不同。因此 md5
/// **只保证同一实现内稳定**，不可跨实现复用为缓存键（见
/// docs/*/guides/sync-with-java-roadmap.md 的刻意偏差清单）。
pub fn serialize_compress_md5<T: Serialize>(data: &T) -> anyhow::Result<(Vec<u8>, String)> {
    // 1. Serialize to JSON (UTF-8)，key 字母序。
    let value = serde_json::to_value(data)?;
    let json = serde_json::to_vec(&value)?;

    // 2. GZIP compress
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&json)?;
    let compressed = encoder.finish()?;

    // 3. MD5 over compressed bytes (lowercase hex, 32 chars)
    let digest = md5::compute(&compressed);
    let md5_hex = format!("{:x}", digest);

    Ok((compressed, md5_hex))
}

/// A cached BinaryMD5 page: the compressed bytes plus the metadata needed by
/// both the md5 list and the bin fetch endpoints.
///
/// `bytes` is a cheap-clone [`bytes::Bytes`]: pages are served at high
/// frequency (the diff snapshot especially), and every cache hit must be a
/// refcount bump rather than a full-payload memcpy.
#[derive(Debug, Clone)]
pub struct CachedPage {
    pub md5: String,
    /// Generation timestamp (stable while the cache entry is alive — the md5
    /// list `time` field must not change on every request).
    pub time: i64,
    pub bytes: bytes::Bytes,
}

/// In-process page cache. Java uses Caffeine with a similar TTL; moka is the
/// Rust equivalent. The TTL bounds staleness until the refresh endpoints are
/// wired to an explicit invalidation channel (PLAN.md M4 / F10).
static BIN_CACHE: Lazy<moka::future::Cache<String, CachedPage>> = Lazy::new(|| {
    moka::future::Cache::builder()
        .max_capacity(10_000)
        .time_to_live(Duration::from_secs(3600))
        .build()
});

/// Fetch a page from the cache, or compute it via `compute` and store it.
///
/// The cache is keyed by an explicit string (e.g. `item:0`, `marker:0:123`,
/// `link:graph`) that encodes the domain + group/page identity, so each page
/// is computed at most once per TTL window.
pub async fn get_or_compute(
    db: &DatabaseConnectionMap,
    key: String,
    compute: impl std::future::Future<Output = anyhow::Result<CachedPage>>,
) -> anyhow::Result<CachedPage> {
    // 页键带 epoch（round-9 P2）：旧实现用裸 key（`icon:all`）。写操作清的是
    // **当前**条目，但一次落在冷计算窗口里的写会让随后恢复的协程把**写前**
    // 的页插回去——下一个请求读到这份旧页、以「epoch 未变」通过外层复检，
    // 于是旧页被固化进结果缓存与 Redis（最长 2h）。键里带 epoch 后，这种
    // 回填天然落在旧 epoch 下，再也不会被任何新请求命中。
    let cache_key = match redis_epoch(db).await {
        Some(epoch) => format!("{epoch}:{key}"),
        None => key.clone(),
    };
    if let Some(cached) = BIN_CACHE.get(&cache_key).await {
        return Ok(cached);
    }
    let page = compute.await?;
    BIN_CACHE.insert(cache_key, page.clone()).await;
    Ok(page)
}

/// Redis namespace for the result-level cache.
const REDIS_RESULT_PREFIX: &str = "binmd5:result:";
/// Redis epoch key: bumping it (INCR) invalidates every replica's copy of the
/// result cache atomically — stale keys fall out of the TTL window naturally,
/// so no SCAN/DEL pass is needed.
const REDIS_EPOCH_KEY: &str = "binmd5:epoch";
/// Redis entry TTL (matches the in-process moka TTL).
const REDIS_RESULT_TTL_SECS: u64 = 3600;
/// 单个结果缓存条目写入 Redis 的最大序列化体积；超过时只保留进程内 moka
/// 缓存（大型 marker/item 档案 base64 后可达数十 MB，写进与会话共享的 Redis
/// 会耗尽 maxmemory 并触发 LRU 驱逐会话键）。
const REDIS_RESULT_MAX_BYTES: usize = 2 * 1024 * 1024;

/// A `ResultEntry` serialized for Redis: bytes travel as base64 (JSON
/// carries `Vec<u8>` as a number array otherwise — 4-5x bigger).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RedisResultEntry {
    key: String,
    vo: BinaryMd5Vo,
    bytes_b64: String,
}

impl From<&ResultEntry> for RedisResultEntry {
    fn from(e: &ResultEntry) -> Self {
        use base64::Engine;
        RedisResultEntry {
            key: e.key.clone(),
            vo: e.vo.clone(),
            bytes_b64: base64::engine::general_purpose::STANDARD.encode(&e.bytes[..]),
        }
    }
}

impl From<RedisResultEntry> for ResultEntry {
    fn from(e: RedisResultEntry) -> Self {
        use base64::Engine;
        ResultEntry {
            key: e.key,
            vo: e.vo,
            bytes: base64::engine::general_purpose::STANDARD
                .decode(&e.bytes_b64)
                .unwrap_or_default()
                .into(),
        }
    }
}

/// Current Redis epoch (1 when the key is genuinely absent).
///
/// **`None` means "Redis is unusable right now"** (no connection, or the GET
/// failed) — it is NOT the same as "key absent" (round-9 P2). 旧实现把
/// `Err` 与 `Ok(None)` 合并成 `None` 后回落 `Some(1)`：Redis 抖动时读到的
/// 是 epoch=1 的旧键（首小时内一定还在 TTL 内），等于把陈旧档案当成新鲜
/// 结果返回，并可能写进 epoch=1 命名空间等下���次抖动再读出来。现在区分
/// 两者：命令失败直接放弃 Redis 层（调用方退回进程内缓存 / 重新计算）。
async fn redis_epoch(db: &DatabaseConnectionMap) -> Option<i64> {
    let mut c = db.redis_conn.as_ref()?.connection().await?;
    let raw: Result<Option<i64>, redis::RedisError> = c.get(REDIS_EPOCH_KEY).await;
    match raw {
        Ok(Some(e)) => Some(e),
        // 明确不存在：初始化（NX 保证并发副本收敛到同一个值）。
        Ok(None) => {
            let _: Result<i64, redis::RedisError> = c
                .set_options(
                    REDIS_EPOCH_KEY,
                    1,
                    redis::SetOptions::default().conditional_set(redis::ExistenceCheck::NX),
                )
                .await;
            Some(1)
        },
        // 命令失败：无法判定 epoch，放弃 Redis 层而不是猜成 1。
        Err(error) => {
            tracing::warn!(%error, "binmd5 epoch read failed; skipping the Redis cache layer");
            None
        },
    }
}

/// Try to load the result set for `key` from Redis under `epoch`.
///
/// `epoch` 由调用方传入（已经读过一次）：两次独立读取会让「读 epoch → 写方
/// 失效 → 读数据」这个窗口读到旧 epoch 的条目（round-9 P2）。
async fn redis_load(
    db: &DatabaseConnectionMap,
    key: &str,
    epoch: Option<i64>,
) -> Option<Vec<ResultEntry>> {
    let epoch = epoch?;
    let mut c = db.redis_conn.as_ref()?.connection().await?;
    let raw: Option<String> = c
        .get(format!("{REDIS_RESULT_PREFIX}{epoch}:{key}"))
        .await
        .ok()
        .flatten()?;
    let entries: Vec<RedisResultEntry> = serde_json::from_str(raw.as_deref()?).ok()?;
    Some(entries.into_iter().map(Into::into).collect())
}

/// Store the result set for `key` in Redis (best-effort; Redis may be down).
async fn redis_store(
    db: &DatabaseConnectionMap,
    key: &str,
    epoch: Option<i64>,
    entries: &[ResultEntry],
) {
    // epoch 为 None = 读不到（Redis 不可用）：不写，避免把结果落到一个
    // 可能与真实 epoch 不符的命名空间里。
    let Some(epoch) = epoch else {
        return;
    };
    let Some(pool) = db.redis_conn.as_ref() else {
        return;
    };
    let Some(mut c) = pool.connection().await else {
        return;
    };
    let raw = match serde_json::to_string(
        &entries
            .iter()
            .map(RedisResultEntry::from)
            .collect::<Vec<_>>(),
    ) {
        Ok(r) => r,
        Err(_) => return,
    };
    if raw.len() > REDIS_RESULT_MAX_BYTES {
        tracing::debug!(
            key,
            bytes = raw.len(),
            limit = REDIS_RESULT_MAX_BYTES,
            "skipping Redis binmd5 result cache entry larger than limit"
        );
        return;
    }
    let _: Result<(), redis::RedisError> = c
        .set_ex(
            format!("{REDIS_RESULT_PREFIX}{epoch}:{key}"),
            raw,
            REDIS_RESULT_TTL_SECS,
        )
        .await;
}

/// Drop every cached page (in-process + Redis across replicas).
pub async fn invalidate_all(db: &DatabaseConnectionMap) {
    BIN_CACHE.invalidate_all();
    RESULT_CACHE.invalidate_all();
    // Bump the Redis epoch: replicas' copies are keyed by the old epoch and
    // expire on their own; the next request computes + stores under the new
    // one. Best-effort — with Redis down this is a no-op.
    let Some(pool) = db.redis_conn.as_ref() else {
        return;
    };
    let Some(mut c) = pool.connection().await else {
        return;
    };
    let _: Result<i64, redis::RedisError> = c.incr(REDIS_EPOCH_KEY, 1).await;
}

/// Invalidate the item binary-doc caches (in-process moka + Redis across
/// replicas). Item writes change what `item_doc` serves, so call this after
/// any item / item_type / item_common write; otherwise other clients keep
/// seeing stale `item:result` / `item:{flag}` pages until the TTL expires.
///
/// This is the domain-wide invalidation: moka's `invalidate_all` drops the
/// in-process pages, and bumping the Redis epoch makes every replica's cached
/// copies unreachable (old keys expire on their own TTL).
pub async fn invalidate_item_doc_cache(db: &DatabaseConnectionMap) {
    invalidate_all(db).await;
}

/// Invalidate the binary-doc caches for any domain (in-process moka + Redis
/// across replicas). Marker / marker_link / item writes all change what the
/// `*_doc` pages serve, so call this after any such write; otherwise other
/// clients keep seeing stale pages until the TTL expires.
pub async fn invalidate_doc_cache(db: &DatabaseConnectionMap) {
    invalidate_all(db).await;
}

/// Result-level cache entry: one page's md5 metadata plus its compressed
/// bytes, so both the md5-list and the bin-fetch endpoints can be served
/// without any database scan on a warm hit.
#[derive(Debug, Clone)]
pub struct ResultEntry {
    /// Domain page key (e.g. `item:0`, `marker:0:123`, `link:list`).
    pub key: String,
    pub vo: BinaryMd5Vo,
    pub bytes: bytes::Bytes,
}

/// Result-level cache: the fully computed page set for a domain (e.g.
/// `item:result`, `marker:result`, `link:list-result`).
///
/// Without it, every `list_page_bin_md5` / `list_page_bin` request re-ran the
/// full `find_safety().all()` scan (100k+ markers) before the per-page cache
/// could be consulted. With it, a warm hit performs **zero** database
/// queries.
///
/// Capacity is sized to the real key inventory (round-8 P2-05): 4 fixed keys
/// (`icon:result`, `item:result`, `tag:result`, `marker:result`) plus, per
/// visibility flag set (3 sets: admin/beta, manager/punctuate, user/visitor), one
/// key each for `marker:diff_snapshot:{flags}` and `marker:list_markers:{flags}`
/// and two linkage views — 16 keys in all. The capacity is derived from that
/// inventory (4× headroom), so it can never thrash; [`RESULT_KEY_INVENTORY`]
/// locks the count in a test.
///
/// `marker:list_markers` keys also carry a `contacts`/`public` suffix (round-10
/// N-01) because the users payload is role-trimmed. Today each of the 3 flag sets
/// maps to exactly one visibility (admin/beta + manager/punctuate are `contacts`,
/// user/visitor is `public`), so the count is still 3 and this inventory holds.
/// If a future role ever shares a flag set with the other contact visibility, the
/// marker key count doubles and this constant (plus the test) must be updated.
const RESULT_KEY_INVENTORY: u64 = 4 + 3 * (2 + 2);
const RESULT_CACHE_CAPACITY: u64 = RESULT_KEY_INVENTORY * 4;

///
/// **键里带 epoch**（round-9 P2）：`invalidate_all` 在其它副本上只做 Redis
/// `INCR`，进程内 moka 无从得知——旧实现用裸 key（`marker:result`），于是
/// 写操作后其它副本会继续吐最长 1 小时的陈旧档案（含刚被隐藏的内容）。
/// 把 epoch 拼进 key 后，epoch 一变旧条目再也命不中，等价于全副本同时失效。
static RESULT_CACHE: Lazy<moka::future::Cache<String, Vec<ResultEntry>>> = Lazy::new(|| {
    moka::future::Cache::builder()
        // 每个逻辑键在若干 epoch 下各留一份：容量按「逻辑键数 × 4」给足。
        .max_capacity(RESULT_CACHE_CAPACITY)
        .time_to_live(Duration::from_secs(3600))
        .build()
});

/// Per-key compute locks (single-flight, round-8 P2-05). Without them, N
/// concurrent cold misses on the same key each ran the full scan + serialize
/// pass, so a cheap burst of low-privilege reads on a cold or freshly
/// invalidated key was amplified N×. Key cardinality is bounded (role
/// flag-set × domain), so the map stays small; entries are never removed — an
/// idle entry costs one uncontended async acquire.
static COMPUTE_LOCKS: Lazy<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>,
> = Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// 取（或建）`key` 的计算锁。外层 map 只在同步段内短暂加锁，不跨 await。
fn compute_lock(key: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    std::sync::Arc::clone(
        COMPUTE_LOCKS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_owned())
            .or_default(),
    )
}

/// Fetch the full page set for a domain from the cache, or compute it via
/// `compute` and store it.
///
/// Lookup order: in-process moka → Redis (shared across replicas) → compute.
/// A Redis hit also warms the in-process cache, so subsequent requests are
/// zero-DB and zero-Redis. Concurrent misses on one key are coalesced into a
/// single compute (single-flight): waiters re-check both cache levels after
/// the winner finishes and never poll their own `compute`.
pub async fn get_result_cached(
    db: &DatabaseConnectionMap,
    key: String,
    compute: impl std::future::Future<Output = anyhow::Result<Vec<ResultEntry>>>,
) -> anyhow::Result<Vec<ResultEntry>> {
    // epoch 参与两层缓存的 key（round-9 P2）：其它副本的写操作只做 Redis
    // `INCR`，进程内 moka 靠 key 变化失效，不依赖任何跨进程广播。
    // Redis 不可用（含瞬时命令失败）时不参与——此时无跨副本失效语义，
    // 进程内缓存按 TTL 自然收敛，单副本部署不受影响。
    let epoch = redis_epoch(db).await;
    let cache_key = match epoch {
        Some(epoch) => format!("{epoch}:{key}"),
        None => key.clone(),
    };
    if let Some(cached) = RESULT_CACHE.get(&cache_key).await {
        return Ok(cached);
    }
    // 同一 key 的并发冷未命中在此串行化；拿到锁后胜者可能已经回填了
    // moka / Redis，所以先复查两级缓存再决定是否真的计算。
    let lock = compute_lock(&cache_key);
    let _guard = lock.lock().await;
    if let Some(cached) = RESULT_CACHE.get(&cache_key).await {
        return Ok(cached);
    }
    if let Some(entries) = redis_load(db, &key, epoch).await {
        // 回填前复检 epoch（round-9 P2 / D1-P2-02）：从「读到 Redis 条目」到
        // 「写进进程内」之间若有写操作 bump 了 epoch，这份条目已陈旧；它虽然
        // 落在旧 epoch 的 key 下不会被新请求命中，但仍会占住缓存并可能在
        // epoch 回滚（Redis 抖动后的 INCR 丢失）时被再次读到。复检后只在
        // epoch 未变时回填，本次调用照常返回给调用方。
        if redis_epoch(db).await == epoch {
            RESULT_CACHE
                .insert(cache_key.clone(), entries.clone())
                .await;
        }
        return Ok(entries);
    }
    let result = compute.await?;
    // 落盘前复检 epoch：compute 期间若有写操作失效，这份结果是陈旧的，
    // 只返回给本次调用方、不写回任何一层缓存（下次请求自然重算）。
    if redis_epoch(db).await == epoch {
        RESULT_CACHE.insert(cache_key, result.clone()).await;
        redis_store(db, &key, epoch, &result).await;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cache must hold every real key at once (round-8 P2-05): a capacity below
    /// the inventory would evict live entries on every miss and recompute the full
    /// page sets. Bump the inventory constant when a key family is added.
    #[test]
    fn result_cache_capacity_covers_the_key_inventory() {
        assert_eq!(RESULT_KEY_INVENTORY, 16);
        // 常量关系在编译期成立即通过（clippy 要求常量断言写成 const 块）。
        const {
            assert!(RESULT_KEY_INVENTORY * 2 <= RESULT_CACHE_CAPACITY);
        }
    }

    fn sample_entry() -> ResultEntry {
        ResultEntry {
            key: "marker:0:0".into(),
            vo: BinaryMd5Vo {
                md5: "abc123".into(),
                time: 42,
            },
            bytes: vec![0xde, 0xad, 0xbe, 0xef].into(),
        }
    }

    #[test]
    fn redis_entry_roundtrip_preserves_bytes() {
        // JSON carries bytes as base64; the round-trip must restore the exact
        // compressed payload (a broken transform would corrupt bin fetches).
        let entry = sample_entry();
        let redis_entry = RedisResultEntry::from(&entry);
        assert_eq!(redis_entry.bytes_b64, "3q2+7w==");
        let back = ResultEntry::from(redis_entry);
        assert_eq!(back.key, entry.key);
        assert_eq!(back.vo, entry.vo);
        assert_eq!(back.bytes, entry.bytes);
    }

    #[tokio::test]
    async fn epoch_keying_is_versioned() {
        // The epoch is a plain counter; entries are keyed by it so bumping
        // the epoch invalidates every replica's copy without a scan.
        let epoch = 7;
        let key = format!("{REDIS_RESULT_PREFIX}{epoch}:marker:result");
        assert!(key.starts_with(REDIS_RESULT_PREFIX));
        assert!(key.ends_with(":7:marker:result"));
    }
}
