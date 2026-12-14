//! m20261129_000001_oauth_client_details —— 新建 `oauth_client_details`
//! （Java Spring OAuth2 客户端表）。
//!
//! 背景：`/oauth/token` 现在要求**客户端鉴权**（对齐 Java
//! `clients.withClientDetails(clientDetailsServiceImpl)`），客户端凭据从这张表读取。
//! Rust 迁移此前从未建过它：与 Java 共用的线上库里表已存在（Java 侧所建），纯
//! Rust 的全新库则缺失。本迁移补上后者。
//!
//! - **幂等**：`CREATE TABLE IF NOT EXISTS`。线上库（表已存在）上是 no-op，只把本
//!   迁移记录为 applied——绝不对线上表做 ALTER / DROP。
//! - **DDL 即 Java 的 DDL**：列名 / 类型 / 可空性 / 默认值逐列照抄 Java PDManer
//!   模型（`java-genshin-map-cloud/database/pdmaner` 的 `oauth_client_details`
//!   实体）与 Java 实体 `OauthClientDetails`。全新库与线上库结构一致，库交回
//!   Java 也能直接用。
//! - **不进 baseline 的 `for_each_entity!` 清单**：baseline 已冻结（见 lib.rs
//!   「演进纪律」）；由 sea-orm 实体推导的 DDL 带不出 Java 的列默认值
//!   （`version DEFAULT 1`、`create_time DEFAULT now()` …），所以这里手写 DDL。
//!   实体列集合与本 DDL 的一致性由本文件的单元测试锁定（`init_db --check` 的
//!   漂移检测沿用 baseline 的 24 实体清单，不含本表；`--check` 会先跑
//!   `Migrator::up`，本迁移在那一刻把缺失的表建出来）。
//!
//! 本迁移**只建表、不播种**：客户端行是部署凭据，由运维用 SQL 写入（步骤见
//! `deploy/README.md`）；e2e / CI 用 `scripts/seed_oauth_client.py` 播种假凭据。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Java 的建表 DDL，`{schema}` 为占位符（由 [`create_table_sql`] 填入经
/// `default_schema()` 校验的 schema 名，与 `m20261001_000001` 的索引迁移同一
/// 套显式限定写法——未限定表名经 `search_path` 解析，显式限定不受其影响）。
/// 留成常量是为了让下方测试能直接对照 DDL 文本。
const CREATE_TABLE_DDL: &str = r#"CREATE TABLE IF NOT EXISTS "{schema}"."oauth_client_details" (
    "version"                 int8         NOT NULL DEFAULT 1,
    "id"                      bigserial    NOT NULL,
    "creator_id"              int8,
    "updater_id"              int8,
    "create_time"             timestamp    NOT NULL DEFAULT now(),
    "update_time"             timestamp    DEFAULT now(),
    "del_flag"                bool         NOT NULL DEFAULT false,
    "client_id"               varchar(256) NOT NULL,
    "client_secret"           varchar(256) NOT NULL,
    "scope"                   varchar(256),
    "authorized_grant_types"  varchar(256),
    "web_server_redirect_uri" varchar(256),
    "authorities"             varchar(256),
    "access_token_validity"   int4,
    "refresh_token_validity"  int4,
    "additional_information"  varchar(4096),
    "auto_approve"            varchar(256),
    PRIMARY KEY ("id")
)"#;

/// 把 schema 名填进 [`CREATE_TABLE_DDL`]。
fn create_table_sql(schema: &str) -> String {
    CREATE_TABLE_DDL.replace("{schema}", schema)
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        manager
            .get_connection()
            .execute_unprepared(&create_table_sql(&schema))
            .await?;
        Ok(())
    }

    /// 不回滚：在共享库上这张表由 Java 建立，行是运维写入的客户端凭据，
    /// 本迁移从未拥有它（`up` 对已存在的表本是 no-op）——删表会连带丢弃
    /// 凭据，让两个后端都无法登录。
    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use sea_orm_migration::sea_orm::{IdenStatic, Iterable};

    use super::{CREATE_TABLE_DDL, create_table_sql};
    use _database::models::system::oauth_client_details;

    /// Java PDManer 模型的 17 列（列序即模型字段序）。
    const JAVA_COLUMNS: [&str; 17] = [
        "version",
        "id",
        "creator_id",
        "updater_id",
        "create_time",
        "update_time",
        "del_flag",
        "client_id",
        "client_secret",
        "scope",
        "authorized_grant_types",
        "web_server_redirect_uri",
        "authorities",
        "access_token_validity",
        "refresh_token_validity",
        "additional_information",
        "auto_approve",
    ];

    /// DDL 里逐列声明的列名：每个列定义行以带引号的列名开头；`PRIMARY KEY`
    /// 行不以引号开头，自然被排除。
    fn ddl_columns(sql: &str) -> BTreeSet<String> {
        sql.lines()
            .filter_map(|line| line.trim().strip_prefix('"'))
            .filter_map(|rest| rest.split('"').next())
            .map(str::to_owned)
            .collect()
    }

    /// 实体的真实 DB 列名（`Column` 枚举 → snake_case 列名，与 `init_db --check`
    /// 的漂移检测同一取法）。
    fn entity_columns() -> BTreeSet<String> {
        oauth_client_details::Column::iter()
            .map(|c| c.as_str().to_owned())
            .collect()
    }

    /// 折叠所有空白为单个空格，让类型断言不依赖 DDL 的对齐排版。
    fn squeeze(text: &str) -> String {
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// 手写 DDL 与实体是两份清单（见文件头），本测试是它们之间的漂移检测：
    /// 列集合必须完全一致，否则 sea-orm 按 `ClientAuthRow` 投影生成的 SELECT 会
    /// 在全新库上缺列。同时对照 Java PDManer 模型的 17 列。
    #[test]
    fn ddl_columns_match_entity_and_java_model() {
        let ddl = ddl_columns(&create_table_sql("genshin_map"));
        let entity = entity_columns();
        assert_eq!(ddl, entity, "DDL 与实体的列集合漂移");
        assert_eq!(ddl, JAVA_COLUMNS.into_iter().map(str::to_owned).collect());
    }

    /// 与 Java DDL 逐列对照类型 / 可空性 / 默认值（照抄 PDManer 模型，防止
    /// 「顺手改成 sea-orm 惯用类型」让全新库与线上库结构分叉）。
    #[test]
    fn ddl_definitions_match_java_pdmaner_model() {
        let sql = squeeze(&create_table_sql("genshin_map"));
        for fragment in [
            r#""version" int8 NOT NULL DEFAULT 1,"#,
            r#""id" bigserial NOT NULL,"#,
            r#""creator_id" int8,"#,
            r#""updater_id" int8,"#,
            r#""create_time" timestamp NOT NULL DEFAULT now(),"#,
            r#""update_time" timestamp DEFAULT now(),"#,
            r#""del_flag" bool NOT NULL DEFAULT false,"#,
            r#""client_id" varchar(256) NOT NULL,"#,
            r#""client_secret" varchar(256) NOT NULL,"#,
            r#""scope" varchar(256),"#,
            r#""authorized_grant_types" varchar(256),"#,
            r#""web_server_redirect_uri" varchar(256),"#,
            r#""authorities" varchar(256),"#,
            r#""access_token_validity" int4,"#,
            r#""refresh_token_validity" int4,"#,
            r#""additional_information" varchar(4096),"#,
            r#""auto_approve" varchar(256),"#,
            r#"PRIMARY KEY ("id")"#,
        ] {
            assert!(
                sql.contains(&squeeze(fragment)),
                "DDL 缺少 `{}`；实际：\n{sql}",
                squeeze(fragment)
            );
        }
    }

    /// 幂等 + 显式 schema 限定：线上库（表已存在）上必须是 no-op，且不受连接
    /// `search_path` 影响。
    #[test]
    fn ddl_is_idempotent_and_schema_qualified() {
        assert!(
            CREATE_TABLE_DDL
                .starts_with(r#"CREATE TABLE IF NOT EXISTS "{schema}"."oauth_client_details""#)
        );
        // 占位符恰好一处，替换后不残留。
        assert_eq!(CREATE_TABLE_DDL.matches("{schema}").count(), 1);
        let sql = create_table_sql("genshin_map");
        assert!(!sql.contains("{schema}"));
        assert!(
            sql.starts_with(r#"CREATE TABLE IF NOT EXISTS "genshin_map"."oauth_client_details""#)
        );
    }
}
