//! Idempotent schema initializer for local/e2e development.
//!
//! 建表与索引已收编进 sea-orm-migration 迁移体系（`packages/migration`）：
//! 本 bin 的主流程是 建连接（含 ensure schema）→ `_migration::Migrator::up`
//! （状态表 `seaql_migrations` + 幂等 baseline，天然可重复执行）→ `--check`
//! 漂移检测 / 播种 dev admin。baseline 的建表 DDL 直接来自 sea-orm 实体
//! 定义、索引来自 `scripts/indexes_dev.sql`（均已编进 `_migration`），
//! 与实体代码不可能漂移。
//!
//! **如何新增迁移**：在 `packages/migration/src/` 加 `mYYYYMMDD_NNNNNN_
//! name.rs`（up 写 ALTER/CREATE，down 写逆操作）并注册进 `Migrator::
//! migrations`。baseline（m20260927_000001）已冻结，禁止修改——存量库已
//! 记录它为 applied，改它等于篡改历史。查看迁移状态：
//!   cargo run -p _migration -- status
//! （其余子命令 up/down/fresh/refresh 见其 main.rs 顶部注释，均面向
//! dev 环境。）
//!
//! **漂移检测模式（`--check`，#141 引入）**：在迁移跑完后，对全部 24 个
//! 实体逐一把「实体声明的列集合」与库侧 `information_schema.columns`
//! 比对并打印中文报告（实体清单单一事实源是 `_migration::for_each_entity!`
//! 宏，与 baseline 建表共用同一份列表）：
//!
//! - 实体有、库无（missing）→ 硬失败，退出码 1（SELECT 列清单缺列，
//!   运行期 500 面）；
//! - 库有、实体无（extra）→ 仅警告，不影响退出码（sea-orm SELECT 用
//!   显式列清单，多余库列不破坏读取，只提示历史漂移）。
//!
//! `--check` 不播种 dev admin（检测不写业务数据），也绝不做 ALTER——
//! 补齐/回退由运维执行。建议 CI/运维在部署前对目标库跑一次，把漂移从
//! 运行期 500 提前到部署期：
//!
//!   cargo run --bin init_db -- --check
//!
//! Usage (from the workspace root):
//!   cargo run --bin init_db            # 迁移 + 播种 dev admin
//!   cargo run --bin init_db -- --check # 迁移 + 漂移检测（不播种）
//!
//! DB connection comes from the standard `DB_*` env vars (see `.env.example`);
//! `scripts/init_db.py` wraps this for the e2e/dev workflow (透传本 bin 的
//! 全部参数，含 `--check`).

// 本文件同时被 `lib.rs` 以 `bin_init_db` 模块引入（迁移链测试与 `--check`
// 共用同一份漂移比对）。经库路径编译时 `main` / 播种入口没有调用方，因此
// 对它们单独放行 `dead_code`，而不是把 CLI 逻辑拆成两个文件。
#![allow(dead_code)]

use anyhow::{Context, Result, bail};

use sea_orm::{
    ActiveValue::Set, ColumnTrait, ConnectionTrait, DbBackend, EntityTrait, IdenStatic, Iterable,
    QueryFilter, Statement,
};

use std::collections::BTreeSet;

use _database::default_schema;

use _database::models::system::sys_user as sys_user_entity;

// `Migrator::up` 是 MigratorTrait 的关联函数，trait 需在作用域内。
use _migration::{Migrator, MigratorTrait};

/// `--check` 模式的逐表比对入口：与 baseline 建表共用
/// `_migration::for_each_entity!` 清单（全路径实体、`#[macro_export]`
/// 导出），保证「检测到的 24 张表」与「实际建出来的 24 张表」永远同源
/// 同序。
macro_rules! check_drift {
    ($db:expr, $schema:expr, $($entity:expr),+ $(,)?) => {{
        let mut report = Vec::new();
        $(
            // stringify! 会把 `::` 规整成 " :: "，去掉空格让报告里的实体
            // 路径与源码写法一致（...models::marker::marker::Entity）
            let label = stringify!($entity).replace(" :: ", "::");
            report.push(
                check_entity_drift($db, $schema, label, $entity)
                    .await
                    .with_context(|| format!("check drift for {}", stringify!($entity)))?,
            );
        )+
        report
    }};
}

/// `--check` 的逐表比对：由 [`check_drift`] 展开，包一层供 [`check`] 调用
///（本文件同时是 `_router` 的 `bin_init_db` 库模块，见 `lib.rs`）。
pub async fn drift_report(
    db: &sea_orm::DatabaseConnection,
    schema: &str,
) -> Result<Vec<TableDrift>> {
    Ok(_migration::for_each_entity!(check_drift, db, schema))
}

/// `--check` 的完整判定：逐表列集合比对 + 约束 / 唯一索引 / 缺省值 / schema
/// 索引 / varchar 长度。返回 `true` 表示存在漂移（调用方以退出码 1 阻断）。
/// 迁移链测试复用同一实现（round-8 P3-10）：**链跑出来的 schema 必须通过
/// 生产漂移检测**，而不是只通过一份测试自带的宽松断言。
pub async fn check(db: &sea_orm::DatabaseConnection, schema: &str) -> Result<bool> {
    let report = drift_report(db, schema).await?;
    let has_missing = print_drift_report(&report);
    let has_constraint_drift = check_schema_constraints(db, schema).await?;
    Ok(has_missing || has_constraint_drift)
}

#[tokio::main]
async fn main() -> Result<()> {
    // CLI：无参数 = 现有行为（迁移 + 播种 dev admin）；--check = 漂移检测
    // 模式（迁移后比对列集合，不播种，见文件头）。其余参数一律报错拒绝
    // 而不是静默忽略——初始化工具「猜错意图」比报错危险。
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    let check_mode = match cli_args.as_slice() {
        [] => false,
        [arg] if arg == "--check" => true,
        args => bail!(
            "未知参数 {args:?}：用法 init_db [--check]（--check = 漂移检测模式，详见文件头注释）"
        ),
    };

    let schema = default_schema();
    let db = _database::connect_standalone_pg().await?;

    // 迁移体系接管建表与索引（替代旧的 ensure_tables! + on-demand 探测 +
    // ensure_indexes 三段）：状态表 + IF NOT EXISTS baseline 对任意存量库
    // 幂等——旧库首跑对已有对象 no-op 后记录 applied，全新库一次建成，
    // 重复执行永远安全。
    Migrator::up(&db, None).await.context("apply migrations")?;
    println!("Schema ready ({schema}): migrations applied, indexes ensured");

    if check_mode {
        // 检测模式不播种 dev admin：检测是对目标库结构的只读判定，不应写
        // 业务数据；播种只在普通模式分支执行。
        let has_drift = check(&db, &schema).await?;
        if has_drift {
            // 漂移是「检测结果」而非异常链：完整报告已打印到 stdout，再走
            // anyhow 只会把摘要重复打印一遍——直接以退出码表达部署阻断。
            std::process::exit(1);
        }
        return Ok(());
    }

    ensure_admin_account(&db).await?;
    Ok(())
}

/// Ensure a dev admin account exists (dev-only bootstrap). Prints the
/// credentials to stdout when it creates one; override via
/// `INIT_ADMIN_USERNAME` / `INIT_ADMIN_PASSWORD`. 已有 admin（按角色查询）
/// 则跳过——迁移体系的幂等语义下重复跑本 bin 不会重复造号。
async fn ensure_admin_account(db: &sea_orm::DatabaseConnection) -> Result<()> {
    let username = std::env::var("INIT_ADMIN_USERNAME").unwrap_or_else(|_| "admin".into());
    // 密码必须显式给定（round-13 P3）：固定默认值 `admin123` 是「看过文档的
    // 人都能登进任何用本 bin 播种过的库」——与 JWT_SECRET 的占位符拒绝同一
    // 条 fail-fast 纪律。`.env.example` 已把 INIT_ADMIN_PASSWORD 列为该工具
    // 的必填项。
    let password = std::env::var("INIT_ADMIN_PASSWORD")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "INIT_ADMIN_PASSWORD is required to seed the dev admin account                  (refusing the insecure default; see .env.example)"
            )
        })?;

    let existing = sys_user_entity::Entity::find()
        .filter(sys_user_entity::Column::RoleId.eq(_utils::types::SystemUserRole::Admin))
        .one(db)
        .await?;
    if existing.is_some() {
        println!(
            "Admin account already present ({}); nothing to seed",
            existing.map(|u| u.username).unwrap_or_default()
        );
        return Ok(());
    }

    let now = chrono::Utc::now().naive_utc();
    sys_user_entity::Entity::insert(sys_user_entity::ActiveModel {
        version: Set(1),
        id: sea_orm::ActiveValue::NotSet,
        // 审计字段：新增时 create/update 两组时间设置。引导用户是库里第一行，
        // 尚无任何可引用的操作者——creator/updater 置 NULL（Some(0) 会撞
        // fk-sys-user-creator_id 自引用外键：空表不存在 id=0 的行，全新库
        // 播种必失败）。
        create_time: Set(now),
        update_time: Set(Some(now)),
        creator_id: Set(None),
        updater_id: Set(None),
        del_flag: Set(false),
        username: Set(username.clone()),
        password: Set(_utils::bcrypt::generate_storage_password(&password)?),
        nickname: Set(Some("Dev Admin".into())),
        qq: Set(None),
        phone: Set(None),
        logo: Set(None),
        role_id: Set(_utils::types::SystemUserRole::Admin),
        access_policy: Set(None),
        remark: Set(Some("Auto-seeded by init_db (dev only)".into())),
    })
    .exec(db)
    .await?;

    // 不回显口令（round-9 P3）：init_db 的输出会进 CI 日志、部署脚本日志与
    // 运维复制粘贴的记录里，明文口令一旦落在这些地方就等同于泄漏。口令来自
    // 调用者自己的环境变量，需要时它自己知道。
    println!(
        "Seeded dev admin account: username={username} password=<set from INIT_ADMIN_PASSWORD> \
         (dev only — override via INIT_ADMIN_USERNAME / INIT_ADMIN_PASSWORD)"
    );
    Ok(())
}

/// 约束 / 唯一索引基线检查：共享 Java schema 规范为 0 外键；上列业务唯一
/// 索引必须存在（由 m20261215 迁移创建）。返回是否存在漂移。
async fn check_schema_constraints(db: &sea_orm::DatabaseConnection, schema: &str) -> Result<bool> {
    let fk_stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT conrelid::regclass::text AS table_name, conname \
         FROM pg_constraint c JOIN pg_namespace n ON n.oid = c.connamespace \
         WHERE n.nspname = $1 AND c.contype = 'f' ORDER BY 1, 2",
        [schema.into()],
    );
    let mut fks: Vec<(String, String)> = Vec::new();
    for row in db.query_all_raw(fk_stmt).await? {
        let table: String = row.try_get("", "table_name").unwrap_or_default();
        let name: String = row.try_get("", "conname").unwrap_or_default();
        fks.push((table, name));
    }
    let idx_stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT indexname FROM pg_indexes WHERE schemaname = $1",
        [schema.into()],
    );
    let existing_indexes: BTreeSet<String> = db
        .query_all_raw(idx_stmt)
        .await?
        .into_iter()
        .filter_map(|row| row.try_get("", "indexname").ok())
        .collect();
    let missing: Vec<&str> = _migration::EXPECTED_UNIQUE_INDEXES
        .iter()
        .map(|(name, _, _)| *name)
        .filter(|name| !existing_indexes.contains(*name))
        .collect();
    println!("── 约束 / 唯一索引检查 ──");
    let mut drift = false;
    if fks.is_empty() {
        println!("  ok       外键约束：0 条（与共享 Java schema 一致）");
    } else {
        drift = true;
        println!(
            "  drift    发现 {} 条外键约束（共享 schema 规范为 0 条）：",
            fks.len()
        );
        for (table, name) in &fks {
            println!("      - {table}.{name}");
        }
    }
    if missing.is_empty() {
        println!(
            "  ok       唯一索引：{} 条期望索引全部存在",
            _migration::EXPECTED_UNIQUE_INDEXES.len()
        );
    } else {
        drift = true;
        println!("  missing  缺少 {} 个期望唯一索引：", missing.len());
        for name in &missing {
            println!("      - {name}");
        }
    }

    // round-7 S-1/S-2/S-3：列缺省值 / schema 索引 / varchar 长度三项核对
    //（清单来自 m20261215_000002_schema_parity，即共享 Java 库的权威形态）。
    // 缺省值与长度是库「行为语义」的一部分：全新库缺了它们会与共享库在
    // 同一批写入上走出不同结果（前者正是 S-1 的教训）。
    let mut default_missing: Vec<String> = Vec::new();
    let mut default_mismatch: Vec<String> = Vec::new();
    for (table, column, expr) in _migration::EXPECTED_COLUMN_DEFAULTS {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT column_default FROM information_schema.columns              WHERE table_schema = $1 AND table_name = $2 AND column_name = $3",
            [schema.into(), (*table).into(), (*column).into()],
        );
        let current = db
            .query_one_raw(stmt)
            .await?
            .and_then(|row| row.try_get::<Option<String>>("", "column_default").ok())
            .flatten();
        match current {
            Some(actual) if actual.trim() == *expr => {},
            Some(actual) => default_mismatch.push(format!(
                "{table}.{column}: expected `{expr}`, got `{}`",
                actual.trim()
            )),
            None => default_missing.push(format!("{table}.{column}")),
        }
    }
    if default_missing.is_empty() && default_mismatch.is_empty() {
        println!(
            "  ok       列缺省值：{} 条全部在位",
            _migration::EXPECTED_COLUMN_DEFAULTS.len()
        );
    } else {
        drift = true;
        if !default_missing.is_empty() {
            println!("  missing  缺少 {} 条列缺省值：", default_missing.len());
            for entry in &default_missing {
                println!("      - {entry}");
            }
        }
        for entry in &default_mismatch {
            println!("  drift    列缺省值不符：{entry}");
        }
    }

    let schema_indexes: Vec<&str> = _migration::EXPECTED_SCHEMA_INDEXES
        .iter()
        .map(|(name, _, _)| *name)
        .filter(|name| !existing_indexes.contains(*name))
        .collect();
    if schema_indexes.is_empty() {
        println!(
            "  ok       schema 索引：{} 条全部存在",
            _migration::EXPECTED_SCHEMA_INDEXES.len()
        );
    } else {
        drift = true;
        println!("  missing  缺少 {} 个 schema 索引：", schema_indexes.len());
        for name in &schema_indexes {
            println!("      - {name}");
        }
    }

    let mut length_missing: Vec<String> = Vec::new();
    let mut length_mismatch: Vec<String> = Vec::new();
    for (table, column, len) in _migration::EXPECTED_VARCHAR_LENGTHS {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT character_maximum_length AS len FROM information_schema.columns              WHERE table_schema = $1 AND table_name = $2 AND column_name = $3                AND data_type = 'character varying'",
            [schema.into(), (*table).into(), (*column).into()],
        );
        let current = db
            .query_one_raw(stmt)
            .await?
            .and_then(|row| row.try_get::<Option<i32>>("", "len").ok())
            .flatten();
        match current {
            Some(actual) if actual == *len => {},
            Some(actual) => length_mismatch.push(format!(
                "{table}.{column}: expected varchar({len}), got varchar({actual})"
            )),
            None => length_missing.push(format!("{table}.{column}")),
        }
    }
    if length_missing.is_empty() && length_mismatch.is_empty() {
        println!(
            "  ok       varchar 长度：{} 列全部在位",
            _migration::EXPECTED_VARCHAR_LENGTHS.len()
        );
    } else {
        drift = true;
        if !length_missing.is_empty() {
            println!("  missing  {} 列仍无长度上限：", length_missing.len());
            for entry in &length_missing {
                println!("      - {entry}");
            }
        }
        for entry in &length_mismatch {
            println!("  drift    varchar 长度不符：{entry}");
        }
    }

    // round-13：可空性核对（curated list）。Java 模型标 NOT NULL、Rust 实体建成
    // 可空的 TEXT 列——共享库已经是 NOT NULL（no-op），全新库经迁移
    // m20261228 收紧后亦然。清单随发现随扩。
    let mut not_null_missing: Vec<String> = Vec::new();
    for (table, column) in _migration::EXPECTED_NOT_NULL_COLUMNS {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT is_nullable FROM information_schema.columns              WHERE table_schema = $1 AND table_name = $2 AND column_name = $3",
            [schema.into(), (*table).into(), (*column).into()],
        );
        let is_nullable: Option<String> = db
            .query_one_raw(stmt)
            .await?
            .and_then(|row| row.try_get::<Option<String>>("", "is_nullable").ok())
            .flatten();
        match is_nullable.as_deref() {
            Some("NO") => {},
            Some(other) => {
                not_null_missing.push(format!("{table}.{column} (is_nullable = {other:?})"));
            },
            None => not_null_missing.push(format!("{table}.{column} (column not found)")),
        }
    }
    if not_null_missing.is_empty() {
        println!(
            "  ok       可空性：{} 列全部 NOT NULL",
            _migration::EXPECTED_NOT_NULL_COLUMNS.len()
        );
    } else {
        drift = true;
        println!("  drift    可空性不符（须 NOT NULL）：");
        for entry in &not_null_missing {
            println!("      - {entry}");
        }
    }
    Ok(drift)
}

// ── 漂移检测（--check）────────────────────────────────────────────────────

/// 单表的漂移比对结果。missing/extra 由两侧 BTreeSet 差集算出，天然有序：
/// 同样的漂移两次运行输出完全一致，便于 CI 日志对比与回归追踪。
///
/// 供迁移链测试（`tests/rust/tests/migration_chain_test.rs`）复用：它对
/// 临时 schema 跑完整条迁移链后，用同一套比对断言「链的结果与实体定义一致」
///（round-8 P3-10）。
use _utils::db_operations::TableDrift;

/// 实体侧「表名 + 声明的全部列名」。列名取 sea-orm 为 `Column` 枚举生成的
/// `IdenStatic::as_str`（变体名 → snake_case 的真实 DB 列名，支持
/// `column_name` 属性覆盖）——与 `create_table_from_entity` 生成 DDL 用的是
/// 同一个标识符来源，实体侧不可能出现「DDL 里没有的列」，比对基准因此与
/// 建表路径严格同源。迁移链测试与 `--check` 共用这一份实现（round-8 P3-10）。
pub fn entity_columns<E: EntityTrait>(entity: E) -> (String, BTreeSet<String>) {
    (
        entity.table_name().to_owned(),
        E::Column::iter().map(|c| c.as_str().to_owned()).collect(),
    )
}

/// 库侧列名：参数化查询 `information_schema.columns`，schema/表名都走绑定
/// 参数，杜绝任何 SQL 拼接面。schema 名来自 `default_schema()`（已有 bare
/// identifier 校验回退），表名即 `entity_columns` 的返回值——两侧比对的是
/// 同一张表的同一套命名，不存在「实体叫 A、库里查 B」的错位。
pub async fn db_columns(
    db: &sea_orm::DatabaseConnection,
    schema: &str,
    table: &str,
) -> Result<BTreeSet<String>> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        "SELECT column_name FROM information_schema.columns \
         WHERE table_schema = $1 AND table_name = $2",
        [schema.into(), table.into()],
    );
    let rows = db.query_all_raw(stmt).await?;
    let mut columns = BTreeSet::new();
    for row in rows {
        let name: String = row
            .try_get("", "column_name")
            .with_context(|| format!("read column_name for table {table}"))?;
        columns.insert(name);
    }
    Ok(columns)
}

/// 比对单个实体与库结构，产出该表的漂移结果。
pub async fn check_entity_drift<E: EntityTrait>(
    db: &sea_orm::DatabaseConnection,
    schema: &str,
    entity_label: String,
    entity: E,
) -> Result<TableDrift> {
    let (table, entity_cols) = entity_columns(entity);
    let db_cols = db_columns(db, schema, &table).await?;
    Ok(TableDrift {
        entity: entity_label,
        missing: entity_cols.difference(&db_cols).cloned().collect(),
        extra: db_cols.difference(&entity_cols).cloned().collect(),
        table,
    })
}

/// 打印中文漂移报告，返回是否存在缺失列（= 硬失败 / 退出码 1 的依据）。
/// extra 不参与退出码：退出码的语义是「此库能否安全跑当前代码」，多余库列
/// 不影响读取；missing 则是必然的运行期 500，必须阻断部署。
fn print_drift_report(report: &[TableDrift]) -> bool {
    println!(
        "── 漂移检测报告（实体定义 ↔ 目标库结构，共 {} 张表）──",
        report.len()
    );
    let mut has_missing = false;
    for t in report {
        if !t.missing.is_empty() {
            has_missing = true;
            println!(
                "  missing  {}：实体有、库无 {} 列（SELECT 将缺列 → 运行期 500 面）[{}]",
                t.table,
                t.missing.len(),
                t.entity
            );
            for c in &t.missing {
                println!("      - {c}");
            }
            // 同表既有缺失又有多余时，多余列并进 missing 分支打印，仍只是警告
            if !t.extra.is_empty() {
                println!(
                    "      另有库有、实体无 {} 列（仅警告）：{}",
                    t.extra.len(),
                    t.extra.join(", ")
                );
            }
        } else if !t.extra.is_empty() {
            println!(
                "  extra    {}：库有、实体无 {} 列（仅警告，不影响读取）[{}]",
                t.table,
                t.extra.len(),
                t.entity
            );
            for c in &t.extra {
                println!("      - {c}");
            }
        } else {
            println!("  ok       {}", t.table);
        }
    }

    let missing_tables = report.iter().filter(|t| !t.missing.is_empty()).count();
    let missing_cols: usize = report.iter().map(|t| t.missing.len()).sum();
    let extra_tables = report.iter().filter(|t| !t.extra.is_empty()).count();
    let extra_cols: usize = report.iter().map(|t| t.extra.len()).sum();

    if has_missing {
        println!(
            "汇总：{missing_tables}/{} 张表缺失列（共 {missing_cols} 列），\
             {extra_tables} 张表有多余列（共 {extra_cols} 列）",
            report.len()
        );
        println!(
            "修复指引：在目标库补齐缺失列，或回退实体改动；\
             ALTER 由运维执行——本工具不做 DDL 变更。"
        );
    } else if extra_cols > 0 {
        println!(
            "汇总：无缺失列；{extra_tables} 张表有多余列\
             （共 {extra_cols} 列，历史漂移提示，不阻断部署）"
        );
        println!("schema 漂移检测通过：全部 {} 张表无缺失列。", report.len());
    } else {
        println!(
            "schema 漂移检测通过：全部 {} 张表列集合与实体定义一致。",
            report.len()
        );
    }
    has_missing
}

/// 列名提取方法的正确性证明（无 DB 也能跑）：`entity_columns` 必须产出真实
/// DB 列名（snake_case），而不是 `Column` 枚举的变体名（如 `MarkerTitle`）。
/// 断言逐列对照 `_database::models` 里各实体的字段定义。
#[cfg(test)]
mod tests {
    use super::*;

    // sys_user_entity 经 `use super::*` 取得；这里只补测试专属的两个别名。
    use _database::models::{
        marker::marker as marker_entity, marker::marker_linkage as marker_linkage_entity,
    };

    #[test]
    fn marker_entity_columns_are_real_db_names() {
        let (table, cols) = entity_columns(marker_entity::Entity);
        assert_eq!(table, "marker");
        // 对照 packages/database/src/models/marker/marker.rs 的全部字段
        for expected in [
            "version",
            "id",
            "create_time",
            "update_time",
            "creator_id",
            "updater_id",
            "del_flag",
            "marker_stamp",
            "marker_title",
            "position",
            "content",
            "picture",
            "marker_creator_id",
            "picture_creator_id",
            "video_path",
            "refresh_time",
            "hidden_flag",
            "extra",
        ] {
            assert!(
                cols.contains(expected),
                "marker 应含列 {expected}，实际列集合 {cols:?}"
            );
        }
        // 变体名绝不能出现——证明拿到的是列名而非枚举名
        assert!(!cols.contains("MarkerTitle"));
        assert!(!cols.contains("HiddenFlag"));
    }

    #[test]
    fn sys_user_entity_columns_are_real_db_names() {
        let (table, cols) = entity_columns(sys_user_entity::Entity);
        assert_eq!(table, "sys_user");
        for expected in [
            "version",
            "id",
            "create_time",
            "update_time",
            "creator_id",
            "updater_id",
            "del_flag",
            "username",
            "password",
            "nickname",
            "qq",
            "phone",
            "logo",
            "role_id",
            "access_policy",
            "remark",
        ] {
            assert!(
                cols.contains(expected),
                "sys_user 应含列 {expected}，实际列集合 {cols:?}"
            );
        }
        assert!(!cols.contains("Username"));
    }

    #[test]
    fn marker_linkage_entity_columns_are_real_db_names() {
        let (table, cols) = entity_columns(marker_linkage_entity::Entity);
        assert_eq!(table, "marker_linkage");
        // 链接表也覆盖一组：证明方法对任意实体成立，不止主表
        for expected in ["version", "id", "group_id", "from_id", "to_id"] {
            assert!(
                cols.contains(expected),
                "marker_linkage 应含列 {expected}，实际列集合 {cols:?}"
            );
        }
    }
}
