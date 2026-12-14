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

    // 统计总数
    let total = query.clone().count(&db.pg_conn).await?;

    // 分页（Java HistorySearchDto 继承 PageSearchDto：current=0、size=10）：
    // 未传分页参数即取第 1 页 10 条 —— 同时避免无参请求把 40 万行以上的
    // history 表整表读出。MyBatis-Plus 对 `size<0` 不拼 LIMIT（全量且跳过
    // count），Rust 用 MAX_PAGE_SIZE 防护上限封顶（登记偏离）。
    let mut select = query;
    let win = payload.page.resolve();
    select = select.limit(win.limit).offset(win.offset);

    let items = select.all(&db.pg_conn).await?;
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

    let users = super::sys_user_map(&db.pg_conn, &user_ids).await?;
    Ok(CommonResponse::new(Ok(HistoryListResponse {
        total: total as i64,
        size: win.size,
        items: arr,
    }))
    .with_users(users))
}
