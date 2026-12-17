use anyhow::Result;
use chrono::{NaiveDateTime, SubsecRound};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// 成功响应的固定文案（Java `Codes.SUCCESS` 的 `msg`）。
///
/// Java `RUtils.create(data)` 走 `new R(Codes.SUCCESS, null, null, data)`，
/// `message` 取 `code.getMsg()` —— 每个成功响应都带 `message: "成功"`。
/// 错误响应保留各自的文案（Java `R` 的两个构造器都以入参/异常消息优先）。
pub const SUCCESS_MESSAGE: &str = "成功";

/// users 字段的序列化默认值：空对象（前端 `Record<string, SysUserSmallVo>`）
fn default_users() -> serde_json::Value {
    serde_json::json!({})
}

/// 将 `CommonResponse.time` 截断到微秒精度后再走 chrono 的默认 ISO 序列化
/// （`%.f` 分组：亚秒为 0 时无小数位、整毫秒 3 位、其余微秒 6 位，截断不补零），
/// 对齐 Java `LocalDateTime`（`DateTimeFormatter.ISO_LOCAL_DATE_TIME`）的线上输出。
/// 反序列化仍沿用 chrono 默认实现，接受客户端传入的任意亚秒位数。
fn serialize_time_micros<S>(
    time: &NaiveDateTime,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    time.trunc_subsecs(6).serialize(serializer)
}

/// 收集 `CommonResponse.users` 的用户 id —— Java
/// `UserAppenderService.getUserMap` 的口径：逐行取**创建者**与**最后编辑者**，
/// 跳过 null 后去重（Java 控制器对同一批记录各调一次 `appendUser`）。
///
/// `rows` 是即将下发的那一批记录（分页接口取当前页，不是过滤后的全集）。
pub fn audit_user_ids<T>(
    rows: &[T],
    creator_id: impl Fn(&T) -> Option<i64>,
    updater_id: impl Fn(&T) -> Option<i64>,
) -> HashSet<i64> {
    let mut ids = HashSet::with_capacity(rows.len() * 2);
    for row in rows {
        if let Some(id) = creator_id(row) {
            ids.insert(id);
        }
        if let Some(id) = updater_id(row) {
            ids.insert(id);
        }
    }
    ids
}

/// 统一响应信封（Java `R<T>`）：
/// `{error, errorStatus, errorData, message, data, users, time}`。
///
/// - 成功：`message` 恒为 [`SUCCESS_MESSAGE`]，`errorStatus` 为 200；
/// - 失败：`message` 为错误文案，`errorStatus` 由调用方按场景指定
///   （Java `RestException`：业务异常 500、参数校验 501）；
/// - `users`：`{用户 id: SysUserSmallVo}`，仅部分端点填充（见各域业务函数），
///   其余端点为空对象；
/// - `time`：本地时间，至多保留微秒精度（截断纳秒、不补零），线上按 0 / 3 / 6
///   位小数分组输出，与 Java `LocalDateTime` 一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommonResponse<T> {
    pub error: bool,
    pub error_status: u16,
    pub error_data: Option<serde_json::Value>,
    pub message: String,
    pub data: Option<T>,
    /// 用户信息 map：`{id: {username, nickname, qq, phone, logo, remark}}`
    ///（Java `SysUserSmallVo`，前端按 key 取昵称）
    #[serde(default = "default_users")]
    pub users: serde_json::Value,
    #[serde(serialize_with = "serialize_time_micros")]
    pub time: NaiveDateTime,
}

impl<T> CommonResponse<T> {
    pub fn new(result: Result<T>) -> Self {
        match result {
            Ok(data) => Self {
                error: false,
                data: Some(data),
                // message / users / time 取 Default：成功文案 + 空用户表
                ..Default::default()
            },
            Err(err) => Self {
                error: true,
                // 错误信封保留自己的文案，覆盖 Default 的成功文案
                message: err.to_string(),
                ..Default::default()
            },
        }
    }

    pub fn with_users(mut self, users: serde_json::Value) -> Self {
        self.users = users;
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.error_status = status;
        self
    }

    pub fn with_error_data(mut self, error_data: serde_json::Value) -> Self {
        self.error_data = Some(error_data);
        self
    }

    pub fn with_message(mut self, message: String) -> Self {
        self.message = message;
        self
    }
}

impl<T> Default for CommonResponse<T> {
    fn default() -> Self {
        Self {
            error: false,
            error_status: 200,
            error_data: None,
            message: SUCCESS_MESSAGE.to_string(),
            data: None,
            users: serde_json::json!({}),
            // 截断至微秒精度（保留本地时钟）：对齐 Java `LocalDateTime` 的
            // 0 / 3 / 6 位小数分组，不再输出 9 位纳秒。
            time: chrono::Local::now().naive_local().trunc_subsecs(6),
        }
    }
}

/// 单页行数的防护上限 —— 对 Java 的**刻意偏离**（登记在案）：Java
/// `PaginationInnerInterceptor`（PgsqlAutoConfiguration.java:28，未设
/// `maxLimit`）对 `size=-1` 不拼 LIMIT 全量拉取且跳过 count；
/// `/api/history/get/list` 一类的表有几十万行，无防护的负数 size 会把进程
/// 内存打爆。Rust 用本上限封顶：正数超过它按它取，负数（全量）也最多取它。
pub const MAX_PAGE_SIZE: u64 = 10_000;

/// 列表分页的求解结果 —— 所有分页端点统一经 [`Pagination::resolve`] 取得，
/// 不再各写一套截断 / 偏移计算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageWindow {
    /// 实际执行的 LIMIT 行数：`size < 0` → [`MAX_PAGE_SIZE`]（全量防护）；
    /// `size == 0` → `0`（空页，同 MyBatis-Plus `LIMIT 0`）；正数 →
    /// `min(size, MAX_PAGE_SIZE)`。
    pub limit: u64,
    /// OFFSET：`current <= 1` → `0`（Java `IPage.offset()`）；否则
    /// `(current - 1) * limit`（饱和运算防溢出，再按 PG bigint 夹紧）。
    pub offset: u64,
    /// 响应回显的 `size` 字段 = 请求值（缺省 10），同 Java
    /// `PageListVo.size = Page.getSize()`（不夹上限、原样回显）。
    /// 公告列表例外 —— Java 回当前页记录数（`list.size()`），由该端点自行覆盖。
    pub size: i64,
}

/// `Option<Vec<String>>` 字段（Java `List<String>`，排序条件等）：
/// 缺省 / null → None；每个元素按 Jackson 标量强转（数字 / 布尔 → 其文本表示，
/// 同 `StringDeserializer`），null 元素跳过（Java 端 `StrUtil.isBlank` 同样
/// 忽略）；数组 / 对象元素保持反序列化失败（对应 Spring 400）。
pub fn optional_string_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<Vec<serde_json::Value>>::deserialize(deserializer)?;
    match v {
        None => Ok(None),
        Some(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    serde_json::Value::Null => {},
                    serde_json::Value::String(s) => out.push(s),
                    serde_json::Value::Number(n) => out.push(n.to_string()),
                    serde_json::Value::Bool(b) => out.push(b.to_string()),
                    other => {
                        return Err(serde::de::Error::custom(format!(
                            "expected scalar sort item, got {other}"
                        )));
                    },
                }
            }
            Ok(Some(out))
        },
    }
}

/// 分页参数（Java `PageSearchDto`：`current` / `size` 都是 `Long`），按 Jackson
/// 标量语义解析——与其它请求模型的整数字段共用 [`jackson::optional_i64`]：
/// 数字字符串强转（`"50"` → 50）、空串 / `"null"` 视为缺省、浮点截断取整
/// （`1.5` → 1，`ACCEPT_FLOAT_AS_INT`）；非数字文本、布尔、数组、对象与越界数值
/// 反序列化失败（Spring 400）。
///
/// [`jackson::optional_i64`]: crate::models::marker::jackson::optional_i64
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pagination {
    /// 当前页：缺省 / null → 第 1 页（Java `PageSearchDto.current = 0L`，
    /// `Page` 构造把 ≤1 夹回 1 → offset 0）。
    #[serde(
        default,
        deserialize_with = "crate::models::marker::jackson::optional_i64"
    )]
    pub current: Option<i64>,
    /// 每页大小：缺省 / null → 10（`PageSearchDto.size = 10L`）；负数 → 全量
    /// （防护上限见 [`MAX_PAGE_SIZE`]）。
    #[serde(
        default,
        deserialize_with = "crate::models::marker::jackson::optional_i64"
    )]
    pub size: Option<i64>,
}

impl Pagination {
    /// 按 Java（MyBatis-Plus 3.5.3.1 `Page` + `PaginationInnerInterceptor`）
    /// 的口径求解分页窗口：
    ///
    /// - `size` 缺省 10（`PageSearchDto.size = 10L`）。设备 / 日志 / 邀请列表
    ///   的 Java DTO 没有字段缺省值，缺参时 `new Page<>(null, null)` 拆箱
    ///   NPE（HTTP 500）—— Rust 不复刻该崩溃，同样回落 10；
    /// - `size < 0`：不分页（全量），这里最多取 [`MAX_PAGE_SIZE`] 行（登记
    ///   偏离；Java 还会跳过 count 使 `total` 恒为 0，Rust 始终返回真实总数）；
    ///   偏移也固定为 0——Java 在 `size < 0` 且无 `maxLimit` 时根本不拼分页
    ///   SQL，`current` 不参与，若这里按 `(current-1)*limit` 计算会跳过前几万行
    ///   甚至返回空页，与「全量」矛盾；
    /// - `size == 0`：空页（`LIMIT 0`，同 MyBatis-Plus）；
    /// - `current <= 1`：offset 0（Java `IPage.offset()`）；
    /// - 正数超过 [`MAX_PAGE_SIZE`] 夹紧（登记偏离；Java 无上限）。
    pub fn resolve(&self) -> PageWindow {
        let size = self.size.unwrap_or(10);
        let limit = if size < 0 || size > MAX_PAGE_SIZE as i64 {
            MAX_PAGE_SIZE
        } else {
            size as u64
        };
        // Java `IPage.offset()`：`current <= 1` 直接 0；否则 `(current-1)*size`
        // （长整型溢出后 Math.max 兜回 0 —— Rust 用饱和乘法 + bigint 夹紧）。
        // 负数 size 走「不分页」分支，偏移恒 0（见上）。
        let current = self.current.unwrap_or(0);
        let offset = if size < 0 || current <= 1 {
            0
        } else {
            ((current - 1) as u64)
                .saturating_mul(limit)
                .min(i64::MAX as u64)
        };
        PageWindow {
            limit,
            offset,
            size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java `RUtils.create(data)`：成功信封固定携带 `message: "成功"`。
    #[test]
    fn new_ok_carries_the_java_success_message() {
        let resp = CommonResponse::new(Ok(vec![1, 2]));
        assert!(!resp.error);
        assert_eq!(resp.error_status, 200);
        assert_eq!(resp.error_data, None);
        assert_eq!(resp.message, "成功");
        assert_eq!(SUCCESS_MESSAGE, "成功");
        assert_eq!(resp.data, Some(vec![1, 2]));
        assert_eq!(resp.users, serde_json::json!({}));
    }

    /// `Default` 即成功信封（`new(Ok)` 以它补齐其余字段）。
    #[test]
    fn default_is_a_success_envelope() {
        let resp: CommonResponse<()> = CommonResponse::default();
        assert!(!resp.error);
        assert_eq!(resp.error_status, 200);
        assert_eq!(resp.message, "成功");
        assert_eq!(resp.data, None);
        assert_eq!(resp.users, serde_json::json!({}));
    }

    /// 错误信封保留自己的文案，不会被成功文案覆盖。
    #[test]
    fn new_err_keeps_its_own_message() {
        let resp = CommonResponse::<()>::new(Err(anyhow::anyhow!("地区不存在")));
        assert!(resp.error);
        assert_eq!(resp.message, "地区不存在");
        assert_eq!(resp.data, None);
        assert_eq!(resp.users, serde_json::json!({}));
    }

    /// 构建器：`with_message` 显式覆盖文案，`with_status` / `with_error_data`
    /// 补齐 Java `RUtils.create(codes, message, errData, data)` 的三个槽位。
    #[test]
    fn builders_override_their_own_slots_only() {
        let resp = CommonResponse::<()>::default()
            .with_status(501)
            .with_error_data(serde_json::json!(["参数不能为空"]))
            .with_message("参数校验异常".into());
        assert_eq!(resp.error_status, 501);
        assert_eq!(resp.error_data, Some(serde_json::json!(["参数不能为空"])));
        assert_eq!(resp.message, "参数校验异常");
        assert!(!resp.error, "builders do not flip the error flag");
    }

    /// 线上形态 = Java `R` 的七个字段（camelCase），字段序与 Java `R` 的声明序
    /// 一致；`serde_json::Value` 的 Map 不保证插入序，键集按字典序断言。
    #[test]
    fn serializes_with_the_java_r_field_set() {
        let resp = CommonResponse::new(Ok(serde_json::json!({"id": 7})))
            .with_users(serde_json::json!({"7": {"nickname": "空荧"}}));
        let text = serde_json::to_string(&resp).expect("serialize envelope");
        assert!(
            text.starts_with(
                r#"{"error":false,"errorStatus":200,"errorData":null,"message":"成功","data":{"id":7},"users":{"7":{"nickname":"空荧"}},"time":""#
            ),
            "wire field order follows the Java R declaration: {text}"
        );
        let wire = serde_json::to_value(&resp).expect("serialize envelope");
        let mut keys: Vec<&str> = wire
            .as_object()
            .expect("envelope is a JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "data",
                "error",
                "errorData",
                "errorStatus",
                "message",
                "time",
                "users",
            ]
        );
        assert_eq!(wire["message"], "成功");
        assert_eq!(wire["errorStatus"], 200);
        assert_eq!(wire["errorData"], serde_json::Value::Null);
        assert_eq!(wire["data"], serde_json::json!({"id": 7}));
        assert_eq!(wire["users"]["7"]["nickname"], "空荧");
        let time = wire["time"]
            .as_str()
            .expect("time is an ISO local date-time");
        let frac_len = time
            .split_once('.')
            .map(|(_, frac)| frac.len())
            .unwrap_or(0);
        assert!(
            matches!(frac_len, 0 | 3 | 6),
            "time must use Java microsecond grouping (0/3/6 fractional digits), got {time}"
        );
    }

    /// `time` 精度与分组：默认构造成员本身已截断到微秒（无纳秒残余）；序列化对
    /// 任意纳秒值截断不进位、不补零（整秒 0 位、整毫秒 3 位、其余微秒 6 位）；
    /// 反序列化仍接受客户端可能发来的任意精度。
    #[test]
    fn time_truncates_to_microseconds_and_deserializes_any_precision() {
        use chrono::{NaiveDate, Timelike};

        let fresh: CommonResponse<()> = CommonResponse::default();
        assert_eq!(
            fresh.time.nanosecond() % 1_000,
            0,
            "default time must carry at most microsecond precision: {}",
            fresh.time
        );

        let base_date = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let cases = [
            // 纳秒截断（不进位）-> 6 位小数
            (705_961_468, "2026-12-01T11:07:37.705961"),
            (705_961_999, "2026-12-01T11:07:37.705961"),
            // 整微秒末位为 0（非整毫秒）-> 6 位小数
            (668_490_000, "2026-12-01T11:07:37.668490"),
            // 恰好在毫秒边界 / 截断后落在毫秒边界 -> 3 位小数
            (668_000_000, "2026-12-01T11:07:37.668"),
            (668_000_999, "2026-12-01T11:07:37.668"),
            // 亚秒为 0 / 截断后为 0 -> 无小数位
            (0, "2026-12-01T11:07:37"),
            (999, "2026-12-01T11:07:37"),
        ];
        for (nanos, expected) in cases {
            let resp = CommonResponse::<()> {
                time: base_date.and_hms_nano_opt(11, 7, 37, nanos).unwrap(),
                ..Default::default()
            };
            let wire = serde_json::to_value(&resp).expect("serialize envelope");
            assert_eq!(wire["time"], expected, "nanos = {nanos}");
        }

        // 反序列化兼容 0 / 3 / 6 / 9 位小数输入。
        for raw_time in [
            "2026-12-01T11:07:37",
            "2026-12-01T11:07:37.668",
            "2026-12-01T11:07:37.668499",
            "2026-12-01T11:07:37.705961468",
        ] {
            let payload = format!(
                r#"{{"error":false,"errorStatus":200,"errorData":null,"message":"成功","data":null,"users":{{}},"time":"{raw_time}"}}"#
            );
            let parsed: CommonResponse<()> = serde_json::from_str(&payload)
                .unwrap_or_else(|e| panic!("failed to deserialize time {raw_time}: {e}"));
            assert_eq!(parsed.time.date(), base_date);
        }
    }

    /// 反序列化：请求方不带 `users`（旧客户端/旧缓存）时回落为空对象。
    #[test]
    fn missing_users_deserialize_to_an_empty_object() {
        let resp: CommonResponse<()> = serde_json::from_str(
            r#"{"error":true,"errorStatus":500,"errorData":null,"message":"地区不存在","data":null,"time":"2026-11-13T09:14:37"}"#,
        )
        .expect("deserialize envelope");
        assert!(resp.error);
        assert_eq!(resp.error_status, 500);
        assert_eq!(resp.message, "地区不存在");
        assert_eq!(resp.users, serde_json::json!({}));
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Row {
        creator_id: Option<i64>,
        updater_id: Option<i64>,
    }

    fn row(creator_id: Option<i64>, updater_id: Option<i64>) -> Row {
        Row {
            creator_id,
            updater_id,
        }
    }

    /// `users` 的 id 口径：创建者 ∪ 最后编辑者，null 跳过、重复去重。
    #[test]
    fn audit_user_ids_unions_creators_and_updaters() {
        let rows = [
            row(Some(1), Some(116)),
            row(Some(16), None),
            row(None, Some(201)),
            row(Some(1), Some(16)),
            row(None, None),
        ];
        let ids = audit_user_ids(&rows, |r| r.creator_id, |r| r.updater_id);
        assert_eq!(ids, HashSet::from([1, 16, 116, 201]));
    }

    /// 没有 id 可收集时不发用户查询（返回空集）。
    #[test]
    fn audit_user_ids_of_nothing_is_empty() {
        let rows = [row(None, None)];
        assert!(audit_user_ids(&rows, |r| r.creator_id, |r| r.updater_id).is_empty());
        let none: [Row; 0] = [];
        assert!(audit_user_ids(&none, |r| r.creator_id, |r| r.updater_id).is_empty());
    }

    // ── 分页求解（Java Page + PaginationInnerInterceptor 口径 + 防护上限）──

    fn page(current: Option<i64>, size: Option<i64>) -> Pagination {
        Pagination { current, size }
    }

    /// 缺省 = Java `PageSearchDto`（current=0L、size=10L）→ 第 1 页 10 条。
    #[test]
    fn resolve_defaults_to_java_page_search_dto() {
        let win = page(None, None).resolve();
        assert_eq!(win.limit, 10);
        assert_eq!(win.offset, 0);
        assert_eq!(win.size, 10);
        // current=0（Java DTO 缺省）与显式 null 同第 1 页。
        for cur in [None, Some(0), Some(1)] {
            let win = page(cur, Some(10)).resolve();
            assert_eq!(win.offset, 0, "current = {cur:?} must stay on page 1");
        }
    }

    /// `current <= 1` → offset 0（Java `IPage.offset()`）；否则 `(current-1)*size`。
    #[test]
    fn resolve_offset_follows_java_ipage_offset() {
        assert_eq!(page(Some(2), Some(10)).resolve().offset, 10);
        assert_eq!(page(Some(3), Some(25)).resolve().offset, 50);
        // 负数 current 同第 1 页（Java `Page` 构造把 ≤1 夹回 1）。
        assert_eq!(page(Some(-7), Some(10)).resolve().offset, 0);
    }

    /// `size < 0` = 全量，防护上限封顶（Java 无上限 —— 登记偏离）。
    #[test]
    fn resolve_negative_size_is_a_capped_full_fetch() {
        let win = page(Some(1), Some(-1)).resolve();
        assert_eq!(win.limit, MAX_PAGE_SIZE);
        assert_eq!(win.offset, 0);
        // 回显 = 请求值原样（Java `PageListVo.size = Page.getSize()`）。
        assert_eq!(win.size, -1);
    }

    /// 负数 size 就是「不分页」：`current` 不参与偏移。Java 在
    /// `size < 0` 且无 `maxLimit` 时根本不拼分页 SQL；若这里按
    /// `(current-1)*limit` 计算，`current = 3` 会跳过两万行、返回空页。
    #[test]
    fn resolve_negative_size_ignores_current_for_the_offset() {
        for current in [0, 1, 3, i64::MAX] {
            let win = page(Some(current), Some(-1)).resolve();
            assert_eq!(
                win.offset, 0,
                "current {current} must not offset a full fetch"
            );
            assert_eq!(win.limit, MAX_PAGE_SIZE);
        }
    }

    /// `size == 0` = 空页（MyBatis-Plus `LIMIT 0`）。
    #[test]
    fn resolve_zero_size_is_an_empty_page() {
        let win = page(Some(4), Some(0)).resolve();
        assert_eq!(win.limit, 0);
        // offset 仍按 (current-1)*size 计算（= 0，同 Java `IPage.offset()`）。
        assert_eq!(win.offset, 0);
        assert_eq!(win.size, 0);
    }

    /// 正数超过 [`MAX_PAGE_SIZE`] 夹紧到上限。
    #[test]
    fn resolve_clamps_oversize_to_max_page_size() {
        let win = page(Some(1), Some(250)).resolve();
        assert_eq!(win.limit, 250, "250 is under the cap and must be honoured");
        let win = page(Some(1), Some(MAX_PAGE_SIZE as i64)).resolve();
        assert_eq!(win.limit, MAX_PAGE_SIZE);
        let win = page(Some(2), Some(MAX_PAGE_SIZE as i64 + 1)).resolve();
        assert_eq!(win.limit, MAX_PAGE_SIZE);
        assert_eq!(win.offset, MAX_PAGE_SIZE);
        assert_eq!(win.size, MAX_PAGE_SIZE as i64 + 1, "echo keeps the request");
    }

    /// 极端 current：饱和乘法 + PG bigint 夹紧，不 panic、不出负偏移。
    #[test]
    fn resolve_saturates_absurd_current() {
        let win = page(Some(i64::MAX), Some(10)).resolve();
        assert!(win.offset <= i64::MAX as u64);
        assert_eq!(
            win.offset,
            ((i64::MAX - 1) as u64)
                .saturating_mul(10)
                .min(i64::MAX as u64)
        );
    }

    // ── 分页字段反序列化（Jackson `Long` 语义）──

    #[test]
    fn pagination_accepts_integers_and_numeric_strings() {
        let p: Pagination = serde_json::from_str(r#"{"current":3,"size":50}"#).unwrap();
        assert_eq!(p.current, Some(3));
        assert_eq!(p.size, Some(50));
        let p: Pagination = serde_json::from_str(r#"{"current":"2","size":"50"}"#).unwrap();
        assert_eq!(p.current, Some(2));
        assert_eq!(p.size, Some(50));
        // 负数字符串 / 负数（全量语义）。
        let p: Pagination = serde_json::from_str(r#"{"size":"-1"}"#).unwrap();
        assert_eq!(p.size, Some(-1));
        let p: Pagination = serde_json::from_str(r#"{"size":-5}"#).unwrap();
        assert_eq!(p.size, Some(-5));
        // 缺省 / null / 空串 / 小写 "null" → None。
        for body in [
            "{}",
            r#"{"current":null,"size":null}"#,
            r#"{"size":""}"#,
            r#"{"size":"null"}"#,
        ] {
            let p: Pagination = serde_json::from_str(body)
                .unwrap_or_else(|e| panic!("{body} must deserialize: {e}"));
            assert_eq!(p.current, None);
            assert_eq!(p.size, None);
        }
        // Jackson 的 `_hasTextualNull` 大小写敏感：其它拼写走数字解析 → 400。
        for body in [r#"{"size":"Null"}"#, r#"{"size":"NULL"}"#] {
            assert!(
                serde_json::from_str::<Pagination>(body).is_err(),
                "{body} must be rejected like Jackson"
            );
        }
    }

    /// 浮点按 Jackson `ACCEPT_FLOAT_AS_INT` 截断取整（与其它请求模型的整数字段
    /// 同一个解析器）；带小数的数字字符串、非数字、布尔、数组、对象与越界数值
    /// 反序列化失败（Spring 400）。
    #[test]
    fn pagination_truncates_floats_and_rejects_nonsense() {
        let p: Pagination = serde_json::from_str(r#"{"current":2.9,"size":50.5}"#).unwrap();
        assert_eq!(p.current, Some(2));
        assert_eq!(p.size, Some(50));
        let p: Pagination = serde_json::from_str(r#"{"current":1.0,"size":-1.5}"#).unwrap();
        assert_eq!(p.current, Some(1));
        assert_eq!(p.size, Some(-1));
        for body in [
            r#"{"size":"1.5"}"#,
            r#"{"size":"abc"}"#,
            r#"{"size":true}"#,
            r#"{"size":[1]}"#,
            r#"{"size":{"a":1}}"#,
            r#"{"size":18446744073709551615}"#,
        ] {
            assert!(
                serde_json::from_str::<Pagination>(body).is_err(),
                "{body} must be rejected as a Spring 400"
            );
        }
    }

    /// 排序数组（Java `List<String>`）：数字 / 布尔标量强转为文本，null 元素
    /// 跳过，数组 / 对象元素 400；缺省 / null → None。
    #[test]
    fn optional_string_list_coerces_scalars_and_skips_nulls() {
        #[derive(Deserialize)]
        struct Probe(
            #[serde(default, deserialize_with = "optional_string_list")] Option<Vec<String>>,
        );

        let p: Probe = serde_json::from_str(r#"["id+","nickname-"]"#).unwrap();
        assert_eq!(p.0, Some(vec!["id+".into(), "nickname-".into()]));
        let p: Probe = serde_json::from_str(r#"[123,true,null]"#).unwrap();
        assert_eq!(p.0, Some(vec!["123".into(), "true".into()]));
        let p: Probe = serde_json::from_str("null").unwrap();
        assert_eq!(p.0, None);
        assert!(serde_json::from_str::<Probe>(r#"[["id+"]]"#).is_err());
        assert!(serde_json::from_str::<Probe>(r#"[{"a":1}]"#).is_err());
    }
}
