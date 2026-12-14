use anyhow::Result;

use axum::{
    extract::{Json, State},
    http::StatusCode,
    response::IntoResponse,
};

use crate::middlewares::ExtractAuthInfo;
use _utils::models::marker::LenientIds;

/// 根据物品ID查询物品
/// 输入ID列表查询，单个查询也用此API
/// POST /item/get/list_byid
///
/// 请求体是 Java `@RequestBody List<Long> itemIdList`（裸数组）。按 Jackson
/// 语义宽容解析：元素接受数字字符串，列表内的 null 元素跳过（Java 得到含
/// null 的列表，`IN` 同样命中不了任何行）；空数组返回空列表。
#[tracing::instrument(skip(db, auth))]
pub async fn get_list_by_id(
    State(db): State<crate::routes::SharedDb>,
    ExtractAuthInfo(auth): ExtractAuthInfo,
    Json(payload): Json<LenientIds>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::api::item::do_get_list_by_id(db.as_ref(), auth, payload.0).await {
        Ok(v) => Ok((StatusCode::OK, Json(v))),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `List<Long>` 请求体：裸数组、数字字符串与 null 元素都被接受；
    /// 对象 / 非数字字符串仍被拒绝（Jackson 400）。
    #[test]
    fn item_list_by_id_body_follows_jackson_semantics() {
        let ids: LenientIds =
            serde_json::from_value(serde_json::json!([1, "2", null, 3.0])).unwrap();
        assert_eq!(ids.0, vec![1, 2, 3]);
        let ids: LenientIds = serde_json::from_value(serde_json::json!([])).unwrap();
        assert!(ids.0.is_empty());
        for body in [
            serde_json::json!({"itemIdList": [1]}),
            serde_json::json!(["abc"]),
            serde_json::json!(null),
        ] {
            assert!(
                serde_json::from_value::<LenientIds>(body.clone()).is_err(),
                "must be rejected: {body}"
            );
        }
    }
}
