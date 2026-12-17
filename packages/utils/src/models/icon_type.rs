use serde::{Deserialize, Serialize};

use crate::models::{marker::jackson, wrapper::Pagination};

/// 图标类型基础请求模型（Java `IconTypeVo` 字段全部可空，显式 `null` 等价于缺省）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconTypeBaseRequest {
    /// 分类名（新增缺省落空串，更新缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub name: Option<String>,
    /// 父级分类 ID（-1 为根分类；新增缺省落 -1，更新缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub parent_id: Option<i64>,
    /// 是否为末端类型（Java 始终按子级重算，客户端传入值被忽略，保留可选解析兼容）
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub is_final: Option<bool>,
}

/// 新增图标类型请求
pub type IconTypeAddRequest = IconTypeBaseRequest;

/// 更新图标类型请求（Java `IconTypeVo`：`id` / `version` 及业务字段全部可空）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconTypeUpdateRequest {
    /// 图标类型 ID
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub id: Option<i64>,
    /// 乐观锁版本号（携带时按客户端版本条件更新，缺省时沿用库内当前版本）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub version: Option<i64>,
    /// 基础图标类型信息
    #[serde(flatten)]
    pub base: IconTypeBaseRequest,
}

/// 图标类型 VO（Java `IconTypeVo` 的字段集：审计四字段 + `version`、
/// `name`/`parentId`/`isFinal`；Java VO 没有 `delFlag`，这里不再下发）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconTypeVO {
    pub version: i64,
    pub id: i64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_ms")]
    pub create_time: f64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    pub creator_id: Option<i64>,
    pub updater_id: Option<i64>,

    pub name: String,
    pub parent_id: i64,
    pub is_final: bool,
}

/// 图标类型列表查询请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconTypeListRequest {
    /// 父级类型 ID 列表（-1 为根分类）
    pub type_id_list: Option<Vec<i64>>,
    /// 分页参数
    #[serde(flatten)]
    pub page: Pagination,
}

/// 图标类型列表响应
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IconTypeListResponse {
    pub total: i64,
    #[serde(rename = "record")]
    pub items: Vec<IconTypeVO>,
    /// 页大小（Java PageListVo 契约）
    pub size: i64,
}
