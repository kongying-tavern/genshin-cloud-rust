use serde::{Deserialize, Serialize};

use crate::{
    models::{marker::jackson, wrapper::Pagination},
    types::{HiddenFlag, IconStyleType},
};

/// `Option<IconStyleType>` 的 Jackson 语义反序列化：缺省 / null / 空串 / `"null"` →
/// `None`；数字、数字字符串或枚举名 → `Some(IconStyleType)`；未知值报错（400）。
fn optional_icon_style_type<'de, D>(deserializer: D) -> Result<Option<IconStyleType>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = serde_json::Value::deserialize(deserializer)?;
    let parsed = match v {
        serde_json::Value::Null => return Ok(None),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("null") {
                return Ok(None);
            }
            if let Ok(i) = trimmed.parse::<i64>() {
                IconStyleType::deserialize(serde_json::Value::Number(i.into()))
            } else {
                IconStyleType::deserialize(serde_json::Value::String(s))
            }
        },
        other => IconStyleType::deserialize(other),
    };
    parsed.map(Some).map_err(serde::de::Error::custom)
}

/// 物品基础请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemRequest {
    /// 物品名称
    pub name: String,
    /// 地区 ID
    /// 须确保是末端地区
    pub area_id: i64,
    /// 默认刷新时间
    /// 单位为毫秒
    #[serde(default)]
    pub default_refresh_time: i64,
    /// 默认描述模板
    /// 用于提交新物品点位时的描述模板
    pub default_content: Option<String>,
    /// 默认数量
    #[serde(default)]
    pub default_count: i32,
    /// 图标标签
    #[serde(default)]
    pub icon_id: i64,
    /// 图标样式类型
    #[serde(default)]
    pub icon_style_type: IconStyleType,
    /// 权限屏蔽标记
    #[serde(default)]
    pub hidden_flag: HiddenFlag,
    /// 物品排序
    #[serde(default)]
    pub sort_index: i32,
    /// 特殊物品标记
    /// 低位第一位: 前台是否显示
    pub special_flag: Option<i32>,
}

/// 物品添加请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemAddRequest {
    /// 地区 ID
    pub area_id: i64,
    /// 默认描述模板（Java `ItemVo.defaultContent` 是 `String`：缺省 / null 都
    /// 落库 NULL——MyBatis-Plus 对 null 字段不进 INSERT，列无默认值；
    /// 数字 / 布尔按 Jackson 标量强转为文本）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub default_content: Option<String>,
    /// 默认点位计数（Java `Integer`：缺省 / null 不进 INSERT，落库默认 **1**，
    /// `item.default_count` 列的默认值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub default_count: Option<i64>,
    /// 默认刷新时间
    pub default_refresh_time: Option<i64>,
    /// 权限屏蔽标记
    #[serde(default)]
    pub hidden_flag: HiddenFlag,
    /// 物品显示类型
    #[serde(default)]
    pub icon_style_type: IconStyleType,
    /// 图标标签
    #[serde(default)]
    pub icon_id: i64,
    /// 图标标签名（前端以 iconTag 提交；iconId 为 0 时按此查 tag 表解析）
    #[serde(default)]
    pub icon_tag: Option<String>,
    /// 物品名称
    pub name: String,
    /// 排序
    pub sort_index: Option<i64>,
    /// 特殊物品标记，二进制表示；低位第一位：是否为显示物品
    /// 存量数据可能为 null，缺失或 null 均接受
    #[serde(default)]
    pub special_flag: Option<i64>,
    /// 物品类型 ID 列表（Java `List<Long>`：缺省 / null 都跳过类型关联写入；
    /// 元素接受数字字符串，列表内 null 元素跳过——与更新路径
    /// `ItemUpdateData.type_id_list` 同一解析口径）
    #[serde(default, deserialize_with = "jackson::optional_id_list")]
    pub type_id_list: Option<Vec<i64>>,
}

/// 物品更新数据结构（Java `ItemVo`：全部字段可空，缺省 / `null` 保持库中原值）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemUpdateData {
    /// 乐观锁版本号（Java `ItemService.updateItem:263` 使用库内当前版本，
    /// 忽略客户端传入值；保留可选解析以兼容携带该字段的调用方）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub version: Option<i64>,
    /// 地区 ID（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub area_id: Option<i64>,
    /// 默认描述模板（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub default_content: Option<String>,
    /// 默认点位计数（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub default_count: Option<i64>,
    /// 默认刷新时间（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub default_refresh_time: Option<i64>,
    /// 权限屏蔽标记（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_hidden_flag")]
    pub hidden_flag: Option<HiddenFlag>,
    /// 物品显示类型（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "optional_icon_style_type")]
    pub icon_style_type: Option<IconStyleType>,
    /// 图标 ID（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub icon_id: Option<i64>,
    /// 图标标签名（前端以 iconTag 提交；仅显式提交时按 tag 表解析）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub icon_tag: Option<String>,
    /// 物品 ID
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub id: Option<i64>,
    /// 物品名称（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub name: Option<String>,
    /// 排序（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub sort_index: Option<i64>,
    /// 特殊物品标记（缺省 / null 保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub special_flag: Option<i64>,
    /// 物品类型 ID 列表（缺省 / null 不改动现有关联；显式数组按集合差量刷新）
    #[serde(default, deserialize_with = "jackson::optional_id_list")]
    pub type_id_list: Option<Vec<i64>>,
}

/// 物品筛选请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemFilterRequest {
    /// 末端地区 ID 列表
    pub area_id_list: Option<Vec<i64>>,
    /// 物品名，模糊查询
    pub name: Option<String>,
    /// 排序（Java `List<String> sort`：数字 / 布尔标量强转为文本，未知键由
    /// 业务层忽略而非 400 —— Java 的 SortConfig 只注册 sortIndex）
    #[serde(
        default,
        deserialize_with = "crate::models::wrapper::optional_string_list"
    )]
    pub sort: Option<Vec<String>>,
    /// 特殊标记
    pub special_flag: Option<f64>,
    /// 末端物品类型 ID 列表
    pub type_id_list: Option<Vec<i64>>,
    /// 分页参数
    #[serde(flatten)]
    pub page: Pagination,
}

/// 物品更新请求模型
/// 使用 flatten 展开基础字段，避免重复定义
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemUpdateRequest {
    /// 物品 ID
    pub id: i64,
    /// 乐观锁版本号
    pub version: i64,
    /// 基础物品信息
    #[serde(flatten)]
    pub item: ItemRequest,
}

/// 物品列表查询请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemListRequest {
    /// 物品名称（模糊搜索）
    pub name: Option<String>,
    /// 地区 ID
    pub area_id: Option<i64>,
    /// 权限屏蔽标记
    pub hidden_flag: Option<HiddenFlag>,

    #[serde(flatten)]
    pub page: Pagination,
}

/// 物品返回值 VO（Java `ItemVo` 的字段集；Java VO 与前端契约都没有 `iconTag`，
/// 旧 Rust 实现多出的该字段不再下发）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemVO {
    pub version: i64,
    pub id: i64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_ms")]
    pub create_time: f64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    pub creator_id: Option<i64>,
    pub updater_id: Option<i64>,
    pub name: String,
    pub area_id: i64,
    pub default_refresh_time: i64,
    pub default_content: Option<String>,
    pub default_count: i32,
    /// 图标 ID（远程 schema 列）
    pub icon_id: i64,
    pub icon_style_type: crate::types::IconStyleType,
    pub hidden_flag: crate::types::HiddenFlag,
    pub sort_index: i32,
    pub special_flag: Option<i64>,
    /// 所属物品类型（`item_type_link`），Java `ItemVo.typeIdList`
    /// 前端按类型过滤/分组物品，缺失会导致筛选面板恒空。
    #[serde(default)]
    pub type_id_list: Vec<i64>,
    /// 点位数量（`marker_item_link` 计数），Java `ItemVo.count`
    #[serde(default)]
    pub count: Option<i64>,
    /// 点位数量分组，Java `ItemVo.countSplit`（`Map<Integer, Integer>`，字段
    /// 初始化为空 map —— Java 恒输出 `{}` 而非 null；分组统计口径尚未实现）
    #[serde(default)]
    pub count_split: std::collections::BTreeMap<i64, i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemListResponse {
    pub total: i64,
    /// 每页大小（Java `PageListVo.size` 契约，默认 10）
    pub size: i64,
    #[serde(rename = "record")]
    pub items: Vec<ItemVO>,
}

/// 公用物品 VO（Java `ItemAreaPublicVo`，`item_common` 列表 `record[]` 的
/// 元素）。前端按 `itemId` 关联/操作公用物品。
///
/// 审计字段按 Java `ItemAreaPublicDto.withItemDto` 的合成口径：
/// - `id` / `version` / `updaterId` / `updateTime` 取**关联行**
///   （`item_area_public`，`id` 不是物品 ID）；
/// - `creatorId` / `createTime` 取物品行（为空才回退关联行）；
/// - Java VO 没有 `count` / `countSplit` / `iconTag`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemAreaPublicVo {
    /// 乐观锁（关联行）
    pub version: i64,
    /// 关联行 ID（`item_area_public.id`；物品 ID 见 `itemId`）
    pub id: i64,
    pub creator_id: Option<i64>,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_ms")]
    pub create_time: f64,
    /// 更新人（关联行）
    pub updater_id: Option<i64>,
    /// 更新时间（关联行）
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    /// 物品 ID
    pub item_id: i64,
    pub name: String,
    pub area_id: i64,
    pub default_refresh_time: i64,
    pub default_content: Option<String>,
    pub default_count: i32,
    /// 图标 ID
    pub icon_id: i64,
    pub icon_style_type: crate::types::IconStyleType,
    pub hidden_flag: crate::types::HiddenFlag,
    pub sort_index: i32,
    pub special_flag: Option<i64>,
    /// 所属物品类型（`item_type_link`）
    #[serde(default)]
    pub type_id_list: Vec<i64>,
}

/// 公用物品列表响应
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemAreaPublicListResponse {
    pub total: i64,
    /// 每页大小（Java `PageListVo.size` 契约，默认 10）
    pub size: i64,
    #[serde(rename = "record")]
    pub items: Vec<ItemAreaPublicVo>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemSingleResponse {
    pub item: ItemVO,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemAddResponse {
    pub id: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyCountResponse {
    pub count: i64,
}
