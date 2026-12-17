//! Cache invalidation endpoints.
//!
//! In the Java backend, these wire to `CacheService.clean*` which evicts
//! Caffeine in-process cache entries. The Rust backend keeps the BinaryMD5
//! `*_doc` pages in an in-process moka cache (see `binary_doc`), so the item /
//! marker / marker-link / icon_tag refresh handlers flush it (icon_tag's only
//! cache IS the shared binary-doc blob: the tag domain serves `tag_doc` pages
//! from it). The other domains (area / common_item / notice) have no
//! in-process cache yet, so their handlers remain honest no-ops.

use anyhow::Result;

use _database::DatabaseConnectionMap;
use _utils::{jwt::AuthInfo, models::wrapper::CommonResponse};

use super::super::ws;
use super::binary_doc;

/// 缓存清除的纵深防御（round-9 P2）：路由层是 `ExtractAdmin`，这里再断言一次
/// 调用者确实是 Admin——避免将来路由层被放宽时静默放开「全量打冷 16 个结果键」
/// 的能力（单点凭据失效会放大成整库扫描 DoS）。
fn require_cache_admin(auth: &AuthInfo) -> Result<()> {
    auth.require_non_anonymous()?;
    if auth.info.role_id != _utils::types::SystemUserRole::Admin {
        return Err(_utils::errors::DomainError::Business("无权操作缓存".into()).into());
    }
    Ok(())
}

/// 缓存清除的 WS 广播：与写接口同口径，经 30s 尾沿去抖——Java
/// `CacheController` 调用的 `CacheService.clean*` 同样走
/// `runAfterTransactionDebounceByKey`，事件名只有四个（无 `IconTagBinaryPurged`）。
fn purge_broadcast(event: &str) {
    ws::ws_broadcast_debounced(event, serde_json::Value::Null, ws::PURGE_DEBOUNCE_WINDOW);
}

/// 清除地区缓存。当前无对应缓存层，为 no-op。
pub async fn do_delete_area_cache(auth: AuthInfo) -> Result<CommonResponse<bool>> {
    require_cache_admin(&auth)?;
    Ok(CommonResponse::new(Ok(true)))
}

/// 清除物品缓存（BinaryMD5 item 页）。
pub async fn do_delete_item_cache(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
) -> Result<CommonResponse<bool>> {
    require_cache_admin(&auth)?;
    binary_doc::invalidate_all(db).await;
    purge_broadcast("ItemBinaryPurged");
    Ok(CommonResponse::new(Ok(true)))
}

/// 清除公共物品缓存。当前无对应缓存层，为 no-op。
pub async fn do_delete_common_item_cache(auth: AuthInfo) -> Result<CommonResponse<bool>> {
    require_cache_admin(&auth)?;
    Ok(CommonResponse::new(Ok(true)))
}

/// 清除图标标签缓存（历史路由别名，对应 Java `DELETE /api/cache/icon`）。
///
/// 进程内没有独立的「icon_tag 缓存」——标签域唯一的缓存就是 `tag_doc` 的
/// BinaryMD5 档案（moka `tag:all` / `tag:result` + Redis 结果缓存，见
/// `binary_doc`），所以这里的清除 = `invalidate_all`：进程内 moka 全量丢弃 +
/// Redis epoch 自增让各副本的旧结果同时失效。此前只广播 WS、不失效缓存，
/// 同一 TTL 窗口内客户端会一直拿到旧的 md5。`tags` 参数（要清除的 tag 名
/// 列表）无法映射为部分失效——blob 是整包数据，只能整体重建。
/// Java `CacheService` 仅有四个 `*BinaryPurged` 事件，无
/// `IconTagBinaryPurged`，对齐为广播 `IconBinaryPurged`。
pub async fn do_delete_icon_tag_cache(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    _tags: Vec<String>,
) -> Result<CommonResponse<bool>> {
    require_cache_admin(&auth)?;
    binary_doc::invalidate_all(db).await;
    purge_broadcast("IconBinaryPurged");
    Ok(CommonResponse::new(Ok(true)))
}

/// 清除图标缓存（Java `CacheController` `DELETE /api/cache/icon`，
/// body `List<Long>` 图标 ID 列表，空列表 = 全量清除）。
///
/// Java 侧按 ID 精确驱逐 Caffeine 图标缓存；Rust 的 icon 缓存是整块
/// blob（icon_doc / 二进制导出），无法按单 ID 部分失效——空列表与非空
/// 列表都整体失效（blob 中含所请求的 ID，粗粒度失效保持一致性）。
/// 依赖方拉取新 blob 后自然拿到最新图标集。
pub async fn do_delete_icon_cache(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    _icon_ids: Vec<i64>,
) -> Result<CommonResponse<bool>> {
    require_cache_admin(&auth)?;
    binary_doc::invalidate_all(db).await;
    purge_broadcast("IconBinaryPurged");
    Ok(CommonResponse::new(Ok(true)))
}

/// 清除点位缓存（BinaryMD5 marker 页）。
pub async fn do_delete_marker_cache(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
) -> Result<CommonResponse<bool>> {
    require_cache_admin(&auth)?;
    binary_doc::invalidate_all(db).await;
    purge_broadcast("MarkerBinaryPurged");
    Ok(CommonResponse::new(Ok(true)))
}

/// 清除点位连线缓存（BinaryMD5 link list/graph 页）。
pub async fn do_delete_marker_link_cache(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
) -> Result<CommonResponse<bool>> {
    require_cache_admin(&auth)?;
    binary_doc::invalidate_all(db).await;
    purge_broadcast("MarkerLinkageBinaryPurged");
    Ok(CommonResponse::new(Ok(true)))
}

/// 清除公告缓存。当前无对应缓存层，为 no-op。
pub async fn do_delete_notice_cache(auth: AuthInfo) -> Result<CommonResponse<bool>> {
    require_cache_admin(&auth)?;
    Ok(CommonResponse::new(Ok(true)))
}
