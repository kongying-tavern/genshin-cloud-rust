//! Boolean environment variables, parsed the way operators write them.
//!
//! Every boolean switch in the workspace goes through the same two truth
//! tables, so `=TRUE`, `=1` or `= yes` never silently means the opposite of
//! what the operator intended. Two switches used to compare the value with the
//! exact string `"true"` (`REDIS_REQUIRED`, `SKIP_ACCESS_POLICY`): `TRUE` or
//! `1` fell back to the lenient behaviour without a word, the same class of
//! trap as a `TRUST_PROXY_HEADERS` that was trusted merely for existing.

/// `1` / `true` / `yes` / `on`, case-insensitive, ignoring surrounding blanks.
pub fn is_truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `0` / `false` / `no` / `off`, case-insensitive, ignoring surrounding blanks.
pub fn is_falsy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

/// A switch that is OFF unless explicitly turned on (`REDIS_REQUIRED`,
/// `SKIP_ACCESS_POLICY`, `JWT_ACCEPT_HS256`, `TRUST_PROXY_HEADERS`): unset,
/// empty, malformed and non-UTF-8 values keep it off.
pub fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| is_truthy(&value))
}

/// A switch that is ON unless explicitly turned off (`WS_AUTH_REQUIRED`):
/// unset keeps the default; an empty or unrecognised value keeps it on too,
/// because for a guard "off" must be an explicit choice.
pub fn env_flag_default_on(name: &str) -> bool {
    std::env::var(name)
        .map(|value| !is_falsy(&value))
        .unwrap_or(true)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn truthy_spellings() {
        for value in [
            "1", "true", "TRUE", "True", "yes", "YES", "on", "On", " true ", "\tyes",
        ] {
            assert!(is_truthy(value), "{value:?} must be truthy");
        }
        for value in [
            "", " ", "0", "false", "FALSE", "no", "off", "OFF", "2", "-1", "truee", "y", "enable",
            "是",
        ] {
            assert!(!is_truthy(value), "{value:?} must not be truthy");
        }
    }

    #[test]
    fn falsy_spellings() {
        for value in ["0", "false", "FALSE", "no", "No", "off", "Off", " false "] {
            assert!(is_falsy(value), "{value:?} must be falsy");
        }
        for value in [
            "", " ", "1", "true", "yes", "on", "00", "falsee", "n", "disable",
        ] {
            assert!(!is_falsy(value), "{value:?} must not be falsy");
        }
    }

    #[test]
    fn spellings_are_disjoint() {
        // A value can never be both, so the default-on and default-off
        // helpers agree on what an explicit `false` / `true` means.
        for value in [
            "", " ", "1", "true", "yes", "on", "0", "false", "no", "off", "junk",
        ] {
            assert!(!(is_truthy(value) && is_falsy(value)), "{value:?}");
        }
    }
}
