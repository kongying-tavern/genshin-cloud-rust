pub mod app;
pub mod area;
pub mod cache;
pub mod history;
pub mod icon;
pub mod icon_doc;
pub mod icon_type;
pub mod item;
pub mod item_common;
pub mod item_doc;
pub mod item_type;
pub mod marker;
pub mod marker_doc;
pub mod marker_link;
pub mod marker_link_doc;
pub mod notice;
pub mod res;
// 已弃用（对齐决策，见 docs/zh-Hans/guides/sync-with-java-roadmap.md）：
// Java 的 /api/route（RouteController）与 /api/punctuate、/api/punctuate_audit
// 三域不在本后端提供；route 模块与路由挂载因此保持注释状态。
// pub mod route;
pub mod score;
pub mod tag;
pub mod tag_doc;
pub mod tag_type;

use anyhow::Result;

use std::net::SocketAddr;

use axum::response::IntoResponse as _;
use axum::{
    Router,
    extract::{ConnectInfo, Request},
    middleware::{Next, from_extractor, from_fn},
    response::Response,
};

use crate::middlewares::ExtractIP;
use _functions::functions::system::rate_limit::enforce_local_ip_rate_limit;
use _utils::errors::DomainError;

/// 档案类（`*_doc`）端点的默认每 IP 读速率上限（次/分钟，round-8 P2-05
/// 余项）。这些端点只挂任意有效令牌即可读，冷未命中要按可见 flag 组全量扫描
/// 并序列化压缩；single-flight 已把同一 key 的并发冷未命中合并成一次计算，
/// 这里再按 IP 给整个读路径封顶，让「循环打不同 key / 等 TTL 过期再打」也无法
/// 持续触发计算。默认值远高于前端的真实节奏（一次同步 = 各域一次 md5 清单 +
/// 若干变更页），只截得住脚本化的紧循环。
const DEFAULT_DOC_READ_RATE_LIMIT_PER_MINUTE: u32 = 600;

/// 读取 `ARCHIVE_READ_RATE_LIMIT_PER_MINUTE`（`0` / 非法值回退默认并告警）。
fn doc_read_rate_limit() -> u32 {
    let raw = std::env::var("ARCHIVE_READ_RATE_LIMIT_PER_MINUTE").ok();
    match raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => DEFAULT_DOC_READ_RATE_LIMIT_PER_MINUTE,
        Some(text) => match text.parse::<u32>() {
            Ok(0) | Err(_) => {
                log::warn!(
                    "ARCHIVE_READ_RATE_LIMIT_PER_MINUTE={text:?} is not a positive integer, falling back to {DEFAULT_DOC_READ_RATE_LIMIT_PER_MINUTE}"
                );
                DEFAULT_DOC_READ_RATE_LIMIT_PER_MINUTE
            },
            Ok(limit) => limit,
        },
    }
}

/// 把一个子路由包上缓存清除限流层（`route_layer` 只作用于已匹配的路由）。
fn cache_clear_limited(router: Router<crate::routes::SharedDb>) -> Router<crate::routes::SharedDb> {
    router.route_layer(from_fn(cache_clear_limit_layer))
}

/// 把一个 `*_doc` 子路由包上读限流层（`route_layer` 只作用于已匹配的路由）。
fn doc_read_limited(router: Router<crate::routes::SharedDb>) -> Router<crate::routes::SharedDb> {
    router.route_layer(from_fn(doc_read_limit_layer))
}

/// 按客户端 IP 的进程内固定窗口限流（不走 Redis，理由见
/// `enforce_local_ip_rate_limit`），超限按业务错误的 R 包装应答（HTTP 200 +
/// `errorStatus 500`，与函数层限流器同一形态）。oneshot 等没有 `ConnectInfo`
/// 的调用方不计数（请求 extensions 里没有就跳过）；代理头受
/// `TRUST_PROXY_HEADERS` 管控。`ConnectInfo` 不实现 Optional 提取器，故直接读
/// extensions。
async fn ip_rate_limit_layer(
    bucket: &'static str,
    limit: u32,
    proxy_ip: Option<SocketAddr>,
    req: Request,
    next: Next,
) -> Response {
    let native_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0);
    let client = proxy_ip.or(native_ip);
    if let Some(ip) = client
        && enforce_local_ip_rate_limit(bucket, ip.ip(), limit, 60).is_err()
    {
        tracing::warn!("{bucket} rate-limited (ip={})", ip.ip());
        return crate::routes::internal_error(DomainError::Business(
            "Too many requests; please try again later".into(),
        ))
        .into_response();
    }
    next.run(req).await
}

/// `*_doc` 读路径的限流层。
async fn doc_read_limit_layer(
    ExtractIP(proxy_ip): ExtractIP,
    req: Request,
    next: Next,
) -> Response {
    ip_rate_limit_layer("doc_read", doc_read_rate_limit(), proxy_ip, req, next).await
}

/// `/api/cache/*` 的默认每 IP 上限（次/分钟）。缓存清除会让 16 个结果键全部
/// 打冷并触发全表重算，是「单点凭据失效放大成整库扫描」的杠杆；正常运维节奏
/// 是「发版后点一下」，30 次/分钟足够，脚本化紧循环会被截住。
const DEFAULT_CACHE_CLEAR_RATE_LIMIT_PER_MINUTE: u32 = 30;

/// 读取 `CACHE_CLEAR_RATE_LIMIT_PER_MINUTE`（`0` / 非法值回退默认并告警）。
fn cache_clear_rate_limit() -> u32 {
    let raw = std::env::var("CACHE_CLEAR_RATE_LIMIT_PER_MINUTE").ok();
    match raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => DEFAULT_CACHE_CLEAR_RATE_LIMIT_PER_MINUTE,
        Some(text) => match text.parse::<u32>() {
            Ok(0) | Err(_) => {
                log::warn!(
                    "CACHE_CLEAR_RATE_LIMIT_PER_MINUTE={text:?} is not a positive integer, falling back to {DEFAULT_CACHE_CLEAR_RATE_LIMIT_PER_MINUTE}"
                );
                DEFAULT_CACHE_CLEAR_RATE_LIMIT_PER_MINUTE
            },
            Ok(limit) => limit,
        },
    }
}

/// `/api/cache/*`（以及 `/api/app/trigger/update`）的限流层。
async fn cache_clear_limit_layer(
    ExtractIP(proxy_ip): ExtractIP,
    req: Request,
    next: Next,
) -> Response {
    ip_rate_limit_layer("cache_clear", cache_clear_rate_limit(), proxy_ip, req, next).await
}

/// 写域（内容编辑）的默认每 IP 上限（次/分钟）。
///
/// round-9 P2（C1-P2-02 的速率半）：这些端点的每次成功写都会把整份快照写进
/// `history` 并失效档案缓存，而请求体上限是 16 MiB——一个已登录的打点员
/// 用紧循环即可把 history 表撑到数十 GB。600 次/分钟远高于人工编辑节奏
///（实测高峰约每分钟数十次），只截得住脚本化循环。
const DEFAULT_WRITE_RATE_LIMIT_PER_MINUTE: u32 = 600;

/// 读取 `WRITE_RATE_LIMIT_PER_MINUTE`（`0` / 非法值回退默认并告警）。
fn write_rate_limit() -> u32 {
    let raw = std::env::var("WRITE_RATE_LIMIT_PER_MINUTE").ok();
    match raw
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => DEFAULT_WRITE_RATE_LIMIT_PER_MINUTE,
        Some(text) => match text.parse::<u32>() {
            Ok(0) | Err(_) => {
                log::warn!(
                    "WRITE_RATE_LIMIT_PER_MINUTE={text:?} is not a positive integer, falling back to {DEFAULT_WRITE_RATE_LIMIT_PER_MINUTE}"
                );
                DEFAULT_WRITE_RATE_LIMIT_PER_MINUTE
            },
            Ok(limit) => limit,
        },
    }
}

/// 写域限流层。
///
/// 只对**写接口**计数，读接口直通（round-10 复检 N-05 / N-13）：写域子路由里
/// 同时挂着读接口，且它们全是 POST 形态、路径统一在 `/get/` 之下（`/marker/get/page`、
/// `/item/get/list`、`/area/get/list` 等）。早前按「非 GET 方法即写」过滤是死
/// 代码（写域里根本没有 GET 路由），读接口仍吃 `write` 桶；现在改按路径判定：
/// 路径含 `/get/` 或以 `/get` 结尾的请求视为读，不计写额度。将来若新增不带
/// `/get/` 的读路由会被计入写桶——保守方向（宁可多限，不漏限真实写）。
pub(super) async fn write_limit_layer(
    ExtractIP(proxy_ip): ExtractIP,
    req: Request,
    next: Next,
) -> Response {
    // round-12 F12-05：按 **axum 的路由模板**（`MatchedPath`，如
    // `/api/tag/{tagName}`）而不是原始 URI 判定读写。否则 `PUT /api/tag/get`
    // 这类「tag 名恰为 get」的写请求会命中 `ends_with("/get")` 被误当读请求
    // 放行。模板里的占位符不会含字面 `get`；读路由的模板仍是
    // `/api/marker/get/page` 这类固定段。取不到模板（未匹配/单测直调）时
    // 按「写」处理（保守）。
    let read_only = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .is_some_and(|matched| is_read_only_write_domain_path(matched.as_str()));
    if read_only {
        // 写域里的读接口不再共享 `write` 桶（round-10 N-13），但也不能完全
        // 无限流（round-11 R11-03）：给它们单独一个 `write_domain_read` 桶，
        // 额度与 `*_doc` 读档共用同一个调参口（ARCHIVE_READ_RATE_LIMIT_PER_MINUTE）。
        return ip_rate_limit_layer(
            "write_domain_read",
            doc_read_rate_limit(),
            proxy_ip,
            req,
            next,
        )
        .await;
    }
    ip_rate_limit_layer("write", write_rate_limit(), proxy_ip, req, next).await
}

/// 写域子路由里的只读接口判定（round-10 N-05 / N-13，round-12 F12-05 收紧）：
/// 这些域的全部读路由都挂在 `/get/` 下（`/api/marker/get/page`、
/// `/api/item/get/list` …），据此把读请求从 `write` 桶里排除。传入的必须是
/// axum 的路由**模板**（`MatchedPath`）而不是实际路径——路由参数（tag 名）可能
/// 恰好是 `get`。不带 `/get/` 的新读路由会被当作写计入——保守方向。
fn is_read_only_write_domain_path(template: &str) -> bool {
    template.contains("/get/") || template.ends_with("/get")
}

/// 把一个写域子路由包上写限流层（`route_layer` 只作用于已匹配的路由）。
fn write_limited(router: Router<crate::routes::SharedDb>) -> Router<crate::routes::SharedDb> {
    router.route_layer(from_fn(write_limit_layer))
}

/// 以 `Router<SharedDb>` 返回（泛型贯穿说明见 [`crate::routes::router`]）：
/// 本层与各域子路由均不做 `with_state`，连接值由组合根统一注入。
pub async fn router() -> Result<Router<crate::routes::SharedDb>> {
    let ret = Router::new()
        .nest("/app", cache_clear_limited(app::router().await?))
        .nest("/area", write_limited(area::router().await?))
        .nest("/cache", cache_clear_limited(cache::router().await?))
        .nest("/history", history::router().await?)
        .nest("/icon", write_limited(icon::router().await?))
        .nest("/icon_doc", doc_read_limited(icon_doc::router().await?))
        .nest("/icon_type", write_limited(icon_type::router().await?))
        .nest("/item", write_limited(item::router().await?))
        .nest("/item_common", write_limited(item_common::router().await?))
        .nest("/item_doc", doc_read_limited(item_doc::router().await?))
        .nest("/item_type", write_limited(item_type::router().await?))
        .nest("/marker", write_limited(marker::router().await?))
        .nest("/marker_doc", doc_read_limited(marker_doc::router().await?))
        .nest("/marker_link", write_limited(marker_link::router().await?))
        .nest(
            "/marker_link_doc",
            doc_read_limited(marker_link_doc::router().await?),
        )
        .nest("/notice", write_limited(notice::router().await?))
        .nest("/res", res::router().await?)
        // .nest("/route", route::router().await?)
        .nest("/score", score::router().await?)
        .nest("/tag", write_limited(tag::router().await?))
        .nest("/tag_doc", doc_read_limited(tag_doc::router().await?))
        .nest("/tag_type", write_limited(tag_type::router().await?))
        .layer(from_extractor::<crate::middlewares::ExtractAuthInfo>());

    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::is_read_only_write_domain_path;

    /// 写域里的读接口在 `/get/` 下，不计入写额度；写路径必须计入。
    /// 传入的是 axum 的路由模板（`MatchedPath`）。
    #[test]
    fn read_paths_in_write_domains_are_exempt_from_the_write_bucket() {
        for template in [
            "/api/marker/get/page",
            "/api/item/get/list",
            "/api/area/get/list",
            "/api/item_common/get/list",
            "/api/notice/get/list",
            "/api/tag/get/single/{name}",
            "/api/tag/get/list",
            "/api/marker_link/get/graph",
            "/api/item_type/get/list_all",
            "/api/icon/get/single/{iconId}",
            "/api/area/get/{area_id}",
        ] {
            assert!(is_read_only_write_domain_path(template), "{template}");
        }
        for template in [
            "/api/marker/single",
            "/api/marker/tweak",
            "/api/marker/{id}",
            "/api/item/add",
            "/api/area/update",
            "/api/score/generate",
            "/api/notice/add",
            // round-12 F12-05：tag 名恰为 `get` 的路由模板是 `/{tagName}`，
            // 不带字面 `get`；按模板判定才不会把 `PUT /api/tag/get` 误当读。
            "/api/tag/{tagName}",
            "/api/tag/{tagName}/{iconId}",
        ] {
            assert!(!is_read_only_write_domain_path(template), "{template}");
        }
    }
}
