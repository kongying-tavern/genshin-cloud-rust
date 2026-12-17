use serde::{Deserialize, Serialize};

use crate::{
    models::{marker::jackson, wrapper::Pagination},
    types::HiddenFlag,
};

fn default_root_parent() -> i64 {
    -1
}

fn parent_id_or_default<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(jackson::optional_i64(deserializer)?.unwrap_or_else(default_root_parent))
}

/// 物品类型对外 VO（对齐 Java `ItemTypeVo` 的 13 个字段；Java VO 无 `iconTag`）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemTypeVO {
    pub version: i64,
    pub id: i64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_ms")]
    pub create_time: f64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    pub creator_id: Option<i64>,
    pub updater_id: Option<i64>,
    pub name: String,
    /// 图标 ID（远程 schema 列）
    pub icon_id: i64,
    pub content: Option<String>,
    pub parent_id: i64,
    pub is_final: bool,
    pub hidden_flag: HiddenFlag,
    pub sort_index: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemTypeListResponse {
    pub total: i64,
    #[serde(rename = "record")]
    pub items: Vec<ItemTypeVO>,
    /// 页大小（Java PageListVo 契约）
    pub size: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemTypeAllResponse(pub Vec<ItemTypeVO>);

/// 物品类型基础请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemTypeRequest {
    /// 图标标签
    #[serde(default)]
    pub icon_id: i64,
    /// 类型名
    pub name: String,
    /// 类型补充说明
    pub content: Option<String>,
    /// 父级类型 ID
    /// 无父级则为 -1
    pub parent_id: i64,
    /// 是否为末端类型
    pub is_final: bool,
    /// 权限屏蔽标记
    pub hidden_flag: HiddenFlag,
    /// 排序
    pub sort_index: i32,
}

/// 物品类型添加请求模型（Java `ItemTypeVo` 字段全部可空，显式 `null` 等价于缺省）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemTypeAddRequest {
    /// 类型补充说明
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub content: Option<String>,
    /// 权限屏蔽标记（缺省 / null 落默认 0）
    #[serde(default, deserialize_with = "jackson::hidden_flag_or_default")]
    pub hidden_flag: HiddenFlag,
    /// 图标 ID（缺省 / null 落 0）
    #[serde(default, deserialize_with = "jackson::i64_or_zero")]
    pub icon_id: i64,
    /// 图标标签名（前端以 iconTag 提交；iconId 为 0 时按此查 tag 表解析）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub icon_tag: Option<String>,
    /// 是否为末端类型（Java `addItemType` 恒写 `true`，客户端传入值被忽略）
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub is_final: Option<bool>,
    /// 类型名
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub name: Option<String>,
    /// 父级 ID，无父级为 -1
    #[serde(
        default = "default_root_parent",
        deserialize_with = "parent_id_or_default"
    )]
    pub parent_id: i64,
    /// 排序
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub sort_index: Option<i64>,
}

/// 物品类型更新请求模型（Java `ItemTypeVo`：所有字段可空，缺省 / `null` 保持库中原值）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemTypeUpdateData {
    /// 乐观锁版本号（携带时按客户端版本条件更新，缺省时沿用库内当前版本）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub version: Option<i64>,
    /// 类型补充说明（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub content: Option<String>,
    /// 权限屏蔽标记（缺省 / null 保持原值，避免把隐藏 / 测试分类重置为公开）
    #[serde(default, deserialize_with = "jackson::optional_hidden_flag")]
    pub hidden_flag: Option<HiddenFlag>,
    /// 图标 ID（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub icon_id: Option<i64>,
    /// 图标标签名（前端以 iconTag 提交；仅显式提交时按 tag 表解析）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub icon_tag: Option<String>,
    /// 物品类型 ID
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub id: Option<i64>,
    /// 是否为末端类型（Java 始终重算，客户端传入值被忽略，保留可选解析兼容）
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub is_final: Option<bool>,
    /// 类型名（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub name: Option<String>,
    /// 父级 ID，无父级为 -1（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub parent_id: Option<i64>,
    /// 排序（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub sort_index: Option<i64>,
}

/// 物品类型列表查询请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemTypeListRequest {
    /// 父级类型 ID 列表
    pub type_id_list: Option<Vec<i64>>,
    /// 分页参数
    #[serde(flatten)]
    pub page: Pagination,
}

/// 原有的物品类型更新请求模型
/// 使用 flatten 展开基础字段，避免重复定义
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemTypeUpdateRequest {
    /// 物品类型 ID
    pub id: i64,
    /// 乐观锁版本号
    pub version: i64,
    /// 基础物品类型信息
    #[serde(flatten)]
    pub item_type: ItemTypeRequest,
}

/// 原有的物品类型列表查询请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemTypeListLegacyRequest {
    /// 类型名（模糊搜索）
    pub name: Option<String>,
    /// 父级类型 ID
    pub parent_id: Option<i64>,
    /// 权限屏蔽标记
    pub hidden_flag: Option<HiddenFlag>,
    /// 是否遍历子类型
    #[serde(
        default,
        deserialize_with = "crate::models::marker::jackson::optional_bool"
    )]
    pub is_traverse: Option<bool>,
}
