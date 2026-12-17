use anyhow::Result;
use serde::{Deserialize, Serialize};

use axum::{
    extract::{Json, State},
    response::IntoResponse,
};

use crate::middlewares::ExtractAdmin;
use _utils::models::{PageWindow, Pagination, marker::jackson, wrapper::optional_string_list};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionLogParams {
    /// 操作名（Java `SysActionLogSearchVo.action` 为自由 String，非枚举；
    /// Jackson 2.12 把数字/布尔标量强转为字符串，数组/对象拒绝为 400）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub action: Option<String>,
    #[serde(flatten)]
    pub pagination: Option<Pagination>,
    /// 设备ID
    pub device_id: Option<String>,
    /// IPv4
    pub ipv4: Option<String>,
    /// 是否是错误日志
    pub is_error: Option<bool>,
    /// 排序（Java `List<String> sort`：数字 / 布尔标量强转为文本，未知键由
    /// 业务层忽略而非 400 —— Java 的 SortConfig 未注册 createTime，"createTime+"
    /// 同样被忽略）
    #[serde(default, deserialize_with = "optional_string_list")]
    pub sort: Option<Vec<String>>,
    /// 用户ID
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub user_id: Option<i64>,
}

/// 获取操作日志
/// POST /action_log/list
#[tracing::instrument(skip(db, auth))]
pub async fn list(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(query): Json<ActionLogParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    let window: PageWindow = query
        .pagination
        .as_ref()
        .unwrap_or(&Pagination::default())
        .resolve();

    match _functions::functions::system::action_log::do_list(
        db.as_ref(),
        auth,
        query.user_id,
        query.action,
        query.device_id,
        query.ipv4,
        query.is_error,
        query.sort,
        window,
    )
    .await
    {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `SysActionLogSearchVo.action` 是 `String`（非枚举）：接受任意字符串
    /// （含 `"LOGIN"` / `"5"` / `"UNKNOWN"` / `""`）以及 Jackson 2.12 标量强转
    /// （数字/布尔）；仅数组与对象在反序列化阶段被拒（对应 Spring 400）。
    #[test]
    fn action_log_params_accepts_string_and_scalar_action_and_rejects_containers() {
        let p: ActionLogParams =
            serde_json::from_value(serde_json::json!({"action": "LOGIN"})).unwrap();
        assert_eq!(p.action.as_deref(), Some("LOGIN"));

        let p: ActionLogParams =
            serde_json::from_value(serde_json::json!({"action": "5"})).unwrap();
        assert_eq!(p.action.as_deref(), Some("5"));

        let p: ActionLogParams = serde_json::from_value(serde_json::json!({"action": 5})).unwrap();
        assert_eq!(p.action.as_deref(), Some("5"));

        let p: ActionLogParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(p.action, None);

        let p: ActionLogParams =
            serde_json::from_value(serde_json::json!({"action": null})).unwrap();
        assert_eq!(p.action, None);

        for bad in [
            serde_json::json!({"action": {}}),
            serde_json::json!({"action": []}),
        ] {
            assert!(
                serde_json::from_value::<ActionLogParams>(bad.clone()).is_err(),
                "container action must be rejected as 400: {bad}"
            );
        }
    }
}
