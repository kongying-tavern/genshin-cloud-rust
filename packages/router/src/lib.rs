//! Library surface of the router crate.
//!
//! The route table (`routes::router()`), the middlewares, and the `functions`
//! re-export live here so the integration test crate (`tests/rust`) can drive
//! the assembled `Router` directly via `tower::ServiceExt::oneshot` — no port,
//! no DB. Process-level wiring (logging, shutdown signals, the listener)
//! stays in `main.rs`; that binary consumes this crate like any other
//! downstream crate.

/// `init_db` 的漂移比对（`--check` 与迁移链测试共用的**唯一**实现，
/// round-8 P3-10）：`Migrator::up` 跑完后逐表比对实体列集合与库侧列集合。
/// 该 bin 自身的 `main` 只做 CLI 与播种。
#[path = "bin/init_db.rs"]
pub mod bin_init_db;
pub mod framework;
pub mod functions;
pub mod middlewares;
pub mod routes;
