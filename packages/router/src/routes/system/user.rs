use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Json, Path, State},
    response::IntoResponse,
};

use crate::middlewares::{ExtractAdmin, ExtractIP, ExtractManager, ExtractMapUser};
use _functions::functions::system::user::*;
use _utils::{
    models::{Pagination, marker::jackson},
    types::{AccessPolicyItemEnum, SystemUserRole},
};

/// 管理员注册请求体。Java `SysUserRegisterVo` 只有 `username` / `password`
/// （SysUserRegisterVo.java:13-25），其余键被 Jackson 当未知属性丢弃；这里照样
/// 接受（保持请求体可解析）但**在业务层全部忽略**——注册通道不得预置风控策略 /
/// 头像 / 备注，`roleId` 也只落到 MAP_USER。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRegisterParams {
    /// 权限策略（忽略：Java 的注册 VO 没有该字段）
    pub access_policy: Option<Vec<AccessPolicyItemEnum>>,
    /// 头像链接（忽略）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub logo: Option<String>,
    /// 备注（忽略，落 NULL）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub remark: Option<String>,
    /// 角色列表（忽略，恒 MAP_USER）
    pub role_id: Option<SystemUserRole>,
    /// 用户名（缺省 / null 交由业务层按 Java 文案拒绝）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub username: Option<String>,
    /// 初始密码（缺省 / null 交由业务层按 Java 文案拒绝）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub password: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserRegisterQQParams {
    /// 权限策略
    pub access_policy: Option<Vec<AccessPolicyItemEnum>>,
    /// 头像链接
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub logo: Option<String>,
    /// 备注
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub remark: Option<String>,
    /// 用户名（QQ 号；缺省 / null 交由业务层按 Java 文案拒绝）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub username: Option<String>,
    /// 初始密码（缺省 / null 交由业务层按 Java 文案拒绝）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub password: Option<String>,
    /// QQ 号（与 Java 契约一致：注册时 username 即 QQ 号，缺省时与
    /// username 相同；不做腾讯 OAuth 的 openid 语义）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub qq: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserUpdateParams {
    /// 用户 ID
    pub user_id: Option<i64>,
    /// 用户 ID（前端 InfoEditor 展开 userStore.info 时使用 `id` 字段）
    pub id: Option<i64>,
    /// 权限策略
    pub access_policy: Option<Vec<AccessPolicyItemEnum>>,
    /// 头像链接
    pub logo: Option<String>,
    /// 昵称
    pub nickname: Option<String>,
    /// 手机号
    pub phone: Option<String>,
    /// QQ
    pub qq: Option<String>,
    /// 备注
    pub remark: Option<String>,
    /// 角色列表
    pub role_id: Option<SystemUserRole>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserUpdatePasswordParams {
    /// 权限策略
    pub access_policy: Option<Vec<AccessPolicyItemEnum>>,
    /// ID
    pub user_id: i64,
    /// 头像链接
    pub logo: Option<String>,
    /// 旧密码（缺省 / null 与空串一样按 Java 文案拒绝——Jackson 把缺字段解码成
    /// null，`checkPasswordParamEmpty` 的 `StrUtil.isEmpty` 对 null / "" 同判）
    pub old_password: Option<String>,
    /// 新密码
    pub new_password: Option<String>,
    /// 新密码（前端兼容字段，与 new_password 二选一）
    pub password: Option<String>,
    /// 备注
    pub remark: Option<String>,
    /// 角色列表
    pub role_id: Option<SystemUserRole>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserUpdatePasswordByAdminParams {
    /// 新密码（缺省 / null 交由业务层按 Java 文案拒绝，与空串同文案）
    pub password: Option<String>,
    /// 用户 ID
    pub user_id: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserListParams {
    #[serde(flatten)]
    pub pagination: Pagination,
    /// 昵称
    pub nickname: Option<String>,
    /// 角色 ID
    pub role_ids: Option<Vec<SystemUserRole>>,
    /// 排序优先级（Java `List<String> sort`：数字 / 布尔标量强转为文本，
    /// 未知键由业务层忽略而非 400）
    #[serde(
        default,
        deserialize_with = "_utils::models::wrapper::optional_string_list"
    )]
    pub sort: Option<Vec<String>>,
    /// 用户名
    pub username: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // request body type for the kick-out endpoint (not yet wired)
pub struct UserKickOutParams {
    pub work_id: String,
}

/// 注册用户（地图管理员及以上，Java authorities-filter 将
/// /system/user/register 划给 MAP_MANAGER）
/// POST /user/register
#[tracing::instrument(skip(db, auth, payload))]
pub async fn register(
    State(db): State<crate::routes::SharedDb>,
    ExtractManager(auth): ExtractManager,
    Json(payload): Json<UserRegisterParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    Ok(Json(
        do_register(
            db.as_ref(),
            auth,
            payload.access_policy,
            payload.logo,
            payload.remark,
            payload.username,
            payload.password,
        )
        .await
        .map_err(crate::routes::internal_error)?,
    )
    .into_response())
}

/// 用QQ注册用户（公开接口：QQ 授权后未登录调用）
/// POST /user/register/qq
#[tracing::instrument(skip(db, payload))]
pub async fn register_qq(
    State(db): State<crate::routes::SharedDb>,
    ConnectInfo(native_ip): ConnectInfo<SocketAddr>,
    ExtractIP(proxy_ip): ExtractIP,
    Json(payload): Json<UserRegisterQQParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    // 代理头可信时优先用代理解析的客户端 IP，否则回退到连接对端地址
    //（与 oauth handler 一致；供注册限流使用）
    let ip = proxy_ip.unwrap_or(native_ip);
    Ok(Json(
        do_register_qq(
            db.as_ref(),
            ip,
            payload.access_policy,
            payload.logo,
            payload.remark,
            payload.username,
            payload.password,
            payload.qq,
        )
        .await
        .map_err(crate::routes::internal_error)?,
    )
    .into_response())
}

/// 获取用户信息
/// GET /user/info/{userId}
/// Java 网关把 /system/user/info/** 划给 MAP_USER 及以上（bootstrap.yml），
/// VISITOR / 匿名令牌空体 403（`ExtractMapUser`）；业务层的越权拒绝在
/// `do_get_info` 内按 Java 文案返回（HTTP 200 + errorStatus 500）。
#[tracing::instrument(skip(db, auth))]
pub async fn get_info(
    State(db): State<crate::routes::SharedDb>,
    ExtractMapUser(auth): ExtractMapUser,
    Path(user_id): Path<i64>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    // 业务错误（越权 / 用户不存在）走 internal_error：HTTP 200 +
    // errorStatus:500 + Java 文案（此前漏挂映射，errorStatus 落回 200）。
    let vo = do_get_info(db.as_ref(), auth, user_id)
        .await
        .map_err(crate::routes::internal_error)?;
    Ok(Json(_utils::models::wrapper::CommonResponse::new(Ok(vo))).into_response())
}

/// 更新用户信息
/// POST /user/update
/// Java 网关把本路径划给 MAP_USER 及以上（bootstrap.yml），VISITOR / 匿名
/// 令牌空体 403（`ExtractMapUser`）；非本人且非 Admin 的越权拒绝在函数层。
#[tracing::instrument(skip(db, auth))]
pub async fn update(
    State(db): State<crate::routes::SharedDb>,
    ExtractMapUser(auth): ExtractMapUser,
    Json(payload): Json<UserUpdateParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    let uid = payload
        .user_id
        .or(payload.id)
        .ok_or_else(|| crate::routes::route_error("user id is required"))?;
    Ok(Json(
        do_update(
            db.as_ref(),
            auth,
            uid,
            payload.access_policy,
            payload.logo,
            payload.nickname,
            payload.phone,
            payload.qq,
            payload.remark,
            payload.role_id,
        )
        .await
        .map_err(crate::routes::internal_error)?,
    )
    .into_response())
}

/// 更新用户密码
/// POST /user/update_password
/// Java 网关把本路径划给 MAP_USER 及以上（bootstrap.yml），VISITOR / 匿名
/// 令牌空体 403（`ExtractMapUser`）。
#[tracing::instrument(skip(db, auth, payload))]
pub async fn update_password(
    State(db): State<crate::routes::SharedDb>,
    ExtractMapUser(auth): ExtractMapUser,
    Json(payload): Json<UserUpdatePasswordParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    // 缺 / 空的密码与旧密码都落在业务错误「密码不允许为空」
    //（Java checkPasswordParamEmpty：缺字段 → Jackson null → isEmpty），
    // 不在反序列化层以英文 400 拒绝。
    let new_pw = payload.new_password.or(payload.password);
    Ok(Json(
        do_update_password(
            db.as_ref(),
            auth,
            payload.user_id,
            payload.old_password,
            new_pw,
        )
        .await
        .map_err(crate::routes::internal_error)?,
    )
    .into_response())
}

/// 更新用户密码（管理员）
/// POST /user/update_password_by_admin
#[tracing::instrument(skip(db, auth, payload))]
pub async fn update_password_by_admin(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(payload): Json<UserUpdatePasswordByAdminParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    Ok(Json(
        do_update_password_by_admin(db.as_ref(), auth, payload.password, payload.user_id)
            .await
            .map_err(crate::routes::internal_error)?,
    )
    .into_response())
}

/// 删除用户
/// DELETE /user/{workId}
#[tracing::instrument(skip(db, auth))]
pub async fn delete(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Path(work_id): Path<i64>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    do_delete(db.as_ref(), auth, work_id)
        .await
        .map_err(crate::routes::internal_error)?;
    Ok(Json(_utils::models::wrapper::CommonResponse::new(Ok(true))).into_response())
}

/// 用户信息(批量查询)
/// POST /user/info/list
/// Java authorities-filter 将本端点划给 MAP_MANAGER
#[tracing::instrument(skip(db, auth))]
pub async fn list(
    State(db): State<crate::routes::SharedDb>,
    ExtractManager(auth): ExtractManager,
    Json(payload): Json<UserListParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    Ok(Json(
        do_list(
            db.as_ref(),
            auth,
            payload.pagination,
            payload.nickname,
            payload.role_ids,
            payload.sort,
            payload.username,
        )
        .await
        .map_err(crate::routes::internal_error)?,
    )
    .into_response())
}

/// 踢出用户
/// DELETE /user/kick_out/{workId}
#[tracing::instrument(skip(db, auth))]
pub async fn kick_out(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Path(work_id): Path<String>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    do_kick_out(db.as_ref(), auth, work_id)
        .await
        .map_err(crate::routes::internal_error)?;
    Ok(Json(_utils::models::wrapper::CommonResponse::new(Ok(true))).into_response())
}
