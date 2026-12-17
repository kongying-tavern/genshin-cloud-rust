use anyhow::Result;

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};
use serde::Deserialize;

use crate::middlewares::ExtractPunctuate;

/// 获取资源信息（去重上传第一跳）
/// GET /res/get?filePath=...
///
/// Java 网关对 `/api/res/**`（不分方法）要求 MAP_PUNCTUATE 及以上角色
/// （bootstrap.yml authorities-filter 的 MAP_PUNCTUATE 组），低角色 403
/// 空体——上传去重只发生在管理端的编辑流程里，这里同样按角色门槛拦截。
#[tracing::instrument(skip(db))]
pub async fn get(
    State(db): State<crate::routes::SharedDb>,
    ExtractPunctuate(_auth): ExtractPunctuate,
    Query(query): Query<GetResourceQuery>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::api::res::do_get(db.as_ref(), query.file_path).await {
        Ok(v) => Ok((StatusCode::OK, axum::Json(v))),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

/// 查询参数（Java `getResource(String filePath)`：可缺省）。
#[derive(Debug, Deserialize)]
pub struct GetResourceQuery {
    #[serde(rename = "filePath")]
    pub file_path: Option<String>,
}
