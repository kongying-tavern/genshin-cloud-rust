//! 签发端：把一张 CDN 访问凭证写成两个 `Set-Cookie` 头（Sign、Payload），并在签发
//! 成功后记一条 `DSP_ISSUE` 操作日志。移植自 Java `DspCookieIssuer` 与
//! `DspTokenCookieFilter` 里「签」与「记日志」的部分；HTTP 层的挂接（读响应、追加
//! 头）在 `packages/router/src/routes/dsp.rs`。
//!
//! DSP 凭证只承载 uid 与 exp，不承载资源范围——「哪些路径需要验证凭证」由 CDN 的
//! 路径规则决定，「这份凭证现在还能不能用」由校验段每次回调现判。范围不在凭证里的
//! 好处是它不会被凭证一起复制走：爬虫拿到凭证，也只能以这个 uid 的身份去问校验段。
//!
//! 这里只负责「签」。防爬虫的实际效果取决于调用方在这之前的动作：额度扣减、
//! 频率限制、人机校验。签名本身拦不住能跑 JS 的爬虫。

use std::net::SocketAddr;

use sea_orm::{ActiveValue::Set, prelude::*};

use _database::{DatabaseConnectionMap, models};

use super::{
    config::{self, DspConfig},
    protocol::{self, DspPayload, FIELD_PAYLOAD, FIELD_SIGN},
};

/// 下发 DSP Cookie 的操作日志动作名（Java `DspTokenCookieFilter.ACTION_DSP_ISSUE`）。
pub const ACTION_DSP_ISSUE: &str = "DSP_ISSUE";

/// 一次成功签发的全部产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issued {
    pub payload: DspPayload,
    /// payload 原文（第一段签名覆盖的内容，也是 `Payload` Cookie 的值）。
    pub payload_text: String,
    /// 第一段签名：`hex(HMAC(signingKey, payload 原文))`，64 位小写 hex。
    pub signature: String,
    /// 追踪标签（只进操作日志，不进 Cookie）。
    pub trace_tag: String,
    /// 两条完整的 `Set-Cookie` 头值：**先 Sign 后 Payload**（与 Java 过滤器的添加
    /// 顺序一致），调用方按此顺序 `append` 两个独立的 `Set-Cookie` 头。
    pub set_cookie_headers: [String; 2],
}

/// 为用户签发一张 CDN 访问凭证。
///
/// 权威检查在 [`DspConfig::from_lookup`]（启动期一次判掉空值、密钥长度、有效期
/// 上限）；这里对 uid / exp 再判一遍是为了「绕过启动期校验构造出来的配置」也挡得住
/// ——签发失败会被调用方降级成一条 warn，是整条链路上最不该靠日志兜底的地方。
pub fn issue(
    config: &DspConfig,
    uid: i64,
    subject_version: u64,
    now_epoch_seconds: i64,
) -> Result<Issued, String> {
    // 它同时是 Cookie 的 Max-Age，所以这个守卫也顺带保住了「浏览器不会当场丢弃 Cookie」。
    let expiry_seconds = config.signing_expiry_seconds;
    if expiry_seconds <= 0 {
        return Err(format!(
            "{} must be positive, otherwise the issued cookie expires immediately",
            config::ENV_SIGNING_EXPIRY_SECONDS
        ));
    }
    let expire_at = now_epoch_seconds
        .checked_add(expiry_seconds)
        .ok_or_else(|| format!("exp overflow: {now_epoch_seconds} + {expiry_seconds}"))?;
    // 会话版本锚点进 payload（round-13）：吊销全部后锚点推进，旧凭证在校验段
    // 被拒——降权 / 踢人 / 改密不再留下一张活到 exp 的 CDN 凭证。
    let payload = DspPayload::of(uid, expire_at, subject_version)?;
    let payload_text = payload.serialize();
    // 第一段待签串就是 payload 本身（没有前缀）：
    // Sign = HMAC-SHA256(secretKey, <Payload cookie 的值>)，可用 openssl 手工复现。
    let signature = protocol::sign(&config.signing_secret_key, &payload_text);
    let trace_tag = protocol::trace_tag(&config.signing_secret_key, uid);
    let set_cookie_headers = [
        build_set_cookie(config, &config.cookie_name(FIELD_SIGN), &signature),
        build_set_cookie(config, &config.cookie_name(FIELD_PAYLOAD), &payload_text),
    ];
    Ok(Issued {
        payload,
        payload_text,
        signature,
        trace_tag,
        set_cookie_headers,
    })
}

/// 拼一条 `Set-Cookie`（Java Spring `ResponseCookie` 的输出形态，值为原文不加引号）：
/// `name=value; Path=…; Max-Age=…[; Domain=…][; Secure][; HttpOnly]; SameSite=…`。
///
/// Max-Age 与签名寿命取同一个值：浏览器与边缘对「这份凭证还能用多久」始终一致。
/// 与 Java 的有意差异：不输出 `Expires`（Spring 会按 Max-Age 现算一份给不认识
/// Max-Age 的老客户端兜底；现代浏览器一律以 Max-Age 为准，省掉一个需要格式化
/// HTTP 日期的出错面）。
pub fn build_set_cookie(config: &DspConfig, name: &str, value: &str) -> String {
    let mut header = format!(
        "{name}={value}; Path={}; Max-Age={}",
        config.cookie_path, config.signing_expiry_seconds
    );
    if let Some(domain) = &config.cookie_domain {
        header.push_str("; Domain=");
        header.push_str(domain);
    }
    if config.cookie_secure {
        header.push_str("; Secure");
    }
    if config.cookie_http_only {
        header.push_str("; HttpOnly");
    }
    header.push_str("; SameSite=");
    header.push_str(&config.cookie_same_site);
    header
}

/// `DSP_ISSUE` 操作日志行（Java `recordIssueAction`）。extraData 三项：`sign` 是凭证
/// 签名、`exp` 是秒级过期时间、`traceTag` 是水印载荷里那枚标签。三者都可用于事后
/// 反查：拿到水印的人解出 traceTag，持密钥方枚举 uid 重算比对即可定位到这条签发
/// 记录；`sign` 与 `exp` 则能与边缘的验签、过期判定对上。`is_error = false`。
pub fn issue_action_model(
    user_id: i64,
    ip: SocketAddr,
    user_agent: &str,
    issued: &Issued,
) -> models::system::sys_action_log::ActiveModel {
    let now = chrono::Utc::now().naive_utc();
    models::system::sys_action_log::ActiveModel {
        version: Set(1),
        id: sea_orm::ActiveValue::NotSet,
        // 审计字段：新增时 create/update 两组全部设置；操作者即拿到凭证的用户本人。
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(user_id)),
        updater_id: Set(Some(user_id)),
        del_flag: Set(false),
        user_id: Set(Some(user_id)),
        ipv4: Set(Some(ip.ip().to_string())),
        device_id: Set(user_agent.to_string()),
        action: Set(ACTION_DSP_ISSUE.to_string()),
        is_error: Set(false),
        extra_data: Set(Some(serde_json::json!({
            "sign": issued.signature,
            "exp": issued.payload.expire_at(),
            "traceTag": issued.trace_tag,
        }))),
    }
}

/// 写入 `DSP_ISSUE` 操作日志。只在签发成功后调用；写日志失败由调用方降级为 warn
/// ——凭证已经签好也塞进响应头了，不该因为日志表不可用就让这次登录失败。
pub async fn record_issue_action(
    db: &DatabaseConnectionMap,
    user_id: i64,
    ip: SocketAddr,
    user_agent: &str,
    issued: &Issued,
) -> anyhow::Result<()> {
    issue_action_model(user_id, ip, user_agent, issued)
        .insert(&db.pg_conn)
        .await
        .map_err(|err| anyhow::anyhow!("insert DSP_ISSUE action log: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;

    use sea_orm::ActiveValue;

    use super::*;
    use crate::functions::dsp::config::{self, DspConfig};

    const KEY: &str = "dsp-issue-test-signing-key-0123456789abcdef";
    const EDGE: &str = "dsp-issue-test-edge-key-0123456789abcdef";
    const NOW: i64 = 1_700_000_000;

    fn config_with(env: &[(&'static str, String)]) -> DspConfig {
        let mut map: BTreeMap<&'static str, String> = BTreeMap::from([
            (config::ENV_SIGNING_SECRET_KEY, KEY.to_string()),
            (config::ENV_COOKIE_PREFIX, "gcs_".to_string()),
            (config::ENV_COOKIE_PATH, "/".to_string()),
            (config::ENV_COOKIE_SAME_SITE, "Lax".to_string()),
            (config::ENV_SIGNING_EXPIRY_SECONDS, "3600".to_string()),
            (config::ENV_ISSUE_ALLOWED_ROLES, "MAP_BETA".to_string()),
            (config::ENV_EDGE_TOKENS, EDGE.to_string()),
            (config::ENV_EDGE_CALLBACK_WINDOW_SECONDS, "300".to_string()),
            (config::ENV_EDGE_TICKET_TOLERANCE_SECONDS, "60".to_string()),
        ]);
        for (name, value) in env {
            map.insert(name, value.clone());
        }
        DspConfig::from_lookup(&|name| Ok(map.get(name).cloned()))
            .expect("valid config")
            .expect("DSP on")
    }

    /// 签发：payload 的 exp = now + expiry；Sign 可用签发密钥复现；两条头先 Sign
    /// 后 Payload；属性按默认（无 Domain、Secure、HttpOnly、SameSite=Lax）。
    #[test]
    fn issue_produces_reproducible_signature_and_two_cookies() {
        let config = config_with(&[]);
        let issued = issue(&config, 42, 0, NOW).expect("issue");
        assert_eq!(issued.payload_text, "uid=42&exp=1700003600&ver=0");
        assert_eq!(issued.payload.uid(), 42);
        assert_eq!(issued.payload.expire_at(), NOW + 3600);
        assert_eq!(
            issued.signature,
            protocol::sign(KEY, "uid=42&exp=1700003600&ver=0"),
        );
        assert_eq!(issued.trace_tag, protocol::trace_tag(KEY, 42));
        assert_eq!(
            issued.set_cookie_headers,
            [
                format!("gcs_Sign={}; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=Lax", issued.signature),
                "gcs_Payload=uid=42&exp=1700003600&ver=0; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=Lax".to_string(),
            ]
        );
    }

    /// 签发端值域：uid ≤ 0 或 > 2^53-1 → 错误（签发失败由调用方降级为 warn）。
    #[test]
    fn issue_rejects_out_of_range_uid() {
        let config = config_with(&[]);
        assert!(issue(&config, 0, 0, NOW).is_err());
        assert!(issue(&config, -7, 0, NOW).is_err());
        assert!(issue(&config, protocol::MAX_SAFE_INTEGER + 1, 0, NOW).is_err());
        assert!(issue(&config, protocol::MAX_SAFE_INTEGER, 0, NOW).is_ok());
        // now 大到 exp 溢出：不 panic，按错误返回
        assert!(issue(&config, 1, 0, i64::MAX).is_err());
    }

    /// Set-Cookie 拼装：Domain 空 / 非空、Secure 与 HttpOnly 开关、SameSite 取值。
    #[test]
    fn set_cookie_string_follows_configured_attributes() {
        let base = config_with(&[]);
        assert_eq!(
            build_set_cookie(&base, "gcs_Sign", "abc"),
            "gcs_Sign=abc; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=Lax"
        );

        let full = config_with(&[
            (config::ENV_COOKIE_DOMAIN, ".example.com".to_string()),
            (config::ENV_COOKIE_PATH, "/api".to_string()),
            (config::ENV_COOKIE_SAME_SITE, "None".to_string()),
            (config::ENV_SIGNING_EXPIRY_SECONDS, "60".to_string()),
        ]);
        assert_eq!(
            build_set_cookie(&full, "p_Payload", "uid=1&exp=2"),
            "p_Payload=uid=1&exp=2; Path=/api; Max-Age=60; Domain=.example.com; Secure; HttpOnly; SameSite=None"
        );

        // 两个布尔开关显式关掉：不再写 Secure / HttpOnly
        let insecure = config_with(&[
            (config::ENV_COOKIE_SECURE, "false".to_string()),
            (config::ENV_COOKIE_HTTP_ONLY, "off".to_string()),
        ]);
        assert_eq!(
            build_set_cookie(&insecure, "gcs_Sign", "abc"),
            "gcs_Sign=abc; Path=/; Max-Age=3600; SameSite=Lax"
        );

        // 空白 Domain 视为不写 Domain；Strict 规范拼写
        let blank_domain = config_with(&[
            (config::ENV_COOKIE_DOMAIN, "  ".to_string()),
            (config::ENV_COOKIE_SAME_SITE, "strict".to_string()),
        ]);
        assert_eq!(
            build_set_cookie(&blank_domain, "gcs_Sign", "abc"),
            "gcs_Sign=abc; Path=/; Max-Age=3600; Secure; HttpOnly; SameSite=Strict"
        );
    }

    /// 操作日志行：动作名 `DSP_ISSUE`、`is_error = false`、extraData 三项、客户端信息。
    #[test]
    fn issue_action_model_carries_sign_exp_and_trace_tag() {
        let config = config_with(&[]);
        let issued = issue(&config, 42, 0, NOW).expect("issue");
        let ip: SocketAddr = "203.0.113.7:443".parse().expect("ip");
        let model = issue_action_model(42, ip, "ua-test", &issued);

        assert!(matches!(model.id, ActiveValue::NotSet));
        assert_eq!(model.user_id, Set(Some(42)));
        assert_eq!(model.creator_id, Set(Some(42)));
        assert_eq!(model.updater_id, Set(Some(42)));
        assert_eq!(model.del_flag, Set(false));
        assert_eq!(model.ipv4, Set(Some("203.0.113.7".to_string())));
        assert_eq!(model.device_id, Set("ua-test".to_string()));
        assert_eq!(model.action, Set(ACTION_DSP_ISSUE.to_string()));
        assert_eq!(model.is_error, Set(false));
        let extra = match &model.extra_data {
            Set(Some(value)) => value.clone(),
            other => panic!("extra_data must be set, got {other:?}"),
        };
        assert_eq!(
            extra,
            serde_json::json!({
                "sign": issued.signature,
                "exp": NOW + 3600,
                "traceTag": issued.trace_tag,
            })
        );
    }
}
