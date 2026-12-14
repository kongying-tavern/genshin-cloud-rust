//! m20261214_000001_history_and_action_log_index —— 审计两张大表的读路径索引。
//!
//! 第四轮验收复核（2026-12-14）在真实数据规模下（history 46 万行 /
//! sys_action_log 持续增长）实测出的两处索引缺口：
//!
//! 1. **history**：前端历史页（`pageHistory`，`useHistoryList.ts`）的固定
//!    请求形态是 `WHERE del_flag = false [AND edit_type = ..] ORDER BY
//!    update_time DESC LIMIT .. OFFSET ..`（`history.rs:96-118` 只注册
//!    updateTime 排序、`find_safety` 恒带软删过滤）。该表现有索引只有
//!    Java 时代遗留的 `(create_time, type, t_id)`，与本查询无关——实测
//!    `ORDER BY update_time DESC LIMIT 20 OFFSET 200000` 为 644ms 且
//!    结果集为空时同样是 ~75ms 的恒定全表扫。补 `(del_flag, update_time)`
//!    复合索引：前缀过滤软删、后缀直接按序扫描，深分页不再需要全表排序。
//!    （Java `HistoryService` 的 SortConfig 同样只注册 updateTime，两端
//!    查询形态一致、库共用，这条索引对两端同时生效。）
//!
//! 2. **sys_action_log**：登录与失败尝试每次都写一行（含 IP / UA），是
//!    增长最快的审计表；`action_log.rs::do_list` 按 `user_id` 等值过滤、
//!    按 `updateTime±` 排序（排序键清单见 :63-77，**没有** createTime——
//!    因此第四轮报告建议的 `(create_time)` 索引在此修正为
//!    `(update_time)`，与实际可用的排序键对齐）。当前全表仅 6 千行全扫
//!    无感，但一年量级可达数十万行，届时 admin 端列表会退化，趁早补。
//!
//! 与 `m20261001` 同一写法：up/down 幂等（IF NOT EXISTS / IF EXISTS），
//! 索引名带 schema 限定。`CREATE INDEX`（非 CONCURRENTLY）在 46 万行上
//! 的构建耗时为秒级，部署窗口内可接受；CONCURRENTLY 不能在事务块内跑，
//! 会破坏迁移框架的事务语义，不采用。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        for (name, table, columns) in [
            (
                "idx_history_del_flag_update_time",
                "history",
                r#""del_flag", "update_time""#,
            ),
            (
                "idx_sys_action_log_user_id",
                "sys_action_log",
                r#""user_id""#,
            ),
            (
                "idx_sys_action_log_update_time",
                "sys_action_log",
                r#""update_time""#,
            ),
        ] {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    r#"CREATE INDEX IF NOT EXISTS "{name}"
                       ON "{schema}"."{table}" ({columns})"#
                ))
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        for name in [
            "idx_history_del_flag_update_time",
            "idx_sys_action_log_user_id",
            "idx_sys_action_log_update_time",
        ] {
            manager
                .get_connection()
                .execute_unprepared(&format!(r#"DROP INDEX IF EXISTS "{schema}"."{name}""#))
                .await?;
        }
        Ok(())
    }
}
