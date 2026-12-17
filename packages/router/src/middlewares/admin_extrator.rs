use axum::{
    extract::FromRequestParts,
    http::{StatusCode, request::Parts},
    response::Response,
};

use _utils::{jwt::AuthInfo, types::SystemUserRole};

use super::auth_extrator::{ExtractAuthInfo, empty_response};

/// Admin-only auth extractor: authenticates like `ExtractAuthInfo` and rejects
/// any non-Admin role with 403. Replaces the repetitive
/// `if auth.info.role_id != SystemUserRole::Admin { 403 }` boilerplate in the
/// system routes.
pub struct ExtractAdmin(pub AuthInfo);

impl<S> FromRequestParts<S> for ExtractAdmin
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let ExtractAuthInfo(auth) = ExtractAuthInfo::from_request_parts(parts, state).await?;
        if auth.info.role_id != SystemUserRole::Admin {
            // 角色/权限不足：空体 403（Java 网关 `SecurityFilter` 的
            // `response.setComplete()` 形态，无 body、无 Content-Type）。
            // 业务层的权限拒绝（`DomainError::Forbidden` → R 包装）不走这里。
            return Err(empty_response(StatusCode::FORBIDDEN));
        }
        Ok(Self(auth))
    }
}
