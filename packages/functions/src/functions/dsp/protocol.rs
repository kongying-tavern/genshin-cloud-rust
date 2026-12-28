//! DSP（Data Shield Protection，数据防护）协议层：签发端、边缘、校验段三边
//! 必须**逐字节一致**的部分——载荷编解码、两段待签串、HMAC-SHA256（小写 hex）
//! 与常量时间比较。移植自 Java `site.yuanshen.genshin.core.dsp.protocol`。
//!
//! 两段签名不可互换，由「结构不相交」保证而不是由前缀保证：第一段待签串
//! （payload 本身）含 0 个 `\n`，第二段（[`edge_sign_message`]）含恰好 1 个
//! ——任何串都不可能同时属于两者，即使两把密钥被误配成同一个值。前提是
//! payload 里不允许出现 `\n`，由 [`DspPayload::parse`] 的整串正则承担；放宽该
//! 正则等于同时拆掉两段之间的隔离。
//!
//! 协议里没有版本位。遇到「形状相同但语义变了」的变更（例如 exp 从秒改成
//! 毫秒），用「重置 Cookie 前缀」或「改字段名」隔离——前者让浏览器根本不会
//! 带上旧凭证，后者让旧凭证的正则直接不匹配。

use hmac::{Hmac, Mac};
use once_cell::sync::Lazy;
use sha2::Sha256;

/// Cookie 字段名后缀，实际名字由 `DSP_COOKIE_PREFIX` 拼出（`DspConfig::cookie_name`）。
///
/// 只有 Sign 与 Payload 两个：DSP 凭证里不携带「校验接口在哪」这类地址信息——
/// 回调目标只存在边缘自己的配置里，请求方能影响它的任何一点都是 SSRF 面。
pub const FIELD_SIGN: &str = "Sign";
pub const FIELD_PAYLOAD: &str = "Payload";

/// 「数字进过 Lua 就变成 double」的字段的合法上界（含）：2^53-1，即 IEEE-754
/// double 能精确表示的最大整数。kid 与 payload 里的 uid 共用——边缘是 Lua，
/// 超过这个值的数在边缘侧已经失真（`kid mod slotCount` 选错回流密钥、两个 uid
/// 撞成同一个值），校验段再挡一次是为了让「配错了会拒」在两端都成立。
pub const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// exp 的可信上限（**不含**），10^11 秒 ≈ 3169 年：秒级时间戳在可预见的未来都
/// 远小于它，而毫秒 ≥ 10^12、微秒 ≥ 10^15。没有这道判断时，一个毫秒级的 exp 会让
/// 「now - tolerance > exp」恒为假——这份 DSP 凭证实际上永不过期，而且是静默通过。
pub const MAX_PLAUSIBLE_EPOCH_SECONDS: i64 = 100_000_000_000;

/// ver 的可信上限（**不含**），10^10 次吊销在可预见的未来都到不了；10 位数字也
/// 限定了正则的位数上限。
pub const MAX_PAYLOAD_VERSION: u64 = 10_000_000_000;

/// payload 原文的长度上限（Java `DspPayload.MAX_LENGTH`）：规范形态最长 52 字节
/// （`uid=` 4 + 16 位 + `&exp=` 5 + 12 位 + `&ver=` 5 + 10 位），64 只是解析前的粗筛。
const PAYLOAD_MAX_LENGTH: usize = 64;

/// 追踪标签的域分隔前缀（不与任何一段签名撞上）与长度（前 8 字节 = 16 位 hex）。
const TRACE_PREFIX: &str = "dsp-trace:v1:";
const TRACE_TAG_HEX_LEN: usize = 16;

type HmacSha256 = Hmac<Sha256>;

/// 整串正则：Java 用 `^…\z` 配 `matches()`；regex-lite 非多行模式下 `^` / `$`
/// 本就只匹配文本首尾，这里显式用 `\A` / `\z` 锚定，`is_match` / `captures`
/// 只可能匹配整串——`uid=1&exp=2\n`、` uid=…`、`…&exp=2&exp=3` 一律不匹配。
static CANONICAL: Lazy<regex_lite::Regex> = Lazy::new(|| {
    regex_lite::Regex::new(r"\Auid=([0-9]{1,16})&exp=([0-9]{1,12})&ver=([0-9]{1,10})\z")
        .expect("DSP payload regex must compile")
});

/// 第二段签名的形态：HMAC-SHA256 的 32 字节，小写 hex，正好 64 字符。结尾锚是
/// `\z` 而不是 `$`——`$` 还能在末尾换行符之前匹配，「64 个 hex + 换行」也算过了
/// 形态检查，那样只会得到「签名不对」这一个拒因，而形态检查存在的意义正是把
/// 「边缘换了编码」和「边缘算错了」分开。
static HEX64: Lazy<regex_lite::Regex> =
    Lazy::new(|| regex_lite::Regex::new(r"\A[0-9a-f]{64}\z").expect("hex64 regex must compile"));

/// SAP-Payload：`uid=<uid>&exp=<exp>&ver=<ver>`。
///
/// payload 本身就是第一段待签串的内容，所以它只能有一个规范形态：字段顺序固定、
/// 不多不少、无空白。解析用整串正则而不是「按 `&` 切开逐个取值」——宽松解析等于
/// 把签名覆盖的范围交给攻击者决定。只约束形态、不做数值归一化：`uid=012345` 与
/// `uid=12345` 数值相同、串不同，两者都能解析成功（签名覆盖整串原文）。
///
/// `ver` 是签发时主体的会话版本锚点（round-13：吊销通道）。校验段拿它与
/// TokenStore 的当前锚点比对，旧版本的凭证（降权 / 踢人 / 改密前签发）即被拒
/// ——没有它，解绑会话的动作管不住已经发出去的 CDN 凭证。Java 分支无此字段，
/// 登记偏离。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DspPayload {
    uid: i64,
    expire_at: i64,
    /// 签发时主体的会话版本锚点；吊销后签发的凭证带更大的值。
    version: u64,
}

impl DspPayload {
    /// 签发端构造：uid ∈ [1, 2^53-1]、exp ∈ [1, 10^11)、ver ∈ [0, 10^10)。签发端
    /// 自己就把值域收住，放出去的凭证若带一个边缘认不出的 uid，症状是「签发成功、
    /// 边缘静默拒」。
    pub fn of(uid: i64, expire_at: i64, version: u64) -> Result<Self, String> {
        if uid <= 0 {
            return Err("uid 必须为正整数".to_string());
        }
        if uid > MAX_SAFE_INTEGER {
            return Err(format!(
                "uid 超出 double 能精确表示的整数范围（须 ≤ {MAX_SAFE_INTEGER}）"
            ));
        }
        if expire_at <= 0 {
            return Err("exp 必须为秒级时间戳".to_string());
        }
        if expire_at >= MAX_PLAUSIBLE_EPOCH_SECONDS {
            return Err(format!(
                "exp 超出秒级可信范围（须小于 {MAX_PLAUSIBLE_EPOCH_SECONDS}），疑似把秒写成了毫秒"
            ));
        }
        if version > MAX_PAYLOAD_VERSION {
            return Err(format!("ver 超出可信范围（须 ≤ {MAX_PAYLOAD_VERSION}）"));
        }
        Ok(Self {
            uid,
            expire_at,
            version,
        })
    }

    /// 解析 payload 原文：结构合法且 uid / exp / ver 在值域内才返回 `Some`。
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() || raw.len() > PAYLOAD_MAX_LENGTH {
            return None;
        }
        let groups = CANONICAL.captures(raw)?;
        // 位数上限（16 / 12 / 10 位）保证了 i64 / u64 一定放得下，parse 不会溢出。
        let uid: i64 = groups.get(1)?.as_str().parse().ok()?;
        let expire_at: i64 = groups.get(2)?.as_str().parse().ok()?;
        let version: u64 = groups.get(3)?.as_str().parse().ok()?;
        // 值域是判据：正则只保证形态（位数），这里保证「这个数落在判据线以内」。
        Self::of(uid, expire_at, version).ok()
    }

    /// 规范形态的 payload 原文，也是第一段签名覆盖的内容。
    pub fn serialize(&self) -> String {
        format!(
            "uid={}&exp={}&ver={}",
            self.uid, self.expire_at, self.version
        )
    }

    pub fn uid(&self) -> i64 {
        self.uid
    }

    pub fn expire_at(&self) -> i64 {
        self.expire_at
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// 是否已过期：`now - tolerance > exp`。
    pub fn is_expired(&self, now: i64, tolerance_seconds: i64) -> bool {
        now.saturating_sub(tolerance_seconds) > self.expire_at
    }
}

/// 第二段待签串（边缘用自己的回流密钥签，回调校验段时带上）：
/// `payload + "\n" + timestampRaw`。
///
/// timestamp 收**原始字符串**而不是 long：签名覆盖的是边缘实际写下的那串字节，
/// 先 parse 再 toString 等于隐含假设「边缘一定用规范数字形式」（前导零、正号都会
/// 破坏它）。拼接用 `\n` 而不是 `&`——payload 自身就是 `k=v&k=v` 串，直接拼接会
/// 产生歧义串（`exp=2`+`34` 与 `exp=23`+`4` 拼出同一串），`\n` 不在字符集里，
/// 切分点唯一。
pub fn edge_sign_message(payload: &str, timestamp_raw: &str) -> String {
    format!("{payload}\n{timestamp_raw}")
}

/// HMAC-SHA256，输出**小写 hex**（32 字节 → 64 字符）。签发端 / 边缘 / 校验接口
/// 三方共用同一种字符集——任意一端改了编码都必须三方同改同上线。
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    // Hmac 对任意长度密钥都合法（短钥补齐、长钥先哈希），`new_from_slice` 不会失败。
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC-SHA256 accepts any key length");
    mac.update(message);
    let digest = mac.finalize().into_bytes();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 用字符串密钥计算 DSP 签名（UTF-8 字节），小写 hex。
pub fn sign(secret_key: &str, message: &str) -> String {
    hmac_sha256_hex(secret_key.as_bytes(), message.as_bytes())
}

/// 常量时间比较签名：逐字节比较不短路，攻击者无法按字节逐位爆破。
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq as _;

    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// 追踪标签：`hex(HMAC(signingKey, "dsp-trace:v1:" + uid))` 的前 16 个字符
/// （16 位小写 hex），与边缘验签侧同一算法。只服务于签发日志，不进 Cookie 和
/// payload；持签名密钥的一方枚举 uid 重算即可反查，其他人只能判断两条记录是不是
/// 同一个人。
pub fn trace_tag(signing_key: &str, uid: i64) -> String {
    sign(signing_key, &format!("{TRACE_PREFIX}{uid}"))[..TRACE_TAG_HEX_LEN].to_string()
}

/// 第二段签名的形态检查：正好 64 位小写 hex。比对本身也拦得住其它形态（长度不同
/// 直接不等），但那样只会得到同一个「签名不对」——排障时无法区分「边缘算错了」
/// 和「边缘压根用了另一种编码」。
pub fn is_hex64(value: &str) -> bool {
    HEX64.is_match(value)
}

/// RFC 4231 第 4.1.1 节（HMAC-SHA256）测试向量：key 是 20 个 0x0b、data 是
/// `"Hi There"`。两个输入是公开常量，不构成密钥管理问题。
pub const RFC4231_TEST_KEY: [u8; 20] = [0x0b; 20];
pub const RFC4231_TEST_DATA: &str = "Hi There";
pub const RFC4231_TEST_HMAC_SHA256: &str =
    "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7";

/// 启动期自检：拿公开测试向量算一次 HMAC-SHA256，对不上则拒绝启动。
///
/// 它挡的不是「算法库坏了」，而是「这台机器上的实现悄悄走了另一条路径」这类看不
/// 出症状的偏差：上线之后所有凭证签得不对、所有回流验不过，而线上日志只会写
/// 「签名不一致」，把人往「密钥是不是抄错了」引。跑一遍已知答案，把这一整片
/// 排查空间在启动期一次性消掉。
pub fn self_test() -> Result<(), String> {
    let actual = hmac_sha256_hex(&RFC4231_TEST_KEY, RFC4231_TEST_DATA.as_bytes());
    if actual != RFC4231_TEST_HMAC_SHA256 {
        return Err(format!(
            "DSP HMAC-SHA256 startup self-test failed: RFC 4231 test vector produced {actual}, expected {RFC4231_TEST_HMAC_SHA256} — this build's HMAC implementation does not behave as expected, every issued ticket would be rejected at the edge"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "dsp-unit-test-signing-key-0123456789abcdef";

    /// 规范形态：字段顺序固定、无空白；uid / exp 原样输出。
    #[test]
    fn payload_serializes_in_canonical_form() {
        let payload = DspPayload::of(42, 1_700_000_000, 0).expect("valid payload");
        assert_eq!(payload.serialize(), "uid=42&exp=1700000000&ver=0");
        assert_eq!(payload.uid(), 42);
        assert_eq!(payload.expire_at(), 1_700_000_000);
        assert_eq!(payload.version(), 0);
    }

    /// 签发端的值域：uid ∈ [1, 2^53-1]、exp ∈ [1, 10^11)。
    #[test]
    fn payload_of_enforces_issue_ranges() {
        assert!(DspPayload::of(0, 1_700_000_000, 0).is_err());
        assert!(DspPayload::of(-1, 1_700_000_000, 0).is_err());
        assert!(DspPayload::of(MAX_SAFE_INTEGER, 1_700_000_000, 0).is_ok());
        assert!(DspPayload::of(MAX_SAFE_INTEGER + 1, 1_700_000_000, 0).is_err());
        assert!(DspPayload::of(1, 0, 0).is_err());
        assert!(DspPayload::of(1, -5, 0).is_err());
        assert!(DspPayload::of(1, MAX_PLAUSIBLE_EPOCH_SECONDS - 1, 0).is_ok());
        assert!(DspPayload::of(1, MAX_PLAUSIBLE_EPOCH_SECONDS, 0).is_err());
    }

    /// 解析接受规范形态与上界值；前导零合法（签名覆盖原文，串不同即不同）。
    #[test]
    fn payload_parse_accepts_canonical_and_leading_zeros() {
        let payload = DspPayload::parse("uid=42&exp=1700000000&ver=0").expect("canonical");
        assert_eq!(payload.serialize(), "uid=42&exp=1700000000&ver=0");
        assert_eq!(payload.version(), 0);

        // uid 16 位、exp 12 位：位数上限与值域上限严格对应
        assert_eq!(
            DspPayload::parse("uid=9007199254740991&exp=99999999999&ver=0")
                .map(|payload| payload.serialize()),
            Some("uid=9007199254740991&exp=99999999999&ver=0".to_string())
        );
        // 前导零：数值相同、串不同，两者都能解析；序列化回规范形态。
        // exp 补到 12 位为止——13 位（再多补一个零）超出位数上限，与 Java 同样被拒。
        let zeros = DspPayload::parse("uid=000123&exp=001700000000&ver=0").expect("leading zeros");
        assert_eq!(zeros.serialize(), "uid=123&exp=1700000000&ver=0");
        assert!(DspPayload::parse("uid=000123&exp=0001700000000&ver=0").is_none());
    }

    /// 形态拒绝：换行、空白、多字段、乱序、缺字段、重复字段、非数字、位数超限。
    #[test]
    fn payload_parse_rejects_non_canonical_shapes() {
        for raw in [
            "",
            "uid=1&exp=2\n",
            "uid=1&exp=2\r",
            "\nuid=1&exp=2",
            " uid=1&exp=2",
            "uid=1&exp=2 ",
            "uid=1 &exp=2",
            "uid=1&exp=2&kid=3",
            "kid=3&uid=1&exp=2",
            "exp=2&uid=1",
            "uid=1",
            "exp=2",
            "uid=1&exp=2&uid=3",
            "uid=&exp=2",
            "uid=1&exp=",
            "uid=+1&exp=2",
            "uid=-1&exp=2",
            "uid=1&exp=-2",
            "uid=1.0&exp=2",
            "uid=a&exp=2",
            "uid=1&exp=0x10",
            "UID=1&exp=2",
            "uid=1&EXP=2",
            "uid=1&exp=２",
        ] {
            assert!(DspPayload::parse(raw).is_none(), "{raw:?} must be rejected");
        }
    }

    /// 位数上限：uid 17 位、exp 13 位在正则层就被拒（与值域判据对应——13 位 exp
    /// 必然 ≥ 10^12）。
    #[test]
    fn payload_parse_rejects_overlong_digit_runs() {
        assert!(DspPayload::parse("uid=1234567890123456&exp=2&ver=0").is_some());
        assert!(DspPayload::parse("uid=12345678901234567&exp=2&ver=0").is_none());
        assert!(DspPayload::parse("uid=1&exp=100000000000&ver=0").is_none());
        assert!(DspPayload::parse("uid=1&exp=123456789012&ver=0").is_none());
        // 位数合法但值域越界：uid=0、exp=0、exp=10^11-1 合法 / 10^11 不合法
        assert!(DspPayload::parse("uid=0&exp=2&ver=0").is_none());
        assert!(DspPayload::parse("uid=0000000000000000&exp=2&ver=0").is_none());
        assert!(DspPayload::parse("uid=1&exp=000000000000&ver=0").is_none());
        assert!(DspPayload::parse(&format!("uid=1&exp={:0>12}&ver=0", 1)).is_some());
    }

    /// exp ≥ 10^11 的拒绝不依赖位数：12 位的 `100000000000` 恰好是判据线本身。
    #[test]
    fn payload_parse_rejects_millisecond_epoch() {
        assert!(DspPayload::parse("uid=1&exp=1700000000000&ver=0").is_none());
        assert!(DspPayload::parse("uid=1&exp=99999999999&ver=0").is_some());
        assert!(DspPayload::parse("uid=1&exp=100000000000&ver=0").is_none());
    }

    /// 长度 > 64 字节一律拒（规范形态最长 37 字节）。
    #[test]
    fn payload_parse_rejects_overlong_input() {
        let long = format!("uid=1&exp={}{}", "0".repeat(10), "x".repeat(50));
        assert!(long.len() > 64);
        assert!(DspPayload::parse(&long).is_none());
        // 位数上限形态（37 字节）仍可解析（前导零填充）
        let widest = format!(
            "uid={}1&exp={}2&ver={}0",
            "0".repeat(15),
            "0".repeat(11),
            "0".repeat(9)
        );
        assert_eq!(widest.len(), 52);
        assert!(DspPayload::parse(&widest).is_some());
    }

    /// 过期判定：`now - tolerance > exp`，容差边界恰好相等不算过期。
    #[test]
    fn payload_expiry_uses_tolerance() {
        let payload = DspPayload::of(1, 1_000, 0).expect("payload");
        assert!(!payload.is_expired(1_000, 0));
        assert!(!payload.is_expired(1_000, 10));
        assert!(!payload.is_expired(1_010, 10));
        assert!(payload.is_expired(1_011, 10));
        assert!(payload.is_expired(2_000, 0));
        // now 早于 exp（时钟回拨）不过期
        assert!(!payload.is_expired(500, 0));
    }

    /// RFC 4231 §4.1.1 公开向量：启动期自检的依据。
    #[test]
    fn hmac_sha256_matches_rfc4231_vector() {
        assert_eq!(
            hmac_sha256_hex(&RFC4231_TEST_KEY, RFC4231_TEST_DATA.as_bytes()),
            RFC4231_TEST_HMAC_SHA256
        );
        assert_eq!(self_test(), Ok(()));
        // 空密钥、空消息也能算（HMAC 的合法输入）
        assert_eq!(
            hmac_sha256_hex(b"", b""),
            "b613679a0814d9ec772f95d778c35fc5ff1697c493715653c6c712144292c5ad"
        );
    }

    /// 已知答案：`HMAC("key", "The quick brown fox jumps over the lazy dog")` 的
    /// 公开 SHA-256-HMAC 向量（Wikipedia），锁定「UTF-8 字节 + 小写 hex」。
    #[test]
    fn sign_uses_lowercase_hex_over_utf8_bytes() {
        assert_eq!(
            sign("key", "The quick brown fox jumps over the lazy dog"),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
        let digest = sign(KEY, "uid=1&exp=2");
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
    }

    /// 常量时间比较：长度不同、内容不同都不等；不 panic。
    #[test]
    fn constant_time_eq_compares_bytes() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abd"));
        assert!(!constant_time_eq("abc", "ab"));
        assert!(!constant_time_eq("", "a"));
        assert!(constant_time_eq("", ""));
        assert!(!constant_time_eq("ABC", "abc"));
    }

    /// 追踪标签：`HMAC(key, "dsp-trace:v1:" + uid)` 的前 16 个小写 hex 字符。
    #[test]
    fn trace_tag_is_first_sixteen_hex_chars() {
        let tag = trace_tag(KEY, 42);
        assert_eq!(tag.len(), 16);
        assert_eq!(tag, sign(KEY, "dsp-trace:v1:42")[..16]);
        assert!(tag.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(tag, trace_tag(KEY, 43));
    }

    /// 第二段待签串：恰好一个 `\n`，timestamp 用原始串。
    #[test]
    fn edge_sign_message_joins_with_newline() {
        assert_eq!(
            edge_sign_message("uid=1&exp=2", "0003"),
            "uid=1&exp=2\n0003"
        );
        assert_eq!(
            sign(KEY, &edge_sign_message("uid=1&exp=2", "0003")),
            hmac_sha256_hex(KEY.as_bytes(), b"uid=1&exp=2\n0003")
        );
    }

    /// 第二段签名形态：正好 64 位小写 hex；大写、短、长、换行、非 hex 都不过。
    #[test]
    fn is_hex64_accepts_only_lowercase_sixty_four() {
        assert!(is_hex64(&"0".repeat(64)));
        assert!(is_hex64(&"f".repeat(64)));
        for bad in [
            "",
            &"0".repeat(63),
            &"0".repeat(65),
            &"F".repeat(64),
            &format!("{}\n", "0".repeat(64)),
            &format!("\n{}", "0".repeat(64)),
            &"g".repeat(64),
            &format!("{} ", "0".repeat(64)),
        ] {
            assert!(!is_hex64(bad), "{bad:?} must be rejected");
        }
    }
}
