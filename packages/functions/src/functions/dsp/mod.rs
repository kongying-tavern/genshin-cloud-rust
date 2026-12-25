//! DSP — Data Shield Protection（数据防护）。
//!
//! 它把「直接爬 CDN 资源」变成「先取得一份有时效的凭证」：凭证是一对 Cookie，
//! 随 `/oauth/token` 的成功响应下发，由 CDN 边缘函数即时验证，边缘再把校验结论
//! 签名回调本服务复核（`POST /dsp/verify`）。移植自 Java
//! `site.yuanshen.genshin.core.dsp`，协议逐字节一致（同一套 `DSP_*` 环境变量、同
//! 一对 Cookie 名、同一个小写 hex HMAC），可与 Java 校验段 / 同一个边缘并存。
//!
//! 术语按「谁签发、谁持有、是什么」区分：
//! - **DSP 凭证**：`/oauth/token` 成功（password 登录或 refresh 刷新）时下发给白名单
//!   角色的一对 Cookie。载荷 Cookie（`{prefix}Payload`）装 `uid=&exp=`，签名 Cookie
//!   （`{prefix}Sign`）装它的 HMAC。
//! - **业务令牌**（`access_token`）：OAuth 授权端签发、业务接口鉴权用的 JWT（与本模块
//!   无关）。
//! - **回流密钥**（`DSP_EDGE_TOKENS` 的某一槽）：边缘与校验段共享的 HMAC 密钥，签回流
//!   请求，不下发浏览器。
//! - **载荷签名密钥**（`DSP_SIGNING_SECRET_KEY`）：签发端与边缘共享的 HMAC 密钥，签
//!   载荷 Cookie。
//!
//! 分三层，切法是「谁和谁必须逐字节一致」，不是「谁是什么类型」：
//! - [`protocol`] —— 签发端、边缘、校验段三边必须一致的部分：协议常量与待签串、
//!   payload 编解码、HMAC 算法、追踪标签。改这里等于改协议，三边必须同改。
//! - [`config`] —— `DSP_*` 环境变量的读取与启动期校验（fail-fast，宁可起不来，
//!   不要静默降级）。
//! - [`issue`] —— 签发端：把凭证写成两条 `Set-Cookie`，并产出 `DSP_ISSUE` 操作日志行。
//! - [`verify`] —— 校验段：按 `kid mod 槽位数`（槽位数 = 回流密钥表长度）选出该边缘
//!   那一把回流密钥验第二段签名，再自查载荷结构与过期，最后交给 [`verify::business_decision`]，
//!   回答「这份凭证现在能不能取资源」。
//!
//! 「哪些请求需要验凭证」不在这套代码里：由 CDN 侧的路径规则决定，请求路径也不进
//! 待签串。凭证只承载 uid 与 exp，不承载权限——封禁、登出、权限变更这类「当前状态」
//! 由校验段在每次回调时现判。

pub mod config;
pub mod issue;
pub mod protocol;
pub mod verify;

pub use config::DspConfig;
pub use issue::{ACTION_DSP_ISSUE, Issued, build_set_cookie, issue, record_issue_action};
pub use protocol::DspPayload;
pub use verify::{DspVerifyRequest, parse_request, verify_edge_callback};
