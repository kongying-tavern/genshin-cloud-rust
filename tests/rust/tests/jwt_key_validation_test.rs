//! Startup validation of RSA key material (blind round-6 B-03).
//!
//! A malformed `JWT_RSA_PRIVATE_KEY_PEM` used to leave `is_rsa_signing()` true
//! while the signer fell back to HMAC, breaking every login/token verification
//! and publishing an empty JWKS without failing startup. `main` now calls
//! `validate_key_configuration()`; this process isolates the env mutation.

use _utils::jwt::validate_key_configuration;

struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, val: Option<&str>) -> Self {
        let prev = std::env::var(key).ok();
        // SAFETY: each test in this binary serialises through ENV_LOCK.
        unsafe {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: same lock is held while restoring.
        unsafe {
            match &self.prev {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn malformed_private_key_is_rejected_at_startup() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _g = EnvGuard::set("JWT_RSA_PRIVATE_KEY_PEM", Some("not-a-pem"));
    let err = validate_key_configuration().expect_err("malformed private PEM must fail");
    assert!(
        err.to_string().contains("JWT_RSA_PRIVATE_KEY_PEM"),
        "unexpected error: {err:#}"
    );
    let _g2 = EnvGuard::set("JWT_RSA_PRIVATE_KEY_PEM", None);
    validate_key_configuration().expect("no RSA config is valid (HS256 mode)");
}

#[test]
fn malformed_verify_key_is_rejected_at_startup() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _g = EnvGuard::set("JWT_RSA_PRIVATE_KEY_PEM", None);
    let _g2 = EnvGuard::set("JWT_RSA_VERIFY_KEYS", Some("-----BEGIN PUBLIC KEY-----bad"));
    let err = validate_key_configuration().expect_err("malformed verify PEM must fail");
    assert!(
        err.to_string().contains("JWT_RSA_VERIFY_KEYS"),
        "unexpected error: {err:#}"
    );
}
