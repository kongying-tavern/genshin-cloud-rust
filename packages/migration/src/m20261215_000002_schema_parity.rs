//! m20261215_000002_schema_parity —— 全新库与共享 Java 库的列缺省值 / 索引 /
//! varchar 长度对齐（盲测第七轮 S-1 / S-2 / S-3）。
//!
//! baseline 由实体生成 DDL：全模型树只有 2 处 `default_value`，`#[sea_orm(indexed)]`
//! 不产出任何索引，字符串列全部落成无界 `varchar`——全新 Rust 库与共享库（Java
//! 建立，`oauth_client_details` 除外）在行为细节上分叉。本迁移把共享库上提取的
//! 权威事实（144 条非序列列缺省值、33 条索引、41 条 varchar 长度）固化为幂等
//! 语句，并导出给 `init_db --check` 作为核对清单：
//!
//! 1. **列缺省值**（S-1）：对每条共享库事实执行 `SET DEFAULT`（`id` 的
//!    `nextval` 序列缺省由 baseline 自行生成，不在清单内）。`SET DEFAULT` 是
//!    纯元数据操作，对已有同值缺省的共享库为 no-op，且不改写任何既有行。
//! 2. **索引**（S-2）：`CREATE INDEX IF NOT EXISTS`，名称与共享库**逐字一致**，
//!    因此共享库 no-op、全新库补齐 20 条 Java 域索引（其余 13 条由
//!    `indexes_dev.sql` / m20261001 / m20261214 以同名创建，此处同样兜底）。
//! 3. **varchar 长度**（S-3）：仅当列仍是无界 `varchar` 时 `ALTER ... TYPE
//!    varchar(n)`——共享库长度齐备故整段跳过（不触发表重写），全新库在
//!    baseline 刚建表后补齐（空表，代价可忽略）。
//!
//! 不修改冻结的 baseline（见 lib.rs 演进纪律）；全部语句幂等。

use sea_orm_migration::prelude::*;

/// 共享库（Java 建立）的全部非序列列缺省值，来源 `information_schema.columns`
/// （genshin_map schema；`oauth_client_details` 由 m20261129 自建、与 Java 逐字
/// 一致，`seaql_migrations` 为迁移框架自有）。
pub const EXPECTED_COLUMN_DEFAULTS: &[(&str, &str, &str)] = &[
    ("area", "create_time", r#"now()"#),
    ("area", "del_flag", r#"false"#),
    ("area", "hidden_flag", r#"0"#),
    ("area", "icon_id", r#"0"#),
    ("area", "is_final", r#"true"#),
    ("area", "sort_index", r#"0"#),
    ("area", "special_flag", r#"0"#),
    ("area", "update_time", r#"now()"#),
    ("area", "version", r#"1"#),
    ("history", "create_time", r#"now()"#),
    ("history", "del_flag", r#"false"#),
    ("history", "edit_type", r#"0"#),
    ("history", "t_id", r#"0"#),
    ("history", "update_time", r#"now()"#),
    ("history", "version", r#"1"#),
    ("icon", "create_time", r#"now()"#),
    ("icon", "del_flag", r#"false"#),
    ("icon", "description", r#"''::character varying"#),
    ("icon", "tag", r#"''::character varying"#),
    ("icon", "update_time", r#"now()"#),
    ("icon", "url", r#"''::character varying"#),
    ("icon", "url_variants", r#"'{}'::json"#),
    ("icon", "version", r#"1"#),
    ("icon_type", "create_time", r#"now()"#),
    ("icon_type", "del_flag", r#"false"#),
    ("icon_type", "is_final", r#"true"#),
    ("icon_type", "update_time", r#"now()"#),
    ("icon_type", "version", r#"1"#),
    ("icon_type_link", "create_time", r#"now()"#),
    ("icon_type_link", "del_flag", r#"false"#),
    ("icon_type_link", "update_time", r#"now()"#),
    ("icon_type_link", "version", r#"1"#),
    ("item", "create_time", r#"now()"#),
    ("item", "default_count", r#"1"#),
    ("item", "default_refresh_time", r#"0"#),
    ("item", "del_flag", r#"false"#),
    ("item", "hidden_flag", r#"0"#),
    ("item", "icon_id", r#"0"#),
    ("item", "icon_style_type", r#"0"#),
    ("item", "sort_index", r#"0"#),
    ("item", "special_flag", r#"0"#),
    ("item", "update_time", r#"now()"#),
    ("item", "version", r#"1"#),
    ("item_area_public", "create_time", r#"now()"#),
    ("item_area_public", "del_flag", r#"false"#),
    ("item_area_public", "update_time", r#"now()"#),
    ("item_area_public", "version", r#"1"#),
    ("item_type", "create_time", r#"now()"#),
    ("item_type", "del_flag", r#"false"#),
    ("item_type", "hidden_flag", r#"0"#),
    ("item_type", "icon_id", r#"0"#),
    ("item_type", "is_final", r#"true"#),
    ("item_type", "sort_index", r#"0"#),
    ("item_type", "update_time", r#"now()"#),
    ("item_type", "version", r#"1"#),
    ("item_type_link", "create_time", r#"now()"#),
    ("item_type_link", "del_flag", r#"false"#),
    ("item_type_link", "update_time", r#"now()"#),
    ("item_type_link", "version", r#"1"#),
    ("marker", "create_time", r#"now()"#),
    ("marker", "del_flag", r#"false"#),
    ("marker", "hidden_flag", r#"0"#),
    ("marker", "marker_stamp", r#"''::character varying"#),
    ("marker", "refresh_time", r#"0"#),
    ("marker", "update_time", r#"now()"#),
    ("marker", "version", r#"1"#),
    ("marker_item_link", "count", r#"1"#),
    ("marker_item_link", "create_time", r#"now()"#),
    ("marker_item_link", "del_flag", r#"false"#),
    ("marker_item_link", "update_time", r#"now()"#),
    ("marker_item_link", "version", r#"1"#),
    ("marker_linkage", "create_time", r#"now()"#),
    ("marker_linkage", "del_flag", r#"false"#),
    ("marker_linkage", "extra", r#"'{}'::json"#),
    ("marker_linkage", "from_id", r#"0"#),
    ("marker_linkage", "group_id", r#"''::character varying"#),
    ("marker_linkage", "link_action", r#"''::character varying"#),
    ("marker_linkage", "link_reverse", r#"false"#),
    ("marker_linkage", "path", r#"'[]'::json"#),
    ("marker_linkage", "to_id", r#"0"#),
    ("marker_linkage", "update_time", r#"now()"#),
    ("marker_linkage", "version", r#"1"#),
    ("marker_punctuate", "create_time", r#"now()"#),
    ("marker_punctuate", "del_flag", r#"false"#),
    ("marker_punctuate", "hidden_flag", r#"0"#),
    ("marker_punctuate", "refresh_time", r#"0"#),
    ("marker_punctuate", "update_time", r#"now()"#),
    ("marker_punctuate", "version", r#"1"#),
    ("notice", "channel", r#"'[]'::json"#),
    ("notice", "create_time", r#"now()"#),
    ("notice", "del_flag", r#"false"#),
    ("notice", "sort_index", r#"0"#),
    ("notice", "title", r#"''::character varying"#),
    ("notice", "update_time", r#"now()"#),
    ("notice", "version", r#"1"#),
    ("route", "create_time", r#"now()"#),
    ("route", "del_flag", r#"false"#),
    ("route", "hidden_flag", r#"0"#),
    ("route", "update_time", r#"now()"#),
    ("route", "version", r#"1"#),
    ("score_stat", "create_time", r#"now()"#),
    ("score_stat", "del_flag", r#"false"#),
    ("score_stat", "update_time", r#"now()"#),
    ("score_stat", "version", r#"1"#),
    ("sys_action_log", "action", r#"''::character varying"#),
    ("sys_action_log", "create_time", r#"now()"#),
    ("sys_action_log", "del_flag", r#"false"#),
    ("sys_action_log", "device_id", r#"''::character varying"#),
    ("sys_action_log", "extra_data", r#"'{}'::json"#),
    ("sys_action_log", "is_error", r#"false"#),
    ("sys_action_log", "update_time", r#"now()"#),
    ("sys_action_log", "version", r#"1"#),
    ("sys_user", "access_policy", r#"'[]'::json"#),
    ("sys_user", "create_time", r#"now()"#),
    ("sys_user", "del_flag", r#"false"#),
    ("sys_user", "remark", r#"''::text"#),
    ("sys_user", "update_time", r#"now()"#),
    ("sys_user", "version", r#"1"#),
    ("sys_user_archive", "create_time", r#"now()"#),
    ("sys_user_archive", "del_flag", r#"false"#),
    ("sys_user_archive", "update_time", r#"now()"#),
    ("sys_user_archive", "version", r#"1"#),
    ("sys_user_device", "create_time", r#"now()"#),
    ("sys_user_device", "del_flag", r#"false"#),
    ("sys_user_device", "device_id", r#"''::character varying"#),
    ("sys_user_device", "status", r#"0"#),
    ("sys_user_device", "update_time", r#"now()"#),
    ("sys_user_device", "version", r#"1"#),
    ("sys_user_invitation", "access_policy", r#"'[]'::json"#),
    ("sys_user_invitation", "code", r#"''::character varying"#),
    ("sys_user_invitation", "create_time", r#"now()"#),
    ("sys_user_invitation", "del_flag", r#"false"#),
    ("sys_user_invitation", "remark", r#"''::text"#),
    ("sys_user_invitation", "update_time", r#"now()"#),
    (
        "sys_user_invitation",
        "username",
        r#"''::character varying"#,
    ),
    ("sys_user_invitation", "version", r#"1"#),
    ("tag", "del_flag", r#"false"#),
    ("tag", "hidden_flag", r#"0"#),
    ("tag", "sort_index", r#"0"#),
    ("tag_type", "del_flag", r#"false"#),
    ("tag_type", "is_final", r#"false"#),
    ("tag_type", "parent_id", r#"'-1'::integer"#),
    ("tag_type", "sort_index", r#"0"#),
    ("tag_type_link", "del_flag", r#"false"#),
];
/// 共享库的全部非主键、非部分唯一索引（名称与列清单逐字取自 `pg_indexes`）。
/// 其中 13 条与 `indexes_dev.sql` / m20261001 / m20261214 的产物同名同定义。
pub const EXPECTED_SCHEMA_INDEXES: &[(&str, &str, &str)] = &[
    (
        "idx_from_id_table_marker_linkage",
        "marker_linkage",
        "from_id",
    ),
    (
        "idx_group_id_table_marker_linkage",
        "marker_linkage",
        "group_id",
    ),
    ("idx_history_creator_id", "history", "creator_id"),
    (
        "idx_history_del_flag_update_time",
        "history",
        "del_flag, update_time",
    ),
    ("idx_history_edit_type", "history", "edit_type"),
    (
        "idx_history_table_diff_index",
        "history",
        "create_time, type, t_id",
    ),
    ("idx_history_update_time", "history", "update_time DESC"),
    (
        "idx_icon_id_table_icon_type_link",
        "icon_type_link",
        "icon_id",
    ),
    (
        "idx_item_id_table_item_type_link",
        "item_type_link",
        "item_id, del_flag",
    ),
    (
        "idx_item_id_table_marker_item_link",
        "marker_item_link",
        "item_id",
    ),
    ("idx_item_table_area_id", "item", "area_id"),
    (
        "idx_key_table_score_stat",
        "score_stat",
        "scope, span, user_id, span_start_time, span_end_time",
    ),
    (
        "idx_marker_del_flag_hidden_flag",
        "marker",
        "del_flag, hidden_flag",
    ),
    (
        "idx_marker_id_table_marker_item_link",
        "marker_item_link",
        "marker_id",
    ),
    (
        "idx_marker_item_link_item_id",
        "marker_item_link",
        "item_id",
    ),
    (
        "idx_marker_item_link_marker_id",
        "marker_item_link",
        "marker_id",
    ),
    (
        "idx_original_marker_id_table_marker_punctuate",
        "marker_punctuate",
        "original_marker_id",
    ),
    ("idx_parent_id_table_item_type", "item_type", "parent_id"),
    ("idx_parent_table_icon_type", "icon_type", "parent_id"),
    ("idx_phone_table_sys_user", "sys_user", "phone"),
    ("idx_qq_table_sys_user", "sys_user", "qq"),
    ("idx_sort_index_table_item_type", "item_type", "sort_index"),
    (
        "idx_sys_action_log_create_time",
        "sys_action_log",
        "create_time",
    ),
    (
        "idx_sys_action_log_update_time",
        "sys_action_log",
        "update_time",
    ),
    ("idx_sys_action_log_user_id", "sys_action_log", "user_id"),
    (
        "idx_sys_user_device_user_last_login",
        "sys_user_device",
        "user_id, last_login_time",
    ),
    (
        "idx_sys_user_invitation_code",
        "sys_user_invitation",
        "code",
    ),
    (
        "idx_sys_user_invitation_creator_id",
        "sys_user_invitation",
        "creator_id",
    ),
    ("idx_to_id_table_marker_linkage", "marker_linkage", "to_id"),
    (
        "idx_type_id_table_icon_type_link",
        "icon_type_link",
        "type_id",
    ),
    (
        "idx_type_id_table_item_type_link",
        "item_type_link",
        "type_id",
    ),
    (
        "idx_user_id_table_sys_user_archive",
        "sys_user_archive",
        "user_id",
    ),
    ("idx_username_table_sys_user", "sys_user", "username"),
];
/// 共享库的全部 varchar 长度上限（`character_maximum_length`）。
/// `oauth_client_details` 不在清单内：它由 m20261129 按 Java 源码逐字建为
/// varchar(256)，与共享库现存列的 255 存在历史差异，以 Rust 既有 DDL 为准。
pub const EXPECTED_VARCHAR_LENGTHS: &[(&str, &str, i32)] = &[
    ("area", "code", 255),
    ("area", "content", 255),
    ("area", "name", 255),
    // 45 = IPv6 文本上限（39）+ 方括号/端口余量，见 m20261216_000001。
    ("history", "ipv4", 45),
    ("history", "md5", 255),
    ("icon", "description", 255),
    ("icon", "tag", 255),
    ("icon", "url", 255),
    ("icon_type", "name", 255),
    ("item", "name", 255),
    ("item_type", "content", 255),
    ("item_type", "name", 255),
    ("marker", "marker_stamp", 255),
    ("marker", "marker_title", 255),
    ("marker", "position", 255),
    ("marker", "video_path", 255),
    ("marker_linkage", "group_id", 90),
    ("marker_linkage", "link_action", 255),
    ("marker_punctuate", "audit_remark", 255),
    ("marker_punctuate", "marker_title", 255),
    ("marker_punctuate", "position", 255),
    ("marker_punctuate", "video_path", 255),
    ("notice", "title", 255),
    ("route", "content", 255),
    ("route", "creator_nickname", 255),
    ("route", "name", 255),
    ("score_stat", "scope", 255),
    ("score_stat", "span", 255),
    ("sys_action_log", "action", 255),
    ("sys_action_log", "device_id", 500),
    ("sys_action_log", "ipv4", 45),
    ("sys_user", "nickname", 90),
    ("sys_user", "password", 255),
    ("sys_user", "phone", 90),
    ("sys_user", "qq", 90),
    ("sys_user", "username", 90),
    ("sys_user_archive", "name", 255),
    ("sys_user_device", "device_id", 500),
    ("sys_user_device", "ipv4", 255),
    ("sys_user_invitation", "code", 90),
    ("sys_user_invitation", "username", 90),
];
/// 仅由本仓库迁移链创建的索引名（down() 不摘除，交给各自的迁移回滚）。
const RUST_OWNED_INDEX_NAMES: &[&str] = &[
    "idx_history_creator_id",
    "idx_history_del_flag_update_time",
    "idx_history_edit_type",
    "idx_history_update_time",
    "idx_marker_del_flag_hidden_flag",
    "idx_marker_item_link_item_id",
    "idx_marker_item_link_marker_id",
    "idx_sys_action_log_create_time",
    "idx_sys_action_log_update_time",
    "idx_sys_action_log_user_id",
    "idx_sys_user_device_user_last_login",
    "idx_sys_user_invitation_code",
    "idx_sys_user_invitation_creator_id",
];
fn default_sql(schema: &str, table: &str, column: &str, expr: &str) -> String {
    format!(
        r#"ALTER TABLE IF EXISTS "{schema}"."{table}" ALTER COLUMN "{column}" SET DEFAULT {expr}"#
    )
}

fn index_sql(schema: &str, name: &str, table: &str, columns: &str) -> String {
    format!(r#"CREATE INDEX IF NOT EXISTS "{name}" ON "{schema}"."{table}" ({columns})"#)
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        let schema = _database::default_schema();

        // S-1：列缺省值（纯元数据；对共享库为 no-op）。
        for (table, column, expr) in EXPECTED_COLUMN_DEFAULTS {
            conn.execute_unprepared(&default_sql(&schema, table, column, expr))
                .await?;
        }

        // S-2：索引（IF NOT EXISTS + 与共享库同名 → 共享库 no-op）。
        for (name, table, columns) in EXPECTED_SCHEMA_INDEXES {
            conn.execute_unprepared(&index_sql(&schema, name, table, columns))
                .await?;
        }

        // S-3：varchar 长度——只在列仍是无界 varchar 时收口。用一段 DO 块
        // 在库内判断并 ALTER：共享库（长度齐全）整段 no-op 且不触发表重写，
        // 全新库刚建表（空表）补齐，代价可忽略。每列一次往返，共 41 次，
        // 单次迁移可接受。
        for (table, column, len) in EXPECTED_VARCHAR_LENGTHS {
            conn.execute_unprepared(&format!(
                r#"DO $$
DECLARE
  cur_len integer;
BEGIN
  SELECT character_maximum_length INTO cur_len
  FROM information_schema.columns
  WHERE table_schema = '{schema}' AND table_name = '{table}'
    AND column_name = '{column}' AND data_type = 'character varying';
  IF cur_len IS NULL THEN
    EXECUTE format('ALTER TABLE IF EXISTS %I.%I ALTER COLUMN %I TYPE varchar(%s)',
                   '{schema}', '{table}', '{column}', {len});
  END IF;
END $$;"#
            ))
            .await?;
        }

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();
        let schema = _database::default_schema();
        // 仅摘除 Java 域索引；Rust 自有索引由各自迁移的 down 负责。缺省值 /
        // 长度是「向共享库看齐」的新底线，回滚它们只会重新制造分叉。
        for (name, _, _) in EXPECTED_SCHEMA_INDEXES {
            if RUST_OWNED_INDEX_NAMES.contains(name) {
                continue;
            }
            conn.execute_unprepared(&format!(r#"DROP INDEX IF EXISTS "{schema}"."{name}""#))
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fact_counts_match_shared_schema() {
        assert_eq!(EXPECTED_COLUMN_DEFAULTS.len(), 144);
        assert_eq!(EXPECTED_SCHEMA_INDEXES.len(), 33);
        assert_eq!(EXPECTED_VARCHAR_LENGTHS.len(), 41);
    }

    #[test]
    fn default_expressions_are_single_plain_tokens() {
        for (table, column, expr) in EXPECTED_COLUMN_DEFAULTS {
            assert!(!expr.contains(';'), "{table}.{column}: {expr}");
            assert!(!expr.contains('"'), "{table}.{column}: {expr}");
            assert!(!table.contains('"') && !column.contains('"'));
        }
    }

    #[test]
    fn index_sql_places_columns_inside_parens() {
        for (name, table, columns) in EXPECTED_SCHEMA_INDEXES {
            let sql = index_sql("genshin_map", name, table, columns);
            assert!(
                sql.starts_with(&format!(
                    r#"CREATE INDEX IF NOT EXISTS "{name}" ON "genshin_map"."{table}" ("#
                )) && sql.ends_with(')'),
                "bad index sql: {sql}"
            );
        }
        assert_eq!(RUST_OWNED_INDEX_NAMES.len(), 13);
    }

    #[test]
    fn varchar_lengths_use_java_domains() {
        // 32/90/255/500 是 Java 侧的长度域；45 是本仓库后来扩宽的审计 IP 列
        // （IPv6 文本最长 39，见 m20261216_000001_widen_audit_ip）。
        for (table, column, len) in EXPECTED_VARCHAR_LENGTHS {
            let allowed = matches!(*len, 32 | 45 | 90 | 255 | 500);
            assert!(allowed, "unexpected length {len} at {table}.{column}");
        }
        // Name 域（Java varchar(90)）逐条核对。
        let name_domain: &[(&str, &str)] = &[
            ("marker_linkage", "group_id"),
            ("sys_user", "nickname"),
            ("sys_user", "phone"),
            ("sys_user", "qq"),
            ("sys_user", "username"),
            ("sys_user_invitation", "code"),
            ("sys_user_invitation", "username"),
        ];
        for (table, column) in name_domain {
            let found = EXPECTED_VARCHAR_LENGTHS
                .iter()
                .any(|(t, c, len)| t == table && c == column && *len == 90);
            assert!(found, "{table}.{column} must be varchar(90)");
        }
    }
}
