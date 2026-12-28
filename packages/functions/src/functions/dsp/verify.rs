//! 校验段：边缘（验证端）二次签名后的回流落点 `POST /dsp/verify` 的判定逻辑。
//! 移植自 Java `DspVerifyController`；HTTP 层的请求体解析、状态码与日志在
//! `packages/router/src/routes/dsp.rs`，这里是不含 HTTP 的纯判定（给定字段值、
//! 配置与当前时间得出放行或拒绝原因），便于逐条单测。
//!
//! 它只信任边缘用自己槽位那把回流密钥签出来的东西——不解析、不信任客户端带来的
//! Cookie 原值。校验接口对客户端零信任：第二段签名只证明「这串 payload 是某个持有
//! 合法回流密钥的边缘递来的」，不证明「它现在还有效」，所以载荷结构与过期在这里
//! 各自再判一次。

use std::time::{SystemTime, UNIX_EPOCH};

use super::{
    config::DspConfig,
    protocol::{self, DspPayload},
};

/// 所有拒绝原因的文案（Java `DspVerifyController.deny(...)` 的原文）。
/// 这些是**给人读的**说明：边缘只按状态码办事，不得依赖文案内容；日志是拒因
/// 唯一稳定的出口。
pub mod deny {
    pub const MISSING_FIELDS: &str = "缺少必填字段（payload / timestamp / signature）";
    pub const MISSING_KID: &str = "缺少 kid";
    pub const INVALID_KID: &str = "kid 非法（须是 0 … 2^53-1 之间的整数）";
    pub const BAD_TIMESTAMP: &str = "timestamp 不是整数";
    pub const OUTSIDE_WINDOW: &str = "回流时间超出允许窗口（疑似重放）";
    pub const BAD_SIGNATURE_SHAPE: &str = "signature 形态不对（须为 64 字符小写 hex）";
    pub const SIGNATURE_MISMATCH: &str = "第二段签名与服务端算出的不一致";
    pub const BAD_PAYLOAD: &str = "票面格式不合法（不是预期的 uid / exp 结构）";
    pub const EXPIRED: &str = "票据已过期";
    pub const BUSINESS_DENIED: &str = "业务判定不通过";
    pub const REVOKED: &str = "凭证已被吊销（主体会话版本已推进）";
    pub const BAD_JSON: &str = "请求体不是合法 JSON，或字段类型不对";
    pub const BAD_CONTENT_TYPE: &str = "请求的 Content-Type 不是 application/json";
}

/// 边缘回流请求体的四个字段（与 Java `DspVerifyRequest` 逐项对应；未知字段忽略）。
///
/// - `payload`：`uid=1&exp=…` 查询串形式，不是子对象——它是「一段被签过的字节」，
///   任何重新解析再序列化的动作都可能改动它；
/// - `timestamp`：边缘实际写下的那串字节，必须是 String 而不是 long——后者会先
///   parse 再 to_string，前导零、正号都会悄悄改掉待签串；
/// - `signature`：64 字符小写 hex，形态检查在 [`verify_edge_callback`] 里做；
/// - `kid`：不参与签名，只用来选回流密钥 `slot = kid mod slotCount`；必须非负。
///
/// serde 的默认行为即 Java 的 Jackson 口径：缺省字段为 `None`、显式 `null` 为
/// `None`、类型对不上（如 `kid: "0"` / `kid: 1.5` / `payload: 1`）反序列化失败。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
pub struct DspVerifyRequest {
    pub payload: Option<String>,
    pub timestamp: Option<String>,
    pub signature: Option<String>,
    pub kid: Option<i64>,
}

/// 用 `serde_json` 解析请求体。`kid` 超过 `i64` 的范围（如 2^64）同样按「字段类型
/// 不对」处理（与 Java 上超出 `Long` 范围的整数在绑定阶段失败的形态一致）；
/// `1.0` / `1e3` 这类数学上是整数的 JSON 数按「不是整数」处理（可选的整数类型反
/// 序列化拒绝浮点形态）。
pub fn parse_request(body: &[u8]) -> Option<DspVerifyRequest> {
    serde_json::from_slice::<DspVerifyRequest>(body).ok()
}

/// 业务判定挂载点（Java `businessDecision`）：入参只有载荷——契约的回流请求体里
/// 没有 resource / clientIp，所以「按资源判定」要么改协议加字段（两端同发的协议
/// 变更），要么在签发时写进载荷。当前恒 `true`：这里只回答「这份凭证现在能不能取
/// 资源」，一档结论；接入封禁名单、订阅等级、额度剩余等动态权限时改这里。
pub fn business_decision(_ticket: &DspPayload) -> bool {
    true
}

/// 吊销判定（round-13）：凭证里盖的会话版本锚点落后于主体的当前锚点
/// （降权 / 踢人 / 改密触发过吊销）→ 已吊销。相等或更新 → 有效。
/// Java 分支无此判定——登记偏离（吊销通道对 CDN 凭证生效）。
pub fn stale_ticket(ticket: &DspPayload, current_subject_version: u64) -> bool {
    ticket.version() < current_subject_version
}

/// 判定顺序（Java `DspVerifyController.verify` 逐条同序）：
/// 1. 字段齐全性（payload / timestamp 非空串，signature 非 null）；
/// 2. kid 存在且在 [0, 2^53-1]；
/// 3. timestamp 可解析为 long，且 `|now - timestamp| <= callbackWindow`；
/// 4. `slot = kid mod slotCount`，取该槽回流密钥；
/// 5. signature 形态：正好 64 位小写 hex；
/// 6. 期望签名 `HMAC(回流密钥, payload + "\n" + timestampRaw)` 常量时间比较；
/// 7. payload 整串解析；
/// 8. 过期判定 `now - tolerance > exp`（复用第 3 步的同一个 now）；
/// 9. [`business_decision`]。
///
/// `now_epoch_seconds` 由调用方取一次传入：时间窗与是否过期是同一时刻的结论，
/// 取两次时间会让恰好落在边界上的凭证时而被拒时而被放行。
pub fn verify_edge_callback(
    config: &DspConfig,
    request: &DspVerifyRequest,
    now_epoch_seconds: i64,
) -> Result<DspPayload, &'static str> {
    let (Some(payload), Some(timestamp_raw), Some(signature)) = (
        request.payload.as_deref(),
        request.timestamp.as_deref(),
        request.signature.as_deref(),
    ) else {
        return Err(deny::MISSING_FIELDS);
    };
    // payload / timestamp 要非空串——空串对下面的验签毫无意义，属于「给了但没给」；
    // signature 只判 null：空串交给后面的形态检查，落到「形态不对」那条原因上。
    if payload.is_empty() || timestamp_raw.is_empty() {
        return Err(deny::MISSING_FIELDS);
    }

    let Some(kid) = request.kid else {
        return Err(deny::MISSING_KID);
    };
    if !(0..=protocol::MAX_SAFE_INTEGER).contains(&kid) {
        return Err(deny::INVALID_KID);
    }

    // 时间窗（防重放）：只有这一步需要把 timestamp 解析成数字。
    let Ok(timestamp) = timestamp_raw.parse::<i64>() else {
        return Err(deny::BAD_TIMESTAMP);
    };
    let drift = now_epoch_seconds.abs_diff(timestamp);
    if drift > config.edge_callback_window_seconds.unsigned_abs() {
        return Err(deny::OUTSIDE_WINDOW);
    }

    // 选回流密钥：slot = kid mod slotCount（kid 已判非负，取模自然落在 [0, slotCount)）。
    let slot_count = config.edge_slot_count();
    if slot_count == 0 {
        // 启动期校验保证回流密钥表非空；这里只是不 panic 的兜底。
        return Err(deny::SIGNATURE_MISMATCH);
    }
    let slot = kid as usize % slot_count;
    let edge_token = config.edge_token(slot);

    // 形态先查：不是正好 64 位小写 hex 的一律拒。比对本身也拦得住它们，但那样只会
    // 得到同一个「签名不对」——排障时无法区分「边缘算错了」和「边缘用了另一种编码」。
    if !protocol::is_hex64(signature) {
        return Err(deny::BAD_SIGNATURE_SHAPE);
    }
    // 用 timestampRaw（边缘实际写下的那串字节）而不是解析后的数字。
    let expected = protocol::sign(
        edge_token,
        &protocol::edge_sign_message(payload, timestamp_raw),
    );
    if !protocol::constant_time_eq(&expected, signature) {
        return Err(deny::SIGNATURE_MISMATCH);
    }

    // 载荷结构仍然自己查一遍：uid 是业务判定的输入，必须来自一个自己验证过的结构。
    let Some(ticket) = DspPayload::parse(payload) else {
        return Err(deny::BAD_PAYLOAD);
    };

    // 过期自己也判一次（复用第 3 步的 now）。
    if ticket.is_expired(now_epoch_seconds, config.edge_ticket_tolerance_seconds) {
        return Err(deny::EXPIRED);
    }

    if !business_decision(&ticket) {
        return Err(deny::BUSINESS_DENIED);
    }
    Ok(ticket)
}

/// 当前墙钟（Unix 秒）。
pub fn now_epoch_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::functions::dsp::config::{self, DspConfig};
    use std::collections::BTreeMap;

    const KEY: &str = "dsp-verify-test-signing-key-0123456789abcdef";
    const EDGE_A: &str = "dsp-verify-test-edge-key-a-0123456789abcdef";
    const EDGE_B: &str = "dsp-verify-test-edge-key-b-0123456789abcdef";
    const NOW: i64 = 1_700_000_100;

    fn config() -> DspConfig {
        let map = BTreeMap::from([
            (config::ENV_SIGNING_SECRET_KEY, KEY.to_string()),
            (config::ENV_COOKIE_PREFIX, "gcs_".to_string()),
            (config::ENV_COOKIE_PATH, "/".to_string()),
            (config::ENV_COOKIE_SAME_SITE, "Lax".to_string()),
            (config::ENV_SIGNING_EXPIRY_SECONDS, "3600".to_string()),
            (config::ENV_ISSUE_ALLOWED_ROLES, "MAP_BETA".to_string()),
            (config::ENV_EDGE_TOKENS, format!("{EDGE_A},{EDGE_B}")),
            (config::ENV_EDGE_CALLBACK_WINDOW_SECONDS, "300".to_string()),
            (config::ENV_EDGE_TICKET_TOLERANCE_SECONDS, "60".to_string()),
        ]);
        DspConfig::from_lookup(&|name| Ok(map.get(name).cloned()))
            .expect("valid config")
            .expect("DSP on")
    }

    /// 构造一条由槽位 `slot` 的密钥签出的合法请求。
    fn signed_request(slot: usize, payload: &str, timestamp: &str) -> DspVerifyRequest {
        let edge_token = [EDGE_A, EDGE_B][slot];
        let signature =
            protocol::sign(edge_token, &protocol::edge_sign_message(payload, timestamp));
        DspVerifyRequest {
            payload: Some(payload.to_string()),
            timestamp: Some(timestamp.to_string()),
            signature: Some(signature),
            kid: Some(slot as i64),
        }
    }

    fn valid_payload(exp: i64) -> String {
        format!("uid=42&exp={exp}&ver=0")
    }

    #[test]
    fn valid_callback_is_accepted_and_uses_kid_mod_slot_count() {
        let config = config();
        let payload = valid_payload(NOW + 1000);
        let timestamp = NOW.to_string();
        // kid = slot（0 / 1）
        for slot in [0usize, 1] {
            let request = signed_request(slot, &payload, &timestamp);
            let ticket = verify_edge_callback(&config, &request, NOW).expect("accepted");
            assert_eq!(ticket.serialize(), payload);
        }
        // kid 可以远超槽位数：3 mod 2 = 1 → 槽 1 的密钥
        let mut request = signed_request(1, &payload, &timestamp);
        request.kid = Some(3);
        assert!(verify_edge_callback(&config, &request, NOW).is_ok());
        request.kid = Some(protocol::MAX_SAFE_INTEGER); // 奇数 → 槽 1
        assert!(verify_edge_callback(&config, &request, NOW).is_ok());
    }

    #[test]
    fn missing_fields_come_first() {
        let config = config();
        let good = signed_request(0, &valid_payload(NOW + 1000), &NOW.to_string());
        let cases = [
            DspVerifyRequest {
                payload: None,
                ..good.clone()
            },
            DspVerifyRequest {
                payload: Some(String::new()),
                ..good.clone()
            },
            DspVerifyRequest {
                timestamp: None,
                ..good.clone()
            },
            DspVerifyRequest {
                timestamp: Some(String::new()),
                ..good.clone()
            },
            DspVerifyRequest {
                signature: None,
                ..good.clone()
            },
            // 全空：缺字段优先于缺 kid
            DspVerifyRequest::default(),
        ];
        for request in cases {
            assert_eq!(
                verify_edge_callback(&config, &request, NOW),
                Err(deny::MISSING_FIELDS),
                "{request:?}"
            );
        }
        // signature 为空串不算缺字段，落到形态检查
        let empty_signature = DspVerifyRequest {
            signature: Some(String::new()),
            ..good.clone()
        };
        assert_eq!(
            verify_edge_callback(&config, &empty_signature, NOW),
            Err(deny::BAD_SIGNATURE_SHAPE)
        );
    }

    #[test]
    fn kid_is_required_and_bounded() {
        let config = config();
        let good = signed_request(0, &valid_payload(NOW + 1000), &NOW.to_string());
        for kid in [None, Some(-1), Some(i64::MIN)] {
            let request = DspVerifyRequest {
                kid,
                ..good.clone()
            };
            let expected = if kid.is_none() {
                deny::MISSING_KID
            } else {
                deny::INVALID_KID
            };
            assert_eq!(
                verify_edge_callback(&config, &request, NOW),
                Err(expected),
                "{kid:?}"
            );
        }
        // 上界恰好合法，上界 + 1 非法
        let mut request = good.clone();
        request.kid = Some(protocol::MAX_SAFE_INTEGER + 1);
        assert_eq!(
            verify_edge_callback(&config, &request, NOW),
            Err(deny::INVALID_KID)
        );
        let mut request = good;
        request.kid = Some(protocol::MAX_SAFE_INTEGER);
        // MAX_SAFE_INTEGER = 2^53-1 为奇数 → 槽 1，而签名用的是槽 0 → 不一致
        assert_eq!(
            verify_edge_callback(&config, &request, NOW),
            Err(deny::SIGNATURE_MISMATCH)
        );
    }

    #[test]
    fn timestamp_must_be_integer_inside_window() {
        let config = config();
        let payload = valid_payload(NOW + 1000);
        let request_with = |timestamp: &str| DspVerifyRequest {
            payload: Some(payload.clone()),
            timestamp: Some(timestamp.to_string()),
            signature: Some("0".repeat(64)),
            kid: Some(0),
        };
        for bad in ["abc", "12.0", " 123", "123 ", "+1x", "99999999999999999999"] {
            assert_eq!(
                verify_edge_callback(&config, &request_with(bad), NOW),
                Err(deny::BAD_TIMESTAMP),
                "{bad:?}"
            );
        }
        // 窗口边界：300 秒内（含）放行到验签步骤，301 秒外直接拒
        let inside = signed_request(0, &payload, &(NOW - 300).to_string());
        assert!(verify_edge_callback(&config, &inside, NOW).is_ok());
        let outside = signed_request(0, &payload, &(NOW - 301).to_string());
        assert_eq!(
            verify_edge_callback(&config, &outside, NOW),
            Err(deny::OUTSIDE_WINDOW)
        );
        let future_inside = signed_request(0, &payload, &(NOW + 300).to_string());
        assert!(verify_edge_callback(&config, &future_inside, NOW).is_ok());
        let future_outside = signed_request(0, &payload, &(NOW + 301).to_string());
        assert_eq!(
            verify_edge_callback(&config, &future_outside, NOW),
            Err(deny::OUTSIDE_WINDOW)
        );
    }

    #[test]
    fn signature_shape_is_checked_before_hmac() {
        let config = config();
        let mut request = signed_request(0, &valid_payload(NOW + 1000), &NOW.to_string());
        let good = request.signature.clone().unwrap();
        for bad in [
            good.to_uppercase(),
            good[..63].to_string(),
            format!("{good}0"),
            format!("{good}\n"),
            format!(" {good}"),
            "g".repeat(64),
        ] {
            request.signature = Some(bad);
            assert_eq!(
                verify_edge_callback(&config, &request, NOW),
                Err(deny::BAD_SIGNATURE_SHAPE)
            );
        }
    }

    #[test]
    fn signature_from_other_slot_or_other_fields_is_rejected() {
        let config = config();
        let payload = valid_payload(NOW + 1000);
        let timestamp = NOW.to_string();
        // 槽 0 的签名配 kid 落槽 1 → 用槽 1 的密钥验 → 不一致
        let mut request = signed_request(0, &payload, &timestamp);
        request.kid = Some(1);
        assert_eq!(
            verify_edge_callback(&config, &request, NOW),
            Err(deny::SIGNATURE_MISMATCH)
        );
        // 签名覆盖的是 timestamp 原文：换成去掉前导零的写法验签不过
        let padded = format!("00{timestamp}");
        let request = signed_request(0, &payload, &padded);
        assert!(
            verify_edge_callback(&config, &request, NOW).is_ok(),
            "leading zeros in timestamp are signed as-is"
        );
        let mut tampered = request.clone();
        tampered.timestamp = Some(timestamp.clone());
        assert_eq!(
            verify_edge_callback(&config, &tampered, NOW),
            Err(deny::SIGNATURE_MISMATCH)
        );
        // 在合法时间窗内但签名部件被改（kid 时间窗检查在验签之前）
        let mut request = signed_request(0, &payload, &timestamp);
        request.payload = Some(valid_payload(NOW + 1001));
        assert_eq!(
            verify_edge_callback(&config, &request, NOW),
            Err(deny::SIGNATURE_MISMATCH)
        );
    }

    #[test]
    fn signed_but_malformed_payload_is_rejected() {
        let config = config();
        let timestamp = NOW.to_string();
        for bad in [
            "uid=0&exp=1700001000",
            "uid=1&exp=1700001000\n",
            "exp=1700001000&uid=1",
            "uid=1&exp=1700001000&extra=1",
            "uid=1&exp=1700001000000",
        ] {
            let request = signed_request(0, bad, &timestamp);
            assert_eq!(
                verify_edge_callback(&config, &request, NOW),
                Err(deny::BAD_PAYLOAD),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn expired_ticket_uses_tolerance_and_the_single_now() {
        let config = config();
        let timestamp = NOW.to_string();
        // now - 60 == exp → 未过期（判据是严格大于）
        let boundary = signed_request(0, &valid_payload(NOW - 60), &timestamp);
        assert!(verify_edge_callback(&config, &boundary, NOW).is_ok());
        // now - 60 > exp → 过期
        let expired = signed_request(0, &valid_payload(NOW - 61), &timestamp);
        assert_eq!(
            verify_edge_callback(&config, &expired, NOW),
            Err(deny::EXPIRED)
        );
        // now 早于 exp（边缘时钟略快）并不算过期
        let future = signed_request(0, &valid_payload(NOW + 10), &timestamp);
        assert!(verify_edge_callback(&config, &future, NOW).is_ok());
    }

    #[test]
    fn parse_request_accepts_contract_and_ignores_unknown_fields() {
        let body = br#"{"payload":"uid=1&exp=2","timestamp":"3","signature":"abc","kid":0,"extra":{"x":1}}"#;
        let request = parse_request(body).expect("valid json");
        assert_eq!(
            request,
            DspVerifyRequest {
                payload: Some("uid=1&exp=2".into()),
                timestamp: Some("3".into()),
                signature: Some("abc".into()),
                kid: Some(0),
            }
        );
        // 缺省字段 → None（交给判定逻辑给出「缺少必填字段」）
        let request = parse_request(b"{}").expect("empty object is valid json");
        assert_eq!(request, DspVerifyRequest::default());
        // 显式 null → None
        let request =
            parse_request(br#"{"payload":null,"timestamp":null,"signature":null,"kid":null}"#)
                .expect("nulls");
        assert_eq!(request, DspVerifyRequest::default());
    }

    #[test]
    fn parse_request_rejects_bad_json_and_wrong_types() {
        for bad in [
            "",
            "not json",
            "null",
            "[]",
            "[1,2]",
            "123",
            "\"str\"",
            "{",
            "{\"payload\":1,\"timestamp\":\"3\",\"signature\":\"x\",\"kid\":0}",
            "{\"payload\":\"p\",\"timestamp\":3,\"signature\":\"x\",\"kid\":0}",
            "{\"payload\":\"p\",\"timestamp\":\"3\",\"signature\":1,\"kid\":0}",
            "{\"payload\":\"p\",\"timestamp\":\"3\",\"signature\":\"x\",\"kid\":\"0\"}",
            "{\"payload\":\"p\",\"timestamp\":\"3\",\"signature\":\"x\",\"kid\":1.5}",
            "{\"payload\":\"p\",\"timestamp\":\"3\",\"signature\":\"x\",\"kid\":1.0}",
            "{\"payload\":\"p\",\"timestamp\":\"3\",\"signature\":\"x\",\"kid\":true}",
            "{\"payload\":\"p\",\"timestamp\":\"3\",\"signature\":\"x\",\"kid\":99999999999999999999}",
            "{\"payload\":\"p\",\"timestamp\":\"3\",\"signature\":\"x\",\"kid\":0,\"kid\":1}",
            "{\"payload\":\"p\",\"timestamp\":\"3\",\"signature\":\"x\",\"kid\":0} trailing",
        ] {
            assert!(
                parse_request(bad.as_bytes()).is_none(),
                "{bad:?} must not deserialize"
            );
        }
    }
}
