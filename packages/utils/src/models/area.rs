use serde::{Deserialize, Serialize};

use crate::{models::marker::jackson, types::HiddenFlag};

/// 地区请求模型（Java `AreaVo`：新增与修改共用同一个 VO）。
///
/// Jackson 语义：未知字段忽略；字段缺省与显式 `null` 等价（都是 Java 侧的
/// `null`）；数字字符串按数值强制转换。因此**每个字段都可空**——业务含义
/// （必填守卫、保持原值）由函数层按 Java `createArea` / `updateArea` 解释，
/// 提取器不再因缺字段 / null 给出 422。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AreaRequest {
    /// 地区 ID（新增时不使用；Java `createArea` 仅拿它做自环校验）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub id: Option<i64>,
    /// 乐观锁版本号
    ///
    /// 对齐 Java `AreaService.updateArea:199-201` + MyBatis-Plus `@Version`：
    /// 携带时按客户端版本做条件更新，版本不符返回 `data:false` 且不写库；
    /// 缺省 / null 时沿用库内当前版本校验并自增（避免丢更新）。
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub version: Option<i64>,
    /// 地区名称（Java `StrUtil.isBlank` 守卫：「地区名称不能为空」）
    #[serde(default)]
    pub name: Option<String>,
    /// 地区代码（Java `StrUtil.isBlank` 守卫：「地区代码不能为空」）
    #[serde(default)]
    pub code: Option<String>,
    /// 地区说明（Java 空白值归一化为空字符串）
    #[serde(default)]
    pub content: Option<String>,
    /// 图标 ID（缺省 / null：新增落 0，修改保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub icon_id: Option<i64>,
    /// 图标标签名（前端以 iconTag 提交；iconId 为 0 时按此查 tag 表解析）
    #[serde(default)]
    pub icon_tag: Option<String>,
    /// 父级地区 ID
    /// 无父级则为 -1（Java 守卫：缺省 / null →「父节点不能为空」）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub parent_id: Option<i64>,
    /// 是否为末端地区
    ///
    /// Java 契约：**非客户端可填字段**——`createArea` 强制新地区为末端、
    /// `updateArea` 按子级数量重算、父级随增删子级自动维护，客户端传入值
    /// 一律被忽略。仅为兼容仍携带该字段的旧客户端而保留解析（可选）。
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub is_final: Option<bool>,
    /// 权限屏蔽标记（缺省 / null：新增落 0，修改保持原值）
    #[serde(default, deserialize_with = "jackson::optional_hidden_flag")]
    pub hidden_flag: Option<HiddenFlag>,
    /// 排序（缺省 / null：新增落 0，修改保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i32")]
    pub sort_index: Option<i32>,
    /// 额外标记
    /// 低位第一位：前台是否显示（缺省 / null：新增落 0，修改保持原值）
    #[serde(default, deserialize_with = "jackson::optional_i32")]
    pub special_flag: Option<i32>,
}

/// 地区添加请求模型
/// Java 新增 / 修改共用 `AreaVo`，与 [`AreaRequest`] 同构
pub type AreaAddRequest = AreaRequest;

/// 地区更新请求模型
/// Java 新增 / 修改共用 `AreaVo`，与 [`AreaRequest`] 同构
pub type AreaUpdateRequest = AreaRequest;

/// 地区列表查询请求模型（Java `AreaSearchVo`）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AreaListRequest {
    /// 是否遍历子地区（Java 对 null 直接 NPE；本实现把缺省当作旧版
    /// 「不按父级过滤」行为，见 `area::do_list`）
    #[serde(default, deserialize_with = "jackson::optional_bool")]
    pub is_traverse: Option<bool>,
    /// 父级 ID（Java：缺省按 -1（根）处理）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub parent_id: Option<i64>,
    /// 数据级过滤（与 marker 域一致，normal vs insider）
    #[serde(default, deserialize_with = "jackson::optional_hidden_flag")]
    pub hidden_flag: Option<crate::types::HiddenFlag>,
}

/// 地区返回值 VO（对齐 Java `AreaVo` 的 15 个字段；Java VO 无 `iconTag`）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AreaVO {
    pub version: i64,
    pub id: i64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_ms")]
    pub create_time: f64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    pub creator_id: Option<i64>,
    pub updater_id: Option<i64>,
    pub name: String,
    pub code: Option<String>,
    pub content: Option<String>,
    /// 图标 ID（远程 schema 列）
    pub icon_id: i64,
    pub parent_id: i64,
    pub is_final: bool,
    pub hidden_flag: crate::types::HiddenFlag,
    pub sort_index: i32,
    pub special_flag: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AreaListResponse(pub Vec<AreaVO>);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AreaSingleResponse {
    pub item: AreaVO,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AreaAddResponse {
    pub id: i64,
}
