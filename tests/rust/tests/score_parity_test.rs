//! DB-backed score-generation parity test (wave 2, stream T8).
//!
//! Builds the hand-computed minimal dataset from the T8 analysis (§4): two
//! markers on a fixed +08:00 calendar day (2026-11-13), two in-span histories
//! (one Rust-shaped with explicit keys, one Java-shaped with the `refreshTime`
//! key missing entirely) and one linked item, then asserts the generated
//! `score_stat` rows key-by-key against the Java-side projection:
//!
//! - no phantom `refreshTime` / `hiddenFlag` counts (Java normalises null /
//!   missing to `0` via the diff handlers before comparing),
//! - no phantom `creatorId` / `createTime` counts in the final pair (the
//!   synthesised finalize snapshot must carry the four audit keys, Java
//!   `BeanUtils.copy(marker, MarkerDto)`),
//! - `chars` always carries `markerTitle` / `content` keys, even at distance 0
//!   (Java `compute` is unconditional),
//! - `POST /api/score/data` merges the rows into the same per-user projection,
//! - an absurd generate window (out of chrono range) must return ok and leave
//!   rows near "now" untouched (the old fallback silently mapped out-of-range
//!   timestamps to `Utc::now()`).
//!
//! Same `GCS_TEST_DB` gate as the other `*_db` suites: fail-closed when set,
//! self-skips when unset. Only recreates its own FK-less tables in the
//! configured schema.

use std::sync::Arc;

use tokio::sync::OnceCell;

use _database::DatabaseConnectionMap;
use _database::models::{
    common::history as history_model, common::score_stat as score_stat_model,
    item::item as item_model, marker::marker as marker_model,
    marker::marker_item_link as mil_model, system::sys_user as sys_user_model,
};
use _functions::functions::api::score as score_fns;
use _utils::{
    db_operations::SafeEntityTrait,
    jwt::AuthInfo,
    models::SysUserVO,
    types::{HiddenFlag, HistoryEditType, HistoryOperationType, SystemUserRole},
};
use sea_orm::{
    ActiveValue::{NotSet, Set},
    ConnectionTrait, EntityTrait, Schema,
    sea_query::TableCreateStatement,
};

static MAP: OnceCell<Arc<DatabaseConnectionMap>> = OnceCell::const_new();

async fn map() -> Option<&'static DatabaseConnectionMap> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!("skipped: set GCS_TEST_DB=1 with a reachable Postgres to run");
        return None;
    }
    let arc = MAP
        .get_or_init(|| async {
            Arc::new(
                _database::connect_db_map()
                    .await
                    .expect("GCS_TEST_DB is set, but connect_db_map failed"),
            )
        })
        .await;
    Some(arc)
}

/// Build a CREATE TABLE statement for an entity with all FOREIGN KEY
/// constraints stripped (same recipe as `api_db_test`).
fn ddl_without_foreign_keys<E>(entity: E) -> String
where
    E: sea_orm::EntityTrait,
{
    let schema = Schema::new(sea_orm::DbBackend::Postgres);
    let stmt: TableCreateStatement = schema.create_table_from_entity(entity);
    let sql = stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder);
    let stripped = regex_lite::Regex::new(
        r#",(?:\s)*CONSTRAINT "fk-[^"]+" FOREIGN KEY \([^)]+\) REFERENCES (?:"[^"]+"\.)?"[^"]+" \([^)]+\)"#,
    )
    .expect("static regex")
    .replace_all(&sql, "");
    stripped.into_owned()
}

fn stub_auth() -> AuthInfo {
    let now = chrono::Utc::now();
    AuthInfo {
        info: SysUserVO {
            id: 1,
            username: "stub".into(),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: SystemUserRole::Admin,
            access_policy: _utils::types::AccessPolicyList(vec![]),
            remark: None,
        },
        created_at: now,
        expires_at: now + chrono::Duration::days(1),
    }
}

/// Asia/Shanghai 固定偏移（仓库统一按 +08:00 日历日对齐）。
fn sh() -> chrono::FixedOffset {
    chrono::FixedOffset::east_opt(8 * 3600).unwrap()
}

/// +08:00 本地时刻 → 毫秒时间戳（前端提交形态）。
fn local_ms(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> f64 {
    use chrono::TimeZone;
    sh().with_ymd_and_hms(y, m, d, h, min, s)
        .single()
        .unwrap()
        .timestamp_millis() as f64
}

/// +08:00 本地时刻 → UTC NaiveDateTime（行存储形态）。
fn naive_utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> chrono::NaiveDateTime {
    use chrono::TimeZone;
    sh().with_ymd_and_hms(y, m, d, h, min, s)
        .single()
        .unwrap()
        .naive_utc()
}

/// 手算数据集（T8 分析 §4）——2026-11-13（+08:00）单日窗口：
/// - 物品 50013「甜莓果 / 路边常见」；
/// - 点位 50011：区间内 09:00 由 user 100 新建并挂物品 50013，11:00 被
///   user 200 改名改坐标，此后无历史 → 合成 finalize 承载现值；
/// - 点位 50012：区间前 11-10 08:00 由 user 100 创建，11-12 18:00 后未再
///   更新；11-13 10:00 落一条 type=4 历史 H1（内容 = 更新前快照，Java 形态
///   缺 refreshTime 键），此后无历史、无区间后历史；
/// - H2：点位 50011 的 11:00 编辑历史（Rust 形态显式键，refreshTime: 0）。
///
/// 生成后断言三行 score_stat 的 content 与分析 §4「修复后投影」逐键相等。
#[tokio::test]
async fn score_generation_matches_java_pair_diff_projection() {
    let Some(map) = map().await else {
        return;
    };
    let db = &map.pg_conn;

    let tables = [
        ("marker", ddl_without_foreign_keys(marker_model::Entity)),
        (
            "marker_item_link",
            ddl_without_foreign_keys(mil_model::Entity),
        ),
        ("item", ddl_without_foreign_keys(item_model::Entity)),
        ("history", ddl_without_foreign_keys(history_model::Entity)),
        (
            "score_stat",
            ddl_without_foreign_keys(score_stat_model::Entity),
        ),
        ("sys_user", ddl_without_foreign_keys(sys_user_model::Entity)),
    ];
    let schema = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await
        .expect("create schema");
    for (name, ddl) in &tables {
        db.execute_unprepared(&format!(
            r#"DROP TABLE IF EXISTS "{schema}"."{name}" CASCADE"#
        ))
        .await
        .expect("drop table");
        db.execute_unprepared(ddl).await.expect("create table");
    }

    // ── 夹具：物品、点位、点位-物品关联、两条区间内历史 ──
    item_model::Entity::insert(item_model::ActiveModel {
        version: Set(1),
        id: Set(50013),
        create_time: Set(naive_utc(2026, 11, 10, 8, 0, 0)),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        name: Set("甜莓果".into()),
        area_id: Set(1),
        default_refresh_time: Set(0),
        default_content: Set(Some("路边常见".into())),
        default_count: Set(1),
        icon_id: Set(0),
        icon_style_type: Set(_utils::types::IconStyleType::Default),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(0),
        special_flag: Set(None),
    })
    .exec(db)
    .await
    .expect("seed item");

    for (id, creator, create, updater, update, title, position) in [
        (
            50011_i64,
            Some(100_i64),
            naive_utc(2026, 11, 13, 9, 0, 0),
            Some(200_i64),
            Some(naive_utc(2026, 11, 13, 11, 0, 0)),
            "甜甜莓果",
            "1,3",
        ),
        (
            50012_i64,
            Some(100),
            naive_utc(2026, 11, 10, 8, 0, 0),
            Some(100),
            Some(naive_utc(2026, 11, 12, 18, 0, 0)),
            "落莓果",
            "3,4",
        ),
    ] {
        marker_model::Entity::insert(marker_model::ActiveModel {
            version: Set(1),
            id: Set(id),
            create_time: Set(create),
            update_time: Set(update),
            creator_id: Set(creator),
            updater_id: Set(updater),
            del_flag: Set(false),
            marker_stamp: Set(None),
            marker_title: Set(Some(title.into())),
            position: Set(position.into()),
            content: Set(Some("".into())),
            picture: Set(None),
            marker_creator_id: Set(0),
            picture_creator_id: Set(None),
            video_path: Set(None),
            refresh_time: Set(0),
            hidden_flag: Set(HiddenFlag::Visible),
            extra: Set(None),
        })
        .exec(db)
        .await
        .expect("seed marker");
    }

    mil_model::Entity::insert(mil_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(naive_utc(2026, 11, 13, 9, 0, 0)),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        item_id: Set(50013),
        marker_id: Set(50011),
        count: Set(1),
    })
    .exec(db)
    .await
    .expect("seed marker item link");

    // H1：点位 50012 的 Java 形态历史（fastjson2 缺省不序列化 null →
    // refreshTime 键整体缺席），内容 = 11-13 10:00 编辑前的快照。
    let h1_content = format!(
        r#"{{"id":50012,"markerTitle":"落莓果","position":"3,4","content":"","hiddenFlag":0,"creatorId":100,"createTime":{},"updaterId":100,"updateTime":{}}}"#,
        local_ms(2026, 11, 10, 8, 0, 0) as i64,
        local_ms(2026, 11, 12, 18, 0, 0) as i64,
    );
    // H2：点位 50011 的 Rust 形态历史（显式键，refreshTime: 0），内容 =
    // 11-13 11:00 编辑前的快照。
    let h2_content = format!(
        r#"{{"id":50011,"markerTitle":"甜莓果采集点","position":"1,2","content":"","hiddenFlag":0,"refreshTime":0,"creatorId":100,"createTime":{},"updaterId":100,"updateTime":{}}}"#,
        local_ms(2026, 11, 13, 9, 0, 0) as i64,
        local_ms(2026, 11, 13, 9, 0, 0) as i64,
    );
    for (t_id, create, content) in [
        (50012_i64, naive_utc(2026, 11, 13, 10, 0, 0), h1_content),
        (50011_i64, naive_utc(2026, 11, 13, 11, 0, 0), h2_content),
    ] {
        history_model::Entity::insert(history_model::ActiveModel {
            version: Set(1),
            id: NotSet,
            create_time: Set(create),
            update_time: Set(None),
            creator_id: Set(Some(200)),
            updater_id: Set(None),
            del_flag: Set(false),
            content: Set(content),
            md5: Set(None),
            t_id: Set(t_id),
            history_type: Set(Some(HistoryOperationType::Position)),
            ipv4: Set(None),
            edit_type: Set(HistoryEditType::Modified),
        })
        .exec(db)
        .await
        .expect("seed history");
    }

    // 前端提交 2026-11-13 全天（+08:00 日历日）。
    let start_ms = local_ms(2026, 11, 13, 0, 0, 0);
    let end_ms = local_ms(2026, 11, 13, 23, 59, 59);

    score_fns::do_generate_score(
        map,
        stub_auth(),
        Some(start_ms),
        Some(end_ms),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("generate score")
    .data
    .expect("generate score ok");

    // ── 断言一：score_stat 恰好三行，content 与 §4「修复后投影」逐键相等 ──
    //
    // | 行 | 归属 | fields | chars |
    // | A | (100, +08 日 11-13) | Init→H2：creatorId/createTime/updaterId/
    //   updateTime/markerTitle/position/content 各 1（refreshTime、hiddenFlag
    //   归一后 0 vs 0 不计——修复前这里是 Null vs 0 的幻影 +2） | markerTitle 3
    //   （甜莓果→甜莓果采集点）, content 4（路边常见→""） |
    // | B | (200, +08 日 11-13) | H2→Fin：updaterId/updateTime/markerTitle/
    //   position 各 1（creatorId 100=100、createTime 不计——修复前 finalize
    //   缺审计键会多 +2 幻影） | markerTitle 4, content 0（修复前零距离
    //   不落键） |
    // | C | (100, +08 日 11-12) | Fin→H1：全等 → 空对象（修复前恒 +4 幻影）
    //    | markerTitle 0, content 0 |
    let all = score_stat_model::Entity::find_safety()
        .all(db)
        .await
        .expect("fetch score stats");
    assert_eq!(all.len(), 3, "three score_stat rows (A/B/C), got {all:?}");

    let bucket_1113 = naive_utc(2026, 11, 13, 0, 0, 0);
    let bucket_1112 = naive_utc(2026, 11, 12, 0, 0, 0);
    let find_row = |uid: i64, bucket: chrono::NaiveDateTime| {
        all.iter()
            .find(|s| s.user_id == Some(uid) && s.span_start_time == bucket)
            .unwrap_or_else(|| panic!("score_stat row for user {uid} bucket {bucket} missing"))
    };

    let row_a = find_row(100, bucket_1113);
    let content_a = row_a.content.as_ref().expect("row A content set");
    assert_eq!(
        content_a["fields"],
        serde_json::json!({
            "creatorId": 1, "createTime": 1, "updaterId": 1, "updateTime": 1,
            "markerTitle": 1, "position": 1, "content": 1,
        }),
        "row A (Init→H2) fields: no refreshTime/hiddenFlag phantoms"
    );
    assert_eq!(
        content_a["chars"],
        serde_json::json!({"markerTitle": 3, "content": 4}),
        "row A chars"
    );
    assert_eq!(row_a.span_start_time, bucket_1113);
    assert_eq!(
        row_a.span_end_time,
        bucket_1113 + chrono::Duration::seconds(86_399)
    );

    let row_b = find_row(200, bucket_1113);
    let content_b = row_b.content.as_ref().expect("row B content set");
    assert_eq!(
        content_b["fields"],
        serde_json::json!({
            "updaterId": 1, "updateTime": 1, "markerTitle": 1, "position": 1,
        }),
        "row B (H2→Fin) fields: synthesized finalize carries the four audit keys, so creatorId/createTime must not be counted"
    );
    assert_eq!(
        content_b["chars"],
        serde_json::json!({"markerTitle": 4, "content": 0}),
        "row B chars: zero distance still lands the key"
    );

    let row_c = find_row(100, bucket_1112);
    let content_c = row_c.content.as_ref().expect("row C content set");
    assert_eq!(
        content_c["fields"],
        serde_json::json!({}),
        "row C (Fin→H1) fields: identical states must produce an empty object"
    );
    assert_eq!(
        content_c["chars"],
        serde_json::json!({"markerTitle": 0, "content": 0}),
        "row C chars: Java writes both keys unconditionally"
    );

    // ── 断言二：do_get_score_data 合并投影（查询窗口 = FE 选择的 11-13 全天，
    //    只覆盖桶 11-13；桶 11-12 的行 C 在窗外）──
    let data = score_fns::do_get_score_data(
        map,
        stub_auth(),
        Some(start_ms),
        Some(end_ms),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("get score data")
    .data
    .expect("get score data ok");
    let samples = data.as_array().expect("samples array");
    assert_eq!(samples.len(), 2, "two contributors in window");
    let by_uid = |uid: i64| {
        samples
            .iter()
            .find(|s| s["userId"].as_i64() == Some(uid))
            .unwrap_or_else(|| panic!("sample for user {uid} missing"))
    };
    assert_eq!(
        by_uid(100)["data"]["fields"],
        serde_json::json!({
            "creatorId": 1, "createTime": 1, "updaterId": 1, "updateTime": 1,
            "markerTitle": 1, "position": 1, "content": 1,
        }),
        "merged fields for user 100"
    );
    assert_eq!(
        by_uid(100)["data"]["chars"],
        serde_json::json!({"markerTitle": 3, "content": 4}),
        "merged chars for user 100"
    );
    assert_eq!(
        by_uid(200)["data"]["fields"],
        serde_json::json!({
            "updaterId": 1, "updateTime": 1, "markerTitle": 1, "position": 1,
        }),
        "merged fields for user 200"
    );
    assert_eq!(
        by_uid(200)["data"]["chars"],
        serde_json::json!({"markerTitle": 4, "content": 0}),
        "merged chars for user 200"
    );

    // ── 断言三：单查 11-12 桶（行 C）——chars 的零值键原样透出到 wire ──
    let data = score_fns::do_get_score_data(
        map,
        stub_auth(),
        Some(local_ms(2026, 11, 12, 0, 0, 0)),
        Some(local_ms(2026, 11, 12, 23, 59, 59)),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("get score data (day 11-12)")
    .data
    .expect("get score data ok (day 11-12)");
    let samples = data.as_array().expect("samples array");
    assert_eq!(samples.len(), 1, "only the 11-12 bucket row in window");
    assert_eq!(
        samples[0]["data"]["fields"],
        serde_json::json!({}),
        "empty fields object is returned as-is"
    );
    assert_eq!(
        samples[0]["data"]["chars"],
        serde_json::json!({"markerTitle": 0, "content": 0}),
        "zero-valued chars keys are visible on the wire"
    );

    // ── 断言四：离谱入参（超出 chrono 表示范围）不得静默变成「现在」——
    //    老实现把超范围时间戳回落成 Utc::now()，generate 会清写「今天」的
    //    统计。修复后饱和到远端时刻：返回 ok、不写任何行、现有行原样保留。
    score_stat_model::Entity::insert(score_stat_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(chrono::Utc::now().naive_utc()),
        update_time: Set(None),
        creator_id: Set(Some(1)),
        updater_id: Set(None),
        del_flag: Set(false),
        scope: Set("PUNCTUATE".into()),
        span: Set("DAY".into()),
        span_start_time: Set(chrono::Utc::now().naive_utc() - chrono::Duration::hours(1)),
        span_end_time: Set(chrono::Utc::now().naive_utc() + chrono::Duration::hours(1)),
        user_id: Set(Some(999)),
        content: Set(Some(serde_json::json!({"fields": {}, "chars": {}}))),
    })
    .exec(db)
    .await
    .expect("seed near-now score_stat row");

    score_fns::do_generate_score(
        map,
        stub_auth(),
        Some(1e19),
        Some(1e19),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("generate with absurd window must succeed");

    let all = score_stat_model::Entity::find_safety()
        .all(db)
        .await
        .expect("fetch score stats after absurd generate");
    assert_eq!(all.len(), 4, "absurd window clears and writes nothing");
    assert!(
        all.iter().any(|s| s.user_id == Some(999) && !s.del_flag),
        "the near-now row must survive an absurd generate window"
    );
    assert!(
        all.iter()
            .all(|s| s.span_start_time < naive_utc(2600, 1, 1, 0, 0, 0)),
        "no rows may be written with a far-future bucket"
    );

    // The past-side absurd window behaves the same way, and its saturated
    // bound stays inside the timestamp range PostgreSQL accepts once it is
    // bound as a query parameter.
    score_fns::do_generate_score(
        map,
        stub_auth(),
        Some(-1e19),
        Some(-1e19),
        Some("PUNCTUATE".into()),
        Some("DAY"),
    )
    .await
    .expect("generate with an absurd past window must succeed");

    let all = score_stat_model::Entity::find_safety()
        .all(db)
        .await
        .expect("fetch score stats after the absurd past generate");
    assert_eq!(all.len(), 4, "absurd past window clears and writes nothing");
    assert!(
        all.iter().any(|s| s.user_id == Some(999) && !s.del_flag),
        "the near-now row must survive an absurd past generate window"
    );
    assert!(
        all.iter()
            .all(|s| s.span_start_time > naive_utc(1, 1, 1, 0, 0, 0)),
        "no rows may be written with a far-past bucket"
    );
}
