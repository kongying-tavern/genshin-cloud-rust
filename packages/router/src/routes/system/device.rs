use anyhow::Result;
use serde::{Deserialize, Serialize};

use axum::{
    extract::{Json, State},
    response::IntoResponse,
};

use crate::middlewares::ExtractAdmin;
use _utils::models::{marker::jackson, wrapper::Pagination};

/// `POST /device/list` 请求体（Java `SysUserDeviceSearchVo`）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceListParams {
    #[serde(flatten)]
    pub pagination: Option<Pagination>,
    /// 设备ID（非空白时模糊匹配）
    pub device_id: Option<String>,
    /// IPv4（非空白时模糊匹配）
    pub ipv4: Option<String>,
    /// 排序（Java `List<String> sort`：数字 / 布尔标量强转为文本，未知键由
    /// 业务层忽略而非 400）
    #[serde(
        default,
        deserialize_with = "_utils::models::wrapper::optional_string_list"
    )]
    pub sort: Option<Vec<String>>,
    /// 设备状态（Java `Integer`）
    #[serde(default, deserialize_with = "jackson::optional_i32")]
    pub status: Option<i32>,
    /// 用户ID（必填：缺省 / null →「用户ID不能为空」）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub user_id: Option<i64>,
}

/// 获取用户设备
/// POST /device/list
#[tracing::instrument(skip(db, auth))]
pub async fn list(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(payload): Json<DeviceListParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    let window = payload
        .pagination
        .as_ref()
        .unwrap_or(&Pagination::default())
        .resolve();

    match _functions::functions::system::device::do_list(
        db.as_ref(),
        auth,
        payload.user_id,
        payload.device_id,
        payload.ipv4,
        payload.status,
        payload.sort,
        window,
    )
    .await
    {
        Ok(v) => Ok(Json(v).into_response()),
        Err(e) => Err(crate::routes::internal_error(e)),
    }
}

/// `POST /device/update` 请求体（Java `SysUserDeviceVo`：`id` 缺省 / 设备
/// 不存在 → `data:false`；`status` 缺省只刷新更新人 / 更新时间）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceUpdateParams {
    /// ID
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub id: Option<i64>,
    #[serde(default, deserialize_with = "jackson::optional_i32")]
    pub status: Option<i32>,
}

/// 更新用户设备信息
/// POST /device/update
#[tracing::instrument(skip(db, auth))]
pub async fn update(
    State(db): State<crate::routes::SharedDb>,
    ExtractAdmin(auth): ExtractAdmin,
    Json(payload): Json<DeviceUpdateParams>,
) -> Result<impl IntoResponse, crate::routes::RouteError> {
    match _functions::functions::system::device::do_update(
        db.as_ref(),
        auth,
        payload.id,
        payload.status,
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

    /// Java `SysUserDeviceSearchVo`：userId 缺省 / null 不在提取器被拒（交由
    /// 函数层按「用户ID不能为空」返回），数字字符串按数值强制转换。
    #[test]
    fn device_list_params_follow_jackson_null_semantics() {
        let empty: DeviceListParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty.user_id, None);
        assert_eq!(empty.status, None);
        assert_eq!(empty.device_id, None);
        assert_eq!(empty.ipv4, None);
        assert_eq!(empty.sort, None);

        let nulled: DeviceListParams =
            serde_json::from_value(serde_json::json!({"userId": null, "status": null})).unwrap();
        assert_eq!(nulled.user_id, None);
        assert_eq!(nulled.status, None);

        let paged: DeviceListParams =
            serde_json::from_value(serde_json::json!({"current": 1, "size": 20})).unwrap();
        let page = paged.pagination.expect("flattened pagination present");
        assert_eq!((page.current, page.size), (Some(1), Some(20)));

        let full: DeviceListParams = serde_json::from_value(serde_json::json!({
            "userId": "5", "status": "1", "deviceId": "dev", "ipv4": "192.0.2.1",
            "sort": ["lastLoginTime-", 7],
        }))
        .unwrap();
        assert_eq!(full.user_id, Some(5));
        assert_eq!(full.status, Some(1));
        assert_eq!(full.device_id.as_deref(), Some("dev"));
        // Java `List<String> sort`：数字标量强转为文本 "7"（未知键由业务层忽略）
        assert_eq!(full.sort, Some(vec!["lastLoginTime-".into(), "7".into()]));

        // 超出 Integer 范围的 status 在 Jackson 侧同样是反序列化失败
        assert!(
            serde_json::from_value::<DeviceListParams>(
                serde_json::json!({"userId": 5, "status": 3_000_000_000i64})
            )
            .is_err()
        );
    }

    /// Java `SysUserDeviceVo`（update）：id / status 都可空——id 缺省 →
    /// `data:false`，status 缺省只刷新更新人 / 更新时间。
    #[test]
    fn device_update_params_are_optional() {
        let empty: DeviceUpdateParams = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty.id, None);
        assert_eq!(empty.status, None);

        let full: DeviceUpdateParams =
            serde_json::from_value(serde_json::json!({"id": "9", "status": 0})).unwrap();
        assert_eq!(full.id, Some(9));
        assert_eq!(full.status, Some(0));
    }
}
