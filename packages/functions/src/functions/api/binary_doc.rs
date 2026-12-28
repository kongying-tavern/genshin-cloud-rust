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
//! the whole dataset on every call. Invalidation bumps a process-local epoch
//! that is part of every cache key, so a write makes this process's stale
//! copies unreachable at once (no cross-replica layer: the backend runs as a
//! single process; each replica would simply keep its own cache for the TTL).
//! so every replica drops its stale copy at once.

use flate2::{Compression, write::GzEncoder};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::{io::Write, time::Duration};

use _database::DatabaseConnectionMap;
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
///
/// 容量按压缩后的页面字节数计（round-13 P3）：条目数上限会随数据集增长——
/// 页数 × 单页体积没有天然上界；字节上限让常驻集与页数、单页大小都解耦。
static BIN_CACHE: Lazy<moka::future::Cache<String, CachedPage>> = Lazy::new(|| {
    moka::future::Cache::builder()
        .max_capacity(256 * 1024 * 1024) // 256 MiB of compressed page bodies
        .weigher(|_key, page: &CachedPage| u32::try_from(page.bytes.len()).unwrap_or(u32::MAX))
        .time_to_live(Duration::from_secs(3600))
        .build()
});

/// Fetch a page from the cache, or compute it via `compute` and store it.
///
/// The cache is keyed by an explicit string (e.g. `item:0`, `marker:0:123`,
/// `link:graph`) that encodes the domain + group/page identity, so each page
/// is computed at most once per TTL window. `_db` is kept for call-site
/// uniformity — the cache layer has no cross-process sharing.
pub async fn get_or_compute(
    _db: &DatabaseConnectionMap,
    key: String,
    compute: impl std::future::Future<Output = anyhow::Result<CachedPage>>,
) -> anyhow::Result<CachedPage> {
    // 页键带 epoch（round-9 P2）：旧实现用裸 key（`icon:all`）。写操作清的是
    // **当前**条目，但一次落在冷计算窗口里的写会让随后恢复的协程把**写前**
    // 的页插回去——下一个请求读到这份旧页、以「epoch 未变」通过外层复检，
    // 于是旧页被固化进结果缓存（最长 1h）。键里带 epoch 后，这种回填天然
    // 落在旧 epoch 下，再也不会被任何新请求命中。
    let cache_key = format!("{}:{key}", cache_epoch());
    if let Some(cached) = BIN_CACHE.get(&cache_key).await {
        return Ok(cached);
    }
    let page = compute.await?;
    BIN_CACHE.insert(cache_key, page.clone()).await;
    Ok(page)
}

/// Drop every cached page (in-process) by bumping the epoch.
pub async fn invalidate_all(_db: &DatabaseConnectionMap) {
    BIN_CACHE.invalidate_all();
    RESULT_CACHE.invalidate_all();
    // 推进 epoch：按旧 epoch 组装的键再也命不中，等价于整体失效；旧条目
    // 按 TTL 自然淘汰，不需要扫描删除。
    bump_epoch();
}
/// Invalidate the item binary-doc caches (in-process moka). Item writes change
/// what `item_doc` serves, so call this after any item / item_type /
/// item_common write; otherwise other clients keep seeing stale `item:result`
/// / `item:{flag}` pages until the TTL expires.
pub async fn invalidate_item_doc_cache(_db: &DatabaseConnectionMap) {
    invalidate_all(_db).await;
}

/// Invalidate the binary-doc caches for any domain (in-process moka).
/// Marker / marker_link / item writes all change what the `*_doc` pages
/// serve, so call this after any such write; otherwise other clients keep
/// seeing stale pages until the TTL expires.
pub async fn invalidate_doc_cache(_db: &DatabaseConnectionMap) {
    invalidate_all(_db).await;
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
/// **键里带 epoch**（round-9 P2）：`invalidate_all` 推进进程内 epoch，
/// 旧键再也命不中，等价于整体失效。把 epoch 拼进 key 后，一次写操作
/// 之后所有按旧 epoch 缓存的条目同时失效。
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
///
/// 键必须是**不带 epoch 前缀的逻辑键**（round-13 P2）：`get_result_cached`
/// 的缓存键带 epoch 前缀，而 epoch 随每次内容写入推进——若拿它当锁键，每
/// 次写后的首轮读都会在前缀下新建一批永不回收的锁条目，map 按写入量单调
/// 增长（慢烧内存泄漏）。逻辑键基数有界；跨 epoch 的串行化无害——拿锁后
/// 与落盘前的两次 epoch 复查保证了正确性。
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
/// Concurrent misses on one key are coalesced into a single compute
/// (single-flight): waiters re-check the cache after the winner finishes and
/// never poll their own `compute`. `_db` is kept for call-site uniformity —
/// the cache layer has no cross-process sharing.
pub async fn get_result_cached(
    _db: &DatabaseConnectionMap,
    key: String,
    compute: impl std::future::Future<Output = anyhow::Result<Vec<ResultEntry>>>,
) -> anyhow::Result<Vec<ResultEntry>> {
    let epoch = cache_epoch();
    let cache_key = format!("{epoch}:{key}");
    if let Some(cached) = RESULT_CACHE.get(&cache_key).await {
        return Ok(cached);
    }
    // 同一逻辑 key 的并发冷未命中在此串行化（锁键不带 epoch，见
    // [`COMPUTE_LOCKS`]）；拿到锁后胜者可能已经回填了 moka，所以先复查缓存
    // 再决定是否真的计算。
    let lock = compute_lock(&key);
    let _guard = lock.lock().await;
    if let Some(cached) = RESULT_CACHE.get(&cache_key).await {
        return Ok(cached);
    }
    let result = compute.await?;
    // 落盘前复检 epoch：compute 期间若有写操作失效，这份结果是陈旧的，
    // 只返回给本次调用方、不写回缓存（下次请求自然重算）。
    if cache_epoch() == epoch {
        RESULT_CACHE.insert(cache_key, result.clone()).await;
    }
    Ok(result)
}

/// 进程内缓存纪元：`invalidate_all` 推进它，所有缓存键都带上它。公开读取
/// 供集成测试断言「写路径确实触发了失效」。
static CACHE_EPOCH: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);

pub fn cache_epoch() -> i64 {
    CACHE_EPOCH.load(std::sync::atomic::Ordering::Acquire)
}

fn bump_epoch() {
    CACHE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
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

    /// The epoch is a plain process-local counter; entries are keyed by it so
    /// bumping it invalidates every cached copy without a scan.
    #[tokio::test]
    async fn epoch_keying_is_versioned() {
        let epoch = cache_epoch();
        let key = format!("{epoch}:marker:result");
        assert!(key.ends_with(":marker:result"));
        bump_epoch();
        assert!(cache_epoch() > epoch);
    }
}
