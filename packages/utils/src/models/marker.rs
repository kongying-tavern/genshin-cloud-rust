use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::{models::wrapper::Pagination, types::HiddenFlag};
use serde_json::Value;

/// Jackson（Java `@RequestBody`，冻结版为 Jackson 2.12）标量反序列化语义的
/// Rust 等价，供各域请求模型经 `deserialize_with` 复用：
/// - `null` 与字段缺省等价（都是 Java 侧的 `null`）；
/// - 数字字符串按数值强制转换（`"5"` → 5，先 trim），空串与 `"null"`
///   视为 null；
/// - 浮点数按 `ACCEPT_FLOAT_AS_INT` 截断取整（`5.9` → 5）；
/// - 其余形态（布尔、对象、数组、非数字字符串、越界数值）保持反序列化
///   失败——请求被拒绝，对应 Spring 的 400。
pub mod jackson {
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;

    use crate::types::HiddenFlag;

    /// 文本 → i64：空串 / 小写 `null` → None；否则按十进制整数解析。
    /// `null` 必须全小写：Jackson `_hasTextualNull` 是 `"null".equals(value)`，
    /// `"NULL"` 走数字解析失败 → 400（不能宽松成大小写不敏感）。
    fn text_to_i64(text: &str) -> Result<Option<i64>, String> {
        let text = text.trim();
        if text.is_empty() || text == "null" {
            return Ok(None);
        }
        text.parse::<i64>().map(Some).map_err(|_| text.to_string())
    }

    /// JSON 数字 → i64：整数直接取；浮点截断取整（越界或非有限值视为无效）。
    fn number_to_i64(n: &serde_json::Number) -> Option<i64> {
        if let Some(i) = n.as_i64() {
            return Some(i);
        }
        let truncated = n.as_f64()?.trunc();
        if !truncated.is_finite() || truncated < i64::MIN as f64 || truncated >= i64::MAX as f64 {
            return None;
        }
        Some(truncated as i64)
    }

    /// 单个标量 → `Option<i64>`；不合法时返回 offending 值的文本。
    fn scalar_to_i64(v: Value) -> Result<Option<i64>, String> {
        match v {
            Value::Null => Ok(None),
            Value::Number(n) => number_to_i64(&n).map(Some).ok_or_else(|| n.to_string()),
            Value::String(s) => text_to_i64(&s),
            other => Err(other.to_string()),
        }
    }

    /// `Option<i64>` 字段：缺省 / null → None，数字与数字字符串 → 数值。
    pub fn optional_i64<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(deserializer)?;
        scalar_to_i64(v).map_err(serde::de::Error::custom)
    }

    /// `i64` 字段（需搭配 `#[serde(default)]`）：缺省 / null / 空串 → 0。
    pub fn i64_or_zero<'de, D>(deserializer: D) -> Result<i64, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(optional_i64(deserializer)?.unwrap_or(0))
    }

    /// `Option<i32>` 字段：同 [`optional_i64`]，超出 i32 范围按 Jackson
    /// `Integer` 反序列化失败处理。
    pub fn optional_i32<'de, D>(deserializer: D) -> Result<Option<i32>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(deserializer)?;
        scalar_to_i64(v)
            .and_then(|opt| {
                opt.map(i32::try_from)
                    .transpose()
                    .map_err(|_| "integer out of i32 range".to_string())
            })
            .map_err(serde::de::Error::custom)
    }

    /// `Option<f64>` 字段（毫秒时间戳等）：数字或数字字符串 → 数值；
    /// 非有限值（NaN / Infinity）与布尔 / 对象 / 数组按 Jackson 反序列化失败处理。
    pub fn optional_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(deserializer)?;
        let parsed = match v {
            Value::Null => Ok(None),
            Value::Number(n) => n
                .as_f64()
                .filter(|f| f.is_finite())
                .map(Some)
                .ok_or_else(|| n.to_string()),
            Value::String(s) => {
                let text = s.trim();
                if text.is_empty() || text == "null" {
                    Ok(None)
                } else {
                    text.parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .map(Some)
                        .ok_or_else(|| text.to_string())
                }
            },
            other => Err(other.to_string()),
        };
        parsed.map_err(serde::de::Error::custom)
    }

    /// 毫秒时间戳以**整数**出线（round-8 P3-02）。Java 侧 `createTime` 等是
    /// `Timestamp`，经 fastjson2 写成毫秒 `Long`：`1686500671185`；同一数值在
    /// 这里是 `f64`，serde_json 默认写成 `1686500671185.0`。整数值（且在 i64
    /// 范围内）按 i64 序列化；带小数、非有限或越界的值保持浮点形态。
    pub fn serialize_ms<S>(value: &f64, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        if value.is_finite()
            && value.fract() == 0.0
            && *value >= i64::MIN as f64
            && *value < i64::MAX as f64
        {
            serializer.serialize_i64(*value as i64)
        } else {
            serializer.serialize_f64(*value)
        }
    }

    /// [`serialize_ms`] 的 `Option<f64>` 形态：`None` → `null`。
    pub fn serialize_optional_ms<S>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match value {
            Some(ms) => serialize_ms(ms, serializer),
            None => serializer.serialize_none(),
        }
    }

    /// 显式 `null` 等价于字段缺省：`T` 取 `Default`（需搭配
    /// `#[serde(default)]`，使缺省走同一条默认值路径）。
    ///
    /// **只用于 `T::default()` 就是预期缺省值的字段**：缺省值不是
    /// `Default` 的字段（如点位坐标的 `"0,0"`）要写专用函数，否则显式 null
    /// 与字段缺省会落到不同的值。
    pub fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de> + Default,
    {
        Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
    }

    /// `Option<bool>` 字段（Java `Boolean`）：布尔原样；字符串按 Jackson 的
    /// `BooleanDeserializer` 语义解析——去空白后大小写不敏感，`"true"` / `"false"`
    /// 有效，其他字符串报反序列化失败（Spring 400）；数字、对象、数组同样失败。
    /// 缺省 / null / 空串 → None。
    ///
    /// 实测依据：`{"parentId":"-1","isTraverse":"true"}` 在 Java 上被接受
    /// （`POST /api/area/get/list` 返回完整列表），而只做数字强转的实现会 400。
    pub fn optional_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::Null => Ok(None),
            Value::Bool(b) => Ok(Some(b)),
            Value::String(s) => {
                let text = s.trim();
                if text.is_empty() {
                    return Ok(None);
                }
                if text.eq_ignore_ascii_case("true") {
                    Ok(Some(true))
                } else if text.eq_ignore_ascii_case("false") {
                    Ok(Some(false))
                } else {
                    Err(serde::de::Error::custom(format!("invalid boolean: {s}")))
                }
            },
            other => Err(serde::de::Error::custom(format!(
                "invalid boolean: {other}"
            ))),
        }
    }

    /// `Option<HiddenFlag>` 字段：数字、数字字符串或枚举名；缺省 / null /
    /// 空串 → None（Java `Integer` 语义）。
    pub fn optional_hidden_flag<'de, D>(deserializer: D) -> Result<Option<HiddenFlag>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(deserializer)?;
        let flag = match v {
            Value::Null => return Ok(None),
            Value::String(s) => match text_to_i64(&s) {
                Ok(Some(i)) => HiddenFlag::deserialize(Value::Number(i.into())),
                Ok(None) => return Ok(None),
                Err(_) => HiddenFlag::deserialize(Value::String(s)),
            },
            other => HiddenFlag::deserialize(other),
        };
        flag.map(Some).map_err(serde::de::Error::custom)
    }

    /// `HiddenFlag` 字段（需搭配 `#[serde(default)]`）：缺省 / null → Visible(0)。
    pub fn hidden_flag_or_default<'de, D>(deserializer: D) -> Result<HiddenFlag, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(optional_hidden_flag(deserializer)?.unwrap_or_default())
    }

    /// ID 列表（Java `List<Long>`）：元素为数字或数字字符串；列表内的 null
    /// 元素跳过（Java 得到含 null 的列表，SQL `IN` 同样命中不了任何行）。
    pub fn id_list<'de, D>(deserializer: D) -> Result<Vec<i64>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let list = Vec::<Value>::deserialize(deserializer)?;
        let mut ids = Vec::with_capacity(list.len());
        for item in list {
            match scalar_to_i64(item) {
                Ok(Some(i)) => ids.push(i),
                Ok(None) => {},
                Err(offending) => {
                    return Err(serde::de::Error::custom(format!(
                        "invalid id in list: {offending}"
                    )));
                },
            }
        }
        Ok(ids)
    }

    /// `Option<Vec<i64>>` ID 列表：同 [`id_list`]；null / 缺省 → None。
    pub fn optional_id_list<'de, D>(deserializer: D) -> Result<Option<Vec<i64>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(Option::<super::LenientIds>::deserialize(deserializer)?.map(|ids| ids.0))
    }

    /// `Option<String>` 字段（Java `String`）：缺省 / null → None；字符串原样返回；
    /// 数字与布尔按 Jackson 2.12 默认标量强转为其文本表示（`12345` → `"12345"`、
    /// `true` → `"true"`）；数组与对象保持反序列化失败（对应 Spring 400）。
    pub fn optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let v = Value::deserialize(deserializer)?;
        match v {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s)),
            Value::Number(n) => Ok(Some(n.to_string())),
            Value::Bool(b) => Ok(Some(b.to_string())),
            other => Err(serde::de::Error::custom(format!(
                "expected string or scalar, got {other}"
            ))),
        }
    }
}

/// 裸 ID 数组（`[1,2,3]`）的宽容解析：元素为数字或数字字符串，null 元素跳过。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct LenientIds(pub Vec<i64>);

impl<'de> Deserialize<'de> for LenientIds {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        jackson::id_list(deserializer).map(Self)
    }
}

/// 点位物品关联（对齐 Java `MarkerItemLinkVo` 的 3 个字段；前端按 `itemList`
/// 过滤/渲染点位，Java VO 无 `iconTag`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerItemLinkVo {
    pub item_id: i64,
    pub count: i32,
    /// 图标 ID（远程 schema 列）
    pub icon_id: i64,
}

/// 点位对外返回 VO（对齐 Java `MarkerVo` 的 19 个字段；Java VO 无 `delFlag`）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerVO {
    pub version: i64,
    pub id: i64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_ms")]
    pub create_time: f64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    pub creator_id: Option<i64>,
    pub updater_id: Option<i64>,

    /// 仅兼容历史数据，业务层仍需读取旧记录
    pub marker_stamp: Option<String>,
    pub marker_title: Option<String>,
    pub position: String,
    pub content: Option<String>,
    pub picture: Option<String>,
    pub marker_creator_id: i64,
    pub picture_creator_id: Option<i64>,
    pub video_path: Option<String>,
    pub refresh_time: i64,
    pub hidden_flag: HiddenFlag,
    /// 直接保留原始 extra JSON
    pub extra: Option<Value>,
    /// 点位物品关联（`marker_item_link`），前端过滤/图标依赖
    #[serde(default)]
    pub item_list: Vec<MarkerItemLinkVo>,
    /// 关联（marker_linkage）ID，前端按 linkageId 关联展示；
    /// 当前 marker 域接口未查询 marker_linkage，恒为 None
    #[serde(default)]
    pub linkage_id: Option<String>,
}

/// 添加返回 ID
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerAddResponse {
    pub id: i64,
}

/// ID 列表响应
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerIdListResponse {
    pub ids: Vec<i64>,
}

/// 列表响应（带总数）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerListResponse {
    pub total: usize,
    /// 分页大小（前端 PageListVoMarkerVo 的 size）
    #[serde(default)]
    pub size: Option<i64>,
    #[serde(rename = "record")]
    pub items: Vec<MarkerVO>,
}

/// 仅 items 响应（不含 total）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerItemsResponse {
    #[serde(rename = "record")]
    pub items: Vec<MarkerVO>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerSingleResponse {
    pub marker: MarkerVO,
}

/// 点位基础请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerRequest {
    /// 点位名称
    pub marker_title: Option<String>,
    /// 点位坐标
    /// 形如 "{x},{y}" 的格式，其中 x 与 y 均为浮点数文本
    pub position: String,
    /// 点位说明
    pub content: Option<String>,
    /// 点位图片
    pub picture: Option<String>,
    /// 点位初始标记者
    pub marker_creator_id: i64,
    /// 点位图片上传者
    pub picture_creator_id: Option<i64>,
    /// 点位视频
    pub video_path: Option<String>,
    /// 点位刷新时间
    /// 单位为毫秒
    pub refresh_time: i64,
    /// 权限屏蔽标记
    pub hidden_flag: HiddenFlag,
    /// 额外特殊字段
    pub extra: Option<serde_json::Value>,
}

/// 点位筛选查询请求模型（Java `MarkerSearchVo`：四个 ID 列表全部可空，
/// 元素接受数字字符串，列表内的 null 元素跳过）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerFilterRequest {
    /// 地区 ID 列表
    #[serde(default, deserialize_with = "jackson::optional_id_list")]
    pub area_id_list: Option<Vec<i64>>,
    /// 物品 ID 列表
    #[serde(default, deserialize_with = "jackson::optional_id_list")]
    pub item_id_list: Option<Vec<i64>>,
    /// 类型 ID 列表
    #[serde(default, deserialize_with = "jackson::optional_id_list")]
    pub type_id_list: Option<Vec<i64>>,
    /// 点位 ID 列表（Java `MarkerSearchVo.markerIdList`；list_byid 载入用，
    /// searchMarkerId 忽略该条件 —— 与 Java 行为一致）
    #[serde(default, deserialize_with = "jackson::optional_id_list")]
    pub marker_id_list: Option<Vec<i64>>,
}

/// `POST /marker/get/list_byid` 的双形态请求体：
/// - 旧前端 / 直接调用方：裸 ID 数组 `[1,2,3]`；
/// - 新前端（openapi 生成，对齐 Java `@RequestBody MarkerSearchVo`）：
///   `{"markerIdList":[1,2,3]}` 对象。
///
/// 两种形态都归一为 ID 列表（对象形态取 `markerIdList`，缺省为空）。空列表、
/// 负数 ID、数字字符串与 null 元素都被接受（Java `MarkerSearchVo` 同语义）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MarkerByIdRequest {
    Ids(LenientIds),
    Search(MarkerFilterRequest),
}

impl MarkerByIdRequest {
    /// 归一为点位 ID 列表。
    pub fn into_ids(self) -> Vec<i64> {
        match self {
            MarkerByIdRequest::Ids(ids) => ids.0,
            MarkerByIdRequest::Search(req) => req.marker_id_list.unwrap_or_default(),
        }
    }
}

/// 点位添加请求模型（Java `MarkerVo`：字段全部可空，显式 null 等价于缺省）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerAddRequest {
    /// 点位说明
    pub content: Option<String>,
    /// 额外字段
    pub extra: Option<HashMap<String, Option<serde_json::Value>>>,
    /// 权限屏蔽标记（Java 缺省 / null → 落库默认 0；serde 缺省同语义）
    #[serde(default, deserialize_with = "jackson::hidden_flag_or_default")]
    pub hidden_flag: HiddenFlag,
    /// 点位物品 ID 列表（Java 缺省 null → NPE 500；此处按空列表处理，
    /// 不复制 Java 崩溃）
    #[serde(default, deserialize_with = "jackson::null_to_default")]
    pub item_list: Vec<Option<serde_json::Value>>,
    /// 点位初始标记者。Java createMarker（2026-08-13 修复后）**忽略请求值**，
    /// 恒写入当前登录用户；字段仅为兼容仍携带它的客户端而保留解析。
    #[serde(default, deserialize_with = "jackson::i64_or_zero")]
    pub marker_creator_id: i64,
    /// 点位标题（Java 缺省 null → 落库默认空串）
    #[serde(default, deserialize_with = "jackson::null_to_default")]
    pub marker_title: String,
    /// 点位图片
    pub picture: Option<String>,
    /// 点位图片上传者
    pub picture_creator_id: Option<i64>,
    /// 点位坐标。新增路径要求必填且为「x,y」两个数字（库列 `marker.position`
    /// NOT NULL，Java 侧缺坐标的插入必然失败）；格式校验在
    /// `marker::do_add_single` 里做，模型层保持 Jackson 的宽容语义
    /// （数字 / 布尔强转为文本）。
    #[serde(default, deserialize_with = "jackson::optional_string")]
    pub position: Option<String>,
    /// 刷新时间，+ 正数是毫秒
    /// + 0是不刷新
    /// + -1是次日4点
    /// + -2是点重置可以刷新的点位
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub refresh_time: Option<i64>,
    /// 点位视频
    pub video_path: Option<String>,
}

/// 点位更新请求模型（Java `MarkerVo`；`id` / `version` / `markerTitle` /
/// `position` / `hiddenFlag` 均可空——Jackson 缺省与 null 等价）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerUpdateData {
    /// 点位说明
    pub content: Option<String>,
    /// 乐观锁版本号（Java `@Version` 契约）：携带时按该版本做条件更新，
    /// 冲突返回「该点位已更新，请重新提交」；缺省时按库中当前版本更新。
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub version: Option<i64>,
    /// 额外字段
    pub extra: Option<HashMap<String, Option<serde_json::Value>>>,
    /// 权限屏蔽标记：缺省 / null 时保持库中原值（Java `update(entity, wrapper)`
    /// 跳过 null 字段）
    #[serde(default, deserialize_with = "jackson::optional_hidden_flag")]
    pub hidden_flag: Option<HiddenFlag>,
    /// 点位 ID：缺省 / null 按「点位不存在」处理（Java 为 NPE 500）
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub id: Option<i64>,
    /// 点位物品 ID 列表：缺省 / null 时保持现有关联不动（Java `saveMarkers`
    /// 对 null 的 itemList 不做删除）；显式提交的列表（含空数组）全量替换
    pub item_list: Option<Vec<Option<serde_json::Value>>>,
    /// 点位初始标记者，仅创建时写入，后续不可更改（更新时忽略）
    #[serde(default, deserialize_with = "jackson::i64_or_zero")]
    pub marker_creator_id: i64,
    /// 点位标题：缺省 / null 时保持库中原值
    pub marker_title: Option<String>,
    /// 点位图片
    pub picture: Option<String>,
    /// 点位图片上传者
    pub picture_creator_id: Option<i64>,
    /// 点位坐标：缺省 / null 时保持库中原值
    pub position: Option<String>,
    /// 刷新时间，+ 正数是毫秒
    /// + 0是不刷新
    /// + -1是次日4点
    /// + -2是点重置可以刷新的点位
    #[serde(default, deserialize_with = "jackson::optional_i64")]
    pub refresh_time: Option<i64>,
    /// 点位视频
    pub video_path: Option<String>,
}

/// 点位调整配置枚举 - 属性类型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MarkerTweakConfigPropEnum {
    Content,
    Extra,
    #[serde(rename = "hiddenFlag")]
    HiddenFlag,
    #[serde(rename = "itemList")]
    ItemList,
    Position,
    #[serde(rename = "refreshTime")]
    RefreshTime,
    Title,
    #[serde(rename = "videoPath")]
    VideoPath,
}

/// 点位调整配置枚举 - 调整类型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MarkerTweakConfigTypeEnum {
    Append,
    #[serde(rename = "insertIfAbsent")]
    InsertIfAbsent,
    #[serde(rename = "insertOrUpdate")]
    InsertOrUpdate,
    Merge,
    Prepend,
    #[serde(rename = "removeLeft")]
    RemoveLeft,
    /// 物品关联专用（Java `TweakHandlerEnum.ITEM_LIST$$REMOVE_ITEM`）：
    /// 从 itemList 中删除列出的条目；对文本字段无意义。
    #[serde(rename = "removeItem")]
    RemoveItem,
    #[serde(rename = "removeRight")]
    RemoveRight,
    Replace,
    #[serde(rename = "replaceRegex")]
    ReplaceRegex,
    #[serde(rename = "trimLeft")]
    TrimLeft,
    #[serde(rename = "trimRight")]
    TrimRight,
    /// 物品关联专用（Java `TweakHandlerEnum.ITEM_LIST$$PRESERVE_ITEM`）：
    /// 只保留 itemList 中列出的条目；对文本字段无意义。
    #[serde(rename = "preserveItem")]
    PreserveItem,
    Update,
}

/// 数据值枚举
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TweakValue {
    AnythingArray(Vec<Option<serde_json::Value>>),
    AnythingMap(HashMap<String, Option<serde_json::Value>>),
    Bool(bool),
    // Integer 须在 Double 前：untagged 下 JSON 数字先按 i64 解析，
    // 否则前端发送的整数值（refreshTime/hiddenFlag）全被解析为 Double 而静默失效
    Integer(i64),
    Double(f64),
    String(String),
}

/// 调整配置数据
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TweakMeta {
    /// 物品关联
    pub item_list: Option<Vec<Option<serde_json::Value>>>,
    /// 键值对映射
    pub map: Option<HashMap<String, Option<serde_json::Value>>>,
    /// 替换为
    pub replace: Option<String>,
    /// 检查文本
    pub test: Option<String>,
    /// 数据值
    pub value: Option<TweakValue>,
}

/// 点位调整配置
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerTweakConfig {
    /// 调整配置数据，此项根据调整方法类型使用不同的数据字段
    pub meta: TweakMeta,
    /// 需调整的点位属性
    pub prop: MarkerTweakConfigPropEnum,
    /// 调整方法类型
    #[serde(rename = "type")]
    pub marker_tweak_config_type: MarkerTweakConfigTypeEnum,
}

/// 点位调整请求
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerTweakRequest {
    /// 点位 ID 列表
    pub marker_ids: Vec<i64>,
    /// 点位数据调整配置
    pub tweaks: Vec<MarkerTweakConfig>,
}

/// 原有的点位更新请求模型
/// 使用 flatten 展开基础字段，避免重复定义
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerUpdateRequest {
    /// 点位 ID
    pub id: i64,
    /// 乐观锁版本号
    pub version: i64,
    /// 基础点位信息
    #[serde(flatten)]
    pub marker: MarkerRequest,
}

/// 点位列表查询请求模型
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarkerListRequest {
    /// 点位名称（模糊搜索）
    pub marker_title: Option<String>,
    /// 点位初始标记者
    pub marker_creator_id: Option<i64>,
    /// 权限屏蔽标记
    pub hidden_flag: Option<HiddenFlag>,

    #[serde(flatten)]
    pub page: Pagination,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    /// 把各个 `jackson::*` 助手逐字段挂上的探针模型。
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Probe {
        #[serde(default, deserialize_with = "jackson::optional_i64")]
        opt_i64: Option<i64>,
        #[serde(default, deserialize_with = "jackson::i64_or_zero")]
        i64_zero: i64,
        #[serde(default, deserialize_with = "jackson::optional_i32")]
        opt_i32: Option<i32>,
        #[serde(default, deserialize_with = "jackson::optional_f64")]
        opt_f64: Option<f64>,
        #[serde(default, deserialize_with = "jackson::null_to_default")]
        text: String,
        #[serde(default, deserialize_with = "jackson::hidden_flag_or_default")]
        flag: HiddenFlag,
        #[serde(default, deserialize_with = "jackson::optional_hidden_flag")]
        opt_flag: Option<HiddenFlag>,
        #[serde(default, deserialize_with = "jackson::optional_id_list")]
        ids: Option<Vec<i64>>,
    }

    fn probe(body: serde_json::Value) -> Probe {
        serde_json::from_value(body).expect("body must parse")
    }

    /// Jackson：显式 null 与字段缺省等价，都走默认值。
    #[test]
    fn jackson_null_is_equivalent_to_missing() {
        let missing = probe(serde_json::json!({}));
        let nulled = probe(serde_json::json!({
            "optI64": null, "i64Zero": null, "optI32": null, "optF64": null,
            "text": null, "flag": null, "optFlag": null, "ids": null,
        }));
        assert_eq!(missing.opt_i64, None);
        assert_eq!(missing.i64_zero, 0);
        assert_eq!(missing.opt_i32, None);
        assert_eq!(missing.opt_f64, None);
        assert_eq!(missing.text, "");
        assert_eq!(missing.flag, HiddenFlag::Visible);
        assert_eq!(missing.opt_flag, None);
        assert_eq!(missing.ids, None);
        assert_eq!(nulled.opt_i64, missing.opt_i64);
        assert_eq!(nulled.i64_zero, missing.i64_zero);
        assert_eq!(nulled.opt_i32, missing.opt_i32);
        assert_eq!(nulled.opt_f64, missing.opt_f64);
        assert_eq!(nulled.text, missing.text);
        assert_eq!(nulled.flag, missing.flag);
        assert_eq!(nulled.opt_flag, missing.opt_flag);
        assert_eq!(nulled.ids, missing.ids);
    }

    /// Jackson：数字字符串按数值强制转换（先 trim），浮点截断取整，空串 /
    /// "null" 视为 null；ID 列表内的 null 元素被跳过。
    #[test]
    fn jackson_coerces_numeric_strings_and_truncates_floats() {
        let p = probe(serde_json::json!({
            "optI64": " 42 ", "i64Zero": "-7", "optI32": "3", "optF64": "1.5e12",
            "optFlag": "2", "ids": ["5", 6.9, null, "7"],
        }));
        assert_eq!(p.opt_i64, Some(42));
        assert_eq!(p.i64_zero, -7);
        assert_eq!(p.opt_i32, Some(3));
        assert_eq!(p.opt_f64, Some(1.5e12));
        assert_eq!(p.opt_flag, Some(HiddenFlag::Beta));
        assert_eq!(p.ids, Some(vec![5, 6, 7]));

        let p = probe(serde_json::json!({
            "optI64": "", "i64Zero": "null", "optI32": "null", "optF64": "",
            "optFlag": "", "ids": [null], "flag": "3",
        }));
        assert_eq!(p.opt_i64, None);
        assert_eq!(p.i64_zero, 0);
        assert_eq!(p.opt_i32, None);
        assert_eq!(p.opt_f64, None);
        assert_eq!(p.opt_flag, None);
        assert_eq!(p.ids, Some(vec![]));
        assert_eq!(p.flag, HiddenFlag::Suprise);

        // 只有全小写 "null" 是文本 null（Jackson `_hasTextualNull` 的大小写
        // 敏感性）：其它拼写走数字解析 → 反序列化失败（Spring 400）。
        for spelling in [r#""NULL""#, r#""Null""#, r#""nUlL""#] {
            assert!(
                serde_json::from_value::<Probe>(serde_json::json!({ "optI32": spelling })).is_err(),
                "{spelling} must be rejected like Jackson"
            );
        }

        // 枚举名与整数同样可用；未知枚举名 / 越界等级保持失败
        let p = probe(serde_json::json!({"optFlag": "Hidden", "flag": 1}));
        assert_eq!(p.opt_flag, Some(HiddenFlag::Hidden));
        assert_eq!(p.flag, HiddenFlag::Hidden);
    }

    /// Jackson 仍然拒绝的形态：非数字字符串、布尔、对象、数组、越界数值。
    #[test]
    fn jackson_keeps_rejecting_non_numeric_scalars() {
        for body in [
            serde_json::json!({"optI64": "abc"}),
            serde_json::json!({"optI64": "12abc"}),
            serde_json::json!({"optI64": true}),
            serde_json::json!({"optI64": {}}),
            serde_json::json!({"optI64": []}),
            serde_json::json!({"optI64": 1e300}),
            serde_json::json!({"i64Zero": "x"}),
            serde_json::json!({"optI32": 3_000_000_000i64}),
            serde_json::json!({"optI32": -3_000_000_000i64}),
            serde_json::json!({"optF64": "abc"}),
            serde_json::json!({"optF64": false}),
            serde_json::json!({"optFlag": 9}),
            serde_json::json!({"optFlag": "Visible "}),
            serde_json::json!({"flag": "nonsense"}),
            serde_json::json!({"ids": ["x"]}),
            serde_json::json!({"ids": {}}),
            serde_json::json!({"ids": [true]}),
            serde_json::json!({"text": 5}),
        ] {
            assert!(
                serde_json::from_value::<Probe>(body.clone()).is_err(),
                "must be rejected: {body}"
            );
        }
    }

    /// 点位新增（Java MarkerVo）：字段缺省 / null 都按落库默认值处理，
    /// 提取器不再给出 422。position 保持 Jackson 宽容解析（缺省 / null →
    /// None，由函数层校验必填与格式）。
    #[test]
    fn marker_add_request_treats_nulls_as_defaults() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({
                "hiddenFlag": null, "itemList": null, "markerCreatorId": null,
                "markerTitle": null, "position": null, "refreshTime": null,
                "extra": null, "content": null, "unknownField": 1,
            }),
        ] {
            let req: MarkerAddRequest = serde_json::from_value(body.clone()).expect("must parse");
            assert_eq!(req.hidden_flag, HiddenFlag::Visible, "{body}");
            assert!(req.item_list.is_empty(), "{body}");
            assert_eq!(req.marker_creator_id, 0, "{body}");
            assert_eq!(req.marker_title, "", "{body}");
            assert_eq!(req.position, None, "{body}");
            assert_eq!(req.refresh_time, None, "{body}");
        }
        let req: MarkerAddRequest = serde_json::from_value(serde_json::json!({
            "hiddenFlag": "2", "markerCreatorId": "9", "refreshTime": "1500",
            "itemList": [{"itemId": 3, "count": 2}],
        }))
        .expect("numeric strings parse");
        assert_eq!(req.hidden_flag, HiddenFlag::Beta);
        assert_eq!(req.marker_creator_id, 9);
        assert_eq!(req.refresh_time, Some(1500));
        assert_eq!(req.item_list.len(), 1);

        // position 的 Jackson 标量强转：数字 / 布尔按文本接受，对象 / 数组拒绝
        let req: MarkerAddRequest =
            serde_json::from_value(serde_json::json!({"position": 12.5})).expect("number coerce");
        assert_eq!(req.position.as_deref(), Some("12.5"));
        let req: MarkerAddRequest =
            serde_json::from_value(serde_json::json!({"position": true})).expect("bool coerce");
        assert_eq!(req.position.as_deref(), Some("true"));
        assert!(
            serde_json::from_value::<MarkerAddRequest>(serde_json::json!({"position": {}}))
                .is_err()
        );
    }

    /// 点位更新（Java MarkerVo）：id / version / markerTitle / position /
    /// hiddenFlag / itemList 均可空；缺省的字段由函数层解释为「保持原值」
    /// （itemList 缺省 / null 不动现有关联，显式的空数组才是清空）。
    #[test]
    fn marker_update_request_fields_are_optional() {
        let req: MarkerUpdateData = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(req.id, None);
        assert_eq!(req.version, None);
        assert_eq!(req.hidden_flag, None);
        assert_eq!(req.marker_title, None);
        assert_eq!(req.position, None);
        assert_eq!(req.item_list, None);

        let req: MarkerUpdateData = serde_json::from_value(serde_json::json!({
            "id": "5", "version": 3.0, "hiddenFlag": "1", "markerTitle": null,
            "position": null, "markerCreatorId": null, "itemList": null,
        }))
        .unwrap();
        assert_eq!(req.id, Some(5));
        assert_eq!(req.version, Some(3));
        assert_eq!(req.hidden_flag, Some(HiddenFlag::Hidden));
        assert_eq!(req.marker_title, None);
        assert_eq!(req.position, None);
        assert_eq!(req.marker_creator_id, 0);
        assert_eq!(req.item_list, None);

        // 显式空数组 / 列表必须与「缺省」区分开
        let req: MarkerUpdateData =
            serde_json::from_value(serde_json::json!({"id": 5, "itemList": []})).unwrap();
        assert_eq!(req.item_list, Some(vec![]));

        // Java 同样拒绝的形态
        for body in [
            serde_json::json!({"id": "abc"}),
            serde_json::json!({"id": {}}),
            serde_json::json!({"hiddenFlag": 7}),
            serde_json::json!({"itemList": 5}),
        ] {
            assert!(
                serde_json::from_value::<MarkerUpdateData>(body.clone()).is_err(),
                "must be rejected: {body}"
            );
        }
    }

    /// `POST /marker/get/list_byid`（Java MarkerSearchVo）：空列表、负数 ID、
    /// 数字字符串与 null 元素都被接受；不合法元素仍被拒绝。
    #[test]
    fn list_byid_request_accepts_java_search_shapes() {
        let ids = |body: serde_json::Value| -> Vec<i64> {
            serde_json::from_value::<MarkerByIdRequest>(body)
                .expect("body must parse")
                .into_ids()
        };
        assert_eq!(ids(serde_json::json!([])), vec![] as Vec<i64>);
        assert_eq!(ids(serde_json::json!([-1])), vec![-1]);
        assert_eq!(ids(serde_json::json!([null])), vec![] as Vec<i64>);
        assert_eq!(ids(serde_json::json!({})), vec![] as Vec<i64>);
        assert_eq!(
            ids(serde_json::json!({"markerIdList": null})),
            vec![] as Vec<i64>
        );
        assert_eq!(
            ids(serde_json::json!({"markerIdList": []})),
            vec![] as Vec<i64>
        );
        assert_eq!(ids(serde_json::json!({"markerIdList": [-1]})), vec![-1]);
        assert_eq!(
            ids(serde_json::json!({"markerIdList": ["5", null, 7.9], "areaIdList": [1]})),
            vec![5, 7]
        );
        // 裸数组仍是单元素数组（transparent 序列化）
        assert_eq!(
            serde_json::to_value(LenientIds(vec![1, 2])).unwrap(),
            serde_json::json!([1, 2])
        );
        for body in [
            serde_json::json!({"markerIdList": ["abc"]}),
            serde_json::json!({"markerIdList": 5}),
            serde_json::json!(["abc"]),
            serde_json::json!("abc"),
            serde_json::json!(5),
        ] {
            assert!(
                serde_json::from_value::<MarkerByIdRequest>(body.clone()).is_err(),
                "must be rejected: {body}"
            );
        }
    }

    /// `POST /marker/get/id` / `list_byinfo`（Java MarkerSearchVo）的四个 ID
    /// 列表全部可空，元素宽容解析。
    #[test]
    fn marker_filter_request_id_lists_are_lenient() {
        let req: MarkerFilterRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(req.area_id_list, None);
        assert_eq!(req.item_id_list, None);
        assert_eq!(req.type_id_list, None);
        assert_eq!(req.marker_id_list, None);

        let req: MarkerFilterRequest = serde_json::from_value(serde_json::json!({
            "areaIdList": ["3", null], "itemIdList": null, "typeIdList": [], "markerIdList": [4],
        }))
        .unwrap();
        assert_eq!(req.area_id_list, Some(vec![3]));
        assert_eq!(req.item_id_list, None);
        assert_eq!(req.type_id_list, Some(vec![]));
        assert_eq!(req.marker_id_list, Some(vec![4]));
    }

    /// 前端 `MapMarkerTweakController` 的 itemList 下拉会发 `removeItem` /
    /// `preserveItem`（Java `TweakHandlerEnum.ITEM_LIST$$REMOVE_ITEM` /
    /// `$$PRESERVE_ITEM`）。这两个 wire 值曾因枚举缺变体而在反序列化阶段
    /// 直接 400，导致整批调整请求失败。
    #[test]
    fn tweak_type_accepts_item_list_wire_values() {
        let parse = |wire: &str| -> MarkerTweakConfigTypeEnum {
            serde_json::from_value(serde_json::json!(wire)).unwrap_or_else(|e| {
                panic!("wire value {wire:?} must deserialize, got {e}");
            })
        };
        assert_eq!(parse("removeItem"), MarkerTweakConfigTypeEnum::RemoveItem);
        assert_eq!(
            parse("preserveItem"),
            MarkerTweakConfigTypeEnum::PreserveItem
        );

        // 既有取值不得被这次新增破坏（serde 精确匹配，不做前缀匹配）。
        assert_eq!(parse("removeLeft"), MarkerTweakConfigTypeEnum::RemoveLeft);
        assert_eq!(parse("removeRight"), MarkerTweakConfigTypeEnum::RemoveRight);
        assert_eq!(parse("trimLeft"), MarkerTweakConfigTypeEnum::TrimLeft);
        assert_eq!(parse("trimRight"), MarkerTweakConfigTypeEnum::TrimRight);

        // 序列化必须回到同一 wire 形态（前端回读请求体时用）。
        assert_eq!(
            serde_json::to_value(MarkerTweakConfigTypeEnum::RemoveItem).unwrap(),
            serde_json::json!("removeItem")
        );
        assert_eq!(
            serde_json::to_value(MarkerTweakConfigTypeEnum::PreserveItem).unwrap(),
            serde_json::json!("preserveItem")
        );
    }

    /// 一个完整的 tweak 请求体（与前端实际发出的形状一致）：物品关联 +
    /// `removeItem` 必须能解析成 `MarkerTweakRequest`，而不是在枚举上失败。
    #[test]
    fn tweak_request_with_remove_item_parses() {
        let req: MarkerTweakRequest = serde_json::from_value(serde_json::json!({
            "markerIds": [1, 2],
            "tweaks": [{
                "meta": { "itemList": [{ "itemId": 1001, "count": 1 }] },
                "prop": "itemList",
                "type": "removeItem"
            }]
        }))
        .unwrap();
        assert_eq!(req.marker_ids, vec![1, 2]);
        assert_eq!(req.tweaks.len(), 1);
        assert_eq!(req.tweaks[0].prop, MarkerTweakConfigPropEnum::ItemList);
        assert_eq!(
            req.tweaks[0].marker_tweak_config_type,
            MarkerTweakConfigTypeEnum::RemoveItem
        );
    }

    /// 整数毫秒以整数出线（Java `Timestamp` → 毫秒 `Long`），非时间的 f64
    /// 保持 serde_json 默认的浮点写法；`None` → `null`（round-8 P3-02）。
    #[derive(Serialize, PartialEq, Debug)]
    #[serde(rename_all = "camelCase")]
    struct MsProbe {
        #[serde(serialize_with = "jackson::serialize_ms")]
        create_time: f64,
        #[serde(serialize_with = "jackson::serialize_optional_ms")]
        update_time: Option<f64>,
        score: f64,
    }

    #[test]
    fn integral_milliseconds_serialize_as_integers() {
        let probe = MsProbe {
            create_time: 1_686_500_671_185.0,
            update_time: Some(1_686_500_671_186.0),
            score: 97.5,
        };
        assert_eq!(
            serde_json::to_string(&probe).expect("serialize"),
            "{\"createTime\":1686500671185,\"updateTime\":1686500671186,\"score\":97.5}"
        );
        let probe = MsProbe {
            create_time: 0.0,
            update_time: None,
            score: 2.0,
        };
        assert_eq!(
            serde_json::to_string(&probe).expect("serialize"),
            "{\"createTime\":0,\"updateTime\":null,\"score\":2.0}"
        );
    }

    /// 带小数 / 越界的值不伪装成整数：与 serde_json 对 `f64` 的默认写法逐字相同。
    #[test]
    fn non_integral_or_out_of_range_values_keep_the_float_shape() {
        #[derive(Serialize)]
        struct Serialized(#[serde(serialize_with = "jackson::serialize_ms")] f64);
        for value in [1.5, -0.25, 9.3e18] {
            assert_eq!(
                serde_json::to_string(&Serialized(value)).expect("serialize"),
                serde_json::to_string(&value).expect("serialize"),
                "value {value} must keep serde_json's float shape"
            );
        }
    }
}
