//! DB-backed integration test for the `/oauth/token` **client authentication**
//! (`_functions::functions::system::oauth::{authenticate_oauth_client,
//! load_oauth_client}`) — the DB harness follows `user_db_test.rs`.
//!
//! Gated on the `GCS_TEST_DB` env var: the CI `DB integration` job sets
//! `GCS_TEST_DB=1` (and `GCS_TEST_REDIS=1`) and provisions Postgres + Redis.
//! When `GCS_TEST_DB` is set, Postgres connection failures fail closed (panic);
//! when unset, this test skips cleanly so `cargo test --workspace` stays green
//! without a database.
//!
//! What it verifies against a live Postgres:
//!   1. The `oauth_client_details` entity produces executable DDL
//!      (`Schema::create_table_from_entity`) and its `ClientAuthRow` projection
//!      reads back exactly the three columns the client check needs.
//!   2. `authenticate_oauth_client` matches Java Spring OAuth2 semantics:
//!      `{noop}` and `{bcrypt}` secrets verify, wrong / unprefixed /
//!      unknown-prefix secrets fail, soft-deleted rows count as "no such client"
//!      (Java `@TableLogic`), client ids are matched case-sensitively.
//!   3. `authorized_grant_types` gates grants (`validateGrantType`).
//!   4. A failing lookup (the table not visible to the connection) is an error —
//!      fail closed, never a silent pass — so a missing table means "nobody can
//!      log in", not "everybody can".
//!
//! 与其它 `*_db` 套件不同，本测试**不 DROP 任何表**：客户端表是登录入口的
//! 依赖，而迁移一旦被记录为 applied 就不会再把表建回来——在共享的 dev 库上
//! DROP 它等于让所有人登出且无法自愈。这里只 `CREATE TABLE IF NOT EXISTS`，
//! 只写、只删带 `parityb_` 前缀的行，库里已有的客户端行原样保留。
//!
//! 「查询失败」分支用一个 `search_path` 指向不存在 schema 的第二条连接来
//! 触发（表对该连接不可见），不靠删表模拟。

use std::sync::Arc;

use sea_orm::{ConnectionTrait, EntityTrait, Schema, sea_query::TableCreateStatement};
use tokio::sync::OnceCell;

use _database::DatabaseConnectionMap;
use _database::models::system::oauth_client_details;
use _functions::functions::system::oauth::{
    ClientCredentials, ClientCredentialsChannel, OauthClientAuthError, authenticate_oauth_client,
    load_oauth_client,
};

/// 自持连接映射：本 binary 只构建一次，**不写 `DB_CONN` 全局单例**。
/// `GCS_TEST_DB` 已设置时连库失败直接 panic（fail-closed），不再静默跳过。
static MAP: OnceCell<Arc<DatabaseConnectionMap>> = OnceCell::const_new();

/// 本测试创建的客户端行统一前缀（不与库中已有客户端 / 其它套件的数据碰撞）。
const ROW_PREFIX: &str = "parityb_";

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

/// 表不存在时按实体 DDL 建出来（`IF NOT EXISTS`，绝不删重建）。实体推导的 DDL
/// 与迁移 `m20261129_000001_oauth_client_details` 手写的 Java DDL 列集合一致
/// （迁移文件的单元测试锁定），类型同族（bigint / integer / varchar /
/// timestamp / bool）。
async fn ensure_table(db: &sea_orm::DatabaseConnection) -> anyhow::Result<()> {
    let schema = _database::default_schema();
    db.execute_unprepared(&format!(r#"CREATE SCHEMA IF NOT EXISTS "{schema}""#))
        .await?;

    let schema = Schema::new(sea_orm::DbBackend::Postgres);
    let stmt: TableCreateStatement = schema.create_table_from_entity(oauth_client_details::Entity);
    let sql = stmt.to_string(sea_orm::sea_query::PostgresQueryBuilder);
    let sql = sql.replacen("CREATE TABLE", "CREATE TABLE IF NOT EXISTS", 1);
    db.execute_unprepared(&sql).await?;
    Ok(())
}

/// 清掉本测试遗留的行（开头与结尾各调一次；`LIKE` 里的下划线已转义，只匹配
/// 带前缀的 client_id）。返回删除的行数。
async fn delete_prefixed_rows(db: &sea_orm::DatabaseConnection) -> anyhow::Result<u64> {
    let schema = _database::default_schema();
    let result = db
        .execute_unprepared(&format!(
            r#"DELETE FROM "{schema}"."oauth_client_details" WHERE client_id LIKE 'parityb\_%'"#
        ))
        .await?;
    Ok(result.rows_affected())
}

/// 第二条连接：`search_path` 指向一个不存在的 schema，于是
/// `oauth_client_details` 对它「不存在」。用来在不删表的前提下触发查询失败。
async fn connection_without_client_table() -> anyhow::Result<DatabaseConnectionMap> {
    let db_port = std::env::var("DB_PORT")
        .ok()
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(5432);
    let url = format!(
        "postgres://{}:{}@{}:{}/{}",
        _database::encode_url_component(
            &std::env::var("DB_USERNAME").unwrap_or_else(|_| "genshin_map".into())
        ),
        _database::encode_url_component(&std::env::var("DB_PASSWORD").unwrap_or_default()),
        // 与 `_database::connect_db_map` 同一缺省主机（`localhost` 在 Windows 上
        // 先解析成 `::1`，而本机 Docker 发布的端口只监听 IPv4）。
        std::env::var("DB_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
        db_port,
        _database::encode_url_component(
            &std::env::var("DB_DATABASE").unwrap_or_else(|_| "genshin_map".into())
        ),
    );
    let mut options = sea_orm::ConnectOptions::new(url);
    options.set_schema_search_path("parity_b_auth_schema_that_does_not_exist");
    let pg_conn = sea_orm::Database::connect(options).await?;
    Ok(DatabaseConnectionMap {
        pg_conn,
        minio_conn: None,
        token_store: _database::unconfigured_token_store(),
    })
}

/// 直接经实体插入一行客户端。`deleted = true` 用于软删行（`before_save` 在
/// insert 时不改写 `del_flag`）。
async fn insert_client(
    db: &sea_orm::DatabaseConnection,
    client_id: &str,
    client_secret: &str,
    authorized_grant_types: Option<&str>,
    deleted: bool,
) -> anyhow::Result<i64> {
    use sea_orm::ActiveValue::Set;

    assert!(
        client_id.starts_with(ROW_PREFIX),
        "test rows must be prefixed"
    );
    let now = chrono::Utc::now().naive_utc();
    let am = oauth_client_details::ActiveModel {
        version: Set(1),
        id: sea_orm::ActiveValue::NotSet,
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(deleted),
        client_id: Set(client_id.to_owned()),
        client_secret: Set(client_secret.to_owned()),
        scope: Set(Some("all".to_owned())),
        authorized_grant_types: Set(authorized_grant_types.map(str::to_owned)),
        web_server_redirect_uri: Set(None),
        authorities: Set(None),
        access_token_validity: Set(None),
        refresh_token_validity: Set(None),
        additional_information: Set(None),
        auto_approve: Set(None),
    };
    let res = oauth_client_details::Entity::insert(am).exec(db).await?;
    Ok(res.last_insert_id)
}

/// 插入一行**未删除**的测试客户端，失败即 panic（带 client_id 定位）。
async fn insert_live(
    db: &sea_orm::DatabaseConnection,
    id: &str,
    secret: &str,
    grants: Option<&str>,
) {
    insert_client(db, id, secret, grants, false)
        .await
        .unwrap_or_else(|e| panic!("insert {id}: {e}"));
}

fn basic(client_id: &str, client_secret: &str) -> ClientCredentials {
    ClientCredentials {
        client_id: client_id.to_owned(),
        client_secret: client_secret.to_owned(),
        channel: ClientCredentialsChannel::Basic,
    }
}

/// 公开的 bcrypt 测试向量（`bcrypt` crate 自带用例，cost 4），明文 `password`。
const BCRYPT_HASH_OF_PASSWORD: &str =
    "$2a$04$UuTkLRZZ6QofpDOlMz32MuuxEHA43WOemOYHPz6.SjsVsyO1tDU96";

/// 显然是假值的测试密钥（敏感信息红线：真实凭据不入库）。
const TEST_SECRET: &str = "test-secret";

#[tokio::test]
async fn oauth_client_authentication_reads_oauth_client_details() {
    let Some(map) = map().await else {
        return;
    };
    let db = &map.pg_conn;
    ensure_table(db).await.expect("ensure oauth_client_details");
    delete_prefixed_rows(db)
        .await
        .expect("clear leftover test rows");

    let noop_stored = format!("{{noop}}{TEST_SECRET}");
    let bcrypt_stored = format!("{{bcrypt}}{BCRYPT_HASH_OF_PASSWORD}");
    insert_live(
        db,
        "parityb_noop",
        &noop_stored,
        Some("client_credentials,password,refresh_token"),
    )
    .await;
    insert_live(
        db,
        "parityb_bcrypt",
        &bcrypt_stored,
        Some("password,refresh_token"),
    )
    .await;
    insert_live(
        db,
        "parityb_restricted",
        &noop_stored,
        Some("refresh_token"),
    )
    .await;
    insert_live(db, "parityb_legacy", TEST_SECRET, None).await;
    insert_client(db, "parityb_deleted", &noop_stored, None, true)
        .await
        .expect("insert soft-deleted client");

    // ── 1. 投影只取四列，值原样读回 ───────────────────────────────────────
    let row = load_oauth_client(map, "parityb_noop")
        .await
        .expect("lookup succeeds")
        .expect("row exists");
    assert_eq!(row.client_id, "parityb_noop");
    assert_eq!(row.client_secret, noop_stored);
    assert_eq!(row.scope.as_deref(), Some("all"));
    assert_eq!(
        row.authorized_grant_types.as_deref(),
        Some("client_credentials,password,refresh_token")
    );
    assert!(
        load_oauth_client(map, "no_such_client")
            .await
            .expect("lookup succeeds")
            .is_none(),
        "unknown client must be `None`, not an error"
    );

    // ── 2. 密钥校验（Spring 委托式 PasswordEncoder 语义）────────────────
    let client = authenticate_oauth_client(map, &basic("parityb_noop", TEST_SECRET))
        .await
        .expect("{noop} client with the right secret authenticates");
    assert_eq!(client.client_id, "parityb_noop");

    let client = authenticate_oauth_client(map, &basic("parityb_bcrypt", "password"))
        .await
        .expect("{bcrypt} client with the right secret authenticates");
    assert_eq!(client.client_id, "parityb_bcrypt");

    for (client_id, secret, why) in [
        ("parityb_noop", "wrong-secret", "wrong {noop} secret"),
        ("parityb_bcrypt", "wrong", "wrong {bcrypt} secret"),
        // 无前缀的存储值：Spring 在此抛 IllegalArgumentException（500），
        // 本仓库判为无效客户端（fail-closed）。
        ("parityb_legacy", TEST_SECRET, "unprefixed stored secret"),
    ] {
        let err = authenticate_oauth_client(map, &basic(client_id, secret))
            .await
            .expect_err(why);
        assert!(
            matches!(err, OauthClientAuthError::InvalidCredentials),
            "{why}: {err:?}"
        );
    }

    // 不存在的客户端单独判定：路由层据此给参数通道不同的文案（Java
    // `客户端不存在` vs `Bad client credentials`），所以两者必须是不同变体。
    let err = authenticate_oauth_client(map, &basic("no_such_client", TEST_SECRET))
        .await
        .expect_err("unknown client");
    assert!(
        matches!(err, OauthClientAuthError::UnknownClient),
        "unknown client: {err:?}"
    );

    // client_id 按字节精确匹配：大小写不同或带空白的都不是那一行（Java
    // `selectOne(eq(client_id))` 同样是精确比较，查不到即「客户端不存在」）。
    for (client_id, why) in [
        ("PARITYB_NOOP", "client id is case-sensitive"),
        (" parityb_noop ", "client id is matched exactly"),
    ] {
        let err = authenticate_oauth_client(map, &basic(client_id, TEST_SECRET))
            .await
            .expect_err(why);
        assert!(
            matches!(err, OauthClientAuthError::UnknownClient),
            "{why}: {err:?}"
        );
    }

    // 软删除的行 = 客户端不存在（Java `BaseEntity.delFlag` 的 `@TableLogic`，
    // 查出来是零行——与未知 client_id 同一变体）。
    let err = authenticate_oauth_client(map, &basic("parityb_deleted", TEST_SECRET))
        .await
        .expect_err("soft-deleted client must not authenticate");
    assert!(matches!(err, OauthClientAuthError::UnknownClient));

    // ── 3. grant 授权列表 ────────────────────────────────────────────────
    let restricted = authenticate_oauth_client(map, &basic("parityb_restricted", TEST_SECRET))
        .await
        .expect("restricted client authenticates");
    assert_eq!(restricted.authorize_grant("refresh_token"), Ok(()));
    assert_eq!(
        restricted.authorize_grant("client_credentials"),
        Err("Unauthorized grant type: client_credentials".to_owned())
    );
    // NULL = 未配置 = 拒绝一切 grant（fail-closed；Java 对 NULL 行发不出 token）。
    insert_live(db, "parityb_unconfigured", &noop_stored, None).await;
    let unconfigured = authenticate_oauth_client(map, &basic("parityb_unconfigured", TEST_SECRET))
        .await
        .expect("credentials still authenticate");
    for grant in ["password", "refresh_token", "client_credentials"] {
        assert_eq!(
            unconfigured.authorize_grant(grant),
            Err(format!("Unauthorized grant type: {grant}"))
        );
    }

    // ── 4. 查询失败必须上抛（fail-closed），绝不能退化成「通过」或「不存在」──
    // 表对连接不可见（search_path 指向不存在的 schema）→ 报错而非放行。
    let blinded = connection_without_client_table()
        .await
        .expect("open the blinded connection");
    let err = authenticate_oauth_client(&blinded, &basic("parityb_noop", TEST_SECRET))
        .await
        .expect_err("lookup against an invisible table must fail");
    match err {
        OauthClientAuthError::Lookup(err) => {
            // 原始 `DbErr` 留在错误链上（只进服务端日志）。
            assert!(
                err.chain()
                    .any(|cause| cause.downcast_ref::<sea_orm::DbErr>().is_some()),
                "lookup error must carry the DbErr: {err:#}"
            );
        },
        other => panic!("expected a Lookup failure, got {other:?}"),
    }
    assert!(load_oauth_client(&blinded, "parityb_noop").await.is_err());

    // 收尾：只删本测试的行，表本身与库里原有的客户端行保持不动。
    let removed = delete_prefixed_rows(db).await.expect("clean up test rows");
    assert!(
        removed >= 6,
        "expected to remove the six prefixed rows, removed {removed}"
    );
}
