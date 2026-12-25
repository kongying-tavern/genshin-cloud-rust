//! DSP 配置：环境变量 `DSP_*` 的读取与启动期校验。
//!
//! 变量名与 Java 部署仓库 `.env.example` 里的 `DSP_*` 一组**同名**，两套后端共用
//! 同一份部署配置（Java 侧是 `dsp.*` 的 yml 键，经 compose 的 env 注入）。移植自
//! Java `DspProperties` / `DspEdgeProperties`，校验口径逐条对齐。
//!
//! 取舍与 Java 相同——**默认值一概不给，每一项都必须由配置显式给出**（漏配即启动
//! 失败，而不是静默降级）。唯一的例外是两个布尔安全开关（`Secure` / `HttpOnly`），
//! 默认取在**严格侧**（`true`）：漏配的结果是收紧而不是放开。
//!
//! 与 Java 的两处有意差异（docker compose 会把未设置的变量以**空字符串**传入容器）：
//!
//! - `DSP_SIGNING_SECRET_KEY` 未设置、空串或全空白 → DSP **整体关闭**（不签发、
//!   `/dsp/verify` 404），而不是进入校验后拒绝启动；Java 上对应的是「不配 `dsp.*`
//!   这一组，Filter 因缺 bean 不装配」。
//! - 其余 `DSP_*` 在 DSP 启用时，空串 / 空白一律视为「未配置」→ 启动失败并指出变量名。
//!
//! 读取经由 [`DspConfig::from_lookup`] 的查值闭包完成，进程环境只是它的一个来源
//! （[`DspConfig::from_env`]）——单元测试因此不必改动进程级环境变量。

use std::collections::BTreeSet;

use _utils::{
    env_flags::{is_falsy, is_truthy},
    types::SystemUserRole,
};

use super::protocol;

pub const ENV_SIGNING_SECRET_KEY: &str = "DSP_SIGNING_SECRET_KEY";
pub const ENV_COOKIE_PREFIX: &str = "DSP_COOKIE_PREFIX";
pub const ENV_COOKIE_DOMAIN: &str = "DSP_COOKIE_DOMAIN";
pub const ENV_COOKIE_PATH: &str = "DSP_COOKIE_PATH";
pub const ENV_COOKIE_SECURE: &str = "DSP_COOKIE_SECURE";
pub const ENV_COOKIE_HTTP_ONLY: &str = "DSP_COOKIE_HTTP_ONLY";
pub const ENV_COOKIE_SAME_SITE: &str = "DSP_COOKIE_SAME_SITE";
pub const ENV_SIGNING_EXPIRY_SECONDS: &str = "DSP_SIGNING_EXPIRY_SECONDS";
pub const ENV_ISSUE_ALLOWED_ROLES: &str = "DSP_ISSUE_ALLOWED_ROLES";
pub const ENV_EDGE_TOKENS: &str = "DSP_EDGE_TOKENS";
pub const ENV_EDGE_CALLBACK_WINDOW_SECONDS: &str = "DSP_EDGE_CALLBACK_WINDOW_SECONDS";
pub const ENV_EDGE_TICKET_TOLERANCE_SECONDS: &str = "DSP_EDGE_TICKET_TOLERANCE_SECONDS";

/// 密钥最小长度（字节）。HMAC-SHA256 的密钥短于摘要长度会削弱安全性，而密钥过短
/// 不会有任何报错——短的照样签得出、照样验得过，只在强度上静默变差。
pub const MIN_SECRET_KEY_BYTES: usize = 32;

/// DSP 凭证寿命上限（秒）= 365 天。它不是业务需要，是给 `expiry-seconds` 的
/// 「单位写错」兜底：填成毫秒量级时算出来的 exp 仍是一个合法的秒级数值，只有时长
/// 这一层能看出「这个有效期长得不像话」。
pub const MAX_EXPIRY_SECONDS: i64 = 31_536_000;

/// 环境变量查值：`Ok(None)` = 未设置，`Ok(Some(v))` = 原始值（不 trim），`Err` = 值
/// 不是合法 UTF-8 之类的读取失败。
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Result<Option<String>, String>;

/// 校验通过后的 DSP 配置快照（不可变；按 `Arc` 在签发与校验两处共享）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DspConfig {
    /// Cookie 名前缀，实际名字由 [`cookie_name`](Self::cookie_name) 拼出。
    pub cookie_prefix: String,
    /// Cookie 的 `Domain`；`None` = 不写 `Domain`（只绑本站 host）。
    pub cookie_domain: Option<String>,
    /// Cookie 的 `Path`。
    pub cookie_path: String,
    /// 是否写 `Secure`（默认 `true`）。
    pub cookie_secure: bool,
    /// 是否写 `HttpOnly`（默认 `true`）。
    pub cookie_http_only: bool,
    /// Cookie 的 `SameSite`，规范拼写（`Strict` / `Lax` / `None`）。
    pub cookie_same_site: String,
    /// 签发端密钥（UTF-8 原文，不 trim）：边缘侧持有同一份。
    pub signing_secret_key: String,
    /// DSP 凭证有效期（秒），决定 payload 的 `exp`，同时也是 Cookie 的 `Max-Age`。
    pub signing_expiry_seconds: i64,
    /// 允许下发 DSP 凭证的角色 code 集合（Java `RoleEnum` 的 code）。
    pub issue_allowed_roles: BTreeSet<String>,
    /// 回流密钥表：**表长即槽位数**，**顺序即槽位**（`slot = kid mod slotCount`；
    /// 加边缘只能往表尾追加，插在中间会把后面所有边缘的槽位整体挪一位）。
    pub edge_tokens: Vec<String>,
    /// 回流 `timestamp` 与本机时间的允许偏差（秒）。
    pub edge_callback_window_seconds: i64,
    /// 判载荷是否过期时的时钟容差（秒）。
    pub edge_ticket_tolerance_seconds: i64,
}

impl DspConfig {
    /// 从进程环境读取（[`from_lookup`](Self::from_lookup) 的环境源）。非 UTF-8 的值
    /// 按读取失败处理：它不可能是一把合法的密钥，静默当成未设置才是最坏的选择。
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::from_lookup(&|name| match std::env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name} is not valid UTF-8")),
        })
    }

    /// 读取 + 启动期校验（Java `DspProperties.validate()` 的逐条口径）。返回
    /// `Ok(None)` 表示 DSP 整体关闭：`DSP_SIGNING_SECRET_KEY` 未设置、空串或全空白。
    ///
    /// 顺序与 Java 一致：Cookie 名前缀 → 路径 → SameSite → 签名密钥长度 → HMAC
    /// 自检 → 有效期 → 角色表 → 回流密钥表 → 时间窗 → 容差。任一不合法返回
    /// `Err`，调用方据此拒绝启动（宁可起不来，不要跑起来了却静默降级）。
    pub fn from_lookup(
        get: &dyn Fn(&str) -> Result<Option<String>, String>,
    ) -> Result<Option<Self>, String> {
        // 总开关：未设置 / 空串 / 全空白 → 关闭（compose 会把未设置的变量以空串传入）。
        let signing_secret_key = match get(ENV_SIGNING_SECRET_KEY)? {
            Some(value) if !value.trim().is_empty() => value,
            _ => return Ok(None),
        };

        let cookie_prefix = require_non_blank(get, ENV_COOKIE_PREFIX)?;
        if !is_cookie_token(&cookie_prefix) {
            return Err(format!(
                "\"{ENV_COOKIE_PREFIX}\" must be a cookie-name token (ASCII, no spaces, ';' or '='), got {cookie_prefix:?}"
            ));
        }
        // cookie.domain 有意允许留空：空串是它的合法取值（不写 Domain）——但那必须
        // 来自显式配置之外也别无他法，留空即 None。
        let cookie_domain = match get(ENV_COOKIE_DOMAIN)? {
            Some(value) if !value.trim().is_empty() => {
                if !is_cookie_token(&value) {
                    return Err(format!(
                        "\"{ENV_COOKIE_DOMAIN}\" must be a bare domain (no spaces, ';' or ','), got {value:?}"
                    ));
                }
                Some(value)
            },
            _ => None,
        };
        let cookie_path = require_non_blank(get, ENV_COOKIE_PATH)?;
        if !cookie_path.starts_with('/') || !is_cookie_token(&cookie_path) {
            return Err(format!(
                "\"{ENV_COOKIE_PATH}\" must start with '/' and contain no spaces or ';', got {cookie_path:?}"
            ));
        }
        let cookie_same_site = canonical_same_site(&require_non_blank(get, ENV_COOKIE_SAME_SITE)?)?;
        // 两个布尔安全开关默认取严格侧：未设置 / 空白 / 不认识的值都保持开启，
        // 只有显式 0 / false / no / off 才关。
        let cookie_secure = default_on_flag(get, ENV_COOKIE_SECURE)?;
        let cookie_http_only = default_on_flag(get, ENV_COOKIE_HTTP_ONLY)?;

        // 密钥长度按 UTF-8 字节计，密钥原文不 trim（边缘持有的是同一串字节）。
        if signing_secret_key.len() < MIN_SECRET_KEY_BYTES {
            return Err(format!(
                "\"{ENV_SIGNING_SECRET_KEY}\" must be at least {MIN_SECRET_KEY_BYTES} bytes (HMAC-SHA256 key length), got {} bytes",
                signing_secret_key.len()
            ));
        }
        // HMAC 实现用公开测试向量验一遍：挡的是「这台机器上的实现悄悄走了预期之外
        // 的路径」——症状是上线后所有凭证签得不对、边缘一律验不过。
        protocol::self_test()?;

        let signing_expiry_seconds = parse_integer(get, ENV_SIGNING_EXPIRY_SECONDS)?;
        if signing_expiry_seconds <= 0 || signing_expiry_seconds > MAX_EXPIRY_SECONDS {
            return Err(format!(
                "\"{ENV_SIGNING_EXPIRY_SECONDS}\" must be in 1..={MAX_EXPIRY_SECONDS} seconds, got {signing_expiry_seconds} (a millisecond-scale value is rejected)",
            ));
        }

        let issue_allowed_roles =
            parse_allowed_roles(&require_non_blank(get, ENV_ISSUE_ALLOWED_ROLES)?)?;
        let edge_tokens = parse_edge_tokens(
            &require_non_blank(get, ENV_EDGE_TOKENS)?,
            &signing_secret_key,
        )?;

        let edge_callback_window_seconds = parse_integer(get, ENV_EDGE_CALLBACK_WINDOW_SECONDS)?;
        if edge_callback_window_seconds <= 0 {
            return Err(format!(
                "\"{ENV_EDGE_CALLBACK_WINDOW_SECONDS}\" must be a positive number of seconds, got {edge_callback_window_seconds}"
            ));
        }
        let edge_ticket_tolerance_seconds = parse_integer(get, ENV_EDGE_TICKET_TOLERANCE_SECONDS)?;
        if edge_ticket_tolerance_seconds < 0 {
            return Err(format!(
                "\"{ENV_EDGE_TICKET_TOLERANCE_SECONDS}\" must not be negative, got {edge_ticket_tolerance_seconds}"
            ));
        }
        if edge_ticket_tolerance_seconds > signing_expiry_seconds {
            return Err(format!(
                "\"{ENV_EDGE_TICKET_TOLERANCE_SECONDS}\" ({edge_ticket_tolerance_seconds}) must not exceed \"{ENV_SIGNING_EXPIRY_SECONDS}\" ({signing_expiry_seconds}) — a tolerance close to the ticket lifetime means nothing bounds it",
            ));
        }

        Ok(Some(Self {
            cookie_prefix,
            cookie_domain,
            cookie_path,
            cookie_secure,
            cookie_http_only,
            cookie_same_site: cookie_same_site.to_string(),
            signing_secret_key,
            signing_expiry_seconds,
            issue_allowed_roles,
            edge_tokens,
            edge_callback_window_seconds,
            edge_ticket_tolerance_seconds,
        }))
    }

    /// 拼出 Cookie 对外名字（`<prefix>Sign` / `<prefix>Payload`）。这个约定只在这里
    /// 出现一处，边缘侧对齐时只看它。
    pub fn cookie_name(&self, field: &str) -> String {
        format!("{}{field}", self.cookie_prefix)
    }

    /// 角色代码是否在允许下发 DSP 凭证的范围内。
    pub fn allows_issue_for_role(&self, role_code: &str) -> bool {
        self.issue_allowed_roles.contains(role_code)
    }

    /// 令牌响应里的 `userRoles`（code 列表）命中任一白名单角色即放行；列表为空不
    /// 发凭证——「没有角色信息」不等于「有发凭证资格」。
    pub fn allows_any_role(&self, role_codes: &[String]) -> bool {
        role_codes
            .iter()
            .any(|code| self.allows_issue_for_role(code))
    }

    /// 槽位数（= 回流密钥表的长度）。边缘侧的 `DSP_EDGE_SLOT_COUNT` 必须与它一致。
    pub fn edge_slot_count(&self) -> usize {
        self.edge_tokens.len()
    }

    /// 按槽位取回流密钥（`slot = kid mod slotCount`，取模只在校验处做一次）。
    pub fn edge_token(&self, slot: usize) -> &str {
        &self.edge_tokens[slot]
    }
}

/// 没有默认值的必填项：不能被省略，也不能是空串 / 全空白。
fn require_non_blank(
    get: &dyn Fn(&str) -> Result<Option<String>, String>,
    name: &str,
) -> Result<String, String> {
    match get(name)? {
        Some(value) if !value.trim().is_empty() => Ok(value),
        _ => Err(format!(
            "\"{name}\" must be set to a non-blank value when DSP is enabled (\"{ENV_SIGNING_SECRET_KEY}\" is configured); see .env.example"
        )),
    }
}

/// 默认开启的布尔开关（`Secure` / `HttpOnly`）：未设置、空串、空白或不认识的值都
/// 保持开启；只有显式 `0` / `false` / `no` / `off`（大小写不敏感）才关。
fn default_on_flag(
    get: &dyn Fn(&str) -> Result<Option<String>, String>,
    name: &str,
) -> Result<bool, String> {
    let Some(raw) = get(name)? else {
        return Ok(true);
    };
    if is_truthy(&raw) {
        return Ok(true);
    }
    if is_falsy(&raw) {
        return Ok(false);
    }
    Ok(true)
}

fn parse_integer(
    get: &dyn Fn(&str) -> Result<Option<String>, String>,
    name: &str,
) -> Result<i64, String> {
    let raw = require_non_blank(get, name)?;
    raw.trim()
        .parse::<i64>()
        .map_err(|_| format!("\"{name}\" must be an integer number of seconds, got {raw:?}"))
}

/// `SameSite` 取值：`Strict` / `Lax` / `None`，大小写不敏感、首尾空白裁掉，输出规范
/// 拼写（Java 原样透传；这里把拼错的值变成启动失败，而不是一个被浏览器静默忽略的
/// Cookie 属性）。
fn canonical_same_site(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "strict" => Ok("Strict"),
        "lax" => Ok("Lax"),
        "none" => Ok("None"),
        _ => Err(format!(
            "\"{ENV_COOKIE_SAME_SITE}\" must be one of Strict / Lax / None, got {raw:?}"
        )),
    }
}

/// 允许发凭证的角色代码表（逗号分隔）。每一项都对照真实角色枚举
/// （[`SystemUserRole::from_code`]），拼错就启动失败——写错一个角色的后果是
/// 「那类人静默拿不到凭证」。空项同样拦下。
fn parse_allowed_roles(raw: &str) -> Result<BTreeSet<String>, String> {
    let mut roles = BTreeSet::new();
    for part in raw.split(',') {
        let code = part.trim();
        if code.is_empty() {
            return Err(format!(
                "\"{ENV_ISSUE_ALLOWED_ROLES}\" contains an empty entry (no blanks after commas), got {raw:?}"
            ));
        }
        if SystemUserRole::from_code(code).is_none() {
            return Err(format!(
                "\"{ENV_ISSUE_ALLOWED_ROLES}\" contains an unknown role code {code:?} (expected one of ADMIN, MAP_MANAGER, MAP_BETA, MAP_PUNCTUATE, MAP_USER, VISITOR), got {raw:?}"
            ));
        }
        roles.insert(code.to_string());
    }
    Ok(roles)
}

/// 回流密钥表逐槽检查（Java `validateEdgeTokens`）：每槽非空、互不重复、不带首尾
/// 空白、长度达标，且不得等于签发密钥——后者那份配置看起来毫无异常，唯一后果是两段
/// 签名不再互不可换（两段待签串只靠换行的个数区分）。
fn parse_edge_tokens(raw: &str, signing_key: &str) -> Result<Vec<String>, String> {
    let mut tokens = Vec::new();
    for (index, part) in raw.split(',').enumerate() {
        if part.trim().is_empty() {
            return Err(format!(
                "\"{ENV_EDGE_TOKENS}[{index}]\" is blank — an empty slot rejects every callback that lands on it",
            ));
        }
        if part != part.trim() {
            return Err(format!(
                "\"{ENV_EDGE_TOKENS}[{index}]\" has surrounding whitespace — it would never match the edge's key byte for byte",
            ));
        }
        if part.len() < MIN_SECRET_KEY_BYTES {
            return Err(format!(
                "\"{ENV_EDGE_TOKENS}[{index}]\" is only {} bytes, at least {MIN_SECRET_KEY_BYTES} bytes are required (HMAC-SHA256 key length)",
                part.len()
            ));
        }
        if tokens.iter().any(|seen| seen == part) {
            return Err(format!(
                "\"{ENV_EDGE_TOKENS}[{index}]\" duplicates an earlier slot — distinct keys are what keeps one edge's leak from affecting the others",
            ));
        }
        if part == signing_key {
            return Err(format!(
                "\"{ENV_EDGE_TOKENS}[{index}]\" equals \"{ENV_SIGNING_SECRET_KEY}\" — the two keys must differ, otherwise the two signature legs are interchangeable",
            ));
        }
        tokens.push(part.to_string());
    }
    Ok(tokens)
}

/// RFC 6265 的 token 字符集（`%x21 / %x23-2B / %x2D-3A / %x3C-5B / %x5D-7E`）：Cookie
/// 名、`Domain`、`Path` 都用它把关——排除 CTL、空格、`\"` `,` `;` `\\` 与非 ASCII，
/// 这些字符进了 Set-Cookie 要么拆出一个新属性，要么让浏览器丢弃整条 Cookie。
fn is_cookie_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| matches!(b, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    /// 明显的测试假值（敏感信息红线：不是任何环境的真实密钥）。
    const KEY: &str = "dsp-config-test-signing-key-0123456789abcdef";
    const EDGE_A: &str = "dsp-config-test-edge-key-a-0123456789abcdef";
    const EDGE_B: &str = "dsp-config-test-edge-key-b-0123456789abcdef";

    /// 一份合法配置，每个用例只改其中一项。`DSP_COOKIE_SECURE` /
    /// `DSP_COOKIE_HTTP_ONLY` 故意不配：验证默认严格侧。
    fn valid_env() -> BTreeMap<&'static str, String> {
        BTreeMap::from([
            (ENV_SIGNING_SECRET_KEY, KEY.to_string()),
            (ENV_COOKIE_PREFIX, "gcs_".to_string()),
            (ENV_COOKIE_DOMAIN, String::new()),
            (ENV_COOKIE_PATH, "/".to_string()),
            (ENV_COOKIE_SAME_SITE, "Lax".to_string()),
            (ENV_SIGNING_EXPIRY_SECONDS, "3600".to_string()),
            (
                ENV_ISSUE_ALLOWED_ROLES,
                "ADMIN,MAP_MANAGER,MAP_BETA".to_string(),
            ),
            (ENV_EDGE_TOKENS, format!("{EDGE_A},{EDGE_B}")),
            (ENV_EDGE_CALLBACK_WINDOW_SECONDS, "300".to_string()),
            (ENV_EDGE_TICKET_TOLERANCE_SECONDS, "60".to_string()),
        ])
    }

    fn parse(env: &BTreeMap<&'static str, String>) -> Result<Option<DspConfig>, String> {
        DspConfig::from_lookup(&|name| Ok(env.get(name).cloned()))
    }

    /// 断言 `Err` 且文案点名出错的变量，返回文案供进一步断言。
    fn expect_err(env: &BTreeMap<&'static str, String>, name: &str) -> String {
        let err = parse(env).expect_err("config must be rejected");
        assert!(err.contains(name), "error must name {name}: {err}");
        err
    }

    /// 成功一例：全部字段按原文落位；Domain 留空 → None；布尔默认 true；SameSite
    /// 规范拼写；角色表去序、回流表保序（顺序即槽位）。
    #[test]
    fn valid_config_parses_every_field() {
        let config = parse(&valid_env()).expect("valid config").expect("DSP on");
        assert_eq!(config.cookie_prefix, "gcs_");
        assert_eq!(config.cookie_name("Sign"), "gcs_Sign");
        assert_eq!(config.cookie_name(protocol::FIELD_PAYLOAD), "gcs_Payload");
        assert_eq!(config.cookie_domain, None);
        assert_eq!(config.cookie_path, "/");
        assert!(config.cookie_secure);
        assert!(config.cookie_http_only);
        assert_eq!(config.cookie_same_site, "Lax");
        assert_eq!(config.signing_secret_key, KEY);
        assert_eq!(config.signing_expiry_seconds, 3600);
        assert_eq!(
            config.issue_allowed_roles,
            BTreeSet::from([
                "ADMIN".to_string(),
                "MAP_BETA".to_string(),
                "MAP_MANAGER".to_string()
            ])
        );
        assert_eq!(config.edge_tokens, vec![EDGE_A, EDGE_B]);
        assert_eq!(config.edge_slot_count(), 2);
        assert_eq!(config.edge_token(1), EDGE_B);
        assert_eq!(config.edge_callback_window_seconds, 300);
        assert_eq!(config.edge_ticket_tolerance_seconds, 60);
        assert!(config.allows_issue_for_role("MAP_BETA"));
        assert!(!config.allows_issue_for_role("MAP_USER"));
        assert!(config.allows_any_role(&["MAP_USER".into(), "ADMIN".into()]));
        assert!(!config.allows_any_role(&[]));
    }

    /// 总开关：密钥未设置 / 空串 / 全空白 → `Ok(None)`（DSP 整体关闭，不进校验）。
    /// 即便其余 `DSP_*` 配得一团糟也不会报错——关闭就是不启动这条链路。
    #[test]
    fn blank_signing_key_turns_dsp_off() {
        let mut env = valid_env();
        env.remove(ENV_SIGNING_SECRET_KEY);
        env.insert(ENV_COOKIE_PATH, String::new());
        assert_eq!(parse(&env), Ok(None));

        for blank in ["", " ", "\t\n"] {
            let mut env = valid_env();
            env.insert(ENV_SIGNING_SECRET_KEY, blank.to_string());
            assert_eq!(parse(&env), Ok(None), "secret {blank:?} must turn DSP off");
        }

        // 空环境（compose 未设置任何 DSP_*）同样关闭。
        assert_eq!(DspConfig::from_lookup(&|_| Ok(None)), Ok(None));
    }

    /// 查值失败（非 UTF-8 的环境变量）原样上抛，不静默当成未设置。
    #[test]
    fn lookup_failure_propagates() {
        let err = DspConfig::from_lookup(&|name| {
            if name == ENV_SIGNING_SECRET_KEY {
                Err("not utf8".to_string())
            } else {
                Ok(None)
            }
        })
        .expect_err("must fail");
        assert_eq!(err, "not utf8");
    }

    /// 必填项缺失 / 空串 / 空白 → 启动失败并点名变量（compose 把未设置项以空串传入）。
    #[test]
    fn required_variables_must_be_non_blank() {
        for name in [
            ENV_COOKIE_PREFIX,
            ENV_COOKIE_PATH,
            ENV_COOKIE_SAME_SITE,
            ENV_SIGNING_EXPIRY_SECONDS,
            ENV_ISSUE_ALLOWED_ROLES,
            ENV_EDGE_TOKENS,
            ENV_EDGE_CALLBACK_WINDOW_SECONDS,
            ENV_EDGE_TICKET_TOLERANCE_SECONDS,
        ] {
            let mut env = valid_env();
            env.remove(name);
            expect_err(&env, name);
            for blank in ["", "   "] {
                let mut env = valid_env();
                env.insert(name, blank.to_string());
                expect_err(&env, name);
            }
        }
    }

    /// Cookie 名前缀 / Domain / Path 的形态：必须是能安全进 Set-Cookie 的 token。
    #[test]
    fn cookie_shape_variables_are_validated() {
        // '=' 在 RFC 6265 token 里合法（Java 只判非空）；这里只拒会拆坏 Set-Cookie 的字符
        for bad in ["a b", "a;b", "a\"b", ",", "", "名", "gcs_\n"] {
            let mut env = valid_env();
            env.insert(ENV_COOKIE_PREFIX, bad.to_string());
            expect_err(&env, ENV_COOKIE_PREFIX);
        }
        for bad in [".example.com;", "example com", "a,b"] {
            let mut env = valid_env();
            env.insert(ENV_COOKIE_DOMAIN, bad.to_string());
            expect_err(&env, ENV_COOKIE_DOMAIN);
        }
        for bad in ["api", " /api", "/a;b", "/a b"] {
            let mut env = valid_env();
            env.insert(ENV_COOKIE_PATH, bad.to_string());
            expect_err(&env, ENV_COOKIE_PATH);
        }

        // 合法：带点的父域、空白 Domain 视为留空、多段路径。
        let mut env = valid_env();
        env.insert(ENV_COOKIE_DOMAIN, ".example.com".to_string());
        env.insert(ENV_COOKIE_PATH, "/api/v1".to_string());
        let config = parse(&env).expect("valid").expect("on");
        assert_eq!(config.cookie_domain.as_deref(), Some(".example.com"));
        assert_eq!(config.cookie_path, "/api/v1");
        env.insert(ENV_COOKIE_DOMAIN, "  ".to_string());
        assert_eq!(parse(&env).expect("valid").expect("on").cookie_domain, None);
    }

    /// SameSite 只认 Strict / Lax / None（大小写不敏感、裁空白），输出规范拼写。
    #[test]
    fn same_site_is_canonicalised() {
        for (raw, canonical) in [("Lax", "Lax"), ("strict", "Strict"), (" NONE ", "None")] {
            let mut env = valid_env();
            env.insert(ENV_COOKIE_SAME_SITE, raw.to_string());
            assert_eq!(
                parse(&env).expect("valid").expect("on").cookie_same_site,
                canonical
            );
        }
        for bad in ["lax;", "Never", "1"] {
            let mut env = valid_env();
            env.insert(ENV_COOKIE_SAME_SITE, bad.to_string());
            expect_err(&env, ENV_COOKIE_SAME_SITE);
        }
    }

    /// 两个布尔开关：未设置 / 空串 / 空白 / 不认识的值 → 默认 true（严格侧）；
    /// 显式 0 / false / no / off（大小写不敏感）→ false；显式 1 / true / yes / on → true。
    #[test]
    fn secure_and_http_only_default_to_the_strict_side() {
        for name in [ENV_COOKIE_SECURE, ENV_COOKIE_HTTP_ONLY] {
            for value in [None, Some(""), Some("  "), Some("maybe")] {
                let mut env = valid_env();
                match value {
                    Some(v) => env.insert(name, v.to_string()),
                    None => env.remove(name),
                };
                let config = parse(&env).expect("valid").expect("on");
                let flag = if name == ENV_COOKIE_SECURE {
                    config.cookie_secure
                } else {
                    config.cookie_http_only
                };
                assert!(flag, "{name}={value:?} must default to true");
            }
            for value in ["0", "false", "FALSE", "No", " off "] {
                let mut env = valid_env();
                env.insert(name, value.to_string());
                let config = parse(&env).expect("valid").expect("on");
                let flag = if name == ENV_COOKIE_SECURE {
                    config.cookie_secure
                } else {
                    config.cookie_http_only
                };
                assert!(!flag, "{name}={value:?} must be off");
            }
            for value in ["1", "true", "YES", "on"] {
                let mut env = valid_env();
                env.insert(name, value.to_string());
                let config = parse(&env).expect("valid").expect("on");
                let flag = if name == ENV_COOKIE_SECURE {
                    config.cookie_secure
                } else {
                    config.cookie_http_only
                };
                assert!(flag, "{name}={value:?} must be on");
            }
        }
    }

    /// 签名密钥按 UTF-8 字节计不足 32 → 拒绝。
    #[test]
    fn short_signing_key_is_rejected() {
        let mut env = valid_env();
        env.insert(ENV_SIGNING_SECRET_KEY, "x".repeat(31));
        let err = expect_err(&env, ENV_SIGNING_SECRET_KEY);
        assert!(err.contains("31 bytes"), "{err}");

        let mut env = valid_env();
        env.insert(ENV_SIGNING_SECRET_KEY, "x".repeat(32));
        assert!(parse(&env).expect("valid").is_some());
    }

    /// 有效期：1 与 365 天（含）合法，0 / 负数 / 超限（毫秒量级）拒绝。
    #[test]
    fn expiry_seconds_must_be_within_one_year() {
        // 容差仍配成 60：有效期 1 秒时它超过有效期被拒，是另一条约束，这里只看有效期本身
        for (raw, ok) in [
            ("60", true),
            ("31536000", true),
            ("59", false),
            ("0", false),
            ("-1", false),
            ("31536001", false),
            ("2592000000", false),
            ("abc", false),
            ("1.5", false),
        ] {
            let mut env = valid_env();
            env.insert(ENV_SIGNING_EXPIRY_SECONDS, raw.to_string());
            assert_eq!(
                parse(&env).is_ok(),
                ok,
                "{ENV_SIGNING_EXPIRY_SECONDS}={raw:?}"
            );
        }
    }

    /// 角色表：逗号后留空、未知 code（含历史名 MAP_NEIGUI、大小写不符）都拒绝；
    /// 逗号两侧空白允许（Java `strip()`）。
    #[test]
    fn allowed_roles_must_be_real_role_codes() {
        for raw in [
            "ADMIN,",
            ",ADMIN",
            "ADMIN,,MAP_BETA",
            "SUPERUSER",
            "MAP_NEIGUI",
            "admin",
        ] {
            let mut env = valid_env();
            env.insert(ENV_ISSUE_ALLOWED_ROLES, raw.to_string());
            expect_err(&env, ENV_ISSUE_ALLOWED_ROLES);
        }
        let mut env = valid_env();
        env.insert(ENV_ISSUE_ALLOWED_ROLES, " ADMIN , map_beta ".to_string());
        let err = expect_err(&env, ENV_ISSUE_ALLOWED_ROLES);
        assert!(err.contains("map_beta"), "{err}");
        env.insert(ENV_ISSUE_ALLOWED_ROLES, " ADMIN , MAP_BETA ".to_string());
        let config = parse(&env).expect("valid").expect("on");
        assert_eq!(
            config.issue_allowed_roles,
            BTreeSet::from(["ADMIN".to_string(), "MAP_BETA".to_string()])
        );
    }

    /// 回流密钥表：空槽、首尾空白、过短、重复、与签发密钥相同，逐槽拒绝并报下标。
    #[test]
    fn edge_tokens_are_validated_per_slot() {
        let short = "short";
        for (raw, needle) in [
            (format!("{EDGE_A},"), "DSP_EDGE_TOKENS[1]"),
            (format!("{EDGE_A}, {EDGE_B}"), "DSP_EDGE_TOKENS[1]"),
            (format!("{EDGE_A},{short}"), "DSP_EDGE_TOKENS[1]"),
            (format!("{EDGE_A},{EDGE_A}"), "DSP_EDGE_TOKENS[1]"),
            (format!("{EDGE_A},{KEY}"), "DSP_EDGE_TOKENS[1]"),
        ] {
            let mut env = valid_env();
            env.insert(ENV_EDGE_TOKENS, raw);
            let err = expect_err(&env, ENV_EDGE_TOKENS);
            assert!(err.contains(needle), "{err}");
        }
        // 只有一把回流密钥也是合法表（槽位数 1）。
        let mut env = valid_env();
        env.insert(ENV_EDGE_TOKENS, EDGE_A.to_string());
        let config = parse(&env).expect("valid").expect("on");
        assert_eq!(config.edge_slot_count(), 1);
    }

    /// 时间窗必须为正；容差 0 合法、负数拒绝、大于有效期拒绝（等于有效期合法）。
    #[test]
    fn callback_window_and_ticket_tolerance_are_bounded() {
        for raw in ["0", "-5", "abc"] {
            let mut env = valid_env();
            env.insert(ENV_EDGE_CALLBACK_WINDOW_SECONDS, raw.to_string());
            expect_err(&env, ENV_EDGE_CALLBACK_WINDOW_SECONDS);
        }
        for raw in ["-1", "3601"] {
            let mut env = valid_env();
            env.insert(ENV_EDGE_TICKET_TOLERANCE_SECONDS, raw.to_string());
            expect_err(&env, ENV_EDGE_TICKET_TOLERANCE_SECONDS);
        }
        for raw in ["0", "3600"] {
            let mut env = valid_env();
            env.insert(ENV_EDGE_TICKET_TOLERANCE_SECONDS, raw.to_string());
            assert!(parse(&env).expect("valid").is_some(), "tolerance {raw}");
        }
    }

    /// 校验顺序对齐 Java：密钥长度先于其它项报错，角色表先于回流表。
    #[test]
    fn validation_order_matches_java() {
        let mut env = valid_env();
        env.insert(ENV_SIGNING_SECRET_KEY, "x".repeat(31));
        env.insert(ENV_ISSUE_ALLOWED_ROLES, "NOPE".to_string());
        env.insert(ENV_EDGE_TOKENS, "short".to_string());
        expect_err(&env, ENV_SIGNING_SECRET_KEY);

        let mut env = valid_env();
        env.insert(ENV_ISSUE_ALLOWED_ROLES, "NOPE".to_string());
        env.insert(ENV_EDGE_TOKENS, "short".to_string());
        expect_err(&env, ENV_ISSUE_ALLOWED_ROLES);
    }

    #[test]
    fn cookie_token_charset_follows_rfc6265() {
        for ok in [
            "a",
            "gcs_",
            "_dsp-1.2",
            ".example.com",
            "/api/v1",
            "~!@#$%&*()+|^`{}",
        ] {
            assert!(is_cookie_token(ok), "{ok:?}");
        }
        for bad in [
            "", "a b", "a;b", "a,b", "a\"b", "a\\b", "a\tb", "名", "a\u{7f}b",
        ] {
            assert!(!is_cookie_token(bad), "{bad:?}");
        }
    }
}
