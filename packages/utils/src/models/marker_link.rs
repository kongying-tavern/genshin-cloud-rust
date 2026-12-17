use serde::{Deserialize, Serialize};

use crate::models::marker::jackson;

/// 点位关联查询请求（Java `MarkerLinkageSearchVo`）
///
/// `isTraverse` 与 `groupIds` 均可缺省：前端「同步全量关联」只传
/// `{ "isTraverse": true }`，按组刷新只传 `{ "groupIds": [...] }` ——
/// 任何一字段必填都会让另一类调用直接 422。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerLinkSearchRequest {
    /// 是否遍历全部关联（true 时忽略 groupIds，返回全量）
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub is_traverse: Option<bool>,
    /// 关联组 ID 列表
    #[serde(default)]
    pub group_ids: Option<Vec<String>>,
}

/// 箭头类型枚举
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ArrowType {
    #[serde(rename = "ARROW")]
    Arrow,
    #[serde(rename = "CIRCLE")]
    Circle,
    #[serde(rename = "DOT")]
    Dot,
    #[serde(rename = "NONE")]
    None,
}

/// 线条样式枚举
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LineType {
    #[serde(rename = "DASHED")]
    Dashed,
    #[serde(rename = "SOLID")]
    Solid,
    #[serde(rename = "DOTTED")]
    Dotted,
}

/// 点位关联路径边
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerLinkagePathEdge {
    /// 起点箭头形状
    pub arrow_type1: Option<ArrowType>,
    /// 终点箭头形状
    pub arrow_type2: Option<ArrowType>,
    /// 起始曲线句柄 X 坐标，起始位置的三次贝塞尔曲线句柄 X 坐标
    pub handle_x1: Option<f64>,
    /// 终止曲线句柄 X 坐标，终止位置的三次贝塞尔曲线句柄 X 坐标
    pub handle_x2: Option<f64>,
    /// 起始曲线句柄 Y 坐标，起始位置的三次贝塞尔曲线句柄 Y 坐标
    pub handle_y1: Option<f64>,
    /// 终止曲线句柄 Y 坐标，终止位置的三次贝塞尔曲线句柄 Y 坐标
    pub handle_y2: Option<f64>,
    /// 起始点位 ID，输出时会转换为 X1 & Y1
    pub id1: Option<i64>,
    /// 终止点位 ID，输出时会转换为 X2 & Y2
    pub id2: Option<i64>,
    /// 线条样式
    pub line_type: Option<LineType>,
    /// 起始位置 X 坐标
    pub x1: Option<f64>,
    /// 终止位置 X 坐标
    pub x2: Option<f64>,
    /// 起始位置 Y 坐标
    pub y1: Option<f64>,
    /// 终止位置 Y 坐标
    pub y2: Option<f64>,
}

/// 点位关联（Java `MarkerLinkageVo`）
///
/// `fromId` / `toId` 可空：Java `checkLinkList` 把缺省 / null 的端点与 `<= 0`
/// 的端点同样判为「无效的关联节点ID」（HTTP 200 + 文案），而不是 400。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerLinkage {
    /// 起始点点位 ID
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub from_id: Option<i64>,
    /// 关联 ID（新增时可不传）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub id: Option<i64>,
    /// 关联关系（自由文本，对齐 Java `String linkAction`，未知值原样落库并在构图时跳过）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub link_action: Option<String>,
    /// 路线
    pub path: Option<Vec<Option<MarkerLinkagePathEdge>>>,
    /// 终止点点位 ID
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub to_id: Option<i64>,
    /// 是否反向（前端箭头方向契约 linkReverse；缺省 false）
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub link_reverse: Option<bool>,
}

/// 点位关联列表查询请求
pub type MarkerLinkListRequest = MarkerLinkSearchRequest;

/// 点位关联图数据查询请求
pub type MarkerLinkGraphRequest = MarkerLinkSearchRequest;

/// 删除点位关联请求（Java `LinkDeleteQueryVo`）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerLinkDeleteRequest {
    /// 关联组 ID
    pub group_ids: Option<Vec<String>>,
    /// 关联 ID（元素接受数字字符串，列表内的 null 元素跳过）
    #[serde(default, deserialize_with = "jackson::optional_id_list")]
    pub ids: Option<Vec<i64>>,
}

/// 点位关联对外 VO（对齐 Java `MarkerLinkageVo` 的 11 个字段；Java VO 无
/// `creatorId`、含可空 `extra`，`None` 按 Jackson 语义序列化为 `"extra": null`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerLinkVO {
    /// 乐观锁
    pub version: i64,
    /// ID
    pub id: i64,
    /// 更新人
    pub updater_id: Option<i64>,
    /// 更新时间（毫秒时间戳）
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    /// 组 ID
    pub group_id: Option<String>,
    /// 起始点点位 ID
    pub from_id: i64,
    /// 终止点点位 ID
    pub to_id: i64,
    /// 关联操作类型（自由文本，原样透传存储值）
    pub link_action: Option<String>,
    /// 是否反向（Java `Boolean`：同样接受 `"true"` / `"false"` 字符串）
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub link_reverse: Option<bool>,
    /// 路线
    pub path: Option<Vec<Option<MarkerLinkagePathEdge>>>,
    /// 额外数据
    pub extra: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerLinkListResponse(pub Vec<MarkerLinkVO>);

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerLinkGraphResponse(pub HashMap<String, Vec<MarkerLinkVO>>);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerLinkUpsertResult {
    pub id: i64,
    pub status: String,
}
