use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Json, Path, State},
    response::IntoResponse,
};

use crate::middlewares::{ExtractAdmin, ExtractIP};
use _utils::{
    models::{marker::jackson, wrapper::Pagination, wrapper::optional_string_list},
    types::AccessPolicyItemEnum,
};

/// 获取用户邀请列表的请求参数
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationListRequest {
    /// 邀请码
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub code: Option<String>,
    #[serde(flatten)]
    pub pagination: Option<Pagination>,
    /// 排序（Java `List<String>`：未知键 / 无 +/- 后缀的串忽略，数字 / 布尔
    /// 强转文本，null 元素跳过）
    #[serde(default, deserialize_with = "optional_string_list")]
    pub sort: Option<Vec<String>>,
    /// 用户名
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub username: Option<String>,
}

/// 新增/更新用户邀请的请求参数（Java `SysUserInvitationVo`：字段全部可空——
/// accessPolicy 缺省 / null → 空列表，remark → 空串，roleId → VISITOR，
/// username 空白 →「用户名不能为空」）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationUpdateRequest {
    /// 权限策略
    #[serde(default, deserialize_with = "jackson::null_to_default")]
    pub access_policy: Vec<AccessPolicyItemEnum>,
    /// 邀请码（新增时缺省，由后端生成）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub code: Option<String>,
    /// 备注
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub remark: Option<String>,
    /// 角色列表
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub role_id: Option<i64>,
    /// 用户名
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub username: Option<String>,
}

/// 使用用户邀请的请求参数
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationConsumeRequest {
    /// 邀请码（空白 →「邀请码不能为空」）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub code: Option<String>,
    /// 用户名
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub username: Option<String>,
    /// 初始密码（缺省时由后端生成）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub password: Option<String>,
    /// 昵称
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub nickname: Option<String>,
}

/// 检查用户邀请数据的请求参数（Java `SysUserInvitationSmallVo`：两个字段
/// 都可空，空白值由函数层按 Java 文案拒绝）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvitationInfoRequest {
    /// 邀请码
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub code: Option<String>,
    /// 用户名
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub username: Option<String>,
}

/// 获取用户邀请列表
/// POST /invitation/list
#[tracing::instrument(skip(db, auth))]
pub async fn list(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(payload): Json<InvitationListRequest>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    let default_pagination = Pagination::default();
    let window = payload
        .pagination
        .as_ref()
        .unwrap_or(&default_pagination)
        .resolve();

    match _functions::functions::system::invitation::do_list(
        db.as_ref(),
        auth,
        payload.code,
        payload.username,
        payload.sort,
        window,
    )
    .await
    {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

/// 新增/更新用户邀请
/// POST /invitation/update
#[tracing::instrument(skip(db, auth))]
pub async fn update(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(payload): Json<InvitationUpdateRequest>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::system::invitation::do_update(
        db.as_ref(),
        auth,
        payload.code,
        payload.username,
        payload.role_id,
        payload.remark,
        payload.access_policy,
    )
    .await
    {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

/// 检查用户邀请数据
/// POST /invitation/info（公开接口：注册流程未登录调用，对齐 Java pass-filter）
#[tracing::instrument(skip_all)]
pub async fn info(
    State(db): State<crate::routes::SharedDb>,
    ConnectInfo(native_ip): ConnectInfo<SocketAddr>,
    ExtractIP(proxy_ip): ExtractIP,
    Json(payload): Json<InvitationInfoRequest>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    // 代理头可信时优先用代理解析的客户端 IP，否则回退到连接对端地址
    //（与 oauth handler 一致；供公开端点限流使用）
    let ip = proxy_ip.unwrap_or(native_ip);
    match _functions::functions::system::invitation::do_info_public(
        db.as_ref(),
        ip,
        payload.code,
        payload.username,
    )
    .await
    {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

/// 使用用户邀请（公开接口：注册流程未登录调用）
/// POST /invitation/consume
#[tracing::instrument(skip(db, payload))]
pub async fn consume(
    State(db): State<crate::routes::SharedDb>,
    ConnectInfo(native_ip): ConnectInfo<SocketAddr>,
    ExtractIP(proxy_ip): ExtractIP,
    Json(payload): Json<InvitationConsumeRequest>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    // 代理头可信时优先用代理解析的客户端 IP，否则回退到连接对端地址
    //（与 oauth handler 一致；供公开端点限流使用）
    let ip = proxy_ip.unwrap_or(native_ip);
    match _functions::functions::system::invitation::do_consume(
        db.as_ref(),
        ip,
        payload.code,
        payload.username,
        payload.password,
        payload.nickname,
    )
    .await
    {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

/// 删除用户邀请
/// DELETE /invitation/{invitation_id}
#[tracing::instrument(skip(db, auth))]
pub async fn delete(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Path(invitation_id): Path<i64>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::system::invitation::do_delete(db.as_ref(), auth, invitation_id)
        .await
    {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `SysUserInvitationSmallVo`（/invitation/info）：code / username 都
    /// 可空——空请求体不再被提取器以 422 拒绝，而是由函数层返回
    /// 「邀请码不能为空」。
    #[test]
    fn invitation_info_request_code_and_username_are_optional() {
        let empty: InvitationInfoRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty.code, None);
        assert_eq!(empty.username, None);

        let nulled: InvitationInfoRequest =
            serde_json::from_value(serde_json::json!({"code": null, "username": null})).unwrap();
        assert_eq!(nulled.code, None);
        assert_eq!(nulled.username, None);

        let full: InvitationInfoRequest =
            serde_json::from_value(serde_json::json!({"code": "C-1", "username": "u"})).unwrap();
        assert_eq!(full.code.as_deref(), Some("C-1"));
        assert_eq!(full.username.as_deref(), Some("u"));
    }

    /// Java `SysUserInvitationVo`（/invitation/update）：accessPolicy / remark /
    /// roleId / username 均可空，缺省值由函数层按 Java defaultIfNull 语义补齐。
    #[test]
    fn invitation_update_request_follows_jackson_null_semantics() {
        let body = serde_json::json!({"username": "invitee"});
        let req: InvitationUpdateRequest = serde_json::from_value(body).unwrap();
        assert_eq!(req.username.as_deref(), Some("invitee"));
        assert!(req.access_policy.is_empty());
        assert_eq!(req.role_id, None);
        assert_eq!(req.remark, None);
        assert_eq!(req.code, None);

        let req: InvitationUpdateRequest = serde_json::from_value(serde_json::json!({
            "code": "RGX1", "username": "invitee", "roleId": null, "remark": null,
            "accessPolicy": null,
        }))
        .unwrap();
        assert!(req.access_policy.is_empty());
        assert_eq!(req.role_id, None);
        assert_eq!(req.remark, None);

        let req: InvitationUpdateRequest = serde_json::from_value(serde_json::json!({
            "code": "RGX1", "username": "invitee", "roleId": "4", "remark": "note",
            "accessPolicy": ["ip:same_last_ip"],
        }))
        .unwrap();
        assert_eq!(req.role_id, Some(4));
        assert_eq!(req.remark.as_deref(), Some("note"));
        assert_eq!(req.access_policy.len(), 1);

        // 越界 / 非数字的 roleId 与 Jackson 一样是反序列化失败
        assert!(
            serde_json::from_value::<InvitationUpdateRequest>(
                serde_json::json!({"username": "u", "roleId": "abc"})
            )
            .is_err()
        );
    }

    /// `/invitation/consume`：邀请码可空（空白由函数层按「邀请码不能为空」拒绝）。
    #[test]
    fn invitation_consume_request_code_is_optional() {
        let req: InvitationConsumeRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(req.code, None);
        assert_eq!(req.username, None);
        assert_eq!(req.password, None);
        assert_eq!(req.nickname, None);
    }
}
