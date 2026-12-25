use anyhow::Result;
use chrono::{NaiveDateTime, Utc};
use sea_orm::{
    ActiveValue::Set, ColumnTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
    prelude::*,
};

use _database::{
    DatabaseConnectionMap,
    models::common::{history as history_model, score_stat as score_stat_model},
    models::item::item as item_model,
    models::marker::{marker as marker_model, marker_item_link as mil_model},
    models::system::sys_user as sys_user_model,
};
use _utils::{
    db_operations::SafeEntityTrait, errors::DomainError, jwt::AuthInfo,
    models::wrapper::CommonResponse, types::HistoryOperationType,
};

/// Java `ScoreParamsVo.calculateSpan` → `ScoreSpanConfigDto.validateData` +
/// DAY 颗粒度对齐（判定顺序与文案一致）：
/// - 开始 / 结束时间缺省 →「无效的时间范围」；
/// - 时间颗粒度缺省 →「无效的时间颗粒度」；
/// - 查询范围对齐到 +08:00 日历日：起点取当日 00:00:00.000，终点取当日
///   23:59:59.000。Java 的 `toFirstSecondOfDay` / `toLastSecondOfDay` 按 JVM
///   默认时区取日界（部署容器未设 TZ → UTC，有效窗口整体偏 8 小时，见
///   登记 F1）；Rust 有意按 +08:00 对齐——与前端日期选择器语义一致。
///
/// 返回 `(span_start, span_end, scope, span)`，时间为 UTC；scope 缺省按
/// 空串处理——调用方对齐 Java `ScoreGenerateService` / `ScoreDataService`：
/// 仅 `scope == "PUNCTUATE"` 时读写库，其它取值直接返回（generate 不写库、
/// data 返回空列表）。
/// 单次评分生成允许的最大时间窗口（天）。见 `resolve_score_span` 的说明。
const MAX_SCORE_SPAN_DAYS: i64 = 366;

fn resolve_score_span(
    start_time: Option<f64>,
    end_time: Option<f64>,
    scope: Option<String>,
    span: Option<&str>,
) -> Result<(NaiveDateTime, NaiveDateTime, String, String)> {
    let (Some(start_time), Some(end_time)) = (start_time, end_time) else {
        return Err(DomainError::Business("无效的时间范围".into()).into());
    };
    let Some(span) = span else {
        return Err(DomainError::Business("无效的时间颗粒度".into()).into());
    };
    let start = day_bucket_utc(timestamp_to_naive(start_time));
    let end = day_bucket_utc(timestamp_to_naive(end_time)) + chrono::Duration::seconds(86_399);
    // 窗口上限（round-9 P2）：`timestamp_to_naive` 会把越界输入饱和到 0001/9999 年，
    // 于是 `[start=-∞, end=+∞]` 是合法入参——旧实现会一次性把整张 history
    //（几十万行、含 TEXT content）读进内存并逐对跑 Levenshtein。生成接口本就
    // 面向「按日/按周出报表」，把窗口封在 366 天内（含日界余量）既覆盖一切正常
    // 用法，又挡掉全量扫描。
    let span_days = (end - start).num_days();
    if span_days > MAX_SCORE_SPAN_DAYS {
        return Err(DomainError::Business(format!(
            "时间范围过大（最多 {MAX_SCORE_SPAN_DAYS} 天），请缩小范围后再生成"
        ))
        .into());
    }
    Ok((start, end, scope.unwrap_or_default(), span.to_string()))
}

/// 生成评分统计数据（批处理管线，Java `ScoreGenerateService` 语义）。
///
/// 1. 清除 score_stat 中该 scope+span+时间范围的旧数据；
/// 2. 取区间内的点位历史（type=4），点位全集 = 历史涉及 ∪ 区间内新建；
/// 3. 每个点位补齐首尾比对条目（新建点位以首个关联物品合成初始值；
///    区间后首条历史或点位现状合成末值）；
/// 4. 时间线内**相邻对**差分（`diff_pair`）：值先按 Java ActionsPre 语义
///    归一（null / 缺省 → 0 / ""，数字强转字符串），字段差异计
///    `fields[field] += 1`（忽略 version/id/markerCreatorId/pictureCreatorId/
///    itemList/log），`chars.markerTitle/content += Levenshtein(前值, 后值)`
///    （每对无条件落键，距离 0 也写 0，按 UTF-16 code unit 计）；
/// 5. 记账归属「前一条记录的创建者 × 该时刻的 Asia/Shanghai 日桶」；
/// 6. 每个 (贡献者, 日桶) 写一行 score_stat，content = {fields, chars}
///    （Java `ScoreDataPunctuateVo` 形态，读路径直接合并）；`user_id` 是贡献者，
///    `creator_id` / `updater_id` 是触发生成的操作者（Java `getScoreData`）。
///
/// 入参对应 Java `ScoreParamsVo`：时间范围 / 颗粒度缺省按 Java 文案拒绝。
/// 评分生成的并发互斥（round-9 P2）：两次 generate 并发会各自读到同一批
/// `old_ids`、各写一套新行，live 行翻倍、`score/data` 的合并结果随之翻倍。
/// 进程内用一把异步锁串行化同一进程的并发生成；跨进程再加一把事务级
/// advisory lock（事务提交即释放，不依赖任何清理）。
static SCORE_GENERATE_LOCK: once_cell::sync::Lazy<tokio::sync::Mutex<()>> =
    once_cell::sync::Lazy::new(|| tokio::sync::Mutex::new(()));

/// 事务级 advisory lock 的键（任意固定值，只要本仓库内唯一）。
const SCORE_GENERATE_ADVISORY_LOCK: i64 = 0x5343_4f52_4539_0001;

pub async fn do_generate_score(
    db: &DatabaseConnectionMap,
    auth: AuthInfo,
    start_time: Option<f64>,
    end_time: Option<f64>,
    scope: Option<String>,
    span: Option<&str>,
) -> Result<CommonResponse<String>> {
    auth.require_non_anonymous()?;
    let db = &db.pg_conn;

    // 解析时间范围（Java calculateSpan/DAY：对齐到 Asia/Shanghai 日界）。
    let (span_start, span_end, scope, span_name) =
        resolve_score_span(start_time, end_time, scope, span)?;
    // Java `ScoreGenerateService.java:36-37`：仅当 scope == "PUNCTUATE" 时生成，
    // 缺省或其它 scope 直接返回，不清空也不写库。
    if scope != "PUNCTUATE" {
        return Ok(CommonResponse::new(Ok("ok".to_string())));
    }
    let now = Utc::now().naive_utc();

    // 并发生成互斥（round-9 P2）：同一进程用异步锁串行；跨进程靠事务级
    // advisory lock——事务提交/回滚即自动释放，不需要显式解锁。
    let _generate_guard = SCORE_GENERATE_LOCK.lock().await;

    // Java `generateScore` 的 `clearData` + `saveData` 虽然不是同一事务（与 Java
    // 一致），但清空旧数据与重新写入之间不能留下「清了一半」：整个生成过程放在
    // 一个事务里，失败时旧数据原样保留，而不是整段 score 变成空表。
    let txn = db.begin().await?;
    txn.execute_unprepared(&format!(
        "SELECT pg_advisory_xact_lock({SCORE_GENERATE_ADVISORY_LOCK})"
    ))
    .await?;

    // 1. 批量软删除旧数据（该 scope + span + 时间范围内的 score_stat 行）
    let old_ids: Vec<i64> = score_stat_model::Entity::find_safety()
        .filter(score_stat_model::Column::Scope.eq(&scope))
        .filter(score_stat_model::Column::Span.eq(&span_name))
        .filter(score_stat_model::Column::SpanStartTime.gte(span_start))
        .filter(score_stat_model::Column::SpanEndTime.lte(span_end))
        .all(&txn)
        .await?
        .into_iter()
        .map(|m| m.id)
        .collect();

    if !old_ids.is_empty() {
        score_stat_model::Entity::update_many()
            .col_expr(
                score_stat_model::Column::DelFlag,
                sea_orm::sea_query::Expr::value(true),
            )
            .filter(score_stat_model::Column::Id.is_in(old_ids))
            .exec(&txn)
            .await?;
    }

    // 2. 区间内的点位历史（type=4；Java getHistoryList）
    let histories = history_model::Entity::find_safety()
        .filter(history_model::Column::HistoryType.eq(HistoryOperationType::Position))
        .filter(history_model::Column::CreateTime.gte(span_start))
        .filter(history_model::Column::CreateTime.lte(span_end))
        .order_by_asc(history_model::Column::CreateTime)
        .all(&txn)
        .await?;

    // 3. 点位全集 = 历史涉及的点位 ∪ 区间内新建的点位（Java markerFullList）
    let mut marker_ids: Vec<i64> = histories.iter().map(|h| h.t_id).collect();
    let created_markers = marker_model::Entity::find_safety()
        .filter(marker_model::Column::CreateTime.gte(span_start))
        .filter(marker_model::Column::CreateTime.lte(span_end))
        .all(&txn)
        .await?;
    marker_ids.extend(created_markers.iter().map(|m| m.id));
    marker_ids.sort_unstable();
    marker_ids.dedup();
    if marker_ids.is_empty() {
        txn.commit().await?;
        return Ok(CommonResponse::new(Ok("ok".to_string())));
    }
    let mut markers: std::collections::HashMap<i64, marker_model::Model> =
        std::collections::HashMap::new();
    for chunk in marker_ids.chunks(1000) {
        for m in marker_model::Entity::find_safety()
            .filter(marker_model::Column::Id.is_in(chunk.to_vec()))
            .all(&txn)
            .await?
        {
            markers.insert(m.id, m);
        }
    }

    // 4. 初始化比对条目（Java getInitializeHistory）：区间内**新建**的点位，
    //    以其首个关联物品的名称/默认说明合成「变更前」记录。
    // 每个点位的**首个**关联物品（Java：mil 按 create_time、id 升序取第一条）。
    // marker_ids 可能有十万级：`IN` 按 1000 分块（PostgreSQL 单条语句的绑定参数
    // 上限是 65535，整表 IN 会直接报错——Java 用 unnest 数组绕开同一限制）。
    let mut mils: Vec<mil_model::Model> = Vec::new();
    for chunk in marker_ids.chunks(1000) {
        mils.extend(
            mil_model::Entity::find_safety()
                .filter(mil_model::Column::MarkerId.is_in(chunk.to_vec()))
                .order_by_asc(mil_model::Column::CreateTime)
                .order_by_asc(mil_model::Column::Id)
                .all(&txn)
                .await?,
        );
    }
    mils.sort_by_key(|l| (l.create_time, l.id));
    let mut first_item: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    for l in mils {
        first_item.entry(l.marker_id).or_insert(l.item_id);
    }
    let mut items: std::collections::HashMap<i64, item_model::Model> =
        std::collections::HashMap::new();
    {
        let ids: Vec<i64> = first_item.values().copied().collect();
        for chunk in ids.chunks(1000) {
            for it in item_model::Entity::find_safety()
                .filter(item_model::Column::Id.is_in(chunk.to_vec()))
                .all(&txn)
                .await?
            {
                items.insert(it.id, it);
            }
        }
    }

    // 5. 末次比对条目（Java getFinalizeHistory）：区间后首条历史优先；
    //    无则由点位现状合成（creator=updater，time=update+100s）。同样按 1000
    //    分块避免超出 PostgreSQL 的绑定参数上限。
    let mut post_histories: Vec<history_model::Model> = Vec::new();
    for chunk in marker_ids.chunks(1000) {
        post_histories.extend(
            history_model::Entity::find_safety()
                .filter(history_model::Column::HistoryType.eq(HistoryOperationType::Position))
                .filter(history_model::Column::CreateTime.gt(span_end))
                .filter(history_model::Column::TId.is_in(chunk.to_vec()))
                .all(&txn)
                .await?,
        );
    }
    post_histories.sort_by_key(|h| (h.create_time, h.id));
    let mut post_first: std::collections::HashMap<i64, &history_model::Model> =
        std::collections::HashMap::new();
    for h in &post_histories {
        post_first.entry(h.t_id).or_insert(h);
    }

    // ── 组装每个点位的时间线并做相邻对差分（Java getHistoryFieldDiff）──
    struct Rec {
        creator_id: Option<i64>,
        create_time: chrono::NaiveDateTime,
        content: serde_json::Value,
    }
    let parse = |raw: &str| {
        serde_json::from_str::<serde_json::Value>(raw)
            .ok()
            .unwrap_or(serde_json::Value::Null)
    };
    let mut timelines: std::collections::HashMap<i64, Vec<Rec>> = std::collections::HashMap::new();
    for h in &histories {
        timelines.entry(h.t_id).or_default().push(Rec {
            creator_id: h.creator_id,
            create_time: h.create_time,
            content: parse(&h.content),
        });
    }
    for m in created_markers.iter() {
        let item = first_item.get(&m.id).and_then(|iid| items.get(iid));
        timelines.entry(m.id).or_default().push(Rec {
            creator_id: m.creator_id,
            create_time: m.create_time,
            content: serde_json::json!({
                "id": m.id,
                "markerTitle": item.map(|it| it.name.clone()).unwrap_or_default(),
                "content": item
                    .and_then(|it| it.default_content.clone())
                    .unwrap_or_default(),
            }),
        });
    }
    for (mid, marker) in &markers {
        let finalize_rec = match post_first.get(mid) {
            Some(h) => Rec {
                creator_id: h.creator_id,
                create_time: h.create_time,
                content: parse(&h.content),
            },
            None => Rec {
                creator_id: marker.updater_id,
                create_time: (marker.update_time.unwrap_or(marker.create_time).and_utc()
                    + chrono::Duration::seconds(100))
                .naive_utc(),
                content: serde_json::json!({
                    "version": marker.version,
                    "id": marker.id,
                    // 审计四键：Java 的 finalize 合成记录用整个 MarkerDto
                    // （`BeanUtils.copy(marker, MarkerDto)` + fastjson2 序列化
                    // 非 null 字段），creatorId / createTime / updaterId /
                    // updateTime 都在比对字段集内且不在 ignore 清单——缺键会让
                    // 最后一对差分恒 +4 个幻影计数。形态与 marker_history_content
                    // 一致（毫秒数字）。
                    "creatorId": marker.creator_id,
                    "createTime": marker.create_time.and_utc().timestamp_millis(),
                    "updaterId": marker.updater_id,
                    "updateTime": marker.update_time.map(|dt| dt.and_utc().timestamp_millis()),
                    "markerStamp": marker.marker_stamp,
                    "markerTitle": marker.marker_title,
                    "position": marker.position,
                    "content": marker.content,
                    "picture": marker.picture,
                    "videoPath": marker.video_path,
                    "refreshTime": marker.refresh_time,
                    "hiddenFlag": marker.hidden_flag as i32,
                    "extra": marker.extra,
                }),
            },
        };
        timelines.entry(*mid).or_default().push(finalize_rec);
    }

    // 差分记账：(creator, 日桶) → {fields: {字段: 次数}, chars: {字段: 字数}}
    type Bucket = (
        serde_json::Map<String, serde_json::Value>,
        serde_json::Map<String, serde_json::Value>,
    );
    let mut score: std::collections::BTreeMap<(i64, chrono::NaiveDateTime), Bucket> =
        std::collections::BTreeMap::new();
    for recs in timelines.values_mut() {
        recs.sort_by_key(|r| r.create_time);
        for pair in recs.windows(2) {
            let (before, after) = (&pair[0], &pair[1]);
            let before_obj = before.content.as_object().cloned().unwrap_or_default();
            let after_obj = after.content.as_object().cloned().unwrap_or_default();
            let key = (
                before.creator_id.unwrap_or(0),
                day_bucket_utc(before.create_time),
            );
            let (fields, chars) = score
                .entry(key)
                .or_insert_with(|| (serde_json::Map::new(), serde_json::Map::new()));
            diff_pair(&before_obj, &after_obj, fields, chars);
        }
    }

    // 6. 写入 score_stat（每个 (贡献者, 日桶) 一行，content = {fields, chars}）。
    //    审计字段记**生成者**（Java `getScoreData` 的 operatorId + 自动填充），
    //    `user_id` 才是贡献者：贡献者的 creator 为空时归到 0，不能把 0 写进带
    //    外键的 creator_id（`fk-score_stat-creator_id`），否则整次生成失败。
    for ((user_id, bucket_start), (fields, chars)) in score {
        let bucket_end = bucket_start + chrono::Duration::seconds(86_399);
        let am = score_stat_model::ActiveModel {
            version: Set(1),
            id: sea_orm::ActiveValue::NotSet,
            create_time: Set(now),
            update_time: Set(Some(now)),
            creator_id: Set(Some(auth.info.id)),
            updater_id: Set(Some(auth.info.id)),
            del_flag: Set(false),
            scope: Set(scope.clone()),
            span: Set(span_name.clone()),
            span_start_time: Set(bucket_start),
            span_end_time: Set(bucket_end),
            user_id: Set(Some(user_id)),
            content: Set(Some(serde_json::json!({
                "fields": fields,
                "chars": chars,
            }))),
        };
        score_stat_model::Entity::insert(am).exec(&txn).await?;
    }

    txn.commit().await?;
    Ok(CommonResponse::new(Ok("ok".to_string())))
}

/// 字段差分的忽略清单（Java `getDiffConfig().setIgnore`）。
const SCORE_IGNORED_FIELDS: &[&str] = &[
    "log",
    "version",
    "id",
    "markerCreatorId",
    "pictureCreatorId",
    "itemList",
];

/// 单对相邻记录的差分记账（Java `getHistoryFieldDiff` 的内层循环）：
/// 1. 字段差异计入 `fields[field] += 1`（键取双方 content 的并集，忽略
///    `SCORE_IGNORED_FIELDS`；值经 `normalized_field` 归一后比较）；
/// 2. `chars.markerTitle / chars.content += Levenshtein(前值, 后值)`。
fn diff_pair(
    before_obj: &serde_json::Map<String, serde_json::Value>,
    after_obj: &serde_json::Map<String, serde_json::Value>,
    fields: &mut serde_json::Map<String, serde_json::Value>,
    chars: &mut serde_json::Map<String, serde_json::Value>,
) {
    // 1) 字段差异（Java DiffUtils.getFieldsDiff + getDiffConfig）
    let mut keys: Vec<&String> = before_obj.keys().collect();
    for k in after_obj.keys() {
        if !before_obj.contains_key(k) {
            keys.push(k);
        }
    }
    for k in keys {
        if SCORE_IGNORED_FIELDS.contains(&k.as_str()) {
            continue;
        }
        let b = normalized_field(k, before_obj.get(k).unwrap_or(&serde_json::Value::Null));
        let a = normalized_field(k, after_obj.get(k).unwrap_or(&serde_json::Value::Null));
        if b != a {
            let e = fields.entry(k.clone()).or_insert(0.into());
            *e = serde_json::Value::from(e.as_i64().unwrap_or(0) + 1);
        }
    }
    // 2) 文本差异（Java DiffUtils.Levenshtein 距离，作用于 DTO 强转后的
    //    字符串值——与 fields 共用同一份归一结果）。Java 对每对相邻记录
    //    无条件 `compute`（距离 0 也落键写 0），逐字对齐。
    for field in ["markerTitle", "content"] {
        let b = normalized_field(
            field,
            before_obj.get(field).unwrap_or(&serde_json::Value::Null),
        );
        let a = normalized_field(
            field,
            after_obj.get(field).unwrap_or(&serde_json::Value::Null),
        );
        let d = levenshtein(b.as_str().unwrap_or(""), a.as_str().unwrap_or(""));
        let e = chars.entry(field.to_string()).or_insert(0.into());
        *e = serde_json::Value::from(e.as_i64().unwrap_or(0) + d as i64);
    }
}

/// 字段值归一（Java `getDiffConfig` 的 ActionsPre，作用于 fastjson2 反序列化
/// 成 `MarkerDto` 之后的字段值；键缺省与显式 null 同义）：
/// - `hiddenFlag` / `refreshTime`：DTO 字段 Integer / Long，null / 缺省经
///   intHandler / longHandler 归一为 0，数字字符串 / 浮点按 fastjson2 的
///   数值强转语义收窄（`"5"` → 5、`1.5` → 1）；
/// - `position` / `markerTitle` / `content` / `picture` / `videoPath`：DTO
///   字段 String，null / 缺省经 strHandler（`StrUtil.emptyToDefault`）归一为
///   空串，数字 / 布尔按 fastjson2 强转成字符串形态（`123` → `"123"`）；
/// - 其余字段（creatorId / createTime / updaterId / updateTime / markerStamp /
///   extra / linkageId）无 ActionsPre，且 `ignoreBeforeNull=false`——null 与
///   值的比较就是要计差异，原样保留。
fn normalized_field(key: &str, v: &serde_json::Value) -> serde_json::Value {
    match key {
        "hiddenFlag" | "refreshTime" => {
            // 数字字符串按 fastjson2 的 BigDecimal 截断收窄：`"1.5"` → 1。
            let parsed_string = |s: &str| {
                s.parse::<i64>()
                    .ok()
                    .or_else(|| s.parse::<f64>().ok().map(|f| f as i64))
            };
            let n = if let Some(n) = v.as_i64() {
                Some(n)
            } else if let Some(s) = v.as_str() {
                parsed_string(s)
            } else if let Some(f) = v.as_f64() {
                Some(f as i64)
            } else {
                // 布尔按 fastjson2 语义计 1 / 0；对象 / 数组在 Java 侧无法
                // 强转成数值（DTO 反序列化失败，生成整体失败，见登记 F6），
                // 这里按「解析不出数值」回落 0，不复制崩溃。
                v.as_bool().map(i64::from)
            };
            serde_json::Value::from(n.unwrap_or(0))
        },
        "position" | "markerTitle" | "content" | "picture" | "videoPath" => {
            let s = match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => String::new(),
                // fastjson2：数字 / 布尔 / 容器值都强转成其 JSON 字面字符串
                // 形态（`{"a":1}` → `"{\"a\":1}"`、`[1,2]` → `"[1,2]"`），
                // 与 serde_json 的紧凑输出一致（多键对象的键序除外）。
                other => other.to_string(),
            };
            serde_json::Value::String(s)
        },
        _ => v.clone(),
    }
}

/// Levenshtein 编辑距离（Java `DiffUtils.Levenshtein` 语义，两行 DP）。
/// Java 按 UTF-16 code unit 计（`s.substring(i-1, i)` 逐 code unit 比较）：
/// 增删一个 emoji / 增补平面字符计 2——Rust 侧同样对 `encode_utf16()` 序列
/// 计算，不按 Unicode 标量计 1。
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<u16> = a.encode_utf16().collect();
    let b: Vec<u16> = b.encode_utf16().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut cur = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        cur[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[b.len()]
}

/// 时间戳所属的 Asia/Shanghai 日桶（起点，UTC 表示）。
/// Java `calibrateSpan(DAY, ts)`：按 +08:00 日历日对齐，桶 = 该日
/// 00:00:00..23:59:59，存储为 UTC。
fn day_bucket_utc(t: chrono::NaiveDateTime) -> chrono::NaiveDateTime {
    use chrono::TimeZone;
    let local = chrono::FixedOffset::east_opt(8 * 3600)
        .unwrap()
        .from_utc_datetime(&t);
    let day = local.date_naive();
    day.and_hms_opt(0, 0, 0)
        .unwrap()
        .and_local_timezone(chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .single()
        .map(|dt| dt.naive_utc())
        .unwrap_or(t)
}

/// 读取评分统计数据——从 score_stat 表查询真实聚合记录，并按用户聚合为
/// 前端 `ScoreVo[]`（`{userId, user, data{chars,fields}, scope, span}`）结构。
///
/// content JSON 兼容两种来源：
/// - Java 形态：`{fields: {字段: 次数}, chars: {字段: 字数}}`，直接合并；
/// - 本服务 `do_generate_score` 写入的简化形态 `{type, count, fieldWeight}`：
///   编辑次数归入 `fields.content`，加权得分（取整）归入 `chars.content`。
///
/// 入参对应 Java `ScoreParamsVo`：时间范围 / 颗粒度缺省按 Java 文案拒绝；
/// 查询范围与 Java `calculateSpan` 一致，按 +08:00 日历日对齐（score_stat
/// 的日桶以日界存储，不按日界对齐会漏掉首尾两个不完整日的数据）。
pub async fn do_get_score_data(
    db: &DatabaseConnectionMap,
    _auth: AuthInfo,
    start_time: Option<f64>,
    end_time: Option<f64>,
    scope: Option<String>,
    span: Option<&str>,
) -> Result<CommonResponse<serde_json::Value>> {
    let db = &db.pg_conn;

    let (start, end, scope, span_name) = resolve_score_span(start_time, end_time, scope, span)?;
    // Java `ScoreDataService.java:34-35`：仅 scope == "PUNCTUATE" 时查库，其它直接返回空列表。
    if scope != "PUNCTUATE" {
        return Ok(CommonResponse::new(Ok(
            serde_json::Value::Array(Vec::new()),
        )));
    }

    let stats = score_stat_model::Entity::find_safety()
        .filter(score_stat_model::Column::Scope.eq(&scope))
        .filter(score_stat_model::Column::Span.eq(&span_name))
        .filter(score_stat_model::Column::SpanStartTime.gte(start))
        .filter(score_stat_model::Column::SpanEndTime.lte(end))
        // 上限 10 万：原 10_000 会静默截断——单 span 贡献者 >1 万时排行缺人
        // （round3 L13）。保留上限仅为兜底异常超大响应，正常数据量远达不到。
        .limit(100_000)
        .all(db)
        .await?;

    // 按用户聚合（同一用户跨多个时间桶的行合并，对齐 Java `scoreDataMap.merge`）
    type ScoreAgg = (
        serde_json::Map<String, serde_json::Value>,
        serde_json::Map<String, serde_json::Value>,
    );
    let mut groups: std::collections::BTreeMap<i64, ScoreAgg> = std::collections::BTreeMap::new();
    for s in &stats {
        let uid = s.user_id.unwrap_or(0);
        let (fields, chars) = groups
            .entry(uid)
            .or_insert_with(|| (serde_json::Map::new(), serde_json::Map::new()));
        match s.content.as_ref().and_then(|c| c.get("fields")) {
            Some(serde_json::Value::Object(m)) => merge_int_map(fields, m),
            _ => {
                if let Some(v) = s
                    .content
                    .as_ref()
                    .and_then(|c| c.get("count"))
                    .and_then(|v| v.as_i64())
                {
                    let e = fields.entry("content".to_string()).or_insert(0.into());
                    *e = serde_json::Value::from(e.as_i64().unwrap_or(0) + v);
                }
            },
        }
        match s.content.as_ref().and_then(|c| c.get("chars")) {
            Some(serde_json::Value::Object(m)) => merge_int_map(chars, m),
            _ => {
                if let Some(v) = s
                    .content
                    .as_ref()
                    .and_then(|c| c.get("fieldWeight"))
                    .and_then(|v| v.as_f64())
                {
                    let e = chars.entry("content".to_string()).or_insert(0.into());
                    *e = serde_json::Value::from(e.as_i64().unwrap_or(0) + v as i64);
                }
            },
        }
    }

    // 批量查询用户基础信息（Java `UserAppenderService` / `selectUserWithDelete`：
    // 含已软删用户，输出 6 字段 `SysUserSmallVo`，未命中时 6 字段全 null）
    let user_ids: Vec<i64> = groups.keys().copied().collect();
    let mut user_infos: std::collections::HashMap<i64, _utils::models::SysUserSmallVo> =
        std::collections::HashMap::new();
    if !user_ids.is_empty() {
        use sea_orm::{ColumnTrait, QueryFilter};
        // 按 1000 分块（round-9 P2）：贡献者可达 limit(100_000) 量级，一次性
        // `IN (...)` 会超出 PG 的绑定参数上限（65535）直接 500。分块后与
        // `sys_user_map` 的做法一致。
        let mut users = Vec::with_capacity(user_ids.len());
        for chunk in user_ids.chunks(1000) {
            users.extend(
                sys_user_model::Entity::find()
                    .filter(sys_user_model::Column::Id.is_in(chunk.to_vec()))
                    .all(db)
                    .await?,
            );
        }
        // 与 `sys_user_map` 同一口径：低权角色拿不到联系方式（round-9 P2）。
        let contact_visible = super::user_contacts_visible(_auth.info.role_id);
        for u in users {
            let (qq, phone, remark) = if contact_visible {
                (u.qq, u.phone, u.remark)
            } else {
                (None, None, None)
            };
            user_infos.insert(
                u.id,
                _utils::models::SysUserSmallVo {
                    username: Some(u.username),
                    nickname: u.nickname,
                    qq,
                    phone,
                    logo: u.logo,
                    remark,
                },
            );
        }
    }

    let list: Vec<serde_json::Value> = groups
        .into_iter()
        .map(|(uid, (fields, chars))| {
            let user_vo = user_infos.get(&uid).cloned().unwrap_or_default();
            serde_json::json!({
                "userId": uid,
                "user": user_vo,
                "scope": scope,
                "span": span_name,
                "data": { "chars": chars, "fields": fields },
            })
        })
        .collect();

    Ok(CommonResponse::new(Ok(serde_json::Value::Array(list))))
}

/// 将 src 中的整数条目累加合并进 target（跨时间桶同一用户的字段计数相加）。
fn merge_int_map(
    target: &mut serde_json::Map<String, serde_json::Value>,
    src: &serde_json::Map<String, serde_json::Value>,
) {
    for (k, v) in src {
        if let Some(n) = v.as_i64() {
            let e = target.entry(k.clone()).or_insert(0.into());
            *e = serde_json::Value::from(e.as_i64().unwrap_or(0) + n);
        }
    }
}

/// 离谱入参饱和到的远端时刻。PostgreSQL 的 timestamp 下限是公元前 4713 年，
/// 远晚于 chrono 能表示的最早日期，而日界对齐还会把起点按 +08:00 再前移
/// 8 小时——所以过去一侧不能取 chrono 的最老日期（绑定为查询参数时会报
/// `timestamp out of range`），而是落到公元 1 年 1 月 2 日。
fn pg_floor() -> NaiveDateTime {
    chrono::NaiveDate::from_ymd_opt(1, 1, 2)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
}

/// 离谱的未来入参饱和到的远端时刻（公元 9999-01-01，仍在 PostgreSQL 范围内）。
fn distant_future() -> NaiveDateTime {
    chrono::NaiveDate::from_ymd_opt(9999, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
}

/// 将毫秒时间戳转换为 NaiveDateTime。
///
/// 超出 PostgreSQL 可接受范围的时间戳按符号饱和到 [`pg_floor`] /
/// [`distant_future`]：Java 对同样入参（Long / Calendar 可表示）会正常处理
/// 并查不到任何数据（generate 返回 ok、不写任何行），饱和复现这一结果。
/// 绝不能静默回落「现在」——那会让一次离谱的 generate 去清写「今天」的统计。
fn timestamp_to_naive(ms: f64) -> NaiveDateTime {
    let millis = ms as i64; // f64 → i64 饱和转换（NaN → 0）
    match chrono::DateTime::from_timestamp_millis(millis).map(|dt| dt.naive_utc()) {
        Some(dt) if dt < pg_floor() => pg_floor(),
        Some(dt) if dt > distant_future() => distant_future(),
        Some(dt) => dt,
        None if millis < 0 => pg_floor(),
        None => distant_future(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levenshtein_matches_reference_distances() {
        assert_eq!(levenshtein("", ""), 0);
        assert_eq!(levenshtein("abc", "abc"), 0);
        assert_eq!(levenshtein("abc", "abd"), 1);
        assert_eq!(levenshtein("xyz", "xy"), 1);
        assert_eq!(levenshtein("kitten", "sitting"), 3);
        assert_eq!(levenshtein("日本語", "日本"), 1);
    }

    /// Java `DiffUtils.Levenshtein` 按 UTF-16 code unit 计数
    /// （`s.substring(i-1, i)` / `s.length()`）：增删一个增补平面字符
    /// （emoji、扩展 B 区汉字）计 2，而不是按 Unicode 标量计 1。
    #[test]
    fn levenshtein_counts_utf16_code_units() {
        assert_eq!(levenshtein("😀", ""), 2);
        assert_eq!(levenshtein("", "😀"), 2);
        // 😀 (D83D DE00) 与 😂 (D83D DE02) 共享高位代理：按 code unit 计
        // 只差低位代理的替换，距离是 1（按 Unicode 标量计会是 1，但语义
        // 不同——增删整个 emoji 恒计 2，见下）。
        assert_eq!(levenshtein("😀", "😂"), 1);
        assert_eq!(levenshtein("😀a", "a"), 2);
        assert_eq!(levenshtein("a😀b", "ab"), 2);
        // BMP 内与「字符」计数一致（既有语义回归）。
        assert_eq!(levenshtein("日本語", "日本"), 1);
        // 混排：增删一个 emoji（2）。
        assert_eq!(levenshtein("a😀", "a"), 2);
    }

    #[test]
    fn normalized_field_coerces_numeric_strings_and_ints() {
        // Java ActionsPre：hiddenFlag/refreshTime 按整数、文本按字符串比较。
        assert_eq!(
            normalized_field("hiddenFlag", &serde_json::json!(1)),
            normalized_field("hiddenFlag", &serde_json::json!("1"))
        );
        assert_eq!(
            normalized_field("refreshTime", &serde_json::json!(100.0)),
            normalized_field("refreshTime", &serde_json::json!(100))
        );
        assert_ne!(
            normalized_field("hiddenFlag", &serde_json::json!(0)),
            normalized_field("hiddenFlag", &serde_json::json!(1))
        );
        assert_eq!(
            normalized_field("markerTitle", &serde_json::json!("a")),
            serde_json::json!("a")
        );
    }

    /// fastjson2 把 Integer / Long 字段里的数字字符串按 BigDecimal 截断
    /// （JVM 实测：`"1.5"` → 1、`"5"` → 5）；容器值在 String 字段里则强转成
    /// JSON 字面字符串（`{"a":1}` → `"{\"a\":1}"`），不是反序列化失败。
    #[test]
    fn normalized_field_follows_fastjson2_string_and_container_coercion() {
        for (input, expected) in [
            (serde_json::json!("1.5"), serde_json::json!(1)),
            (serde_json::json!("5"), serde_json::json!(5)),
            (serde_json::json!("1e3"), serde_json::json!(1000)),
            (serde_json::json!(1.5), serde_json::json!(1)),
            (serde_json::json!(""), serde_json::json!(0)),
            (serde_json::json!("abc"), serde_json::json!(0)),
        ] {
            assert_eq!(
                normalized_field("hiddenFlag", &input),
                expected,
                "hiddenFlag from {input}"
            );
        }
        assert_eq!(
            normalized_field("content", &serde_json::json!({"a": 1})),
            serde_json::json!("{\"a\":1}")
        );
        assert_eq!(
            normalized_field("content", &serde_json::json!([1, 2])),
            serde_json::json!("[1,2]")
        );
        assert_eq!(
            normalized_field("content", &serde_json::json!(true)),
            serde_json::json!("true")
        );
        assert_eq!(
            normalized_field("content", &serde_json::json!(100.0)),
            serde_json::json!("100.0")
        );
    }

    /// Java 差分前的空值归一（`getDiffConfig` 的 ActionsPre + fastjson2 DTO
    /// 反序列化强转）：handler 字段的 null / 键缺省归一为 0 / ""（与零值 /
    /// 空串不计差异），数字 / 布尔强转成字符串形态；handler 之外的审计字段
    /// （`ignoreBeforeNull=false`）null vs 值就是要计差异，原样保留。
    #[test]
    fn normalized_field_normalizes_java_diff_handler_nulls() {
        // N1: hiddenFlag / refreshTime 的 null（及键缺省形态）↔ 0 不计差异。
        assert_eq!(
            normalized_field("hiddenFlag", &serde_json::Value::Null),
            normalized_field("hiddenFlag", &serde_json::json!(0))
        );
        assert_eq!(
            normalized_field("refreshTime", &serde_json::Value::Null),
            normalized_field("refreshTime", &serde_json::json!(0))
        );
        // N2: 5 个文本字段 null ↔ "" 不计差异。
        for key in ["position", "markerTitle", "content", "picture", "videoPath"] {
            assert_eq!(
                normalized_field(key, &serde_json::Value::Null),
                normalized_field(key, &serde_json::json!("")),
                "null must normalise to an empty string for {key}"
            );
        }
        // N3: 数字 / 布尔 ↔ 字符串形态（fastjson2 强转）不计差异。
        assert_eq!(
            normalized_field("markerTitle", &serde_json::json!(123)),
            normalized_field("markerTitle", &serde_json::json!("123"))
        );
        assert_eq!(
            normalized_field("position", &serde_json::json!(1.5)),
            normalized_field("position", &serde_json::json!("1.5"))
        );
        assert_eq!(
            normalized_field("videoPath", &serde_json::json!(true)),
            normalized_field("videoPath", &serde_json::json!("true"))
        );
        // N4: null vs 非零 / 非空值仍计差异。
        assert_ne!(
            normalized_field("hiddenFlag", &serde_json::Value::Null),
            normalized_field("hiddenFlag", &serde_json::json!(2))
        );
        assert_ne!(
            normalized_field("content", &serde_json::Value::Null),
            normalized_field("content", &serde_json::json!("abc"))
        );
        // N5: 双方 null 相等。
        assert_eq!(
            normalized_field("markerStamp", &serde_json::Value::Null),
            normalized_field("markerStamp", &serde_json::Value::Null)
        );
        // handler 之外的审计字段不做归一：null 保持 null、值保持原样
        // （creatorId null vs 100 由 diff_pair 计差异）。
        assert_eq!(
            normalized_field("creatorId", &serde_json::Value::Null),
            serde_json::Value::Null
        );
        assert_eq!(
            normalized_field("extra", &serde_json::json!({"a": 1})),
            serde_json::json!({"a": 1})
        );
    }

    /// 差分对里的空值归一（报告 §1-N1）：「Java 形态缺键 / 显式 null」与
    /// 「Rust 形态显式 0」的历史行互比不得产生 refreshTime / hiddenFlag
    /// 幻影计数；数字 ↔ 字符串形态的文本值也不得计数。
    #[test]
    fn diff_pair_skips_null_normalised_handler_fields() {
        // Java 时代 fastjson2 缺省不序列化 null → 缺键；Rust 写入显式 null。
        let before: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
            r#"{"id":1,"markerTitle":"a","content":"","hiddenFlag":null,"refreshTime":null}"#,
        )
        .unwrap();
        let after: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
            r#"{"id":1,"markerTitle":"a","content":"","hiddenFlag":0,"refreshTime":0}"#,
        )
        .unwrap();
        let (fields, _) = run_diff_pair(&before, &after);
        assert!(
            fields.is_empty(),
            "null vs 0 must not be counted after normalisation, got {fields:?}"
        );

        // 数字 ↔ 字符串形态（fastjson2 把 123 强转成 "123"）不计差异，
        // Levenshtein 也作用于强转后的字符串（"123" vs "123" 距离 0；同值
        // 的数字与字符串在 fields 里同样不得出现）。
        let before: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"markerTitle":123,"content":45.5}"#).unwrap();
        let after: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"markerTitle":"123","content":"45.5"}"#).unwrap();
        let (fields, _) = run_diff_pair(&before, &after);
        assert!(fields.is_empty(), "numeric-string coercion, got {fields:?}");

        // handler 之外的审计字段 null vs 值仍计差异（ignoreBeforeNull=false）。
        let before: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"markerTitle":"a","creatorId":null}"#).unwrap();
        let after: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"markerTitle":"a","creatorId":100}"#).unwrap();
        let (fields, _) = run_diff_pair(&before, &after);
        assert_eq!(fields.get("creatorId").map(|v| v.as_i64()), Some(Some(1)));
    }

    fn run_diff_pair(
        before: &serde_json::Map<String, serde_json::Value>,
        after: &serde_json::Map<String, serde_json::Value>,
    ) -> (
        serde_json::Map<String, serde_json::Value>,
        serde_json::Map<String, serde_json::Value>,
    ) {
        let (mut fields, mut chars) = (serde_json::Map::new(), serde_json::Map::new());
        diff_pair(before, after, &mut fields, &mut chars);
        (fields, chars)
    }

    /// Java 每对相邻记录无条件累加 chars（`compute`，距离 0 也落键写 0）：
    /// 生成的每行 content 必含 chars.markerTitle / chars.content。
    #[test]
    fn diff_pair_writes_zero_distance_chars_keys() {
        // 文本完全不变：距离 0 也要落键（修复前 chars 为空对象）。
        let before: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"markerTitle":"a","content":"b"}"#).unwrap();
        let after: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"markerTitle":"a","content":"b"}"#).unwrap();
        let (fields, chars) = run_diff_pair(&before, &after);
        assert!(fields.is_empty());
        assert_eq!(
            chars,
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                r#"{"markerTitle":0,"content":0}"#
            )
            .unwrap(),
            "zero distance must still land both chars keys"
        );

        // 非零距离正常累加，且零距离键与非零距离键并存。
        let after: serde_json::Map<String, serde_json::Value> =
            serde_json::from_str(r#"{"markerTitle":"ab","content":"b"}"#).unwrap();
        let (_, chars) = run_diff_pair(&before, &after);
        assert_eq!(
            chars,
            serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                r#"{"markerTitle":1,"content":0}"#
            )
            .unwrap()
        );
    }

    #[test]
    fn day_bucket_aligns_to_shanghai_calendar_day() {
        // 2026-10-22 01:00 UTC = 09:00 (+08) 当日；桶起点应为
        // 2026-10-21 16:00 UTC（= 当地 00:00）。
        let t = chrono::NaiveDate::from_ymd_opt(2026, 10, 22)
            .unwrap()
            .and_hms_opt(1, 0, 0)
            .unwrap();
        let bucket = day_bucket_utc(t);
        assert_eq!(
            bucket,
            chrono::NaiveDate::from_ymd_opt(2026, 10, 21)
                .unwrap()
                .and_hms_opt(16, 0, 0)
                .unwrap()
        );
        // 当地 23:59（UTC 15:59）与次日凌晨（UTC 16:01）分属两个桶。
        let late = chrono::NaiveDate::from_ymd_opt(2026, 10, 22)
            .unwrap()
            .and_hms_opt(15, 59, 0)
            .unwrap();
        let next = chrono::NaiveDate::from_ymd_opt(2026, 10, 22)
            .unwrap()
            .and_hms_opt(16, 1, 0)
            .unwrap();
        assert_eq!(day_bucket_utc(late), bucket);
        assert_ne!(day_bucket_utc(next), bucket);
    }

    fn business_message(err: anyhow::Error) -> String {
        match err.downcast_ref::<DomainError>() {
            Some(DomainError::Business(message)) => message.clone(),
            _ => panic!("expected a business error, got {err:?}"),
        }
    }

    /// +08:00 本地时间 → 毫秒时间戳（前端以毫秒数字提交时间范围）。
    fn local_ms(y: i32, m: u32, d: u32, h: u32, min: u32) -> f64 {
        use chrono::TimeZone;
        let naive = chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, 0)
            .unwrap();
        chrono::FixedOffset::east_opt(8 * 3600)
            .unwrap()
            .from_local_datetime(&naive)
            .single()
            .unwrap()
            .timestamp_millis() as f64
    }

    fn naive(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(y, m, d)
            .unwrap()
            .and_hms_opt(h, min, s)
            .unwrap()
    }

    /// Java validateData：时间范围先于颗粒度校验，文案逐字一致。
    #[test]
    fn resolve_score_span_rejects_missing_range_before_missing_span() {
        let t = local_ms(2026, 11, 13, 10, 30);
        assert_eq!(
            business_message(resolve_score_span(None, None, None, None).unwrap_err()),
            "无效的时间范围"
        );
        assert_eq!(
            business_message(resolve_score_span(Some(t), None, None, None).unwrap_err()),
            "无效的时间范围"
        );
        assert_eq!(
            business_message(resolve_score_span(None, Some(t), None, None).unwrap_err()),
            "无效的时间范围"
        );
        assert_eq!(
            business_message(resolve_score_span(Some(t), Some(t), None, None).unwrap_err()),
            "无效的时间颗粒度"
        );
    }

    /// Java calculateSpan（DAY）：查询范围对齐到 +08:00 日历日——起点取当日
    /// 00:00:00.000，终点取当日 23:59:59.000；scope 缺省按空串查询。
    #[test]
    fn resolve_score_span_aligns_range_to_shanghai_calendar_days() {
        let start = local_ms(2026, 11, 13, 10, 30);
        let end = local_ms(2026, 11, 15, 8, 0);
        let (span_start, span_end, scope, span) =
            resolve_score_span(Some(start), Some(end), None, Some("DAY")).unwrap();
        // 11-13 00:00 +08:00 = 11-12 16:00 UTC；11-15 23:59:59 +08:00 = 15:59:59 UTC
        assert_eq!(span_start, naive(2026, 11, 12, 16, 0, 0));
        assert_eq!(span_end, naive(2026, 11, 15, 15, 59, 59));
        assert_eq!(scope, "");
        assert_eq!(span, "DAY");

        let (_, _, scope, _) = resolve_score_span(
            Some(start),
            Some(end),
            Some("PUNCTUATE".into()),
            Some("DAY"),
        )
        .unwrap();
        assert_eq!(scope, "PUNCTUATE");
    }

    /// 超出 chrono 表示范围的时间戳不得静默回落「现在」（老实现会让一次
    /// 离谱的 generate 去清写「今天」的统计）：饱和到远端时刻——与 Java 对
    /// 同样入参（Long / Calendar 可表示）的行为一致：正常处理、查不到任何
    /// 数据、返回 ok。
    #[test]
    fn resolve_score_span_maps_out_of_range_timestamps_to_distant_instants() {
        let now = Utc::now().naive_utc();
        let far = now + chrono::Duration::days(365 * 100);
        let past = now - chrono::Duration::days(365 * 100);

        // 1e19 ms 超出 i64 毫秒上限，f64 → i64 饱和后仍超出 chrono 范围。
        let (span_start, span_end, _, _) =
            resolve_score_span(Some(1e19), Some(1e19), None, Some("DAY")).unwrap();
        assert!(
            span_start > far,
            "absurd future input must not land near now: {span_start}"
        );
        assert!(span_end > span_start, "span_end must stay after span_start");

        let (span_start, span_end, _, _) =
            resolve_score_span(Some(-1e19), Some(-1e19), None, Some("DAY")).unwrap();
        assert!(
            span_end < past,
            "absurd past input must not land near now: {span_end}"
        );
        assert!(span_start < span_end);

        // 范围内但远超业务数据的毫秒值（约公元 3.4 万年）原样映射，不落「现在」。
        let (span_start, _, _, _) =
            resolve_score_span(Some(1e18), Some(1e18), None, Some("DAY")).unwrap();
        assert!(
            span_start > far,
            "distant input must stay distant: {span_start}"
        );
    }
}
