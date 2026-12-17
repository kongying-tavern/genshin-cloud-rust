use anyhow::{Result, anyhow};

use chrono::Utc;

use sea_orm::{QueryOrder, QuerySelect, prelude::*};

use _database::DatabaseConnectionMap;
use _database::models::common::history as history_model;
use _utils::db_operations::SafeEntityTrait;
use _utils::{
    jwt::AuthInfo,
    models::{
        audit_user_ids, history::HistoryItemVO, history::HistoryListRequest,
        history::HistoryListResponse, wrapper::CommonResponse,
    },
};

/// 写入一条历史记录（Java `MarkerService.saveHistory` /
/// `ItemService.saveHistoryItem` 的等价物）。
///
/// 此前 Rust 侧只读不写：history 表空转导致 `/api/history/get/list` 恒空、
/// score 生成无数据源。content 为实体**变更前**状态的 camelCase DTO JSON
/// （Java 语义：更新/删除记录的是旧值，tweak 记录被批量改写的原值集）。
pub(crate) async fn record<C: sea_orm::ConnectionTrait>(
    db: &C,
    ty: _utils::types::HistoryOperationType,
    edit: _utils::types::HistoryEditType,
    t_id: i64,
    content: String,
    creator_id: Option<i64>,
) -> Result<()> {
    use sea_orm::ActiveValue::{NotSet, Set};

    let now = Utc::now().naive_utc();
    let md5_hex = format!("{:x}", md5::compute(content.as_bytes()));
    history_model::Entity::insert(history_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        // 审计字段：历史行由操作触发，create/update 同刻
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(creator_id),
        updater_id: Set(creator_id),
        del_flag: Set(false),

        content: Set(content),
        md5: Set(Some(md5_hex)),
        t_id: Set(t_id),
        history_type: Set(Some(ty)),
        ipv4: Set(None),
        edit_type: Set(edit),
    })
    .exec(db)
    .await?;
    Ok(())
}

/// 毫秒时间戳 → UTC naive 时间。超出 chrono 可表示范围（约 ±26 万年）的值
/// 报内部错误：Java 同样无法把这种 Timestamp 写进 SQL（Postgres datetime
/// 溢出 → 500「请求失败」），不做成 400。
fn history_timestamp_to_naive(ms: i64) -> Result<chrono::NaiveDateTime> {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.naive_utc())
        .ok_or_else(|| anyhow!("createTime filter timestamp out of range: {ms}"))
}

/// 历史记录内容 JSON 中的隐藏等级是否对当前角色可见。历史行本身不存
/// hidden_flag 列，但 marker/item 的历史内容都带 `hiddenFlag`（marker_history_content /
/// item_history_content）；缺失或非数字（旧数据）按可见处理，避免误伤其他域。
fn history_content_visible(content: &str, allowed: &[i32]) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return true;
    };
    let flag = value.get("hiddenFlag").and_then(|flag| match flag {
        serde_json::Value::Number(n) => n.as_i64(),
        serde_json::Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    });
    match flag {
        Some(flag) => allowed.contains(&(flag as i32)),
        None => true,
    }
}

/// 一条历史行是否对调用者可见：内容里的 hiddenFlag 过滤（原有口径）+ 点位类
/// 历史的生效可见性（round-9 P1-02）。
///
/// 历史表的 `type` 用 `HistoryOperationType`（1=Marker … 4=Item 等，
/// 见 `packages/utils/src/models/history.rs`）。只有点位类历史的 `t_id` 指向
/// marker 表，其余类型（物品/标签/图标/地区）继续沿用内容 flag 判定。
fn history_row_visible(
    it: &history_model::Model,
    allowed: &[i32],
    marker_visible: &std::collections::HashSet<i64>,
) -> bool {
    if !history_content_visible(&it.content, allowed) {
        return false;
    }
    match it.history_type {
        Some(ty) if is_marker_history_type(ty) => marker_visible.contains(&it.t_id),
        // round-12 F12-02：`history.type` 在库里可空（`Option<HistoryOperationType>`）。
        // NULL 行无法判定 `t_id` 指向哪张表，按点到点历史 fail-closed 处理——
        // 否则只凭内容里的 hiddenFlag 就能绕过生效可见性。
        None => marker_visible.contains(&it.t_id),
        _ => true,
    }
}

/// 只取「可能被内容 flag 判为可见」的行做第二道判定：生效可见性要对候选点位
/// 做一次全量计算（覆盖规则不可下推到 SQL），仅当存在这类行时才付出成本。
fn has_potentially_visible_marker_rows(items: &[history_model::Model], allowed: &[i32]) -> bool {
    items.iter().any(|it| {
        (it.history_type.is_none()
            || matches!(it.history_type, Some(ty) if is_marker_history_type(ty)))
            && history_content_visible(&it.content, allowed)
    })
}

/// 只在存在「点位类且内容 flag 可见」的候选行时才计算生效可见集合；否则返回
/// 空集直接跳过整轮候选扫描（多数历史查询是物品/标签/图标类）。
async fn marker_visible_for<C: sea_orm::ConnectionTrait>(
    db: &C,
    rows: &[history_model::Model],
    allowed: &[i32],
) -> Result<std::collections::HashSet<i64>> {
    if !has_potentially_visible_marker_rows(rows, allowed) {
        return Ok(std::collections::HashSet::new());
    }
    super::marker::effectively_visible_marker_ids(db, allowed).await
}

/// 历史行的 `type` 是否为「点位」类：`HistoryOperationType::Position = 4`
/// 的 `t_id` 指向 `marker` 表（1=Area / 2=Icon / 3=Item / 5=IconTag 都不是）。
fn is_marker_history_type(ty: _utils::types::HistoryOperationType) -> bool {
    ty == _utils::types::HistoryOperationType::Position
}

/// 可见性过滤在内存里做时「整集取出再分页」的行数上限（round-8 P3-03）。
/// 结果集不超过它时 `total` 与页内容完全一致；超过则退回按未过滤偏移取页、
/// `total` 保持 Java 口径。500 行 × content 均值 0.4KB（极值 10KB）约 0.2～5MB，
/// 是每次请求可接受的一次性开销。
const HISTORY_SMALL_RESULT_CAP: u64 = 500;

pub async fn do_get_list(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    payload: HistoryListRequest,
) -> Result<CommonResponse<HistoryListResponse>> {
    // Java 网关矩阵把 /api/history/get/** 归 MAP_USER 级：匿名/访客不可读，
    // 真实登录用户可读（并非 Manager 级）——访客门槛由路由层 `ExtractMapUser`
    // 按网关形态拒绝（空体 403），这里保留匿名拦截作纵深防御。
    auth.require_non_anonymous()?;
    // 构建安全查询
    let mut query = history_model::Entity::find_safety();

    // Java `HistorySearchDto.createTimeStart/End` 是 `Timestamp`：数字按毫秒
    //（HistoryService.listPage 的 `.ge` / `.le` 直接用于 SQL 比较）。格式错误
    // 在反序列化期已按 Jackson 口径拒绝；超出 chrono / Postgres 表示范围的值
    // 与 Java 一致走执行期错误（internal_error → 「请求失败」500）。
    if let Some(start) = payload.create_time_start {
        let ndt = history_timestamp_to_naive(start.0)?;
        query = query.filter(history_model::Column::CreateTime.gte(ndt));
    }
    if let Some(end) = payload.create_time_end {
        let ndt = history_timestamp_to_naive(end.0)?;
        query = query.filter(history_model::Column::CreateTime.lte(ndt));
    }

    if let Some(creator_id) = payload.creator_id {
        query = query.filter(history_model::Column::CreatorId.eq(creator_id));
    }

    if let Some(edit_type) = payload.edit_type {
        query = query.filter(history_model::Column::EditType.eq(edit_type));
    }

    // 请求体 `type`（HistoryListRequest.request_type，数字 1..=4）按 history 表的 type 列过滤
    if let Some(ty) = payload.request_type {
        query = query.filter(history_model::Column::HistoryType.eq(ty));
    }

    if let Some(ids) = payload.id
        && !ids.is_empty()
    {
        query = query.filter(history_model::Column::TId.is_in(ids));
    }

    // 排序（Java HistoryService.listPage → PgsqlUtils.sortWrapper，SortConfig
    // 只注册 updateTime；未知键、无 +/- 后缀的串一律忽略，不报错）：只应用
    // 请求给出的排序键；未给出时 Java 没有 ORDER BY，这里同样不加隐式排序
    // —— 否则无参请求取到的行集与 Java 不同，users 的 key 也随之不同。
    if let Some(sorts) = payload.sort {
        for s in sorts {
            match s.as_str() {
                "updateTime+" => query = query.order_by_asc(history_model::Column::UpdateTime),
                "updateTime-" => query = query.order_by_desc(history_model::Column::UpdateTime),
                _ => {},
            }
        }
    }

    // 统计匹配行数（Java 口径：可见性过滤之前）
    let matched = query.clone().count(&db.pg_conn).await?;

    // 可见性：历史快照按内容里的 hiddenFlag 过滤，禁止隐藏/测试服点位/物品的
    // 历史快照通过 history 端点泄漏给低权限角色（Java 无此过滤，Rust 加固）。
    let allowed = _utils::types::allowed_hidden_flags(auth.info.role_id);
    // 点位类历史（type 4 = Position）还要过「生效可见性」：快照里的 hiddenFlag 是
    // 点位**原始** flag，而 JSON 端点与 marker_doc 用的是被 item/area 覆盖
    // 后的生效 flag。只按原始 flag 过滤会让「原始 0、生效 1/2」的点位经
    // history 把标题/坐标/正文泄漏给低权角色（round-9 P1-02）。
    // 具体集合在拿到候选行后再算（见 `marker_visible_for`）：没有点位类历史行
    // 时不必做整轮生效可见性计算。

    // 分页（Java HistorySearchDto 继承 PageSearchDto：current=0、size=10）：
    // 未传分页参数即取第 1 页 10 条 —— 同时避免无参请求把 40 万行以上的
    // history 表整表读出。MyBatis-Plus 对 `size<0` 不拼 LIMIT（全量且跳过
    // count），Rust 用 MAX_PAGE_SIZE 防护上限封顶（登记偏离）。
    //
    // `total` 与页内容的一致性（round-8 P3-03）：过滤只能在内存里做——SQL 侧对
    // content 逐行解析 JSON 再计数的实测代价是普通 count 的 80 倍（46 万行：
    // 18ms → 1.6s），不能进 count。结果集不超过 [`HISTORY_SMALL_RESULT_CAP`] 时
    // 把候选全部取出、过滤后对**可见序列**分页：total 精确、页满、跨页不重不漏；
    // 更大的结果集退回「按未过滤偏移取一页、页内过滤」，total 保持 Java 口径
    //（含被滤除行，页可能短于 size、末页可能为空）——登记偏离。
    let win = payload.page.resolve();
    let (items, total): (Vec<history_model::Model>, u64) = if matched <= HISTORY_SMALL_RESULT_CAP {
        let rows = query.clone().all(&db.pg_conn).await?;
        let marker_visible = marker_visible_for(&db.pg_conn, &rows, &allowed).await?;
        let mut visible: Vec<history_model::Model> = rows
            .into_iter()
            .filter(|it| history_row_visible(it, &allowed, &marker_visible))
            .collect();
        let total = visible.len() as u64;
        let start = usize::try_from(win.offset).unwrap_or(usize::MAX);
        if start < visible.len() {
            visible.drain(..start);
        } else {
            visible.clear();
        }
        visible.truncate(usize::try_from(win.limit).unwrap_or(usize::MAX));
        (visible, total)
    } else {
        let mut items = query
            .limit(win.limit)
            .offset(win.offset)
            .all(&db.pg_conn)
            .await?;
        let marker_visible = marker_visible_for(&db.pg_conn, &items, &allowed).await?;
        items.retain(|it| history_row_visible(it, &allowed, &marker_visible));
        (items, matched)
    };
    // Java HistoryController：对当前页记录各调一次 appendUser（creatorId、
    // updaterId）—— users 同时覆盖创建者与最后编辑者。
    let user_ids = audit_user_ids(&items, |it| it.creator_id, |it| it.updater_id);
    let mut arr = Vec::with_capacity(items.len());
    for it in items {
        arr.push(HistoryItemVO {
            version: it.version,
            id: it.id,
            create_time: it.create_time.and_utc().timestamp_millis() as f64,
            update_time: it
                .update_time
                .map(|dt| dt.and_utc().timestamp_millis() as f64),
            creator_id: it.creator_id,
            updater_id: it.updater_id,
            md5: it.md5,
            ipv4: it.ipv4,
            t_id: it.t_id,
            history_type: it.history_type,
            edit_type: it.edit_type,
            content: it.content,
        });
    }

    let users = super::sys_user_map(&db.pg_conn, &user_ids, auth.info.role_id).await?;
    Ok(CommonResponse::new(Ok(HistoryListResponse {
        total: total as i64,
        size: win.size,
        items: arr,
    }))
    .with_users(users))
}

#[cfg(test)]
mod tests {
    use super::{history_content_visible, history_model, history_row_visible};

    #[test]
    fn hidden_history_content_is_filtered_by_role_visibility() {
        let map_user = [0, 3];
        let manager = [0, 1, 3];
        assert!(history_content_visible(
            r#"{"markerTitle":"ok","hiddenFlag":0}"#,
            &map_user
        ));
        assert!(history_content_visible(
            r#"{"markerTitle":"egg","hiddenFlag":3}"#,
            &map_user
        ));
        assert!(!history_content_visible(
            r#"{"markerTitle":"beta","hiddenFlag":2}"#,
            &map_user
        ));
        assert!(!history_content_visible(
            r#"{"markerTitle":"hidden","hiddenFlag":"1"}"#,
            &map_user
        ));
        assert!(history_content_visible(
            r#"{"markerTitle":"hidden","hiddenFlag":1}"#,
            &manager
        ));
        // Missing / legacy / non-JSON content stays visible (other history domains).
        assert!(history_content_visible("{}", &map_user));
        assert!(history_content_visible("not-json", &map_user));
        assert!(history_content_visible(r#"{"hiddenFlag":99}"#, &manager).eq(&false));
    }

    /// round-12 F12-02：`history.type` 可空（存量旧数据）。NULL 行无法判定
    /// `t_id` 指向哪张表，按点位类 fail-closed 处理：内容 flag 过了也还要
    /// 在生效可见点位集合里，否则会绕过 round-9 P1-02 的生效可见性。
    #[test]
    fn null_history_type_is_fail_closed_like_a_position_history() {
        let row = history_model::Model {
            version: 1,
            id: 1,
            create_time: chrono::NaiveDateTime::parse_from_str(
                "2026-01-01 00:00:00",
                "%Y-%m-%d %H:%M:%S",
            )
            .expect("valid timestamp"),
            update_time: None,
            creator_id: None,
            updater_id: None,
            del_flag: false,
            content: r#"{"markerTitle":"x","hiddenFlag":0}"#.to_string(),
            md5: None,
            t_id: 42,
            history_type: None,
            ipv4: None,
            edit_type: Default::default(),
        };
        let allowed = [0, 3];
        let visible = std::collections::HashSet::from([42i64]);
        assert!(history_row_visible(&row, &allowed, &visible));
        let empty = std::collections::HashSet::new();
        assert!(
            !history_row_visible(&row, &allowed, &empty),
            "NULL history.type must not bypass effective visibility"
        );
    }
}
