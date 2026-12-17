use anyhow::Result;

use axum::{
    extract::{Json, State},
    http::StatusCode,
    response::IntoResponse,
};

use crate::middlewares::ExtractMapUser;
use _utils::models::history::HistoryListRequest;

/// 历史记录分页查询
/// POST /history/get/list
/// Java 网关把 /api/history/get/** 划给 MAP_USER 及以上（bootstrap.yml），
/// VISITOR / 匿名令牌空体 403（`ExtractMapUser`）；实测角色 5 账号与匿名
/// 令牌访问 Java 都返回 403 —— 函数层的 `require_non_anonymous` 保留作
/// 纵深防御，不再承担访客门槛。
#[tracing::instrument(skip(db, auth))]
pub async fn get_list(
    State(db): State<crate::routes::SharedDb>,
    ExtractMapUser(auth): ExtractMapUser,
    Json(payload): Json<HistoryListRequest>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::api::history::do_get_list(db.as_ref(), auth, payload).await {
        Ok(v) => Ok((StatusCode::OK, Json(v))),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}
