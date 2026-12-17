use anyhow::Result;

use axum::{
    extract::{Json, State},
    response::IntoResponse,
};

use crate::middlewares::ExtractManager;
use _utils::models::notice::NoticeAddRequest;

/// 新增公告
/// 线上 Nacos 网关配置把公告增删改放行给 MAP_MANAGER（前端公告管理页
/// `MANAGER_COMPONENT`）：地图管理员可进入业务校验，ADMIN 才是本仓库
/// `bootstrap.yml` 里 `/api/**` 的缺省归属 —— 该文件与线上配置已漂移。
#[tracing::instrument(skip(db, auth))]
pub async fn add_notice(
    State(db): State<crate::routes::SharedDb>,
    ExtractManager(auth): ExtractManager,
    Json(request): Json<NoticeAddRequest>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::api::notice::do_add_notice(db.as_ref(), auth, request).await {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}
