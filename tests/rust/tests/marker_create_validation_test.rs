//! Marker create-path validation parity tests (`PUT /api/marker/single`).
//!
//! 评测报告 invariant.marker.create（report2.txt #257 / #402）：空请求体在
//! Rust 会建出位于 "0,0" 的公开空点位（position 缺省 "0,0"、标题空串、
//! hiddenFlag 0），而 Java 侧同请求因 `marker.position` 列 NOT NULL（更早是
//! `itemList` 的 NPE）必然失败回滚——线上契约里**不存在**「无坐标落库」的
//! 形态。修复后的契约：
//!
//! 1. **模型层**（无 DB）：position 保持 Jackson 宽容解析（缺省 / null →
//!    None，数字 / 布尔按文本强转），其余字段维持既有的缺省语义。
//! 2. **函数层守卫**（mock 连接，任何 SQL 都失败）：坐标缺失 / 非法的新增
//!    在触库之前被 `DomainError::Business` 拒绝——mock 上若守卫缺失，插入
//!    必然先失败并给出不同错误，因此这些用例能区分修复前后。
//! 3. **DB 层**（`GCS_TEST_DB` 门控，fail-closed）：合法坐标正常落库；非法
//!    坐标不写任何行。行按 creator_id + 标题前缀硬删，不碰其他套件的数据。

use sea_orm::{
    ActiveValue::{NotSet, Set},
    ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter,
};
use serde_json::{Value, json};

use _database::{
    DatabaseConnectionMap,
    models::{marker::marker as marker_model, system::sys_user as sys_user_model},
};
use _functions::functions::api::marker as marker_fns;
use _utils::{
    errors::DomainError,
    jwt::AuthInfo,
    models::{SysUserVO, marker::MarkerAddRequest},
    types::{AccessPolicyList, SystemUserRole},
};

fn parse<T: serde::de::DeserializeOwned>(body: Value) -> T {
    serde_json::from_value(body).expect("request body must parse")
}

fn stub_auth(id: i64, role: SystemUserRole) -> AuthInfo {
    let now = chrono::Utc::now();
    AuthInfo {
        info: SysUserVO {
            id,
            username: "mkcreate_stub".into(),
            nickname: None,
            qq: None,
            phone: None,
            logo: None,
            role_id: role,
            access_policy: AccessPolicyList(vec![]),
            remark: None,
        },
        created_at: now,
        expires_at: now + chrono::Duration::days(1),
    }
}

/// 从 `anyhow::Error` 里取出业务文案（非 Business 错误即测试失败）。
fn business_message(err: anyhow::Error) -> String {
    match err.downcast_ref::<DomainError>() {
        Some(DomainError::Business(message)) => message.clone(),
        _ => panic!("expected a business error, got {err:?}"),
    }
}

/// 未预置任何查询结果的 mock 连接：任何 SQL 都会失败——被测的守卫必须在
/// 触库之前返回。
fn mock_map() -> DatabaseConnectionMap {
    DatabaseConnectionMap {
        pg_conn: sea_orm::MockDatabase::new(sea_orm::DbBackend::Postgres).into_connection(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. 模型层 — position 的 Jackson 语义
// ─────────────────────────────────────────────────────────────────────────────

/// 缺省 / null / 数字强转 / 非法形态：与 `MarkerVo.position`（Java `String`）
/// 一致的宽容度；格式判断在函数层，模型层不拦。
#[test]
fn marker_add_position_follows_jackson_semantics() {
    let req: MarkerAddRequest = parse(json!({}));
    assert_eq!(req.position, None);
    let req: MarkerAddRequest = parse(json!({"position": null}));
    assert_eq!(req.position, None);
    let req: MarkerAddRequest = parse(json!({"position": "123.45,678.90"}));
    assert_eq!(req.position.as_deref(), Some("123.45,678.90"));
    // Jackson 2.12：标量强转为文本（前端不会发，但 Java 同样接受）
    let req: MarkerAddRequest = parse(json!({"position": 5}));
    assert_eq!(req.position.as_deref(), Some("5"));
    // Java 拒绝的形态保持拒绝（Spring 400）
    for body in [json!({"position": {}}), json!({"position": ["1,2"]})] {
        assert!(
            serde_json::from_value::<MarkerAddRequest>(body.clone()).is_err(),
            "must be rejected: {body}"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. 函数层守卫 — 缺失 / 非法坐标在任何 SQL 之前被拒
// ─────────────────────────────────────────────────────────────────────────────

/// 空请求体 / 显式 null / 仅 itemList（无坐标）：Java 全部建不出点位
/// （NPE / NOT NULL 违反 → 500 回滚），修复后同样拒绝且不落库。
/// mock 连接保证：若守卫缺失，insert 会以非 Business 错误先失败，
/// 断言的文案对不上 → 用例在未修复代码上失败。
#[tokio::test]
async fn marker_add_without_position_is_rejected_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(11, SystemUserRole::MapPunctuate);
    for body in [
        json!({}),
        json!({"position": null, "itemList": []}),
        json!({"itemList": [{"itemId": 1, "count": 1}]}),
        json!({"markerTitle": "x", "position": null}),
    ] {
        let err = marker_fns::do_add_single(&map, auth.clone(), parse(body.clone()))
            .await
            .unwrap_err();
        assert_eq!(business_message(err), "点位坐标不能为空", "{body}");
    }
}

/// 坐标格式非法（不是「x,y」两个数字）：Java 不校验格式，但库列 NOT NULL 下
/// 这些请求要么以原样字符串落库成坏数据、要么在前端就被拦——按流文件要求
/// 显式拒绝（有意加固，需登记文档）。
#[tokio::test]
async fn marker_add_with_malformed_position_is_rejected_before_any_query() {
    let map = mock_map();
    let auth = stub_auth(11, SystemUserRole::MapPunctuate);
    for bad in [
        "",
        "   ",
        "abc",
        "1",
        "1,",
        ",2",
        "1,2,3",
        "a,b",
        "1;2",
        "NaN,1",
        "1,Infinity",
        "1,,2",
    ] {
        let err = marker_fns::do_add_single(
            &map,
            auth.clone(),
            parse(json!({"position": bad, "itemList": []})),
        )
        .await
        .unwrap_err();
        assert_eq!(business_message(err), "点位坐标格式不正确", "{bad}");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. DB 层 — 合法坐标落库 / 非法坐标零写入（GCS_TEST_DB 门控）
// ─────────────────────────────────────────────────────────────────────────────

/// `GCS_TEST_DB` 未设置时跳过；已设置时连库失败直接 panic（fail-closed）。
async fn test_db() -> Option<sea_orm::DatabaseConnection> {
    if std::env::var("GCS_TEST_DB").is_err() {
        eprintln!("skipped: set GCS_TEST_DB=1 with a reachable Postgres to run");
        return None;
    }
    let map = _database::connect_db_map()
        .await
        .expect("GCS_TEST_DB is set, but connect_db_map failed");
    Some(map.pg_conn)
}

async fn ensure_marker_table(db: &sea_orm::DatabaseConnection) {
    let schema = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await
        .expect("create schema");
    for entity_name in ["sys_user", "marker"] {
        let schema_builder = sea_orm::Schema::new(sea_orm::DbBackend::Postgres);
        let mut stmt = match entity_name {
            "marker" => schema_builder.create_table_from_entity(marker_model::Entity),
            _ => schema_builder.create_table_from_entity(sys_user_model::Entity),
        };
        stmt.if_not_exists();
        let sql = stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder);
        db.execute_unprepared(&sql)
            .await
            .expect("create table on the fly");
    }
    // 其他 DB 套件（api_db）以显式 id 播种 sys_user 而不推进序列；CI 的 DB
    // integration job 在同一个库里按字母序先跑 api_db，紧接其后的自增插入会撞
    // sys_user_pkey。这里把序列对齐到 max(id) + 1（marker 同理）。
    for table in ["sys_user", "marker"] {
        db.execute_unprepared(&format!(
            r#"SELECT setval(
                pg_get_serial_sequence('"{schema}"."{table}"', 'id'),
                COALESCE((SELECT MAX(id) FROM "{schema}"."{table}"), 0) + 1,
                false
            ) WHERE pg_get_serial_sequence('"{schema}"."{table}"', 'id') IS NOT NULL"#
        ))
        .await
        .expect("align the id sequence");
    }
}

/// 用例内部自清理：只删本用例以 `mkcreate_` 前缀创建的行（marker 按标题前缀
/// + creator_id，sys_user 按用户名前缀），不触碰其他 schema / 其他套件的数据。
const TITLE_PREFIX: &str = "mkcreate_";

async fn cleanup(db: &sea_orm::DatabaseConnection) {
    marker_model::Entity::delete_many()
        .filter(marker_model::Column::MarkerTitle.starts_with(TITLE_PREFIX))
        .exec(db)
        .await
        .expect("cleanup markers");
    sys_user_model::Entity::delete_many()
        .filter(sys_user_model::Column::Username.starts_with(TITLE_PREFIX))
        .exec(db)
        .await
        .expect("cleanup users");
}

#[tokio::test]
async fn marker_create_gates_position_against_real_db() {
    let Some(db) = test_db().await else {
        return;
    };
    ensure_marker_table(&db).await;
    cleanup(&db).await;

    let map = DatabaseConnectionMap {
        pg_conn: db.clone(),
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    };
    // marker.creator_id 对 sys_user 有外键：落一行真实用户，auth 用它的 id。
    let user_id = sys_user_model::Entity::insert(sys_user_model::ActiveModel {
        id: NotSet,
        version: Set(1),
        create_time: Set(chrono::Utc::now().naive_utc()),
        update_time: Set(None),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(format!("{TITLE_PREFIX}stub")),
        password: Set(
            _utils::bcrypt::generate_storage_password("mkcreate-test-password")
                .expect("hash test password"),
        ),
        nickname: Set(Some(TITLE_PREFIX.into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(SystemUserRole::MapPunctuate),
        access_policy: Set(None),
        remark: Set(None),
    })
    .exec(&db)
    .await
    .expect("seed user")
    .last_insert_id;
    let auth = stub_auth(user_id, SystemUserRole::MapPunctuate);

    let count = || async {
        marker_model::Entity::find()
            .filter(marker_model::Column::CreatorId.eq(user_id))
            .count(&db)
            .await
            .expect("count markers")
    };
    assert_eq!(count().await, 0, "precondition: no rows for this stub");

    // 修复前：空请求体会落一条 "0,0" 公开空点位；修复后：业务拒绝且零写入。
    let err = marker_fns::do_add_single(&map, auth.clone(), parse(json!({})))
        .await
        .unwrap_err();
    assert_eq!(business_message(err), "点位坐标不能为空");
    assert_eq!(count().await, 0, "rejected create must not write any row");

    // 坐标非法同样零写入
    let err = marker_fns::do_add_single(
        &map,
        auth.clone(),
        parse(json!({"markerTitle": "mkcreate_bad", "position": "not-a-point"})),
    )
    .await
    .unwrap_err();
    assert_eq!(business_message(err), "点位坐标格式不正确");
    assert_eq!(
        count().await,
        0,
        "malformed position must not write any row"
    );

    // 合法坐标（含 Python 回归套件的 "0,0" 形态）照常落库
    let ok = marker_fns::do_add_single(
        &map,
        auth.clone(),
        parse(json!({
            "markerTitle": "mkcreate_ok",
            "position": "0,0",
            "hiddenFlag": 0,
            "itemList": [],
        })),
    )
    .await
    .expect("valid create")
    .data
    .expect("new marker id");
    assert_eq!(count().await, 1, "valid create persists exactly one row");
    let row = marker_model::Entity::find_by_id(ok)
        .one(&db)
        .await
        .expect("load marker")
        .expect("marker row");
    assert_eq!(row.position, "0,0");
    assert_eq!(row.marker_title.as_deref(), Some("mkcreate_ok"));

    cleanup(&db).await;
    assert_eq!(count().await, 0, "cleanup removed the created row");
}
