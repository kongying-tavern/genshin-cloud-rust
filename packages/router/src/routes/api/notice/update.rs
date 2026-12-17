use anyhow::Result;

use axum::{
    extract::{Json, State},
    response::IntoResponse,
};

use crate::middlewares::ExtractManager;
use _utils::models::notice::NoticeUpdateRequest;

/// 更新公告
/// 线上 Nacos 网关配置把公告增删改放行给 MAP_MANAGER（见 add_notice 注释）。
#[tracing::instrument(skip(db, auth))]
pub async fn update_notice(
    State(db): State<crate::routes::SharedDb>,
    ExtractManager(auth): ExtractManager,
    Json(request): Json<NoticeUpdateRequest>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::api::notice::do_update_notice(db.as_ref(), auth, request).await {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}
