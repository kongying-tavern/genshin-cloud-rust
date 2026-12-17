use serde::{Deserialize, Serialize};

/// 公告频道枚举（Java `Notice` 的 `channel` 是 `List<String>`，自由字符串）。
///
/// 历史实现是封闭枚举，未知频道在反序列化阶段直接 400、列表回读时被静默
/// 丢弃——与 Java 的自由字符串契约不符。现在改为「已知常量 + 任意其它值」
/// 的新类型：`NoticeChannel::KNOWN` 列出前端实际使用的 7 个常量，比较与
/// 过滤按原样字符串进行，未知值原样保留与回显。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NoticeChannel(pub String);

impl NoticeChannel {
    /// 前端与 Java 侧实际使用的频道常量（大写蛇形）。
    pub const KNOWN: [&'static str; 7] = [
        "APPLICATION",
        "CLIENT_APP",
        "CLIENT_PC",
        "COMMON",
        "DADIAN",
        "DASHBOARD",
        "WEB",
    ];

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// 是否已知常量（仅用于日志/诊断；过滤按原样字符串比较）。
    pub fn is_known(&self) -> bool {
        Self::KNOWN.contains(&self.0.as_str())
    }
}

impl From<&str> for NoticeChannel {
    fn from(value: &str) -> Self {
        NoticeChannel(value.to_string())
    }
}

/// 公告排序（Java `NoticeService.listNotice` 的 `PgsqlUtils.SortConfig` 条目：
/// id / title / sortIndex / validTimeStart / validTimeEnd / isValid /
/// validType / updateTime，wire 形态 `字段+` 升序 / `字段-` 倒序）—— 请求
/// 模型里按 Jackson `List<String>` 解析（数字 / 布尔标量强转为文本；未知键
/// 由业务层忽略而非 400）。
use crate::models::wrapper::Pagination;

/// 公告添加请求（Java `NoticeVo` 字段全部可空，Jackson 缺省 ≡ null）
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeAddRequest {
    /// 频道：缺省 / null / 空列表都由业务层按 Java 文案「公告频道不能为空」拒绝
    ///（Java `NoticeService.createNotice` 的 `CollUtil.isEmpty` 校验），而非
    /// 反序列化 400。
    pub channel: Option<Vec<NoticeChannel>>,
    pub content: Option<String>,
    #[serde(default)]
    pub sort_index: Option<i64>,
    pub title: Option<String>,
    /// 有效期：接受毫秒数字或 ISO 字符串（前端 el-date-picker 默认序列化为 ISO 字符串）
    pub valid_time_end: Option<serde_json::Value>,
    /// 有效期：接受毫秒数字或 ISO 字符串（前端 el-date-picker 默认序列化为 ISO 字符串）
    pub valid_time_start: Option<serde_json::Value>,
}

/// 公告列表查询请求
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeListRequest {
    pub channels: Option<Vec<NoticeChannel>>,
    /// 是否只取当前有效的公告（Java `Boolean`，接受 `"true"` / `"false"` 字符串）
    #[serde(
        default,
        deserialize_with = "crate::models::marker::jackson::optional_bool"
    )]
    pub get_valid: Option<bool>,
    #[serde(
        default,
        deserialize_with = "crate::models::wrapper::optional_string_list"
    )]
    pub sort: Option<Vec<String>>,
    pub title: Option<String>,
    /// 数据转换器（Java `NoticeSearchDto.transformer` 是自由字符串）：未知取值
    /// 原样忽略（Java `HtmlTransformerEnum.find` 返回 null 时内容不变），
    /// `"Unity"` 的 HTML → Unity 富文本转换未实装（见 do_get_notice_list 注释）。
    pub transformer: Option<String>,
    #[serde(flatten)]
    pub page: Pagination,
}

/// 公告更新请求：**部分更新语义**（Java `NoticeVo` 字段全部可空，
/// `NoticeService.updateNotice` 经 `FieldStrategy.NOT_NULL` 跳过 null 字段，
/// 仅 `validTimeStart` / `validTimeEnd` 显式 `.set`，传 null 可清空）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeUpdateRequest {
    /// 频道：唯一强制字段 —— 缺省 / null / 空列表都按 Java 文案
    /// 「公告频道不能为空」拒绝（`NoticeService.updateNotice` 开头校验）。
    pub channel: Option<Vec<NoticeChannel>>,
    /// 内容（缺省保持库中原值）
    pub content: Option<String>,
    pub id: i64,
    /// 排序（缺省保持库中原值）
    pub sort_index: Option<i64>,
    /// 标题（缺省保持库中原值）
    pub title: Option<String>,
    /// 有效期：接受毫秒数字或 ISO 字符串；显式传 null 清空（Java `.set` 直写）
    pub valid_time_end: Option<serde_json::Value>,
    /// 有效期：接受毫秒数字或 ISO 字符串；显式传 null 清空（Java `.set` 直写）
    pub valid_time_start: Option<serde_json::Value>,
    /// 乐观锁版本：携带时作为更新条件，过期返回 `data:false`（Java
    /// `OptimisticLockerInnerInterceptor` 把请求里的 version 拼进 WHERE）；
    /// 缺省时不比较。
    #[serde(
        default,
        deserialize_with = "crate::models::marker::jackson::optional_i64"
    )]
    pub version: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeVO {
    pub version: i64,
    pub id: i64,
    /// Java `NoticeSearchDto → NoticeVo` 经 `NoticeDto` 拷贝，而 DTO 没有
    /// createTime 字段，列表里该字段恒为 null（键存在，值 null）。
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub create_time: Option<f64>,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub update_time: Option<f64>,
    pub creator_id: Option<i64>,
    pub updater_id: Option<i64>,
    pub title: String,
    pub content: Option<String>,
    #[serde(rename = "channel")]
    pub channels: Vec<NoticeChannel>,
    pub sort_index: i64,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub valid_time_start: Option<f64>,
    #[serde(serialize_with = "crate::models::marker::jackson::serialize_optional_ms")]
    pub valid_time_end: Option<f64>,
}

/// 公告列表响应（Java `PageListVo<NoticeVo>`）。公告域的 `size` 是**当前页的
/// 记录数**（Java `NoticeService.listNotice` 的 `setSize(list.size())`），不是
/// 请求的页大小 —— 与其它分页域不同。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeListResponse {
    pub total: i64,
    #[serde(rename = "record")]
    pub items: Vec<NoticeVO>,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoticeAddResponse {
    pub id: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `transformer` 是自由字符串（Java `NoticeSearchDto.transformer`：
    /// `String`），`HtmlTransformerEnum.find` 查不到的取值原样忽略、内容不变。
    /// 评测 P3（report2.txt #279）的「未知 transformer 取值 Rust 400」：
    /// 修复前该字段是 `Option<NoticeTransformer>` 枚举，未知值反序列化失败
    /// 被 400——任何字符串都必须能解析，本用例在未修复代码上失败。
    #[test]
    fn notice_list_transformer_is_a_free_string() {
        for value in ["Unity", "unity", "OTHER", "whatever-value", "", "  Unity  "] {
            let req: NoticeListRequest = serde_json::from_value(serde_json::json!({
                "transformer": value,
            }))
            .unwrap_or_else(|e| panic!("transformer {value:?} must parse: {e}"));
            assert_eq!(req.transformer.as_deref(), Some(value), "{value}");
        }
        // 缺省 / null → None
        let req: NoticeListRequest =
            serde_json::from_value(serde_json::json!({})).expect("missing transformer");
        assert_eq!(req.transformer, None);
        let req: NoticeListRequest = serde_json::from_value(serde_json::json!({
            "transformer": null,
        }))
        .expect("null transformer");
        assert_eq!(req.transformer, None);
        // 非字符串形态 Jackson 同样拒绝（String 字段）
        assert!(
            serde_json::from_value::<NoticeListRequest>(serde_json::json!({"transformer": 5}))
                .is_err()
        );
    }
}
