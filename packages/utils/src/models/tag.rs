use serde::{Deserialize, Serialize};

use crate::models::{Pagination, marker::jackson};

/// 标签基础请求模型（新增用：tag / iconId 必填）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagBaseRequest {
    /// 标签名
    pub tag: String,
    /// 图标 ID
    pub icon_id: i64,
}

/// 新增标签请求
pub type TagAddRequest = TagBaseRequest;

/// 更新标签的基础字段（部分更新：缺省 / null 保持库中原值）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagUpdateBaseRequest {
    /// 标签名（缺省 / null 保持原值；改名时 tag_type_link 同步重写）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub tag: Option<String>,
    /// 图标 ID（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub icon_id: Option<i64>,
}

/// 更新标签请求
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagUpdateRequest {
    /// 标签 ID
    pub id: i64,
    /// 乐观锁版本号：携带时按客户端版本校验（不一致 → 「数据已更新，请刷新
    /// 后重试」），缺省 / null 不校验（沿用库内当前版本，语义同 icon_type）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub version: Option<i64>,
    /// 基础标签信息（部分更新）
    #[serde(flatten)]
    pub base: TagUpdateBaseRequest,
}

/// 更新标签类型关联请求（特殊接口用）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagUpdateTypeRequest {
    /// 标签名
    pub tag: String,
    /// 标签类型 ID 列表
    pub type_id_list: Vec<i64>,
}

/// 标签列表查询请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagListRequest {
    /// 标签名（模糊搜索）
    pub tag: Option<String>,
    /// 图标 ID
    pub icon_id: Option<i64>,
    /// 标签名列表（精确过滤）
    pub tag_list: Option<Vec<String>>,
    /// 标签类型 ID 列表（通过 tag_type_link 过滤）
    pub type_id_list: Option<Vec<i64>>,

    #[serde(flatten)]
    pub page: Pagination,
}

/// 标签返回值 VO（对齐前端 TagVo 契约）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagVO {
    /// 乐观锁版本号
    pub version: i64,
    /// 标签 ID
    pub id: i64,
    /// 创建时间（毫秒时间戳）
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub create_time: Option<f64>,
    /// 更新时间（毫秒时间戳）
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    /// 创建人
    pub creator_id: Option<i64>,
    /// 更新人
    pub updater_id: Option<i64>,
    /// 标签名
    pub tag: String,
    /// 标签类型 ID 列表
    pub type_id_list: Vec<i64>,
    /// 图标 ID
    pub icon_id: i64,
    /// 图标 URL
    pub url: String,
}

/// 标签列表响应
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagListResponse {
    pub total: i64,
    #[serde(rename = "record")]
    pub list: Vec<TagVO>,
}
