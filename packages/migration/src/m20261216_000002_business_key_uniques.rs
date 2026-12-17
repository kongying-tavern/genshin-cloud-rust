//! m20261216_000002_business_key_uniques —— 业务键的部分唯一索引。
//!
//! 第九轮盲审（round-9 P2 / C2-P2-04）：`tag.tag`、`item_type_link`、
//! `item_area_public`、`tag_type_link` 都没有唯一约束，而写入端是「先查后插」
//! 且**在事务外**——并发创建同名标签会产生两行，之后按名操作（`get_single` /
//! `delete_by_name` / `update_by_name` / `icon_id_by_tag`）只命中任意一行，
//! 另一行变成永久孤儿。
//!
//! 与 `m20261215_000001` 的做法一致：部分唯一索引（`WHERE del_flag = false`），
//! 允许软删后重建同名行。建索引前先按「保留最新一行、其余软删」清理历史重复，
//! 否则在存量库上 `CREATE UNIQUE INDEX` 会失败并阻断整条迁移链。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// (索引名, 表, 列, 唯一键表达式) —— 建索引前的去重语句由 `dedupe_sql` 生成。
const UNIQUES: &[(&str, &str, &str, &str)] = &[
    ("uq_tag_tag_live", "tag", r#"("tag")"#, r#""tag""#),
    (
        "uq_item_type_link_live",
        "item_type_link",
        r#"("item_id", "type_id")"#,
        r#""item_id", "type_id""#,
    ),
    // `item_area_public` 是「该物品对所有地区公开」的标记表，只有 item_id 一列
    // （没有 area_id），唯一键就是物品本身。
    (
        "uq_item_area_public_live",
        "item_area_public",
        r#"("item_id")"#,
        r#""item_id""#,
    ),
    (
        "uq_tag_type_link_live",
        "tag_type_link",
        r#"("tag_name", "type_id")"#,
        r#""tag_name", "type_id""#,
    ),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        for (name, table, columns, key) in UNIQUES {
            // 1) 先软删历史重复：每组保留 update_time / id 最大的那一行。
            //    幂等——没有重复时什么也不做。
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    r#"UPDATE "{schema}"."{table}" SET "del_flag" = true
                       WHERE "del_flag" = false AND "id" NOT IN (
                           SELECT keep_id FROM (
                               SELECT max("id") AS keep_id
                               FROM "{schema}"."{table}"
                               WHERE "del_flag" = false
                               GROUP BY {key}
                           ) AS keepers
                       )"#
                ))
                .await?;
            // 2) 再建部分唯一索引（IF NOT EXISTS：重复执行是 no-op）。
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    r#"CREATE UNIQUE INDEX IF NOT EXISTS "{name}"
                       ON "{schema}"."{table}" {columns}
                       WHERE "del_flag" = false"#
                ))
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        for (name, _, _, _) in UNIQUES {
            manager
                .get_connection()
                .execute_unprepared(&format!(r#"DROP INDEX IF EXISTS "{schema}"."{name}""#))
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::UNIQUES;

    /// round-10 N-22：000001 的 `DEFERRED_UNIQUE_INDEXES` 与本迁移的 `UNIQUES`
    /// 是手写两份名单——两者必须逐项相同，否则改错一个名字要到真库才暴露
    ///（000001 会重新抢建、或 000002 建了却没被 `init_db --check` 认）。
    #[test]
    fn deferred_list_matches_the_indexes_defined_here() {
        use crate::DEFERRED_UNIQUE_INDEXES;

        let mut ours: Vec<&str> = UNIQUES.iter().map(|(name, _, _, _)| *name).collect();
        let mut deferred: Vec<&str> = DEFERRED_UNIQUE_INDEXES.to_vec();
        ours.sort_unstable();
        deferred.sort_unstable();
        assert_eq!(ours, deferred);
    }

    #[test]
    fn every_business_key_gets_a_partial_unique_index() {
        assert_eq!(UNIQUES.len(), 4);
        for (name, table, columns, key) in UNIQUES {
            assert!(name.starts_with("uq_"), "{name}");
            assert!(
                columns.starts_with('(') && columns.ends_with(')'),
                "{columns}"
            );
            assert!(!key.is_empty(), "{table} needs a dedupe key");
        }
    }

    /// 索引列必须真的存在于对应实体上——`item_area_public` 只有 `item_id`
    /// （没有 `area_id`），写错列名会在真实迁移时以 `column does not exist`
    /// 阻断整条链（第九轮已发生过一次）。
    #[test]
    fn indexed_columns_exist_on_their_entities() {
        use sea_orm_migration::sea_orm::{EntityTrait, Schema};

        /// 从实体生成的建表语句里取列名集合——与迁移真正执行的 DDL 同源，
        /// 因此「实体没有这一列」一定会在这里被抓住。
        fn columns_of<E: EntityTrait>() -> Vec<String> {
            let stmt = Schema::new(sea_orm_migration::sea_orm::DbBackend::Postgres)
                .create_table_from_entity(E::default());
            stmt.get_columns()
                .iter()
                .map(|col| col.get_column_name().to_string())
                .collect()
        }

        for (name, table, columns, _) in UNIQUES {
            let cols: Vec<&str> = columns
                .trim_matches(|c| c == '(' || c == ')')
                .split(',')
                .map(|col| col.trim().trim_matches('"'))
                .collect();
            for col in cols {
                let present = match *table {
                    "tag" => columns_of::<_database::models::tag::tag::Entity>()
                        .iter()
                        .any(|name| name == col),
                    "item_type_link" => {
                        columns_of::<_database::models::item::item_type_link::Entity>()
                            .iter()
                            .any(|name| name == col)
                    },
                    "item_area_public" => {
                        columns_of::<_database::models::area::item_area_public::Entity>()
                            .iter()
                            .any(|name| name == col)
                    },
                    "tag_type_link" => {
                        columns_of::<_database::models::tag::tag_type_link::Entity>()
                            .iter()
                            .any(|name| name == col)
                    },
                    other => panic!("unexpected table in {name}: {other}"),
                };
                assert!(present, "{table}.{col} does not exist ({name})");
            }
        }
    }
}
