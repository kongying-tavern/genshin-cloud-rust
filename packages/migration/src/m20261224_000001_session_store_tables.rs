//! m20261224_000001_session_store_tables —— `SESSION_STORE=pg` 的三张表。
//!
//! 背景：鉴权会话（access / refresh jti）的服务端状态此前只在 Redis；引入
//! `TokenStore` 端口后可以用 Kirino 的 PostgreSQL 会话 / 单次凭证存储承载。
//! Kirino 的 `DbSessionStore` **读写 `rbac_sessions` 但不建它**（它的
//! `ensure_schema` 只建版本锚点表 `kirino_subject_versions`），设计上由宿主的
//! 迁移建表，这样应用角色不必持有 DDL 权限。本迁移就是那份宿主 DDL（文本定义在
//! `_database::token_store::SESSION_TABLES_DDL`，运行期预热 `ensure_session_tables`
//! 在缺表时复用同一份——迁移已建表时它只探测，不发 DDL）：
//!
//! - **幂等**：全部 `IF NOT EXISTS`。Kirino 自带的 `ensure_schema`（咨询锁预热）
//!   在表已存在时是 no-op，两条路径互不冲突。
//! - **DDL 即 Kirino 的契约**：`rbac_sessions` / `kirino_subject_versions` 逐列
//!   照抄 `kirino::database::db_session` 与其 `pg_test_support::setup_schema`；
//!   `oauth_refresh_tokens` 照抄 `DbConsumableStore::ensure_schema`（表名经
//!   `with_table` 指定，不与 Kirino 自带的 `kirino_consumables` 混用）。列集合
//!   由本文件的单元测试锁定。
//! - **显式 schema 限定**：与 `m20261129_000001` 同一套写法；Kirino 的 SQL
//!   用裸表名，经连接的 `search_path` 解析到同一 schema。
//! - **`down` 真删表**：与 `oauth_client_details`（行是运维写入的凭据，down 有意
//!   不删）不同，会话行是可再生的状态——`down` 显式撤销本迁移就等于接受全员
//!   重新登录；迁移链测试要求每条迁移都能撤销，生产从不跑 `down`。
//! - **不进 baseline 的 `for_each_entity!` 清单**：baseline 已冻结，且这三张表
//!   没有对应的 sea-orm 实体（访问全部经 Kirino 的存储 API）。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// 三张表的 DDL 与 `ddl_for` 定义在 `_database::token_store`——迁移与运行期预热
/// （`_database::token_store::ensure_session_tables`）必须共用同一份 DDL。这里
/// 原名重导出，便于下方单元测试与 `session_store_db` 测试按迁移侧的名字引用。
pub use _database::token_store::{SESSION_TABLES_DDL as TABLES_DDL, session_tables_ddl as ddl_for};

/// `down` 的删表顺序（三张表之间没有外键，顺序只为可读）。
const DOWN_ORDER: [&str; 3] = [
    "oauth_refresh_tokens",
    "kirino_subject_versions",
    "rbac_sessions",
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        let conn = manager.get_connection();
        // 逐条执行：每条 DDL 独立 prepared，某条失败时错误信息能定位到语句。
        for statement in ddl_for(&schema)
            .split(';')
            .map(str::trim)
            .filter(|statement| !statement.is_empty())
        {
            conn.execute_unprepared(statement).await?;
        }
        Ok(())
    }

    /// 撤销 = 删掉三张表（在线会话随之失效，用户重新登录）。顺序无关：三张表
    /// 之间没有外键。
    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        let conn = manager.get_connection();
        for table in DOWN_ORDER {
            conn.execute_unprepared(&format!(
                r#"DROP TABLE IF EXISTS "{schema}"."{table}" CASCADE"#
            ))
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{TABLES_DDL, ddl_for};

    /// 折叠所有空白为单个空格，让断言不依赖 DDL 的对齐排版。
    fn squeeze(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// 列出某张表 DDL 里逐列声明的列名：每个列定义行以带引号的列名开头；
    /// `PRIMARY KEY` 行不以引号开头，自然被排除。
    fn columns(ddl: &str, table: &str) -> Vec<String> {
        let start = ddl.find(&format!("\"{table}\" (")).expect("table in ddl");
        let body = &ddl[start..];
        let end = body.find("PRIMARY KEY").expect("primary key");
        body[..end]
            .lines()
            .skip(1)
            .filter_map(|line| line.trim().strip_prefix('\"'))
            .filter_map(|rest| rest.split('\"').next())
            .map(str::to_owned)
            .collect()
    }

    /// `rbac_sessions` 的列集合 = Kirino `DbSessionStore` 读写的列
    /// （SELECT 列表 + INSERT 列表 + `update_roles` 的 `updated_at`）。
    #[test]
    fn rbac_sessions_matches_kirino_session_row() {
        let ddl = ddl_for("genshin_map");
        assert_eq!(
            columns(&ddl, "rbac_sessions"),
            vec![
                "id",
                "subject_id",
                "active_roles",
                "context",
                "version",
                "expires_at",
                "created_at",
                "updated_at",
            ]
        );
        assert!(squeeze(&ddl).contains("\"active_roles\" jsonb NOT NULL"));
        assert!(squeeze(&ddl).contains("\"context\" jsonb,"));
    }

    /// 版本锚点表与 refresh 单次凭证表的列集合 = Kirino 两份 `ensure_schema`
    /// 各自建的形状（锚点：subject_id / version / updated_at；凭证：
    /// fingerprint / payload / expires_at(BIGINT) / created_at）。
    #[test]
    fn anchor_and_refresh_tables_match_kirino_ddl() {
        let ddl = ddl_for("genshin_map");
        assert_eq!(
            columns(&ddl, "kirino_subject_versions"),
            vec!["subject_id", "version", "updated_at"]
        );
        assert_eq!(
            columns(&ddl, "oauth_refresh_tokens"),
            vec!["fingerprint", "payload", "expires_at", "created_at"]
        );
        assert!(squeeze(&ddl).contains("\"expires_at\" int8 NOT NULL, \"created_at\" timestamptz"));
    }

    /// DDL 原文逐条语句都必须以 SQL 关键字开头：`contains` 式断言查不出「语句前面
    /// 多了个引号」这类语法错误（CI 真库上曾因 `r#""CREATE ...` 直接语法报错）。
    #[test]
    fn every_statement_starts_with_a_keyword() {
        let ddl = ddl_for("demo");
        assert!(
            ddl.starts_with("CREATE TABLE IF NOT EXISTS \"demo\".\"rbac_sessions\" ("),
            "first statement must be the rbac_sessions CREATE TABLE: {ddl}"
        );
        for statement in ddl.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            assert!(
                statement.starts_with("CREATE TABLE IF NOT EXISTS \"demo\".\"")
                    || statement.starts_with("CREATE INDEX IF NOT EXISTS \""),
                "statement does not start with a keyword: {statement}"
            );
            assert!(
                !statement.ends_with('"'),
                "statement must not end with a stray quote: {statement}"
            );
        }
    }

    /// `down` 删的恰好是 `up` 建的三张表——迁移链测试要求每条迁移可撤销。
    #[test]
    fn down_drops_exactly_the_tables_up_creates() {
        let ddl = squeeze(&ddl_for("demo"));
        for table in super::DOWN_ORDER {
            assert!(
                ddl.contains(&format!(
                    "CREATE TABLE IF NOT EXISTS \"demo\".\"{table}\" ("
                )),
                "down drops {table} but up does not create it",
            );
        }
        assert_eq!(
            super::DOWN_ORDER.len(),
            ddl.matches("CREATE TABLE IF NOT EXISTS").count()
        );
    }

    /// 所有表名都带 schema 限定，且 placeholder 在无 schema 时不残留。
    #[test]
    fn every_table_is_schema_qualified() {
        let ddl = ddl_for("demo");
        assert!(!ddl.contains("{schema}"));
        for table in [
            "rbac_sessions",
            "kirino_subject_versions",
            "oauth_refresh_tokens",
        ] {
            assert!(
                ddl.contains(&format!("\"demo\".\"{table}\"")),
                "{table} must be schema-qualified"
            );
        }
        // 3 张表 + 3 个索引，每个名字都限定一次。
        assert_eq!(TABLES_DDL.matches("{schema}").count(), 6);
    }
}
