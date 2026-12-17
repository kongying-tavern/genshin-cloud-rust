use anyhow::Result;

use bcrypt::{DEFAULT_COST, hash, verify as do_verify};

const BCRYPT_PREFIX: &str = "{bcrypt}";

/// bcrypt 只取密码的前 **72 字节**（算法本身的限制），超出部分被静默丢弃——
/// 于是「密码 A 与 A+任意后缀」会被判为同一个密码（round-9 P3）。注册 / 改密
/// 路径因此在哈希前显式拒绝超长口令，而不是让用户以为长口令更安全。
pub const BCRYPT_MAX_PASSWORD_BYTES: usize = 72;

/// 口令是否超出 bcrypt 的可编码长度（按字节，不是字符）。
pub fn exceeds_bcrypt_limit(password: &str) -> bool {
    password.len() > BCRYPT_MAX_PASSWORD_BYTES
}

/// 验证给定明文与存储值是否匹配。
/// 存储值可为原始 bcrypt hash，或以 `{bcrypt}` 前缀包装的形式（历史兼容）。
pub fn verify_password(input_raw: impl ToString, storage: impl ToString) -> Result<bool> {
    let storage = storage.to_string();
    let hash_str = if storage.starts_with(BCRYPT_PREFIX) {
        storage.trim_start_matches(BCRYPT_PREFIX)
    } else {
        storage.as_str()
    };
    Ok(do_verify(input_raw.to_string(), hash_str)?)
}

/// 生成不带前缀的 bcrypt hash（直接用于底层存储或进一步包装）。
///
/// 超 72 字节的口令直接报错：bcrypt 只编码前 72 字节，静默截断会让
/// 「A」与「A + 任意后缀」成为同一个口令（round-9 P3）。调用方应先给用户
/// 一条可读的业务文案（`BCRYPT_MAX_PASSWORD_BYTES`）。
pub fn generate_hash(password_raw: impl ToString) -> Result<String> {
    let password = password_raw.to_string();
    if exceeds_bcrypt_limit(&password) {
        anyhow::bail!(
            "password is {} bytes; bcrypt only encodes the first {BCRYPT_MAX_PASSWORD_BYTES}",
            password.len()
        );
    }
    Ok(hash(password, DEFAULT_COST)?.to_string())
}

/// 生成带 `{bcrypt}` 前缀的存储值，便于在数据库中区分加密方案
pub fn generate_storage_password(password_raw: impl ToString) -> Result<String> {
    let h = generate_hash(password_raw)?;
    Ok(format!("{}{}", BCRYPT_PREFIX, h))
}

/// [`verify_password`] 的异步形态：bcrypt 是同步 CPU 运算（默认 cost 12，
/// 单次约数百毫秒），必须放到 blocking pool，不能占住 Tokio worker。
pub async fn verify_password_async(input_raw: String, storage: String) -> Result<bool> {
    tokio::task::spawn_blocking(move || verify_password(input_raw, storage))
        .await
        .map_err(|e| anyhow::anyhow!("password verification task failed: {e}"))?
}

/// [`generate_storage_password`] 的异步形态（blocking pool，理由同上）。
pub async fn generate_storage_password_async(password_raw: String) -> Result<String> {
    tokio::task::spawn_blocking(move || generate_storage_password(password_raw))
        .await
        .map_err(|e| anyhow::anyhow!("password hashing task failed: {e}"))?
}

#[cfg(test)]
mod test {
    use super::*;

    /// 回归（round-9 P3）：bcrypt 只编码前 72 字节，超长口令必须在哈希前被
    /// 拒绝——否则「A」与「A + 任意后缀」会落到同一个 hash。
    #[test]
    fn passwords_longer_than_the_bcrypt_limit_are_rejected() {
        let at_limit = "a".repeat(BCRYPT_MAX_PASSWORD_BYTES);
        assert!(generate_hash(at_limit.clone()).is_ok(), "72 bytes is fine");
        assert!(!exceeds_bcrypt_limit(&at_limit));

        let over_limit = "a".repeat(BCRYPT_MAX_PASSWORD_BYTES + 1);
        assert!(exceeds_bcrypt_limit(&over_limit));
        assert!(
            generate_hash(over_limit).is_err(),
            "a 73-byte password must not be silently truncated"
        );
    }

    #[test]
    fn generate_password_hash() {
        let map = [("user", "password_raw")];

        for (user, password_raw) in map.iter() {
            log::info!("{}: {}", user, generate_hash(password_raw).unwrap())
        }
    }
}
