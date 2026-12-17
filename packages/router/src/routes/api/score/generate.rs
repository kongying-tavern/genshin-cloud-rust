use anyhow::Result;

use axum::{
    extract::{Json, State},
    http::StatusCode,
    response::IntoResponse,
};

use super::ScoreParams;
use crate::middlewares::ExtractAdmin;

/// 生成评分数据（管理员专用：全表扫描 + 写 score_stat，任意登录用户可触发
/// 即 DoS 面，权限在路由层收口；functions 层保留 require_non_anonymous 兜底）。
#[tracing::instrument(skip(db, auth))]
pub async fn generate_score(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(request): Json<ScoreParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    let span = request.span.map(super::ScoreSpanParam::as_str);
    match _functions::functions::api::score::do_generate_score(
        db.as_ref(),
        auth,
        request.start_time,
        request.end_time,
        request.scope,
        span,
    )
    .await
    {
        Ok(v) => Ok((StatusCode::OK, Json(v))),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}
