use anyhow::Result;

use axum::extract::{Json, State};
use axum::{extract::Path, response::IntoResponse};

use crate::middlewares::ExtractManager;

/// 删除公告
/// 线上 Nacos 网关配置把公告增删改放行给 MAP_MANAGER（见 add_notice 注释）。
#[tracing::instrument(skip(db, auth))]
pub async fn delete_notice(
    State(db): State<crate::routes::SharedDb>,
    ExtractManager(auth): ExtractManager,
    Path(notice_id): Path<i64>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::api::notice::do_delete_notice(db.as_ref(), auth, notice_id).await {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}
