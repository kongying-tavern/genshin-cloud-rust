use serde::{Deserialize, Serialize};

use crate::models::{Pagination, marker::jackson};

/// 标签类型基础请求模型（新增用：name / parentId 必填）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagTypeBaseRequest {
    /// 分类名称
    pub name: String,
    /// 父级分类 ID（-1 为根分类）
    pub parent_id: i64,
    /// 是否为末端类型
    #[serde(default)]
    pub is_final: bool,
}

/// 新增标签类型请求
pub type TagTypeAddRequest = TagTypeBaseRequest;

/// 更新标签类型的基础字段（部分更新：缺省 / null 保持库中原值）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagTypeUpdateBaseRequest {
    /// 分类名称（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub name: Option<String>,
    /// 父级分类 ID（缺省 / null 保持原值；显式变更时联动新旧父级的末端标志）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub parent_id: Option<i64>,
    /// 是否为末端类型：接受但始终按子级数重算覆盖（与 icon_type 同语义）
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub is_final: Option<bool>,
}

/// 更新标签类型请求
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagTypeUpdateRequest {
    /// 标签类型 ID
    pub id: i64,
    /// 乐观锁版本号：携带时按客户端版本校验（不一致 → 「数据已更新，请刷新
    /// 后重试」），缺省 / null 不校验（沿用库内当前版本，语义同 icon_type）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub version: Option<i64>,
    /// 基础标签类型信息（部分更新）
    #[serde(flatten)]
    pub base: TagTypeUpdateBaseRequest,
}

/// 标签类型列表查询请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagTypeListRequest {
    /// 分类名称（模糊搜索）
    pub name: Option<String>,
    /// 父级分类 ID（typeIdList 缺省时生效，等价于 typeIdList: [parentId]）
    pub parent_id: Option<i64>,
    /// 分类 ID 列表（父级导航的主参数，前端 pageTypeManager 契约：
    /// [-1] = 根分类、[nodeId] = 该节点的直接子级；优先于 parentId）
    pub type_id_list: Option<Vec<i64>>,
    /// 是否遍历子类型：接受但不参与过滤——Java listIconType 的
    /// PageAndTypeSearchDto 同样没有该字段（JSON 里出现即被静默忽略），
    /// 保留解析兼容
    #[serde(
        default,
        deserialize_with = "crate::models::marker::jackson::optional_bool"
    )]
    pub is_traverse: Option<bool>,

    #[serde(flatten)]
    pub page: Pagination,
}

/// 标签类型返回值 VO
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagTypeVO {
    /// 乐观锁版本号（前端编辑时随行提交，用于乐观锁校验）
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

/// 标签类型列表响应
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagTypeListResponse {
    pub total: i64,
    #[serde(rename = "record")]
    pub list: Vec<TagTypeVO>,
    /// 页大小（Java PageListVo 契约）
    pub size: i64,
}
