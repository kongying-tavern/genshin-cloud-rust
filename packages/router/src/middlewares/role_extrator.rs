use axum::{
    extract::FromRequestParts,
    http::{StatusCode, request::Parts},
    response::Response,
};

use _utils::{jwt::AuthInfo, types::SystemUserRole};

use super::auth_extrator::{ExtractAuthInfo, empty_response};

/// Authorize the caller at (or above) `threshold`, mirroring the Java
/// gateway's cumulative `authorities-filter` + `SecurityFilter` sort
/// comparison: a role passes when its ordinal is **<=** the threshold's
/// (smaller ordinal = more privileged, `Admin = 0`).
async fn authorize<S: Send + Sync>(
    parts: &mut Parts,
    state: &S,
    threshold: SystemUserRole,
) -> Result<AuthInfo, Box<Response>> {
    let ExtractAuthInfo(auth) = ExtractAuthInfo::from_request_parts(parts, state).await?;
    if (auth.info.role_id as i32) > (threshold as i32) {
        // 角色/权限不足：空体 403（Java 网关 `SecurityFilter` 的
        // `response.setComplete()` 形态，无 body、无 Content-Type），与
        // auth_extrator 的缺失凭据 403 同一形状。业务层的权限拒绝
        // （`DomainError::Forbidden` → R 包装）不走这里。
        return Err(empty_response(StatusCode::FORBIDDEN).into());
    }
    Ok(auth)
}

/// Map-punctuate-and-above extractor (`/api/marker/**`, `/api/marker_link/**`,
/// `/api/res/**` writes in the Java matrix).
pub struct ExtractPunctuate(pub AuthInfo);

impl<S> FromRequestParts<S> for ExtractPunctuate
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        authorize(parts, state, SystemUserRole::MapPunctuate)
            .await
            .map(Self)
            .map_err(|boxed| *boxed)
    }
}

/// Map-user-and-above extractor：Java 网关矩阵划给 MAP_USER（角色 4）及以上的
/// 路径（`bootstrap.yml` authorities-filter 的 MAP_USER 组）——
/// `/system/role/list`、`/system/user/info/**`、`/system/user/update`、
/// `/system/user/update_password`、`/system/archive/**`、`/api/history/get/**`。
///
/// VISITOR（角色 5）与匿名（client_credentials）身份在这里都被空体 403 拒绝：
/// 匿名 VO 的 `role_id` 就是 VISITOR（`anonymous_vo`），而 Java 侧实测两种身份
/// 访问这些路径同为 403（`SecurityFilter` 的 sort 比较：5 > MAP_USER 的门槛 4，
/// 配置里没有任何条目匹配）。函数层的 `require_non_anonymous` 保留作纵深防御。
pub struct ExtractMapUser(pub AuthInfo);

impl<S> FromRequestParts<S> for ExtractMapUser
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        authorize(parts, state, SystemUserRole::MapUser)
            .await
            .map(Self)
            .map_err(|boxed| *boxed)
    }
}

/// Map-manager-and-above extractor (base-data writes: `area` / `icon` /
/// `icon_type` / `item` / `item_type` / `item_common` / `tag*` in the Java
/// matrix，公告增删改按线上 Nacos 配置同样归 MAP_MANAGER —— 本仓库的
/// `bootstrap.yml` 缺 `/api/notice/**` 条目，与线上配置已漂移).
pub struct ExtractManager(pub AuthInfo);

impl<S> FromRequestParts<S> for ExtractManager
where
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        authorize(parts, state, SystemUserRole::MapManager)
            .await
            .map(Self)
            .map_err(|boxed| *boxed)
    }
}

#[cfg(test)]
mod tests {
    use _utils::types::SystemUserRole;

    /// The ordinal comparison is the entire authorization contract: smaller
    /// ordinal = more privileged, and equality passes (same-role access).
    #[test]
    fn role_ordinals_order_privileges_correctly() {
        use SystemUserRole::*;
        assert!((Admin as i32) < (MapManager as i32));
        assert!((MapManager as i32) < (MapBeta as i32));
        assert!((MapBeta as i32) < (MapPunctuate as i32));
        assert!((MapPunctuate as i32) < (MapUser as i32));
        assert!((MapUser as i32) < (Visitor as i32));

        // threshold check mirrors `(role as i32) > (threshold as i32)` rejection
        let threshold = SystemUserRole::MapManager;
        for role in [Admin, MapManager] {
            assert!(
                (role as i32) <= (threshold as i32),
                "{role:?} must pass Manager gate"
            );
        }
        for role in [MapBeta, MapPunctuate, MapUser, Visitor] {
            assert!(
                (role as i32) > (threshold as i32),
                "{role:?} must fail Manager gate"
            );
        }
    }
}
