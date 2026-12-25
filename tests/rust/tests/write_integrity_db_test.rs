//! DB-backed integration tests for write-path integrity: soft delete and
//! restore, the optimistic-lock strict update, and transaction rollback.
//!
//! Gated on `GCS_TEST_DB` exactly like the other `*_db` suites (CI's
//! `DB integration` job sets `GCS_TEST_DB=1` and `GCS_TEST_REDIS=1` and
//! provisions Postgres + Redis). Without `GCS_TEST_DB` the test skips cleanly
//! so `cargo test --workspace` stays green on a bare machine; with
//! `GCS_TEST_DB` set, Postgres connection failures fail closed (panic).
//!
//! What it pins down, against a real PostgreSQL:
//!   1. `delete_safety` really hides a row from `find_safety`, and
//!      `restore_safety` brings it back (the pair the marker-link
//!      resurrection path relies on).
//!   2. `update_safety_strict` rejects a stale `version` with a
//!      `DomainError` instead of silently updating zero rows; the same
//!      helper stamps `update_time` and leaves soft-deleted rows alone.
//!   3. `do_link` — link / remove / re-link — is consistent through
//!      `find_safety` (delete_safety + restore_safety under a transaction).
//!   4. A mid-batch CHECK-constraint violation inside `do_link` rolls the
//!      whole batch back (the first inserted pair must not survive).
//!   5. A failure in the middle of the `icon_type` BFS cascade rolls the
//!      subtree delete back; retrying after the failure removes the whole
//!      subtree and its icon_type_link rows consistently.
//!
//! The injected failures use temporary CHECK constraints on the scratch tables
//! (created FK-free from the entity DDL), so no production code path needs a
//! test-only hook.

use std::sync::Arc;

use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait, ConnectOptions, ConnectionTrait, Database, EntityTrait, PaginatorTrait,
    QueryFilter, Schema,
    sea_query::TableCreateStatement,
};
use tokio::sync::OnceCell;

use _database::DatabaseConnectionMap;
use _database::models::{
    area::area as area_model,
    icon::{icon_type as icon_type_model, icon_type_link as itl_model},
    item::item as item_model,
    marker::{
        marker as marker_model, marker_item_link as mil_model, marker_linkage as linkage_model,
    },
};
use _functions::functions::api::{
    area as area_fns, icon_type as icon_type_fns, marker_link as marker_link_fns,
};
use _utils::{
    db_operations::SafeEntityTrait,
    errors::DomainError,
    jwt::AuthInfo,
    models::{SysUserVO, marker_link::MarkerLinkage},
    types::{AccessPolicyList, HiddenFlag, IconStyleType, SystemUserRole},
};

/// Self-owned connection map: this binary builds one connection set and never
/// touches the global `DB_CONN` singleton (test isolation contract). Fails
/// closed (panics) when `GCS_TEST_DB` is set and Postgres is unreachable.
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

/// Single-connection pool over the same database and schema as [`map`].
/// Every statement runs on one physical connection, so the driver's
/// statement cache carries over from call to call — the state a pooled
/// production connection accumulates over its lifetime.
async fn pinned_map() -> Option<DatabaseConnectionMap> {
    if std::env::var("GCS_TEST_DB").is_err() {
        return None;
    }
    let db_port = std::env::var("DB_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(5432);
    let url = format!(
        "postgres://{}:{}@{}:{}/{}",
        std::env::var("DB_USERNAME").unwrap_or("genshin_map".into()),
        std::env::var("DB_PASSWORD").unwrap_or_default(),
        std::env::var("DB_HOST").unwrap_or("127.0.0.1".into()),
        db_port,
        std::env::var("DB_DATABASE").unwrap_or("genshin_map".into()),
    );
    let mut opt = ConnectOptions::new(url);
    opt.max_connections(1)
        .min_connections(1)
        .sqlx_logging(false)
        .set_schema_search_path(_database::default_schema());
    let pg_conn = Database::connect(opt)
        .await
        .expect("GCS_TEST_DB is set, but the pinned pool failed to connect");
    Some(DatabaseConnectionMap {
        pg_conn,
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

/// Minimal admin AuthInfo (all hidden flags visible) for calling business
/// functions directly.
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
            access_policy: AccessPolicyList(vec![]),
            remark: None,
        },
        created_at: now,
        expires_at: now + chrono::Duration::days(1),
    }
}

/// Entity DDL with FOREIGN KEY constraints stripped: these tests only need a
/// handful of tables and do not want to build the full dependency graph.
fn ddl_without_foreign_keys<E>(entity: E) -> String
where
    E: EntityTrait,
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

async fn recreate_tables(
    db: &sea_orm::DatabaseConnection,
    table_names: &[&str],
    ddls: &[String],
) -> anyhow::Result<()> {
    let schema = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await?;
    for name in table_names {
        db.execute_unprepared(&format!(
            r#"DROP TABLE IF EXISTS "{schema}"."{name}" CASCADE"#
        ))
        .await?;
    }
    for ddl in ddls {
        db.execute_unprepared(ddl).await?;
    }
    Ok(())
}

/// Create the marker + marker_linkage scratch pair used by the link tests.
async fn recreate_link_tables(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    recreate_tables(
        db,
        &["marker_linkage", "marker"],
        &[
            ddl_without_foreign_keys(marker_model::Entity),
            ddl_without_foreign_keys(linkage_model::Entity),
        ],
    )
    .await
}

/// Create the area + item + marker_item_link + marker scratch tables for the
/// area cascade-delete transaction test.
async fn recreate_area_cascade_tables(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    recreate_tables(
        db,
        &["marker_item_link", "marker", "item", "area"],
        &[
            ddl_without_foreign_keys(area_model::Entity),
            ddl_without_foreign_keys(item_model::Entity),
            ddl_without_foreign_keys(marker_model::Entity),
            ddl_without_foreign_keys(mil_model::Entity),
        ],
    )
    .await
}

async fn seed_area(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    code: &str,
    parent_id: i64,
    is_final: bool,
) -> anyhow::Result<i64> {
    let now = chrono::Utc::now().naive_utc();
    let res = area_model::Entity::insert(area_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(Some(1)),
        updater_id: Set(Some(1)),
        del_flag: Set(false),
        name: Set(name.into()),
        code: Set(Some(code.into())),
        content: Set(Some(String::new())),
        icon_id: Set(0),
        parent_id: Set(parent_id),
        is_final: Set(is_final),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(0),
        special_flag: Set(0),
    })
    .exec(db)
    .await?;
    Ok(res.last_insert_id)
}

async fn seed_item_for_area(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    area_id: i64,
) -> anyhow::Result<i64> {
    let now = chrono::Utc::now().naive_utc();
    let res = item_model::Entity::insert(item_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(Some(1)),
        updater_id: Set(Some(1)),
        del_flag: Set(false),
        name: Set(name.into()),
        area_id: Set(area_id),
        default_refresh_time: Set(0),
        default_content: Set(None),
        default_count: Set(1),
        icon_id: Set(0),
        icon_style_type: Set(IconStyleType::Default),
        hidden_flag: Set(HiddenFlag::Visible),
        sort_index: Set(0),
        special_flag: Set(Some(0)),
    })
    .exec(db)
    .await?;
    Ok(res.last_insert_id)
}

async fn seed_mil(
    db: &sea_orm::DatabaseConnection,
    marker_id: i64,
    item_id: i64,
) -> anyhow::Result<i64> {
    let now = chrono::Utc::now().naive_utc();
    let res = mil_model::Entity::insert(mil_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(Some(1)),
        updater_id: Set(Some(1)),
        del_flag: Set(false),
        item_id: Set(item_id),
        marker_id: Set(marker_id),
        count: Set(1),
    })
    .exec(db)
    .await?;
    Ok(res.last_insert_id)
}

/// Create the icon_type + icon_type_link scratch pair used by the cascade tests.
async fn recreate_icon_type_tables(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    recreate_tables(
        db,
        &["icon_type_link", "icon_type"],
        &[
            ddl_without_foreign_keys(icon_type_model::Entity),
            ddl_without_foreign_keys(itl_model::Entity),
        ],
    )
    .await
}

async fn seed_marker(db: &sea_orm::DatabaseConnection, id: i64) -> anyhow::Result<()> {
    let now = chrono::Utc::now().naive_utc();
    marker_model::Entity::insert(marker_model::ActiveModel {
        version: Set(1),
        id: Set(id),
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(Some(1)),
        updater_id: Set(Some(1)),
        del_flag: Set(false),
        marker_stamp: Set(None),
        marker_title: Set(Some(format!("marker-{id}"))),
        position: Set("0.0,0.0".into()),
        content: Set(None),
        picture: Set(None),
        marker_creator_id: Set(1),
        picture_creator_id: Set(None),
        video_path: Set(None),
        refresh_time: Set(0),
        hidden_flag: Set(HiddenFlag::Visible),
        extra: Set(None),
    })
    .exec(db)
    .await?;
    Ok(())
}

async fn seed_linkage(
    db: &sea_orm::DatabaseConnection,
    id: i64,
    from_id: i64,
    to_id: i64,
) -> anyhow::Result<()> {
    let now = chrono::Utc::now().naive_utc();
    linkage_model::Entity::insert(linkage_model::ActiveModel {
        version: Set(1),
        id: Set(id),
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        group_id: Set("g-write-integrity".into()),
        from_id: Set(from_id),
        to_id: Set(to_id),
        link_action: Set(Some("TRIGGER".to_string())),
        link_reverse: Set(false),
        path: Set(Some(serde_json::json!([]))),
        extra: Set(Some(serde_json::json!({}))),
    })
    .exec(db)
    .await?;
    Ok(())
}

async fn seed_icon_type(
    db: &sea_orm::DatabaseConnection,
    name: &str,
    parent_id: i64,
) -> anyhow::Result<i64> {
    let now = chrono::Utc::now().naive_utc();
    let res = icon_type_model::Entity::insert(icon_type_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        name: Set(name.into()),
        parent_id: Set(parent_id),
        is_final: Set(true),
    })
    .exec(db)
    .await?;
    Ok(res.last_insert_id)
}

async fn seed_icon_type_link(
    db: &sea_orm::DatabaseConnection,
    type_id: i64,
    icon_id: i64,
) -> anyhow::Result<i64> {
    let now = chrono::Utc::now().naive_utc();
    let res = itl_model::Entity::insert(itl_model::ActiveModel {
        version: Set(1),
        id: NotSet,
        create_time: Set(now),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        type_id: Set(type_id),
        icon_id: Set(icon_id),
    })
    .exec(db)
    .await?;
    Ok(res.last_insert_id)
}

async fn raw_linkage(
    db: &sea_orm::DatabaseConnection,
    from_id: i64,
    to_id: i64,
) -> Option<linkage_model::Model> {
    linkage_model::Entity::find()
        .filter(linkage_model::Column::FromId.eq(from_id))
        .filter(linkage_model::Column::ToId.eq(to_id))
        .one(db)
        .await
        .expect("raw linkage query")
}

async fn linkage_visible(db: &sea_orm::DatabaseConnection, from_id: i64, to_id: i64) -> bool {
    linkage_model::Entity::find_safety()
        .filter(linkage_model::Column::FromId.eq(from_id))
        .filter(linkage_model::Column::ToId.eq(to_id))
        .count(db)
        .await
        .expect("visible linkage count")
        > 0
}

fn edge(from_id: i64, to_id: i64) -> MarkerLinkage {
    MarkerLinkage {
        from_id: Some(from_id),
        id: None,
        link_action: Some("TRIGGER".to_string()),
        path: Some(vec![]),
        to_id: Some(to_id),
        link_reverse: None,
    }
}

#[tokio::test]
async fn write_integrity_round_trip() {
    let Some(map) = map().await else {
        return;
    };
    let db = &map.pg_conn;
    let schema = _database::default_schema();

    // ── (a) delete_safety / restore_safety round-trip ──────────────────────
    recreate_link_tables(db)
        .await
        .expect("recreate link tables");
    seed_linkage(db, 5001, 1001, 1002)
        .await
        .expect("seed linkage");
    assert!(
        linkage_visible(db, 1001, 1002).await,
        "seeded row must be visible through find_safety"
    );

    let model = linkage_model::Entity::find_by_id(5001i64)
        .one(db)
        .await
        .expect("read seeded row")
        .expect("seeded row must exist");
    linkage_model::Entity::delete_safety(model.into())
        .expect("build soft delete")
        .exec(db)
        .await
        .expect("soft delete");
    assert!(
        linkage_model::Entity::find_safety_by_id(5001)
            .one(db)
            .await
            .expect("read after delete")
            .is_none(),
        "soft-deleted row must be hidden from find_safety"
    );
    let deleted = linkage_model::Entity::find_by_id(5001i64)
        .one(db)
        .await
        .expect("read raw deleted row")
        .expect("row still exists");
    assert!(deleted.del_flag, "raw row must carry del_flag = true");
    // 软删也是一次修改：update_time 必须由 delete_safety 刷新（种子行是
    // Set(None)）。此前软删只翻 del_flag，删除动作在审计时间线上不可见。
    assert!(
        deleted.update_time.is_some(),
        "delete_safety must refresh update_time, got None"
    );
    let deleted_at = deleted.update_time.expect("checked above");

    linkage_model::Entity::restore_safety(deleted.into())
        .expect("build restore")
        .exec(db)
        .await
        .expect("restore");
    let restored = linkage_model::Entity::find_safety_by_id(5001)
        .one(db)
        .await
        .expect("read after restore")
        .expect("restored row must be visible again");
    assert!(
        !restored.del_flag,
        "restored row must have del_flag = false"
    );
    // 恢复同样是一次修改：update_time 必须再次前进（或至少不等于软删时刻），
    // 否则「何时被恢复」在库里无从查证。
    let restored_at = restored
        .update_time
        .expect("restore_safety must refresh update_time");
    assert!(
        restored_at >= deleted_at,
        "restore must not move update_time backwards ({restored_at} < {deleted_at})"
    );

    // ── (b) update_safety_strict rejects a stale version ──────────────────
    recreate_icon_type_tables(db)
        .await
        .expect("recreate icon type tables");
    let type_id = seed_icon_type(db, "strict-root", -1)
        .await
        .expect("seed icon type");
    let first = icon_type_model::Entity::find_safety_by_id(type_id)
        .one(db)
        .await
        .expect("read first copy")
        .expect("icon type exists");
    let stale = icon_type_model::Entity::find_safety_by_id(type_id)
        .one(db)
        .await
        .expect("read stale copy")
        .expect("icon type exists");

    let mut first_am: icon_type_model::ActiveModel = first.into();
    first_am.name = Set("strict-root-one".into());
    icon_type_model::Entity::update_safety_strict(first_am, db)
        .await
        .expect("first writer must win");

    let mut stale_am: icon_type_model::ActiveModel = stale.into();
    stale_am.name = Set("strict-root-stale".into());
    let err = icon_type_model::Entity::update_safety_strict(stale_am, db)
        .await
        .expect_err("stale writer must fail");
    assert!(
        err.chain()
            .any(|cause| cause.downcast_ref::<DomainError>().is_some()),
        "stale update must surface a DomainError, got: {err:?}"
    );
    let after = icon_type_model::Entity::find_safety_by_id(type_id)
        .one(db)
        .await
        .expect("read after conflict")
        .expect("icon type exists");
    assert_eq!(after.name, "strict-root-one", "losing write must not land");
    assert_eq!(after.version, 2, "winning write must bump the version once");

    // ── (b2) update_safety stamps update_time and ignores soft-deleted rows ─
    // `Entity::update` never runs `ActiveModelBehavior::before_save`, so the
    // stamp (Java `MybatisPlusMetaObjectHandler.updateFill`) and the
    // `AND del_flag = false` restriction both live in the helper itself.
    recreate_icon_type_tables(db)
        .await
        .expect("recreate icon type tables");
    let type_id = seed_icon_type(db, "stamped-root", -1)
        .await
        .expect("seed icon type");
    let stamped_at = chrono::Utc::now().naive_utc();
    let mut stamped: icon_type_model::ActiveModel =
        icon_type_model::Entity::find_safety_by_id(type_id)
            .one(db)
            .await
            .expect("read live copy")
            .expect("icon type exists")
            .into();
    stamped.name = Set("stamped-root-v2".into());
    icon_type_model::Entity::update_safety_strict(stamped, db)
        .await
        .expect("stamp update");
    let stamped_row = icon_type_model::Entity::find_safety_by_id(type_id)
        .one(db)
        .await
        .expect("read stamped copy")
        .expect("icon type exists");
    assert_eq!(stamped_row.name, "stamped-root-v2");
    assert!(
        stamped_row.update_time.is_some_and(|t| t >= stamped_at),
        "update_safety must stamp update_time, got {:?}",
        stamped_row.update_time
    );

    // A row soft-deleted after the caller's read must not be written back.
    let mut stale_live: icon_type_model::ActiveModel =
        icon_type_model::Entity::find_safety_by_id(type_id)
            .one(db)
            .await
            .expect("read pre-delete copy")
            .expect("icon type exists")
            .into();
    stale_live.name = Set("must-not-land".into());
    icon_type_model::Entity::delete_safety_by_id(type_id)
        .expect("soft delete statement")
        .exec(db)
        .await
        .expect("soft delete");
    let err = icon_type_model::Entity::update_safety_strict(stale_live, db)
        .await
        .expect_err("soft-deleted row must reject the write");
    assert!(
        err.chain()
            .any(|cause| cause.downcast_ref::<DomainError>().is_some()),
        "write to a soft-deleted row must surface a DomainError, got: {err:?}"
    );
    let raw = icon_type_model::Entity::find_by_id(type_id)
        .one(db)
        .await
        .expect("read deleted row")
        .expect("row stays (soft delete)");
    assert!(raw.del_flag, "row must stay soft-deleted");
    assert_eq!(raw.name, "stamped-root-v2", "stale write must not land");
    // 这里的 update_time 已被 delete_safety 刷新（软删也是一次修改），所以
    // 不能再与「软删之前的」stamped_row.update_time 比较；要断言的是
    // 「被拒绝的写入没有把业务字段或时间戳再往前推」。
    assert!(
        raw.update_time.is_some(),
        "soft delete must stamp update_time, got None"
    );
    assert_eq!(
        raw.version, stamped_row.version,
        "rejected write must not bump version"
    );

    // ── (b3) one SQL text, one integer width ───────────────────────────────
    // sqlx keys its prepared-statement cache by SQL text and, on a cache hit,
    // never re-checks the parameter types. The root-list count and the
    // update's child count are the *same* statement
    // (`... WHERE "del_flag" = $1 AND "parent_id" = $2`), so both call sites
    // have to bind `parent_id` with the same width. A bare `-1` literal is
    // `Int` (int4) while ids are `BigInt` (int8): whichever runs first on a
    // connection fixes the statement, and every later call with the other
    // width fails on that connection ("incorrect binary data format in bind
    // parameter 2" / "insufficient data left in message") until the pool
    // recycles it. Both orders are pinned here on fresh connections.
    let list_req = || serde_json::from_value(serde_json::json!({})).expect("list request");
    let rename_req = |id: i64, round: usize| {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": format!("shared-child-{round}"),
        }))
        .expect("update request")
    };
    for update_first in [false, true] {
        recreate_icon_type_tables(db)
            .await
            .expect("recreate icon type tables");
        let pinned = pinned_map().await.expect("pinned single-connection pool");
        let auth = stub_auth();
        let root = icon_type_fns::do_add(
            &pinned,
            auth.clone(),
            serde_json::from_value(serde_json::json!({"name": "shared-root", "parentId": -1}))
                .expect("add request"),
        )
        .await
        .expect("add root icon_type");
        let child = icon_type_fns::do_add(
            &pinned,
            auth.clone(),
            serde_json::from_value(serde_json::json!({"name": "shared-child", "parentId": root}))
                .expect("add request"),
        )
        .await
        .expect("add child icon_type");
        for round in 0..3 {
            let list = || async {
                icon_type_fns::do_list(&pinned, auth.clone(), list_req())
                    .await
                    .unwrap_or_else(|err| {
                        panic!("update_first={update_first} round {round}: root list must not depend on earlier statements on its connection: {err}")
                    })
                    .data
                    .expect("list data")
                    .total
            };
            let update = || async {
                icon_type_fns::do_update(&pinned, auth.clone(), rename_req(child, round))
                    .await
                    .unwrap_or_else(|err| {
                        panic!("update_first={update_first} round {round}: update must not depend on earlier statements on its connection: {err}")
                    })
                    .data
            };
            let (total, updated) = if update_first {
                let updated = update().await;
                let total = list().await;
                (total, updated)
            } else {
                let total = list().await;
                let updated = update().await;
                (total, updated)
            };
            assert_eq!(total, 1, "exactly one root icon_type");
            assert_eq!(updated, Some(true));
        }
    }

    // ── (c) do_link: link → remove → re-link (delete + restore) ────────────
    // round-12 F12-01：marker_link 写路径现在跟读侧同一个「生效可见」口径——
    // 除了 hidden_flag 门槛，点位还必须挂在一条未删的可见 item 关联上。
    // 这里重建 area/item/marker/mil 四张表，并给每个点位挂上有效关联。
    recreate_area_cascade_tables(db)
        .await
        .expect("recreate link tables");
    let link_area = seed_area(db, "link-area", "LINK-AREA", -1, true)
        .await
        .expect("seed link area");
    let link_item = seed_item_for_area(db, "link-item", link_area)
        .await
        .expect("seed link item");
    for id in [2001, 2002, 2003, 2004, 2005] {
        seed_marker(db, id).await.expect("seed marker");
        seed_mil(db, id, link_item)
            .await
            .expect("seed marker item link for visibility");
    }
    marker_link_fns::do_link(map, stub_auth(), vec![edge(2001, 2002)])
        .await
        .expect("link 2001-2002");
    assert!(
        linkage_visible(db, 2001, 2002).await,
        "linked pair must be visible"
    );

    marker_link_fns::do_link(map, stub_auth(), vec![edge(2001, 2003)])
        .await
        .expect("re-link 2001 to 2003");
    assert!(
        !linkage_visible(db, 2001, 2002).await,
        "pair absent from the new batch must be soft-deleted"
    );
    assert!(
        linkage_visible(db, 2001, 2003).await,
        "new pair must be visible"
    );

    marker_link_fns::do_link(map, stub_auth(), vec![edge(2001, 2002)])
        .await
        .expect("re-add 2001-2002");
    assert!(
        linkage_visible(db, 2001, 2002).await,
        "restore_safety must resurrect the soft-deleted pair"
    );
    assert!(
        !linkage_visible(db, 2001, 2003).await,
        "pair absent from the new batch must be soft-deleted again"
    );

    // ── (d) do_link rolls the whole batch back on a mid-batch failure ──────
    db.execute_unprepared(&format!(
        r#"ALTER TABLE "{schema}"."marker_linkage"
           ADD CONSTRAINT "chk_wit_reject_2004" CHECK (to_id <> 2004)"#
    ))
    .await
    .expect("install failure-injection constraint");
    let err = marker_link_fns::do_link(map, stub_auth(), vec![edge(2001, 2005), edge(2001, 2004)])
        .await
        .expect_err("second row violates the injected constraint");
    assert!(
        err.chain()
            .any(|cause| cause.downcast_ref::<sea_orm::DbErr>().is_some()),
        "expected a DbErr from the injected constraint, got: {err:?}"
    );
    assert!(
        raw_linkage(db, 2001, 2005).await.is_none(),
        "first inserted pair must be rolled back with the failed batch"
    );
    assert!(
        linkage_visible(db, 2001, 2002).await,
        "pre-existing pair must survive the rolled-back batch"
    );
    db.execute_unprepared(&format!(
        r#"ALTER TABLE "{schema}"."marker_linkage" DROP CONSTRAINT "chk_wit_reject_2004""#
    ))
    .await
    .expect("drop failure-injection constraint");

    // ── (e) icon_type BFS cascade: rollback, then consistent delete ────────
    recreate_icon_type_tables(db)
        .await
        .expect("recreate icon type tables");
    let parent = seed_icon_type(db, "cascade-parent", -1)
        .await
        .expect("seed parent type");
    let child = seed_icon_type(db, "cascade-child", parent)
        .await
        .expect("seed child type");
    let parent_link = seed_icon_type_link(db, parent, 9001)
        .await
        .expect("seed parent link");
    let child_link = seed_icon_type_link(db, child, 9002)
        .await
        .expect("seed child link");

    db.execute_unprepared(&format!(
        r#"ALTER TABLE "{schema}"."icon_type_link"
           ADD CONSTRAINT "chk_wit_block_child_delete"
           CHECK (NOT (del_flag AND type_id = {child}))"#
    ))
    .await
    .expect("install cascade failure constraint");
    icon_type_fns::do_delete(map, stub_auth(), parent)
        .await
        .expect_err("cascade must fail on the child link");
    assert!(
        icon_type_model::Entity::find_safety_by_id(parent)
            .one(db)
            .await
            .expect("read parent after rollback")
            .is_some(),
        "rollback must leave the parent type visible"
    );
    let parent_link_after = itl_model::Entity::find_by_id(parent_link)
        .one(db)
        .await
        .expect("read parent link after rollback")
        .expect("parent link row still exists");
    assert!(
        !parent_link_after.del_flag,
        "rollback must undo the parent link soft delete"
    );
    db.execute_unprepared(&format!(
        r#"ALTER TABLE "{schema}"."icon_type_link" DROP CONSTRAINT "chk_wit_block_child_delete""#
    ))
    .await
    .expect("drop cascade failure constraint");

    icon_type_fns::do_delete(map, stub_auth(), parent)
        .await
        .expect("cascade delete after the constraint is gone");
    for (label, id) in [("parent", parent), ("child", child)] {
        assert!(
            icon_type_model::Entity::find_safety_by_id(id)
                .one(db)
                .await
                .expect("read type after cascade")
                .is_none(),
            "{label} type must be soft-deleted by the cascade"
        );
    }
    for id in [parent_link, child_link] {
        assert!(
            itl_model::Entity::find_safety_by_id(id)
                .one(db)
                .await
                .expect("read link after cascade")
                .is_none(),
            "icon_type_link {id} must be soft-deleted by the cascade"
        );
    }

    // ── (f) area cascade delete: single transaction rollback, then consistent delete ──
    recreate_area_cascade_tables(db)
        .await
        .expect("recreate area cascade tables");
    let grandparent = seed_area(db, "gp", "GP", -1, false)
        .await
        .expect("seed grandparent");
    let area_parent = seed_area(db, "ap", "AP", grandparent, false)
        .await
        .expect("seed area parent");
    let area_child = seed_area(db, "ac", "AC", area_parent, true)
        .await
        .expect("seed area child");
    let other_area = seed_area(db, "oa", "OA", -1, true)
        .await
        .expect("seed other area");
    let child_item = seed_item_for_area(db, "child-item", area_child)
        .await
        .expect("seed child item");
    let other_item = seed_item_for_area(db, "other-item", other_area)
        .await
        .expect("seed other item");
    seed_marker(db, 6001).await.expect("seed exclusive marker");
    seed_marker(db, 6002).await.expect("seed shared marker");
    let link_excl = seed_mil(db, 6001, child_item)
        .await
        .expect("seed exclusive mil");
    let link_shared_child = seed_mil(db, 6002, child_item)
        .await
        .expect("seed shared mil (child)");
    let link_shared_other = seed_mil(db, 6002, other_item)
        .await
        .expect("seed shared mil (other)");

    // Block soft-deleting marker 6001 (the final step of delete_marker_and_item_in_area):
    // without a transaction, area_parent, area_child, child_item and marker_item_link
    // would already be committed as del_flag = true.
    db.execute_unprepared(&format!(
        r#"ALTER TABLE "{schema}"."marker"
           ADD CONSTRAINT "chk_wit_block_marker_6001_delete"
           CHECK (NOT (del_flag AND id = 6001))"#
    ))
    .await
    .expect("install area cascade failure constraint");
    area_fns::do_delete(map, stub_auth(), area_parent)
        .await
        .expect_err("cascade must fail on marker 6001");
    for (label, id) in [("area_parent", area_parent), ("area_child", area_child)] {
        assert!(
            area_model::Entity::find_safety_by_id(id)
                .one(db)
                .await
                .expect("read area after rollback")
                .is_some(),
            "rollback must leave {label} alive"
        );
    }
    assert!(
        item_model::Entity::find_safety_by_id(child_item)
            .one(db)
            .await
            .expect("read item after rollback")
            .is_some(),
        "rollback must leave child_item alive"
    );
    for (label, id) in [
        ("link_excl", link_excl),
        ("link_shared_child", link_shared_child),
    ] {
        assert!(
            mil_model::Entity::find_safety_by_id(id)
                .one(db)
                .await
                .expect("read mil after rollback")
                .is_some(),
            "rollback must leave {label} alive"
        );
    }
    assert!(
        !area_model::Entity::find_safety_by_id(grandparent)
            .one(db)
            .await
            .expect("read grandparent after rollback")
            .expect("grandparent exists")
            .is_final,
        "rollback must keep grandparent is_final = false"
    );
    db.execute_unprepared(&format!(
        r#"ALTER TABLE "{schema}"."marker" DROP CONSTRAINT "chk_wit_block_marker_6001_delete""#
    ))
    .await
    .expect("drop area cascade failure constraint");

    // Retrying after dropping the constraint commits the full cascade atomically.
    assert_eq!(
        area_fns::do_delete(map, stub_auth(), area_parent)
            .await
            .expect("area cascade delete succeeds")
            .data,
        Some(true)
    );
    for (label, id) in [("area_parent", area_parent), ("area_child", area_child)] {
        assert!(
            area_model::Entity::find_safety_by_id(id)
                .one(db)
                .await
                .expect("read area after cascade")
                .is_none(),
            "{label} must be soft-deleted"
        );
    }
    assert!(
        item_model::Entity::find_safety_by_id(child_item)
            .one(db)
            .await
            .expect("read child_item after cascade")
            .is_none(),
        "child_item must be soft-deleted"
    );
    assert!(
        marker_model::Entity::find_safety_by_id(6001)
            .one(db)
            .await
            .expect("read exclusive marker after cascade")
            .is_none(),
        "marker exclusively linked to child_item must be soft-deleted"
    );
    assert!(
        marker_model::Entity::find_safety_by_id(6002)
            .one(db)
            .await
            .expect("read shared marker after cascade")
            .is_some(),
        "marker still linked to other_item must survive"
    );
    assert!(
        mil_model::Entity::find_safety_by_id(link_shared_other)
            .one(db)
            .await
            .expect("read surviving mil")
            .is_some(),
        "link to other_item must survive"
    );
    assert!(
        area_model::Entity::find_safety_by_id(grandparent)
            .one(db)
            .await
            .expect("read grandparent after cascade")
            .expect("grandparent exists")
            .is_final,
        "grandparent becomes leaf again after child subtree deletion"
    );
}
