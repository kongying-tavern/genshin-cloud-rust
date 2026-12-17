use anyhow::Result;

use axum::{extract::FromRequestParts, http::request::Parts, response::Response};

/// 落库用的 `User-Agent` 上限（字符数）。`sys_action_log.device_id` 与
/// `sys_user_device.device_id` 都是 `VARCHAR(500)`（m20261215_000002）：超长值
/// 会让审计/设备 INSERT 报 22001 并被调用方当作可忽略的失败，攻击者凭一个
/// 请求头就能让登录审计**一条都留不下**（round-9 P2）。
pub const USER_AGENT_MAX_CHARS: usize = 500;

/// 把任意 `User-Agent` 收敛成可落库的形态：按**字符**截断（多字节字符的
/// 边界安全），不加省略号以免影响指纹比对。
pub fn clamp_user_agent(raw: &str) -> String {
    if raw.chars().count() <= USER_AGENT_MAX_CHARS {
        return raw.to_string();
    }
    raw.chars().take(USER_AGENT_MAX_CHARS).collect()
}

#[allow(dead_code)]
pub struct ExtractUserAgent(pub String);

impl<S> FromRequestParts<S> for ExtractUserAgent
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let headers = parts.headers.clone();

        // Header values may legally contain non-ASCII bytes; Java's getHeader
        // returns them as an opaque string. Decode lossily instead of turning a
        // malformed request header into a global HTTP 500.
        Ok(Self(match headers.get("User-Agent") {
            Some(user_agent) => clamp_user_agent(&String::from_utf8_lossy(user_agent.as_bytes())),
            None => String::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{USER_AGENT_MAX_CHARS, clamp_user_agent};

    #[test]
    fn short_user_agents_pass_through_unchanged() {
        for raw in ["", "curl/8.0", "Mozilla/5.0 (Windows NT 10.0; Win64; x64)"] {
            assert_eq!(clamp_user_agent(raw), raw);
        }
        let exact = "a".repeat(USER_AGENT_MAX_CHARS);
        assert_eq!(clamp_user_agent(&exact), exact);
    }

    #[test]
    fn overlong_user_agents_are_clamped_to_the_column_width() {
        let raw = "x".repeat(600);
        let clamped = clamp_user_agent(&raw);
        assert_eq!(clamped.chars().count(), USER_AGENT_MAX_CHARS);
        // 多字节字符必须整字符截断（不能切出半个 UTF-8 序列）。
        let wide = "原".repeat(600);
        let clamped = clamp_user_agent(&wide);
        assert_eq!(clamped.chars().count(), USER_AGENT_MAX_CHARS);
        assert_eq!(clamped, "原".repeat(USER_AGENT_MAX_CHARS));
    }

    #[test]
    fn clamped_values_fit_a_varchar_500_column_in_bytes_too() {
        // VARCHAR(500) 在 PG 里按**字符**计长，但 UTF-8 多字节串的字节数
        // 不影响插入；这里只固定「字符数不超过 500」这一契约。
        let raw = "界".repeat(2000);
        assert!(clamp_user_agent(&raw).chars().count() <= 500);
    }
}
