//! CDN 反代模块（挂载于 `/cdn`）：
//! - 上游透传：其余 CDN 路径代理到 `CDN_UPSTREAM` 配置的上游；
//! - 白名单图片代理：`?u=` 参数仅在 host 白名单内放行（防 SSRF）；
//! - dadian 本地兜底：`/dadian-preview.json.bz2` 优先读本地预生成配置，
//!   未配置时返回内置空配置；
//! - bz2 缓存戳：兜底配置以 bz2 压缩输出。

use std::net::SocketAddr;

use axum::Router;

/// CDN 上游地址：默认 `v3.yuanshen.site`，可用 `CDN_UPSTREAM` 环境变量覆盖
/// （例如自建 CDN 或内网镜像）。URL 不带尾斜杠。
fn cdn_upstream() -> String {
    std::env::var("CDN_UPSTREAM")
        .unwrap_or_else(|_| "https://v3.yuanshen.site".into())
        .trim_end_matches('/')
        .to_string()
}

/// 从 URL 字符串中提取 host（小写、去端口）；解析失败、非 http(s)、带 userinfo
/// 或畸形 URI 一律返回 None。必须使用与 reqwest 相同的 WHATWG 解析器，手写
/// 切分会在反斜杠/编码上与真实请求目标产生分歧（SSRF 白名单绕过）。
fn url_host(url: &str) -> Option<String> {
    // Parse with the same WHATWG URL parser reqwest uses; the previous manual
    // split treated `\@` as a userinfo separator while the URL parser treats
    // the backslash as a path delimiter, letting `http://127.0.0.1\@allowed`
    // pass the whitelist as `allowed` and then fetch 127.0.0.1 (SSRF).
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        // Whitelist entries are bare hosts; userinfo only creates ambiguity.
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    Some(host)
}

/// `u=` 图片代理白名单按 host 匹配；显式端口只放行 scheme 默认端口
///（http:80 / https:443）——否则白名单站的任意端口都能借代理访问（把代理
/// 变成对白名单站点的端口扫描跳板，round-13 P3）。解析失败按「非默认端口」
/// 处理（上游反正也会 403）。
fn has_non_default_port(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return true;
    };
    !matches!(
        (parsed.scheme(), parsed.port()),
        ("http", None | Some(80)) | ("https", None | Some(443))
    )
}

/// `/cdn` 的默认每 IP 请求上限（次/分钟，round-13 P3）。`nest_service` 挂在
/// 路由之外，`api/mod.rs` 的限流层罩不到它——而 img 代理与通用代理都是
/// 未鉴权的真实出站工作（流式上游抓取）。默认值远高于前端雪碧图渲染的
/// 真实节奏，只截得住脚本化紧循环。
const DEFAULT_CDN_RATE_LIMIT_PER_MINUTE: u32 = 300;

/// 读取 `CDN_RATE_LIMIT_PER_MINUTE`（非法值回退默认并告警）。
fn cdn_rate_limit(raw: Option<&str>) -> u32 {
    const FALLBACK: u32 = DEFAULT_CDN_RATE_LIMIT_PER_MINUTE;
    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return FALLBACK;
    };
    match raw.parse::<u32>() {
        Ok(0) | Err(_) => {
            log::warn!(
                "CDN_RATE_LIMIT_PER_MINUTE={raw:?} is not a positive integer,                  falling back to {FALLBACK}"
            );
            FALLBACK
        },
        Ok(limit) => limit,
    }
}

/// `/cdn` 限流的客户端地址：代理头受 `TRUST_PROXY_HEADERS` 管控（与路由侧
/// `ExtractIP` 同一规则），无代理头时回退 socket 对端地址。
fn cdn_client_ip(req: &axum::http::Request<axum::body::Body>) -> Option<std::net::IpAddr> {
    let native = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|connect_info| connect_info.0.ip());
    let proxy = _utils::env_flags::env_flag("TRUST_PROXY_HEADERS").then(|| {
        ["X-Real-IP", "X-Forwarded-For"].iter().find_map(|name| {
            req.headers()
                .get(*name)
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| raw.split(',').next())
                .and_then(|first| first.trim().parse::<std::net::IpAddr>().ok())
        })
    });
    match proxy {
        Some(Some(ip)) => Some(ip),
        _ => native,
    }
}

/// `u=` 图片代理白名单里固定放行的资源站（小写、无端口）。
const IMG_PROXY_FIXED_HOSTS: [&str; 3] = [
    "assets.yuanshen.site",
    "tiles.yuanshen.site",
    "v3.yuanshen.site",
];

/// `u=` 图片代理的 host 白名单（小写、无端口）= 图片地址改写的触发 host
/// （`ICON_PROXY_HOSTS`，functions 层读同一变量；默认含开发期 MinIO 图床）
/// ∪ 固定资源站 ∪ `CDN_UPSTREAM` 的 host。改写结果只经由本代理取图，两处
/// 读同一变量保证 host 集合不漂移（见文件末尾的单测）。
fn img_proxy_allowed_hosts() -> Vec<String> {
    img_proxy_allowed_hosts_for(
        &_functions::functions::api::image_proxy_trigger_hosts(),
        &cdn_upstream(),
    )
}

/// [`img_proxy_allowed_hosts`] 的纯函数形式：排序去重，便于断言。
fn img_proxy_allowed_hosts_for(trigger_hosts: &[String], upstream: &str) -> Vec<String> {
    let mut hosts: Vec<String> = trigger_hosts.to_vec();
    hosts.extend(IMG_PROXY_FIXED_HOSTS.iter().map(|h| (*h).to_string()));
    hosts.extend(url_host(upstream));
    hosts.sort();
    hosts.dedup();
    hosts
}

/// 本地 dadian 配置文件路径（`CDN_DADIAN_CONFIG`，可选）。
/// 指向一个预生成的 bz2 压缩配置；未设置时 `/cdn/dadian-preview.json.bz2`
/// 降级为内置的空配置（开发期行为）。
fn dadian_config_file() -> Option<Vec<u8>> {
    let path = std::env::var("CDN_DADIAN_CONFIG").ok()?;
    std::fs::read(path).ok()
}

/// CDN proxy with fallback. Tries remote CDN first, falls back to a locally
/// generated minimal dadian config if the remote file is unavailable.
pub(super) fn cdn_proxy() -> axum::Router {
    use axum::extract::State;
    use axum::http::Request;
    use axum::response::{IntoResponse, Response};
    use futures_util::StreamExt;
    use std::time::Duration;

    // 白名单：初始 URL 与每一跳重定向的 host 都必须留在名单内（或是
    // CDN_UPSTREAM 配置的 host）——否则白名单站的 30x 可能把代理带进内网
    // 地址（重定向型 SSRF）。

    // 通用客户端（代理运维配置的 CDN_UPSTREAM，path 由调用方拼接）**不跟随
    // 重定向**（round-8 P2-03）：上游的 30x 原样透传给调用方（状态 + Location
    // 头，浏览器自行决定是否跟随），服务端绝不替调用方去访问 Location 指向的
    // 地址——否则上游一旦被劫持或存在开放重定向，代理就成了打内网的跳板。
    // 上游挂起时不能无限等待：连接 5s、整体 15s 超时。
    let client = std::sync::Arc::new(
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("build cdn client"),
    );
    // Strict client for the user-influenced img-proxy only: every redirect
    // hop is re-validated against the whitelist (a whitelisted site's 30x must
    // not lead the proxy into an internal address); the generic CDN client
    // above follows no redirect at all.
    // 白名单只算一次：重定向策略与 handler 共用同一份。
    let allowed: std::sync::Arc<[String]> = img_proxy_allowed_hosts().into();
    let img_client = {
        let allowed = allowed.clone();
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                // Custom policies get no automatic loop cap — enforce one.
                if attempt.previous().len() >= 10 {
                    return attempt.error("too many redirects");
                }
                let host = attempt.url().host_str().unwrap_or_default();
                if allowed.iter().any(|a| a == host) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .expect("build img proxy client")
    };
    let upstream = cdn_upstream();
    let upstream_url = UpstreamUrl::new(&upstream);
    let dadian_override = dadian_config_file();

    Router::new()
        .fallback(
            move |State(client): State<std::sync::Arc<reqwest::Client>>,
                  req: Request<axum::body::Body>| {
                let client = client.clone();
                let img_client = img_client.clone();
                let allowed = allowed.clone();
                let upstream_url = upstream_url.clone();
                let dadian_override = dadian_override.clone();
                async move {
                    // 每 IP 限流（round-13 P3）：`nest_service` 挂在路由之外，
                    // `api/mod.rs` 的限流层罩不到 /cdn，而 img 代理与通用代理
                    // 都是未鉴权的真实出站工作（流式上游抓取）。
                    let limit =
                        cdn_rate_limit(std::env::var("CDN_RATE_LIMIT_PER_MINUTE").ok().as_deref());
                    if let Some(ip) = cdn_client_ip(&req)
                        && _functions::functions::system::rate_limit::enforce_local_ip_rate_limit(
                            "cdn", ip, limit, 60,
                        )
                        .is_err()
                    {
                        return Response::builder()
                            .status(429)
                            .header("Access-Control-Allow-Origin", "*")
                            .header("Cache-Control", "no-store")
                            .body(axum::body::Body::from("too many requests"))
                            .unwrap()
                            .into_response();
                    }

                    // `nest_service("/cdn", ...)` 已经剥掉挂载前缀（axum 的
                    // `StripPrefix`），这里拿到的就是 `/xxx`。**不能再 trim 一次**：
                    // 旧实现 `trim_start_matches("/cdn")` 把 `GET /cdn/cdn@host/x`
                    // 的内层路径 `/cdn@host/x` 再剥成 `@host/x`，拼出的
                    // `https://upstream@host/x` 被 WHATWG 解析成「userinfo +
                    // host=host」——未鉴权调用方即可让服务端去 GET 任意主机并把
                    // 响应回传（SSRF）。
                    let path = req.uri().path();

                    // Special case: serve locally generated dadian config
                    if path == "/dadian-preview.json.bz2" {
                        let bz2_bytes = match dadian_override {
                            Some(bytes) => bytes,
                            None => {
                                let config = serde_json::json!({
                                    "tiles": {},
                                    "application": {"avatar": [], "nameCard": []},
                                    "editor": {},
                                    "plugins": {}
                                });
                                let json_bytes = serde_json::to_vec(&config).unwrap_or_default();
                                bz2_bump(&json_bytes)
                            },
                        };
                        return Response::builder()
                            .status(200)
                            .header("Content-Type", "application/octet-stream")
                            .header("Access-Control-Allow-Origin", "*")
                            .body(axum::body::Body::from(bz2_bytes))
                            .unwrap_or_else(|_| {
                                Response::builder()
                                    .status(500)
                                    .body(axum::body::Body::from("compress error"))
                                    .unwrap()
                            })
                            .into_response();
                    }

                    // Image proxy: forward to the image host with wildcard CORS
                    // (the image store may send no CORS headers, which breaks
                    // the frontend sprite renderer).
                    // SSRF 防护：`u` 只能是白名单内的上游 host（`ICON_PROXY_HOSTS`
                    // 图床 + 固定资源站 + CDN_UPSTREAM 配置的 host），其余一律
                    // 403，防止抓取内网地址（169.254.169.254 等）或任意外部站点。
                    if let Some(query) = req.uri().query()
                        && let Some(u) = query.split('&').find_map(|kv| kv.strip_prefix("u="))
                    {
                        let decoded = urlencoding::decode(u).unwrap_or_default().into_owned();
                        let host = url_host(&decoded);
                        let host_allowed = host
                            .as_deref()
                            .is_some_and(|h| allowed.iter().any(|a| a == h));
                        // 白名单按 host 匹配；显式端口只放行 scheme 默认端口
                        //（round-13 P3），否则白名单站的任意端口都能借代理访问。
                        if !host_allowed || has_non_default_port(&decoded) {
                            return Response::builder()
                                .status(403)
                                .header("Access-Control-Allow-Origin", "*")
                                .body(axum::body::Body::from("host not allowed"))
                                .unwrap()
                                .into_response();
                        }
                        match img_client.get(&decoded).send().await {
                            Ok(resp) => {
                                // 流式透传（round-7 R-3）：不再把整包读进内存，
                                // 由 body stream 的 TCP 反压限制占用；15s 整体
                                // 超时仍由 img_client 施加。
                                return Response::builder()
                                    .status(200)
                                    .header("Content-Type", "image/png")
                                    .header("Access-Control-Allow-Origin", "*")
                                    .header("Cache-Control", "no-store")
                                    .body(axum::body::Body::from_stream(resp.bytes_stream()))
                                    .unwrap()
                                    .into_response();
                            },
                            Err(_) => {
                                return Response::builder()
                                    .status(502)
                                    .header("Access-Control-Allow-Origin", "*")
                                    .body(axum::body::Body::from("img proxy error"))
                                    .unwrap()
                                    .into_response();
                            },
                        }
                    }
                    // All other CDN paths: proxy to the configured upstream.
                    // Host 只能来自 `CDN_UPSTREAM`：用 URL 解析 + set_path 拼，
                    // 而不是字符串拼接——拼接时内层路径里的 `@` 会被解析成
                    // userinfo 并改写 host（SSRF）。
                    let Some(url) = upstream_url.join_path(path) else {
                        return Response::builder()
                            .status(502)
                            .header("Access-Control-Allow-Origin", "*")
                            .body(axum::body::Body::from("CDN proxy error"))
                            .unwrap()
                            .into_response();
                    };

                    match client.get(url).send().await {
                        Ok(mut resp) => {
                            let status = resp.status();
                            let headers = resp.headers().clone();

                            // SPA 兜底嗅探只看首个数据块（round-7 R-3：整包
                            // 缓冲会让内存随上游对象体积无界增长；流式透传下
                            // 由 TCP 反压限流，嗅探语义不变）。
                            let first = match resp.chunk().await {
                                Ok(Some(chunk)) => chunk,
                                Ok(None) | Err(_) => bytes::Bytes::new(),
                            };
                            if first.starts_with(b"<!DOCTYPE") || first.starts_with(b"<html") {
                                return Response::builder()
                                    .status(404)
                                    .header("Access-Control-Allow-Origin", "*")
                                    .body(axum::body::Body::from("not found"))
                                    .unwrap()
                                    .into_response();
                            }

                            let mut builder = Response::builder().status(status);
                            for (k, v) in headers.iter() {
                                if is_passthrough_response_header(k.as_str()) {
                                    builder = builder.header(k, v);
                                }
                            }
                            builder = builder.header("Access-Control-Allow-Origin", "*");
                            // 上游响应无缓存头：浏览器可能启发式缓存到之前
                            // 网络抖动期的坏响应（502/空 body），禁止缓存。
                            builder = builder.header("Cache-Control", "no-store");
                            let body = axum::body::Body::from_stream(
                                futures_util::stream::once(async move {
                                    Ok::<bytes::Bytes, reqwest::Error>(first)
                                })
                                .chain(resp.bytes_stream()),
                            );
                            builder
                                .body(body)
                                .unwrap_or_else(|_| {
                                    Response::builder()
                                        .status(500)
                                        .body(axum::body::Body::from("proxy error"))
                                        .unwrap()
                                })
                                .into_response()
                        },
                        // 错误体不回显 {e}：reqwest 的 Display 会带出内部上游
                        // URL（round-7 R-04），对未认证调用方只给固定文案。
                        Err(_) => Response::builder()
                            .status(502)
                            .header("Access-Control-Allow-Origin", "*")
                            .header("Cache-Control", "no-store")
                            .body(axum::body::Body::from("CDN proxy error"))
                            .unwrap()
                            .into_response(),
                    }
                }
            },
        )
        .with_state(client)
}

/// 上游响应头里哪些可以原样透传。
///
/// 排除的几类（round-9 P2）：
/// - `transfer-encoding` / `content-length`：分帧由本服务的流式 body 决定；
/// - `set-cookie`：会以本服务域名种下上游的 cookie（会话固定 / 第三方跟踪）；
/// - `access-control-*`：CORS 由本服务统一给（通配 + 不带凭据）；
/// - `x-content-type-options` / `x-frame-options` / `content-security-policy`：
///   安全头由本服务统一给，上游不应覆盖。
fn is_passthrough_response_header(name: &str) -> bool {
    !matches!(
        name.to_ascii_lowercase().as_str(),
        "transfer-encoding"
            | "content-length"
            | "set-cookie"
            | "access-control-allow-origin"
            | "access-control-allow-credentials"
            | "access-control-allow-methods"
            | "access-control-allow-headers"
            | "x-content-type-options"
            | "x-frame-options"
            | "content-security-policy"
    )
}

/// 已解析的 `CDN_UPSTREAM`：通用代理只改 path/query，host 恒为它自己。
///
/// 为什么不用 `format!("{upstream}{path}")`：字符串拼接会把内层路径里的
/// `@` 变成 URL 的 userinfo 分隔符，`https://upstream@evil/x` 解析出的 host
/// 是 `evil`——未鉴权调用方即可让本服务去 GET 任意主机（SSRF）。`set_path`
/// 只会改写 path，host 由解析结果锁死；`//` 开头之类的畸形输入也被夹在
/// 路径里而不是变成 authority。
#[derive(Debug, Clone)]
struct UpstreamUrl {
    base: Option<reqwest::Url>,
}

impl UpstreamUrl {
    fn new(raw: &str) -> Self {
        let base = reqwest::Url::parse(raw).ok().filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.host().is_some()
        });
        if base.is_none() {
            log::error!("CDN_UPSTREAM is not a usable http(s) base URL; /cdn forwarding disabled");
        }
        Self { base }
    }

    /// 拼出上游 URL：`path` 必须以 `/` 开头（axum 剥前缀后即是），非法输入
    /// 返回 `None`。内部路径段里的 `@`、`?`、`#`、`..` 都由 `Url` 规则处理，
    /// 不会逃出 host。
    fn join_path(&self, path: &str) -> Option<reqwest::Url> {
        let mut url = self.base.clone()?;
        // 去掉点段，避免 `../` 逃出上游前缀。
        let mut segments: Vec<&str> = Vec::new();
        for segment in path.split('/') {
            match segment {
                "" | "." => {},
                ".." => {
                    segments.pop();
                },
                other => segments.push(other),
            }
        }
        url.set_path(&format!("/{}", segments.join("/")));
        url.set_query(None);
        url.set_fragment(None);
        Some(url)
    }
}
/// Compress data with bz2 (pure Rust, no C dependency).
fn bz2_bump(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut writer = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
    writer.write_all(data).ok();
    writer.finish().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        IMG_PROXY_FIXED_HOSTS, UpstreamUrl, img_proxy_allowed_hosts_for,
        is_passthrough_response_header, url_host,
    };

    /// 白名单 host 解析必须与 reqwest 的 WHATWG 解析一致：反斜杠 userinfo
    /// 绕过（`http://127.0.0.1\@allowed`）必须解析成内网 Host 而不是 allowed。
    #[test]
    fn url_host_uses_whatwg_parsing_and_rejects_ambiguous_forms() {
        assert_eq!(
            url_host("https://v3.yuanshen.site/path.png").as_deref(),
            Some("v3.yuanshen.site")
        );
        assert_eq!(
            url_host("HTTPS://V3.YUANSHEN.SITE/a").as_deref(),
            Some("v3.yuanshen.site")
        );
        // userinfo / 反斜杠 userinfo：不得把 @ 后面的白名单 host 当 Host。
        assert_eq!(url_host("https://v3.yuanshen.site@127.0.0.1/x"), None);
        assert_eq!(
            url_host("http://127.0.0.1:80\\@v3.yuanshen.site/"),
            Some("127.0.0.1".to_string())
        );
        assert_eq!(url_host("http://127.0.0.1%5c@v3.yuanshen.site/"), None);
        // 非 HTTP(S) scheme / 畸形 URL 一律拒绝。
        for bad in [
            "file:///etc/passwd",
            "ftp://v3.yuanshen.site/x",
            "not a url",
            "//v3.yuanshen.site/x",
            "",
        ] {
            assert_eq!(url_host(bad), None, "{bad:?}");
        }
        // 解析结果再由 whitelist 过滤：127.0.0.1 不在白名单里。
        let parsed = url_host("http://127.0.0.1:80\\@v3.yuanshen.site/").unwrap();
        assert!(
            !img_proxy_allowed_hosts_for(&[], "https://cdn.example.com").contains(&parsed),
            "loopback must never be whitelisted"
        );
    }

    /// 图片地址改写的触发 host 必须在 img-proxy 白名单内：functions 层把含
    /// 触发 host 的地址改写为 `/cdn/img-proxy?u=`，这里不放行的话改写结果
    /// 一律 403。白名单由同一份 `ICON_PROXY_HOSTS` 拼出，本用例钉住这个
    /// 契约：默认 host、任意配置的 host、固定资源站与 CDN_UPSTREAM host 都
    /// 在名单内，且排序去重后不含空串 / 重复项。
    #[test]
    fn image_proxy_trigger_hosts_are_whitelisted() {
        // 当前环境（测试里不设 ICON_PROXY_HOSTS）的触发 host 全部放行。
        let trigger = _functions::functions::api::image_proxy_trigger_hosts();
        let allowed = img_proxy_allowed_hosts_for(&trigger, "https://cdn.example.com");
        for host in &trigger {
            assert!(
                allowed.contains(host),
                "trigger host {host} must be whitelisted"
            );
        }

        // 显式配置：新图床 + 旧图床并列（迁移形态），加上固定站与上游 host。
        let allowed = img_proxy_allowed_hosts_for(
            &["img.example.com".into(), "ddns.minemc.top".into()],
            "https://cdn.example.com/base",
        );
        for host in [
            "img.example.com",
            "ddns.minemc.top",
            "assets.yuanshen.site",
            "tiles.yuanshen.site",
            "v3.yuanshen.site",
            "cdn.example.com",
        ] {
            assert!(
                allowed.contains(&host.to_string()),
                "{host} must be whitelisted"
            );
        }
        // 排序去重：固定站与上游 host 若重复只保留一项，无空串。
        let deduped =
            img_proxy_allowed_hosts_for(&["v3.yuanshen.site".into()], "https://v3.yuanshen.site");
        assert_eq!(
            deduped,
            vec![
                "assets.yuanshen.site".to_string(),
                "tiles.yuanshen.site".to_string(),
                "v3.yuanshen.site".to_string(),
            ]
        );
        assert_eq!(deduped.len(), IMG_PROXY_FIXED_HOSTS.len());
        assert!(deduped.iter().all(|h| !h.is_empty()));
        // CDN_UPSTREAM 不可解析时没有上游 host，名单仍可用。
        let no_upstream = img_proxy_allowed_hosts_for(&[], "not a url");
        assert_eq!(no_upstream.len(), IMG_PROXY_FIXED_HOSTS.len());
    }

    /// 回归：`nest_service` 已剥前缀，内层路径里的 `@` 不得改写 host。
    /// 这是 round-9 P1-01：旧实现 `format!("{upstream}{path}")` 把
    /// `GET /cdn/cdn@attacker/x` 变成 `https://upstream@attacker/x`，
    /// 服务端真的去 GET attacker 并把响应原样回传（未鉴权 SSRF）。
    #[test]
    fn upstream_url_never_lets_the_path_redefine_the_host() {
        let upstream = UpstreamUrl::new("https://v3.yuanshen.site");
        for path in [
            "/cdn@attacker.example/x",
            "/cdn%2f@attacker.example/x",
            "/@attacker.example/x",
            "//attacker.example/x",
            "/cdn@10.0.0.5:8443/",
        ] {
            let url = upstream.join_path(path).expect("valid upstream");
            assert_eq!(
                url.host_str(),
                Some("v3.yuanshen.site"),
                "path {path:?} must not move the host"
            );
            assert!(url.username().is_empty(), "path {path:?} produced userinfo");
            assert!(
                url.password().is_none(),
                "path {path:?} produced a password"
            );
        }
    }

    /// 正常路径照旧转发，且点段不会逃出上游前缀。
    #[test]
    fn upstream_url_keeps_the_path_and_normalises_dot_segments() {
        let upstream = UpstreamUrl::new("https://v3.yuanshen.site");
        assert_eq!(
            upstream.join_path("/marker/all").unwrap().as_str(),
            "https://v3.yuanshen.site/marker/all"
        );
        assert_eq!(
            upstream.join_path("/a/../b/./c").unwrap().as_str(),
            "https://v3.yuanshen.site/b/c"
        );
        assert_eq!(
            upstream.join_path("/").unwrap().as_str(),
            "https://v3.yuanshen.site/"
        );
    }

    /// 上游配置非法（空串 / 非 http(s) / 带 userinfo）时一律拒绝转发，
    /// 而不是拼出一个畸形 URL。
    #[test]
    fn upstream_url_rejects_unusable_configuration() {
        for raw in [
            "",
            "not a url",
            "file:///etc",
            "https://user:pass@v3.yuanshen.site",
            "ftp://v3.yuanshen.site",
        ] {
            assert!(
                UpstreamUrl::new(raw).join_path("/x").is_none(),
                "{raw:?} must not be usable"
            );
        }
    }

    /// 回归（round-9 P2）：上游的会话/安全类响应头不得透传——`Set-Cookie` 会以
    /// 本服务域名种 cookie，CORS 与安全头由本服务统一给，分帧头由流式 body 决定。
    #[test]
    fn upstream_response_headers_filter_the_dangerous_ones() {
        for blocked in [
            "set-cookie",
            "Set-Cookie",
            "SET-COOKIE",
            "transfer-encoding",
            "content-length",
            "access-control-allow-origin",
            "access-control-allow-credentials",
            "x-content-type-options",
            "x-frame-options",
            "content-security-policy",
        ] {
            assert!(
                !is_passthrough_response_header(blocked),
                "{blocked} must not be relayed from the upstream"
            );
        }
        for allowed in [
            "content-type",
            "etag",
            "last-modified",
            "cache-control",
            "content-encoding",
        ] {
            assert!(is_passthrough_response_header(allowed), "{allowed}");
        }
    }
}
