//! m20261216_000001_widen_audit_ip —— 审计表的 IP 列收不下 IPv6。
//!
//! 第九轮盲审（round-9 P2）：`sys_action_log.ipv4` 与 `history.ipv4` 都是
//! `varchar(32)`，而 Rust `Ipv6Addr` 的 Display 最长 39 字符（完整展开形如
//! `2408:8456:1a2b:3c4d:5e6f:7a8b:9c0d:1e2f`，36 字符即已超限）。IPv6 客户端
//! 登录时审计 INSERT 会被 PG 以 22001 拒绝，而调用点把审计失败当成可忽略的
//! 错误——于是「来自 IPv6 的登录尝试」在 `sys_action_log` 里一条都留不下。
//!
//! 扩到 `varchar(45)`：覆盖 IPv4（15）、IPv6（39）与带方括号/端口的形态（45）。
//! 与 `sys_user_device.ipv4`（已是 varchar(255)）保持一致的安全余量。
//!
//! up/down 都幂等：仅当当前宽度更小时才 ALTER，回滚同样只在宽于目标时收窄
//! （收窄可能因存量 IPv6 数据失败——此时保留宽阔列比丢数据更安全，故 down
//! 有意用 `IF` 判断并允许失败）。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// 需要扩宽的表（同名列名）。
const TABLES: [&str; 2] = ["sys_action_log", "history"];
const COLUMN: &str = "ipv4";
const WIDTH: i32 = 45;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        for table in TABLES {
            // 只在当前宽度 < 45 时扩宽：重复执行与「已经是 45」都是 no-op。
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    r#"DO $$
                    DECLARE current_width int;
                    BEGIN
                        SELECT character_maximum_length INTO current_width
                        FROM information_schema.columns
                        WHERE table_schema = '{schema}'
                          AND table_name = '{table}'
                          AND column_name = '{COLUMN}';
                        IF current_width IS NOT NULL AND current_width < {WIDTH} THEN
                            EXECUTE format('ALTER TABLE %I.%I ALTER COLUMN %I TYPE varchar({WIDTH})',
                                           '{schema}', '{table}', '{COLUMN}');
                        END IF;
                    END $$;"#
                ))
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // 不回退：把 varchar(45) 收窄回 varchar(32) 会在存量 IPv6 数据上失败，
        // 且审计列的宽度只是容量上限，留着没有副作用。
        let _ = manager;
        Ok(())
    }
}
