use anyhow::Result;

use axum::{
    extract::{Json, State},
    http::StatusCode,
    response::IntoResponse,
};

use crate::middlewares::ExtractAdmin;

/// 删除标签缓存
/// DELETE /cache/icon_tag
/// body 为要清除的 tag 列表（`string[]`，list 为空则删除所有标签缓存）
#[tracing::instrument(skip(db, auth))]
pub async fn delete_icon_tag_cache(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(tags): Json<Vec<String>>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::api::cache::do_delete_icon_tag_cache(db.as_ref(), auth, tags).await
    {
        Ok(resp) => Ok((StatusCode::OK, axum::Json(resp))),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}
