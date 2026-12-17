use serde::{Deserialize, Serialize};

use crate::{
    models::wrapper::Pagination,
    types::{HistoryEditType, HistoryOperationType},
};

/// Java `java.sql.Timestamp` 的查询参数口径（`HistorySearchVo.createTimeStart` /
/// `createTimeEnd` 的字段类型是 `Timestamp`）。Jackson `StdDeserializer._parseDate`
/// 只接受三种形态：整数与全数字字符串按**毫秒**解析（必须落在 int64 内），
/// 其余字符串按 ISO-8601 / 常见日期时间格式解析。浮点数、带小数点或指数的
/// 数字字符串、超出 int64 的数字都在反序列化期拒绝（HTTP 400），与 Jackson 一致。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HistoryTimestampMs(pub i64);

impl<'de> Deserialize<'de> for HistoryTimestampMs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            // JSON 浮点（含 `1e3` 这类带指数的写法）与超出 int64 的整数都走这里
            serde_json::Value::Number(n) => n.as_i64().map(Self).ok_or_else(|| {
                serde::de::Error::custom("timestamp must be an integer number of milliseconds")
            }),
            serde_json::Value::String(s) => {
                // 全数字字符串（可带负号）：Jackson `StdDateFormat` 同样按毫秒解析
                let digits = s.strip_prefix('-').unwrap_or(&s);
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    return s.parse::<i64>().map(Self).map_err(|_| {
                        serde::de::Error::custom(format!("timestamp out of range: {s}"))
                    });
                }
                // ISO-8601 / 常见日期时间格式（Jackson StdDateFormat 的子集）
                parse_datetime_string(&s)
                    .map(Self)
                    .ok_or_else(|| serde::de::Error::custom(format!("unparseable timestamp: {s}")))
            },
            _ => Err(serde::de::Error::custom(
                "timestamp must be a number (ms) or an ISO-8601 string",
            )),
        }
    }
}

/// 日期时间字符串 → 毫秒：RFC 3339（带时区）、无时区的 ISO-8601 与空格分隔
/// 形态按 UTC、纯日期按当日 UTC 零点（Jackson `StdDateFormat` 同样接受纯日期）。
fn parse_datetime_string(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp_millis())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|dt| dt.and_utc().timestamp_millis())
        })
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S%.f")
                .ok()
                .map(|dt| dt.and_utc().timestamp_millis())
        })
        .or_else(|| {
            chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|dt| dt.and_utc().timestamp_millis())
        })
}

/// 历史记录分页查询请求
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListRequest {
    /// 创建时间结束时间（毫秒数字或 ISO-8601 字符串）
    pub create_time_end: Option<HistoryTimestampMs>,
    /// 创建时间开始时间（毫秒数字或 ISO-8601 字符串）
    pub create_time_start: Option<HistoryTimestampMs>,
    /// 创建人 ID
    pub creator_id: Option<i64>,
    /// 编辑类型
    pub edit_type: Option<HistoryEditType>,
    /// 类型下的 ID (配合记录类型使用)
    pub id: Option<Vec<i64>>,
    /// 排序（Java `HistoryService.listPage` 的 SortConfig 只注册 updateTime，
    /// wire 形态 `"updateTime+" / "updateTime-"`；未知键由业务层忽略而非 400）
    /// —— 按 Jackson `List<String>` 解析（数字 / 布尔标量强转为文本）
    #[serde(
        default,
        deserialize_with = "crate::models::wrapper::optional_string_list"
    )]
    pub sort: Option<Vec<String>>,
    /// 记录类型
    #[serde(rename = "type")]
    pub request_type: Option<HistoryOperationType>,
    /// 分页参数
    #[serde(flatten)]
    pub page: Pagination,
}

/// 单条历史记录 VO（Java `HistoryVo` 的字段集：审计四字段 + `version`、
/// `content`/`md5`、`tid`/`type`/`ipv4`/`editType`）。
///
/// Java VO 没有 `delFlag`（实体上该字段带 `@JsonIgnore`，列表查询本身也只取
/// 未删除的行），这里不再下发。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItemVO {
    pub version: i64,
    pub id: i64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_ms")]
    pub create_time: f64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    pub creator_id: Option<i64>,
    pub updater_id: Option<i64>,

    /// MD5
    pub md5: Option<String>,
    /// IPv4
    pub ipv4: Option<String>,

    #[serde(rename = "tid")]
    pub t_id: i64,
    #[serde(rename = "type")]
    pub history_type: Option<HistoryOperationType>,
    pub edit_type: HistoryEditType,
    pub content: String,
}

/// 历史记录列表响应
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryListResponse {
    pub total: i64,
    /// 每页大小（Java `PageListVo.size` 契约，默认 10；请求负数时原样回显负值）
    pub size: i64,
    #[serde(rename = "record")]
    pub items: Vec<HistoryItemVO>,
}
