//! m20261215_000001_align_constraints —— 对齐共享库约束基线 + 关键业务唯一索引。
//!
//! 背景（盲测 B-04）：线上共享库（Java 建立）没有任何外键/唯一约束，而 sea-orm
//! 实体 Relation 让 baseline 在全新 Rust 库上生成了 62 条 `fk-*` 外键；`init_db
//! --check` 只比列集合，无法发现这种结构分叉。本迁移：
//! 1. 幂等删除 baseline 推导出的 62 条外键（共享库为 no-op），让全新 Rust 库与
//!    共享库的约束基线一致；应用层已按软删/可见性模型自行维护引用完整性。
//! 2. 为并发下靠应用层「先查后插」保护的业务键补部分唯一索引（仅未软删行）。
//!    线上数据经核无重复值；唯一索引在并发写入时兜底，避免重复账号/邀请/
//!    存档槽位。`del_flag = false` 的部分条件保留软删后可重建的业务语义。
//!
//! 不修改冻结的 baseline（见 lib.rs 演进纪律）；全部语句幂等。

use sea_orm_migration::prelude::*;

/// baseline 由 sea-orm Relation 推导出的全部外键约束（表, 约束名）。
const INFERRED_FOREIGN_KEYS: &[(&str, &str)] = &[
    ("area", "fk-area-creator_id"),
    ("area", "fk-area-updater_id"),
    ("history", "fk-history-creator_id"),
    ("history", "fk-history-updater_id"),
    ("icon_type_link", "fk-icon_type_link-creator_id"),
    ("icon_type_link", "fk-icon_type_link-icon_id"),
    ("icon_type_link", "fk-icon_type_link-type_id"),
    ("icon_type_link", "fk-icon_type_link-updater_id"),
    ("icon_type", "fk-icon_type-creator_id"),
    ("icon_type", "fk-icon_type-updater_id"),
    ("icon", "fk-icon-creator_id"),
    ("icon", "fk-icon-updater_id"),
    ("item_area_public", "fk-item_area_public-creator_id"),
    ("item_area_public", "fk-item_area_public-item_id"),
    ("item_area_public", "fk-item_area_public-updater_id"),
    ("item_type_link", "fk-item_type_link-creator_id"),
    ("item_type_link", "fk-item_type_link-item_id"),
    ("item_type_link", "fk-item_type_link-type_id"),
    ("item_type_link", "fk-item_type_link-updater_id"),
    ("item_type", "fk-item_type-creator_id"),
    ("item_type", "fk-item_type-updater_id"),
    ("item", "fk-item-area_id"),
    ("item", "fk-item-creator_id"),
    ("item", "fk-item-updater_id"),
    ("marker_item_link", "fk-marker_item_link-creator_id"),
    ("marker_item_link", "fk-marker_item_link-item_id"),
    ("marker_item_link", "fk-marker_item_link-marker_id"),
    ("marker_item_link", "fk-marker_item_link-updater_id"),
    ("marker_linkage", "fk-marker_linkage-creator_id"),
    ("marker_linkage", "fk-marker_linkage-from_id"),
    ("marker_linkage", "fk-marker_linkage-to_id"),
    ("marker_linkage", "fk-marker_linkage-updater_id"),
    ("marker_punctuate", "fk-marker_punctuate-author"),
    ("marker_punctuate", "fk-marker_punctuate-creator_id"),
    ("marker_punctuate", "fk-marker_punctuate-updater_id"),
    ("marker", "fk-marker-creator_id"),
    ("marker", "fk-marker-updater_id"),
    ("notice", "fk-notice-creator_id"),
    ("notice", "fk-notice-updater_id"),
    ("route", "fk-route-creator_id"),
    ("route", "fk-route-updater_id"),
    ("score_stat", "fk-score_stat-creator_id"),
    ("score_stat", "fk-score_stat-updater_id"),
    ("sys_action_log", "fk-sys_action_log-creator_id"),
    ("sys_action_log", "fk-sys_action_log-updater_id"),
    ("sys_action_log", "fk-sys_action_log-user_id"),
    ("sys_user_archive", "fk-sys_user_archive-creator_id"),
    ("sys_user_archive", "fk-sys_user_archive-updater_id"),
    ("sys_user_archive", "fk-sys_user_archive-user_id"),
    ("sys_user_device", "fk-sys_user_device-creator_id"),
    ("sys_user_device", "fk-sys_user_device-updater_id"),
    ("sys_user_device", "fk-sys_user_device-user_id"),
    ("sys_user_invitation", "fk-sys_user_invitation-creator_id"),
    ("sys_user_invitation", "fk-sys_user_invitation-updater_id"),
    ("sys_user", "fk-sys_user-creator_id"),
    ("sys_user", "fk-sys_user-updater_id"),
    ("tag_type_link", "fk-tag_type_link-creator_id"),
    ("tag_type_link", "fk-tag_type_link-type_id"),
    ("tag_type", "fk-tag_type-creator_id"),
    ("tag_type", "fk-tag_type-updater_id"),
    ("tag", "fk-tag-creator_id"),
    ("tag", "fk-tag-updater_id"),
];

/// 期望存在的部分唯一索引（名称, 表, 列与 WHERE 子句）。
pub const EXPECTED_UNIQUE_INDEXES: &[(&str, &str, &str)] = &[
    (
        "uq_sys_user_username_live",
        "sys_user",
        r#"("username") WHERE "del_flag" = false"#,
    ),
    (
        "uq_sys_user_qq_live",
        "sys_user",
        r#"("qq") WHERE "del_flag" = false AND "qq" IS NOT NULL"#,
    ),
    (
        "uq_sys_user_invitation_username_live",
        "sys_user_invitation",
        r#"("username") WHERE "del_flag" = false"#,
    ),
    (
        "uq_sys_user_invitation_code_live",
        "sys_user_invitation",
        r#"("code") WHERE "del_flag" = false"#,
    ),
    (
        "uq_oauth_client_details_client_id_live",
        "oauth_client_details",
        r#"("client_id") WHERE "del_flag" = false"#,
    ),
    (
        "uq_sys_user_archive_slot_live",
        "sys_user_archive",
        r#"("user_id", "slot_index") WHERE "del_flag" = false"#,
    ),
    // 业务键唯一索引由 m20261216_000002 创建，列在这里让 `init_db --check`
    // 也把它们当作期望状态校验（round-9 P2）。
    (
        "uq_tag_tag_live",
        "tag",
        r#"("tag") WHERE "del_flag" = false"#,
    ),
    (
        "uq_item_type_link_live",
        "item_type_link",
        r#"("item_id", "type_id") WHERE "del_flag" = false"#,
    ),
    (
        "uq_item_area_public_live",
        "item_area_public",
        r#"("item_id") WHERE "del_flag" = false"#,
    ),
    (
        "uq_tag_type_link_live",
        "tag_type_link",
        r#"("tag_name", "type_id") WHERE "del_flag" = false"#,
    ),
];

/// 由 `m20261216_000002_business_key_uniques` **独占创建**的唯一索引名。
///
/// 这些业务键在存量库里可能存在重复行，000002 会在建索引前先做幂等去重；若
/// 让本迁移也去建（`EXPECTED_UNIQUE_INDEXES` 是「期望存在的全集」，包含它们），
/// 迁移顺序 000001 → 000002 会让唯一冲突先在 000001 炸掉，000002 的去重
/// 永远轮不到（round-10 复检 N-08）。本迁移因此只建自己那 6 条。
pub const DEFERRED_UNIQUE_INDEXES: &[&str] = &[
    "uq_tag_tag_live",
    "uq_item_type_link_live",
    "uq_item_area_public_live",
    "uq_tag_type_link_live",
];

fn create_unique_index_sql(schema: &str, name: &str, table: &str, definition: &str) -> String {
    format!(r#"CREATE UNIQUE INDEX IF NOT EXISTS "{name}" ON "{schema}"."{table}" {definition}"#)
}

/// 这六条唯一索引的**幂等去重预处理**（round-13 P3）：与 m20261216_000002 的
/// 业务键索引共用同一模式——建索引前先把每组重复行软删（每组保留 id 最大的
/// 一行）。共享库经核实无重复时 no-op；其他 Java 建立的库如有脏数据，
/// 去重让迁移不再被唯一冲突整单阻断（round-13 P3）。
const DEDUPE_PRE_PASS: &[(&str, &str, &str)] = &[
    ("sys_user", "uq_sys_user_username_live", r#""username""#),
    ("sys_user", "uq_sys_user_qq_live", r#""qq""#),
    (
        "sys_user_invitation",
        "uq_sys_user_invitation_username_live",
        r#""username""#,
    ),
    (
        "sys_user_invitation",
        "uq_sys_user_invitation_code_live",
        r#""code""#,
    ),
    (
        "oauth_client_details",
        "uq_oauth_client_details_client_id_live",
        r#""client_id""#,
    ),
    (
        "sys_user_archive",
        "uq_sys_user_archive_slot_live",
        r#""user_id", "slot_index""#,
    ),
];

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        let schema = _database::default_schema();
        for (table, constraint) in INFERRED_FOREIGN_KEYS {
            conn.execute_unprepared(&format!(
                r#"ALTER TABLE IF EXISTS "{schema}"."{table}" DROP CONSTRAINT IF EXISTS "{constraint}""#
            ))
            .await?;
        }
        // 幂等去重预处理（round-13 P3）：本迁移的六条部分唯一索引在任何
        // Java 建立的库上都可能撞上存量重复（000002 的四条已有此守卫，
        // 见 m20261216_000002 的说明）。
        for (table, _name, key) in DEDUPE_PRE_PASS {
            conn.execute_unprepared(&format!(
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
        }
        for (name, table, definition) in EXPECTED_UNIQUE_INDEXES {
            // 业务键索引交给 000002：它先幂等去重再建，顺序不能颠倒
            // （见 DEFERRED_UNIQUE_INDEXES 的说明）。
            if DEFERRED_UNIQUE_INDEXES.contains(name) {
                continue;
            }
            conn.execute_unprepared(&create_unique_index_sql(&schema, name, table, definition))
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        let schema = _database::default_schema();
        for (name, _, _) in EXPECTED_UNIQUE_INDEXES {
            // 业务键索引由 000002 建、也由 000002 的 down 删；这里跳过以保持
            // 「谁建谁删」对称（000002 的 down 会先于本迁移执行）。
            if DEFERRED_UNIQUE_INDEXES.contains(name) {
                continue;
            }
            conn.execute_unprepared(&format!(r#"DROP INDEX IF EXISTS "{schema}"."{name}""#))
                .await?;
        }
        // 不恢复外键：它们与共享 Java schema 不兼容（见文件头）；恢复只会重新
        // 制造结构分叉与写入失败。
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFERRED_UNIQUE_INDEXES, EXPECTED_UNIQUE_INDEXES, INFERRED_FOREIGN_KEYS,
        create_unique_index_sql,
    };

    /// round-10 复检 N-08：本迁移不能抢建 000002 的业务键索引，否则存量脏库
    /// 的迁移链会在 000001 就因唯一冲突失败，000002 的去重根本轮不到执行。
    #[test]
    fn business_key_indexes_are_left_to_the_dedupe_migration() {
        let all: Vec<&str> = EXPECTED_UNIQUE_INDEXES.iter().map(|(n, _, _)| *n).collect();
        for deferred in DEFERRED_UNIQUE_INDEXES {
            assert!(
                all.contains(deferred),
                "{deferred} must stay in EXPECTED_UNIQUE_INDEXES (init_db --check relies on it)"
            );
        }
        // 本迁移自己建的 6 条与延后的 4 条必须不重叠。
        let built_here = all
            .iter()
            .filter(|name| !DEFERRED_UNIQUE_INDEXES.contains(name))
            .count();
        assert_eq!(
            built_here, 6,
            "align_constraints builds its own six indexes"
        );
        assert_eq!(DEFERRED_UNIQUE_INDEXES.len(), 4);
    }

    #[test]
    fn unique_index_sql_places_predicate_after_column_list() {
        for (name, table, definition) in EXPECTED_UNIQUE_INDEXES {
            let sql = create_unique_index_sql("genshin_map", name, table, definition);
            assert!(sql.starts_with(&format!(
                r#"CREATE UNIQUE INDEX IF NOT EXISTS "{name}" ON "genshin_map"."{table}" ("#
            )));
            // Parenthesized column list must close before WHERE.
            assert!(sql.contains(") WHERE "), "bad predicate placement: {sql}");
        }
        // 6 条来自 m20261215_000001，4 条业务键来自 m20261216_000002。
        assert_eq!(EXPECTED_UNIQUE_INDEXES.len(), 10);
        assert_eq!(INFERRED_FOREIGN_KEYS.len(), 62);
    }
}
