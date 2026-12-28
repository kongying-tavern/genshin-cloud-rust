//! m20261228_000001_marker_content_not_null —— `marker.content` 收紧为
//! `NOT NULL`（round-13 P3：全新 Rust 库与共享 Java 库的可空性分叉）。
//!
//! Java PDManer 模型对 `marker.content` 标 `notNull`（DescText），共享 Java 库
//! 也是 NOT NULL；Rust 实体把它建成 `Option<String>`，`create_table_from_entity`
//! 生成的全新库因此是可空列——同一份代码在全新库可写入 NULL、在共享库被拒。
//! 写入侧恒有值（写入路径 `payload.content.or(Some(String::new()))` 兜底，
//! 读侧 `.unwrap_or("")`），因此收紧对行为零影响、只对齐 schema。
//!
//! 执行顺序：先把存量 NULL 归一为空串（共享库理论无 NULL，守卫为幂等兜底），
//! 再 `SET NOT NULL`。两条都幂等；`SET NOT NULL` 在列已非空时为 no-op。
//!
//! down 有意不实现：放宽到可空会重新打开「全新库可写 NULL」的分叉，回滚没有
//! 意义（与 m20261023 同一取舍）。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// `--check` 的可空性核对清单（round-13）：共享 Java 库 NOT NULL、而 Rust 实体
/// 建成可空的 TEXT 列。随发现随扩；首条是 `marker.content`（round-13 P3）。
pub const EXPECTED_NOT_NULL_COLUMNS: &[(&str, &str)] = &[("marker", "content")];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let schema = _database::default_schema();
        let conn = manager.get_connection();
        // 存量 NULL 归一为空串（守卫幂等；写入路径也把 NULL 当作空串语义）。
        conn.execute_unprepared(&format!(
            "UPDATE \"{schema}\".\"marker\" SET \"content\" = '' WHERE \"content\" IS NULL"
        ))
        .await?;
        conn.execute_unprepared(&format!(
            "ALTER TABLE \"{schema}\".\"marker\" ALTER COLUMN \"content\" SET NOT NULL"
        ))
        .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        // 不回滚：放宽到可空会重新打开全新库可写 NULL 的分叉（同 m20261023 取舍）。
        Ok(())
    }
}
