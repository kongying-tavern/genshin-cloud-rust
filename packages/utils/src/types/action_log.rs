//! 操作日志域的类型曾在此处（`ActionLogAction` 枚举）。Java
//! `SysActionLogSearchVo.action` 实为自由 `String`，枚举形态会导致未知动作值
//! 在反序列化阶段被 400 拒绝，故已移除——过滤器现直接使用 `Option<String>`
//!（见 `functions/system/action_log.rs` 与 `router/routes/system/action_log.rs`）。
