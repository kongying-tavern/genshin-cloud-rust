use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use jsonwebtoken::{
    Algorithm, DecodingKey, EncodingKey, Header, Validation, crypto::rust_crypto::DEFAULT_PROVIDER,
    decode, encode,
};
use rsa::{
    pkcs1::DecodeRsaPrivateKey,
    pkcs8::{DecodePrivateKey, EncodePublicKey},
    traits::PublicKeyParts,
};

use crate::errors::DomainError;
use crate::models::SysUserVO;

/// HMAC key pair for `secret`. jsonwebtoken 12 returns a `Result` here because
/// it rejects an empty secret; `jwt_secret_raw` already guarantees a non-empty
/// value (and `main` refuses to start with a missing or short one), so an
/// error means the environment is unusable and failing fast is right.
fn hmac_keys(secret: &str) -> (EncodingKey, DecodingKey) {
    let encoding = EncodingKey::from_secret(secret.as_bytes())
        .expect("JWT_SECRET must not be empty (see .env.example)");
    let decoding = DecodingKey::from_secret(secret.as_bytes())
        .expect("JWT_SECRET must not be empty (see .env.example)");
    (encoding, decoding)
}

pub static JWT_SECRET: Lazy<(EncodingKey, DecodingKey)> = Lazy::new(|| {
    // jsonwebtoken requires an explicit process-level CryptoProvider.
    // Install the rust_crypto (ring-based) provider before any JWT operation.
    let _ = DEFAULT_PROVIDER.install_default();

    hmac_keys(&jwt_secret_raw())
});

/// The raw JWT secret (env `JWT_SECRET`, **required**). There is deliberately
/// no dev default: a predictable secret would let anyone forge tokens, and the
/// JWKS endpoint must never publish an HMAC signing key.
///
/// Generates a strong secret with, e.g.:
///   openssl rand -base64 48
pub fn jwt_secret_raw() -> String {
    std::env::var("JWT_SECRET").unwrap_or_else(|_| {
        panic!(
            "JWT_SECRET must be set (see .env.example); generate one with: openssl rand -base64 48"
        )
    })
}

/// The RSA private key PEM (env `JWT_RSA_PRIVATE_KEY_PEM`, optional).
/// When set, tokens are signed with RS256 and the JWKS endpoint publishes the
/// RSA public key. When unset, the workspace stays on HS256.
pub fn jwt_rsa_private_key_pem() -> Option<String> {
    std::env::var("JWT_RSA_PRIVATE_KEY_PEM")
        .ok()
        .map(|v| decode_pem_escapes(&v))
}

/// Undo the `\n` escaping a single-line env file forces on a PEM.
///
/// Docker compose's `env_file` cannot carry a multi-line value, so a PEM there
/// has to be written on one line with `\n` escapes — and what the process
/// receives is the two characters `\` + `n`, not a newline. Parsing that fails,
/// and the signing layer silently keeps using HS256 while the deployment looks
/// healthy (the JWKS just answers `{"keys":[]}`). Decoding here means either
/// spelling works, and no wrapper script is needed to make a compose deployment
/// actually use RSA.
///
/// Only the escape sequence is rewritten, so a real multi-line PEM passes
/// through untouched; stray literal backslashes elsewhere are left alone.
fn decode_pem_escapes(value: &str) -> String {
    if !value.contains("\\n") {
        return value.to_string();
    }
    value.replace("\\n", "\n")
}

/// Historical RSA **public** key PEMs (env `JWT_RSA_VERIFY_KEYS`, optional).
/// **Comma**-separated list (each entry may itself be a multi-line PEM — the
/// newlines inside a PEM must NOT be treated as separators). Keys listed
/// here are accepted for verification (and published in the JWKS) but never
/// used for signing — that's what makes key rotation possible without
/// invalidating live tokens.
pub fn jwt_rsa_verify_keys() -> Vec<String> {
    let Some(v) = std::env::var("JWT_RSA_VERIFY_KEYS").ok() else {
        return Vec::new();
    };
    // Each entry may carry the same `\n` escaping as the private key above.
    let v = decode_pem_escapes(&v);
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Whether RS256 signing is active (an RSA private key is configured).
pub fn is_rsa_signing() -> bool {
    jwt_rsa_private_key_pem().is_some()
}

/// The active signing algorithm.
/// HS256 verification is opt-in via `JWT_ACCEPT_HS256=true` (local/dev only);
/// RSA mode never accepts HMAC signatures by default.
fn accept_alg(alg: Algorithm) -> bool {
    // HS256 is rejected only when RSA signing is active (HMAC downgrade); a
    // pure-HS256 deployment keeps working, and JWT_ACCEPT_HS256=true forces
    // acceptance even in RSA mode (local/dev).
    if alg == Algorithm::HS256 {
        !is_rsa_signing() || crate::env_flags::env_flag("JWT_ACCEPT_HS256")
    } else {
        true
    }
}

fn jwt_alg() -> Algorithm {
    if is_rsa_signing() {
        Algorithm::RS256
    } else {
        Algorithm::HS256
    }
}

/// The JWKS key id of the i-th RSA key: v1 is always the *current* signing
/// key (the private key's public half); the historical verify keys follow in
/// configuration order (v2, v3, ...). Stable as long as the config order is.
fn rsa_kid(index: usize) -> String {
    format!("genshin-cloud-rsa-v{}", index + 1)
}

/// Whether a PEM string is a valid RSA public key accepted by both the rsa
/// parser (used for JWKS rendering) and jsonwebtoken's verifier.
fn rsa_public_pem_parseable(pem: &str) -> bool {
    <rsa::RsaPublicKey as rsa::pkcs8::DecodePublicKey>::from_public_key_pem(pem).is_ok()
        && DecodingKey::from_rsa_pem(pem.as_bytes()).is_ok()
}

/// Validate the RSA key environment up front. Startup calls this so a malformed
/// `JWT_RSA_PRIVATE_KEY_PEM` / `JWT_RSA_VERIFY_KEYS` can never silently degrade
/// into a state where `is_rsa_signing()` is true but the loaded keys are empty
/// (all logins fail, all existing tokens become unverifiable, JWKS is empty).
pub fn validate_key_configuration() -> Result<()> {
    if let Some(pem) = jwt_rsa_private_key_pem() {
        let private = rsa::RsaPrivateKey::from_pkcs8_pem(&pem)
            .or_else(|_| rsa::RsaPrivateKey::from_pkcs1_pem(&pem))
            .map_err(|e| anyhow!("JWT_RSA_PRIVATE_KEY_PEM is not a valid RSA private key: {e}"))?;
        let public = private.to_public_key();
        let public_pem = public
            .to_public_key_pem(rsa::pkcs8::LineEnding::LF)
            .map_err(|e| anyhow!("JWT_RSA_PRIVATE_KEY_PEM public key derivation failed: {e}"))?;
        if !rsa_public_pem_parseable(&public_pem) {
            return Err(anyhow!(
                "JWT_RSA_PRIVATE_KEY_PEM public key could not be loaded for verification"
            ));
        }
        EncodingKey::from_rsa_pem(pem.as_bytes())
            .map_err(|e| anyhow!("JWT_RSA_PRIVATE_KEY_PEM rejected by signer: {e}"))?;
    }
    for (index, pem) in jwt_rsa_verify_keys().iter().enumerate() {
        if !rsa_public_pem_parseable(pem) {
            return Err(anyhow!(
                "JWT_RSA_VERIFY_KEYS entry #{} is not a valid RSA public key PEM",
                index + 1
            ));
        }
    }
    Ok(())
}

/// Lazily parsed key material for both algorithms.
pub struct JwtKeys {
    /// Key used to sign new tokens (HS256 secret or RS256 private key).
    pub encoding: EncodingKey,
    /// RSA verification keys (current + historical, in kid order), present
    /// when RSA is configured.
    pub decoding_rsa: Vec<DecodingKey>,
    /// HS256 verification key (always available — legacy tokens stay valid).
    pub decoding_hmac: DecodingKey,
    /// RSA public keys for JWKS publication: `(kid, pem)`, current first.
    pub rsa_public_keys: Vec<(String, String)>,
}

static JWT_KEYS: Lazy<JwtKeys> = Lazy::new(|| {
    let _ = DEFAULT_PROVIDER.install_default();

    let hmac = jwt_secret_raw();
    let (encoding_hmac, decoding_hmac) = hmac_keys(&hmac);

    let Some(pem) = jwt_rsa_private_key_pem() else {
        return JwtKeys {
            encoding: encoding_hmac,
            decoding_rsa: Vec::new(),
            decoding_hmac,
            rsa_public_keys: Vec::new(),
        };
    };

    match rsa::RsaPrivateKey::from_pkcs8_pem(&pem)
        .or_else(|_| rsa::RsaPrivateKey::from_pkcs1_pem(&pem))
    {
        Ok(private) => {
            let public = private.to_public_key();
            let public_pem = public.to_public_key_pem(rsa::pkcs8::LineEnding::LF).ok();
            let mut rsa_keys: Vec<(String, String)> = Vec::new(); // (kid, pem)
            if let Some(p) = public_pem.filter(|p| rsa_public_pem_parseable(p)) {
                rsa_keys.push((rsa_kid(0), p));
            }
            // Historical verify keys follow the current one, in order. Invalid
            // entries are skipped here (and rejected at startup by
            // validate_key_configuration) so JWKS never fails to render.
            for (i, verify_pem) in jwt_rsa_verify_keys().iter().enumerate() {
                // Dedup: skip a verify key that equals the current public key.
                if rsa_keys.iter().any(|(_, p)| p == verify_pem) {
                    continue;
                }
                if !rsa_public_pem_parseable(verify_pem) {
                    eprintln!("ignoring invalid JWT_RSA_VERIFY_KEYS entry #{}", i + 1);
                    continue;
                }
                rsa_keys.push((rsa_kid(i + 1), verify_pem.clone()));
            }
            let decoding_rsa = rsa_keys
                .iter()
                .filter_map(|(_, p)| DecodingKey::from_rsa_pem(p.as_bytes()).ok())
                .collect();
            let encoding = match EncodingKey::from_rsa_pem(pem.as_bytes()) {
                Ok(k) => k,
                Err(e) => {
                    eprintln!("failed to parse RSA private key PEM: {e}; falling back to HS256");
                    encoding_hmac
                },
            };
            JwtKeys {
                encoding,
                decoding_rsa,
                decoding_hmac,
                rsa_public_keys: rsa_keys,
            }
        },
        Err(e) => {
            eprintln!("failed to parse RSA private key PEM: {e}; falling back to HS256");
            JwtKeys {
                encoding: encoding_hmac,
                decoding_rsa: Vec::new(),
                decoding_hmac,
                rsa_public_keys: Vec::new(),
            }
        },
    }
});

/// Sign a token with the active algorithm.
pub fn encoding_key() -> &'static EncodingKey {
    &JWT_KEYS.encoding
}

/// Verification keys with their matching algorithms. RSA keys come in kid
/// order (current first, then historical), the HMAC fallback last — tokens
/// signed before an RSA/HS256 migration or before a key rotation stay
/// verifiable.
pub fn decoding_key_pairs() -> Vec<(&'static DecodingKey, Algorithm)> {
    if is_rsa_signing() {
        let mut v = Vec::new();
        for k in &JWT_KEYS.decoding_rsa {
            v.push((k, Algorithm::RS256));
        }
        v.push((&JWT_KEYS.decoding_hmac, Algorithm::HS256));
        v
    } else {
        vec![(&JWT_KEYS.decoding_hmac, Algorithm::HS256)]
    }
}

/// Build the JWKS (JSON Web Key Set) for the active signing scheme.
///
/// RS256: publishes **all** RSA public keys (current `v1` first, then the
/// historical `JWT_RSA_VERIFY_KEYS` in order), each with its `kid` — so
/// verifiers can follow a rotation by kid. The key used for signing is always
/// `v1`.
/// HS256: publishes an **empty** key set — the HMAC signing key is a shared
/// secret and must never be disclosed (RFC 7517 §6.4 `oct` keys are for
/// verification-only consumers in trusted environments). Deployments that
/// need JWKS-based verification should configure `JWT_RSA_PRIVATE_KEY_PEM`
/// to switch to RS256.
pub fn jwks() -> anyhow::Result<serde_json::Value> {
    use base64::Engine;
    if JWT_KEYS.rsa_public_keys.is_empty() {
        return Ok(serde_json::json!({ "keys": [] }));
    }
    let mut keys = Vec::new();
    for (kid, pem) in &JWT_KEYS.rsa_public_keys {
        let public = <rsa::RsaPublicKey as rsa::pkcs8::DecodePublicKey>::from_public_key_pem(pem)?;
        let n = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public.n().to_bytes_be());
        let e = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(public.e().to_bytes_be());
        keys.push(serde_json::json!({
            "kty": "RSA",
            "kid": kid,
            "alg": "RS256",
            "use": "sig",
            "n": n,
            "e": e,
        }));
    }
    Ok(serde_json::json!({ "keys": keys }))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthInfo {
    pub info: SysUserVO,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl AuthInfo {
    /// Whether this token belongs to the anonymous client-credentials identity
    /// (user id 0). Anonymous tokens are for read-only browsing: write
    /// operations must call `require_non_anonymous`.
    pub fn is_anonymous(&self) -> bool {
        self.info.id == 0
    }

    /// Reject anonymous (client-credentials) tokens on write operations.
    /// 业务拒绝（匿名身份调写操作）：经函数层流向 router 的
    /// internal_error，按 `DomainError::Business` 映射为 200 + 原文案。
    pub fn require_non_anonymous(&self) -> anyhow::Result<()> {
        if self.is_anonymous() {
            return Err(DomainError::Business(
                "Anonymous token is not allowed for this operation".into(),
            )
            .into());
        }
        Ok(())
    }
}

mod jwt_numeric_date {
    use chrono::{DateTime, TimeZone, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(date: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let timestamp = date.timestamp();
        serializer.serialize_i64(timestamp)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<DateTime<Utc>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Utc.timestamp_opt(i64::deserialize(deserializer)?, 0)
            .single()
            .ok_or_else(|| serde::de::Error::custom("invalid Unix timestamp value"))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Claims {
    pub sub: i64,
    pub jti: Uuid,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub iss: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub aud: String,
    #[serde(with = "jwt_numeric_date")]
    pub iat: DateTime<Utc>,
    #[serde(with = "jwt_numeric_date")]
    pub exp: DateTime<Utc>,
    /// 令牌用途：`access` | `refresh`。旧版本签发的令牌无此声明
    /// （`None`），按原有会话校验路径兼容处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
}

/// Access token 有效期：30 分钟，与 Java `JwtAccessToken`（`expires_in: 1800`）
/// 同节律（2026-12-24 维护者结论：此前的 15 天放宽撤回）。
///
/// 为什么必须是短寿命：DSP 数据防护的票据寿命必须 ≥ access token 有效期，
/// 而设计意图是「DSP 票据随令牌刷新而刷新」——token 30 分钟一刷，票据就
/// 30 分钟一换，被盗 Cookie 的可用窗口不会超过这个节律；若 token 活 15 天，
/// 票据要么活不过 token（边缘 403 时前端收不到 401、不会刷新），要么被
/// 迫放大到 15 天。前端沿用 Java 时代的 30 分钟刷新逻辑即可，无需改动。
///
/// 该常量同时用作会话存储里 access 会话的 TTL 与响应 `expires_in` ——
/// 三处（JWT `exp`、会话 TTL、`expires_in`）必须同源，否则会话行会先于
/// JWT 过期，令牌被误判为已吊销。
pub static EXPIRED_APPEND_DURATION: chrono::Duration = chrono::Duration::minutes(30);

/// Refresh token 有效期：30 天（与 refresh JWT exp 保持一致；Java 侧由
/// `oauth_client_details.refresh_token_validity` 配置，Rust 固定为此值）。
/// refresh 会话的 TTL 必须使用本常量，避免会话先于 JWT 过期导致
/// 「JWT 仍有效但刷新失败」。
pub static REFRESH_APPEND_DURATION: chrono::Duration = chrono::Duration::days(30);

pub async fn generate_token(
    now: DateTime<Utc>,
    user_id: i64,
    jti: Uuid,
    token_type: &str,
    ttl: chrono::Duration,
) -> Result<String> {
    let claims = Claims {
        sub: user_id,
        jti,
        iss: "genshin-cloud".to_string(),
        aud: "genshin-map".to_string(),
        iat: now,
        exp: now + ttl,
        token_type: Some(token_type.to_string()),
    };

    let mut header = Header::new(jwt_alg());
    // RFC 7515 §4.1.4：本仓库的 `/.well-known/jwks.json` 每把 RSA 钥匙都带
    // `kid`（当前签名钥恒为 v1），签发头必须携带同一把钥匙的 kid，外部校验方
    // 才能按 kid 选钥（Spring 生态的校验端忽略 kid，多出的头参数不影响）。
    // HS256 模式不发布 JWKS（HMAC 共享密钥不入 JWKS），头不带 kid。
    if is_rsa_signing() {
        header.kid = Some(rsa_kid(0));
    }

    encode(&header, &claims, encoding_key()).context("Failed to encode token")
}

pub async fn verify_token(token: &str) -> Result<Claims> {
    // Try the active algorithm first, then the fallback — so tokens signed
    // before an RSA/HS256 migration stay verifiable.
    let mut last_err = None;
    for (key, alg) in decoding_key_pairs() {
        if !accept_alg(alg) {
            continue;
        }
        let mut validation = Validation::new(alg);
        validation.set_issuer(&["genshin-cloud"]);
        validation.set_audience(&["genshin-map"]);
        match decode::<Claims>(token, key, &validation) {
            Ok(token_data) => return Ok(token_data.claims),
            Err(e) => last_err = Some(e),
        }
    }
    Err(anyhow::anyhow!(
        "Invalid token: {}",
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// HS256 模式（未配置 RSA）：JWKS 为空集、头不带 `kid`
    ///（HMAC 共享密钥不入 JWKS，没有可供引用的 kid）。
    /// 本用例所在进程未设 `JWT_RSA_PRIVATE_KEY_PEM`，JWT_KEYS 首次访问即在
    /// 此形态下初始化——因此同进程不能有其他触及 JWT_KEYS 的用例。
    #[tokio::test]
    async fn hs256_tokens_carry_no_kid() {
        // SAFETY: 单线程测试进程，JWT_KEYS 首次访问前设置环境变量。
        unsafe {
            std::env::set_var("JWT_SECRET", "jwt-kid-test-secret-0123456789abcd");
        }
        let token = generate_token(
            Utc::now(),
            7,
            Uuid::new_v4(),
            "access",
            chrono::Duration::days(1),
        )
        .await
        .expect("sign hs256 token");
        let header = jsonwebtoken::decode_header(&token).expect("decode header");
        assert_eq!(header.alg, Algorithm::HS256);
        assert_eq!(header.kid, None, "HS256 mode publishes no JWKS, no kid");
        let claims = verify_token(&token).await.expect("verify hs256 token");
        assert_eq!(claims.sub, 7);
    }

    /// compose `env_file` 只能放单行值，PEM 于是写成字面 `\n` 转义。未解码时
    /// 后端收到的不是换行而是两个字符，解析必然失败并静默留在 HS256——线上
    /// 就是这么跑了很久：JWKS 是空集，却没有任何请求失败。
    #[test]
    fn pem_newline_escapes_are_decoded() {
        let escaped = "-----BEGIN PRIVATE KEY-----\\nMIIEv\\n-----END PRIVATE KEY-----";
        let decoded = decode_pem_escapes(escaped);
        assert!(
            decoded.contains('\n'),
            "escaped PEM must regain real newlines"
        );
        assert!(!decoded.contains("\\n"), "no escape may survive");

        // 真正的多行 PEM 原样通过（不重复处理）。
        let multiline = "-----BEGIN PRIVATE KEY-----\nMIIEv\n-----END PRIVATE KEY-----";
        assert_eq!(decode_pem_escapes(multiline), multiline);

        // 与 PEM 无关的反斜杠不受影响。
        assert_eq!(decode_pem_escapes("path\\to\\x"), "path\\to\\x");
    }
}
