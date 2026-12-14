use std::{
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

use axum::{
    extract::FromRequestParts,
    http::{HeaderMap, request::Parts},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractIP(pub Option<std::net::SocketAddr>);

/// 判断环境变量 `TRUST_PROXY_HEADERS` 是否显式开启：
/// 仅 `1` / `true` / `yes` / `on`（去首尾空白、大小写不敏感）为开，
/// 未设置、空串、`0`、`false` 等其余值一律为关，防止运维写成 `=false`
/// 反而信任客户端伪造的代理头。取值规则与其它布尔开关同源
/// （`_utils::env_flags`）。
fn trust_proxy_headers_enabled() -> bool {
    _utils::env_flags::env_flag("TRUST_PROXY_HEADERS")
}

/// 按优先级（`X-Real-IP` → `X-Forwarded-For`）解析代理头中的首个合法 IP。
/// 取值非法（如 `not-an-ip`、空串、非 UTF-8）时忽略该头并继续尝试后续头，
/// 全部无效则返回 `None`（由调用方回退到 socket 对端地址），不抛 HTTP 500
/// （对齐 Java `ClientUtils.getClientIpv4` 逐头校验、非法则继续尝试并回退的语义）。
fn parse_proxy_ip(headers: &HeaderMap) -> Option<SocketAddr> {
    for name in ["X-Real-IP", "X-Forwarded-For"] {
        let Some(raw) = headers.get(name).and_then(|v| v.to_str().ok()) else {
            continue;
        };
        // X-Forwarded-For may be a comma-separated client,proxy list — take the
        // first (original client) entry.
        let first = raw.split(',').next().unwrap_or(raw).trim();
        if let Ok(ip) = IpAddr::from_str(first) {
            return Some(SocketAddr::new(ip, 0));
        }
        tracing::debug!(
            header = name,
            value = first,
            "ignoring invalid proxy IP header"
        );
    }
    None
}

impl<S> FromRequestParts<S> for ExtractIP
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        // Proxy headers (X-Real-IP / X-Forwarded-For) are only trusted when
        // the deployment explicitly enables TRUST_PROXY_HEADERS (1/true/yes/on,
        // case-insensitive) behind a reverse proxy that overwrites them. By
        // default the socket address is used, so clients cannot spoof their
        // IP into access-policy checks or the action log.
        if !trust_proxy_headers_enabled() {
            return Ok(Self(None));
        }

        Ok(Self(parse_proxy_ip(&parts.headers)))
    }
}
