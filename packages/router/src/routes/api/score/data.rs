use anyhow::Result;

use axum::{
    extract::{Json, State},
    http::StatusCode,
    response::IntoResponse,
};

use super::ScoreParams;
use crate::middlewares::ExtractAdmin;

/// 获取评分数据
#[tracing::instrument(skip(db, auth))]
pub async fn get_score_data(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(request): Json<ScoreParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    let span = request.span.map(super::ScoreSpanParam::as_str);
    match _functions::functions::api::score::do_get_score_data(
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
