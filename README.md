<!-- markdownlint-disable MD033 MD041 MD036 -->
<h1 align="center">空荧酒馆·原神地图 Rust 后端</h1>
<h2 align="center">Genshin Map Cloud — Rust Backend</h2>

<p align="center"><strong>原神地图后端服务的 Rust 重写，与 Java 侧 (<code>genshin-map-cloud</code>) 功能对齐</strong></p>

<div align="center">

[![Rust](https://github.com/kongying-tavern/genshin-cloud-rust/workflows/Rust/badge.svg)](https://github.com/kongying-tavern/genshin-cloud-rust/actions/workflows/rust.yml)
[![Test](https://github.com/kongying-tavern/genshin-cloud-rust/workflows/Test/badge.svg)](https://github.com/kongying-tavern/genshin-cloud-rust/actions/workflows/test.yml)
[![GitHub](https://img.shields.io/badge/github-kongying--tavern%2Fgenshin--cloud--rust-blue.svg)](https://github.com/kongying-tavern/genshin-cloud-rust)

</div>

<div align="center">

**简体中文** · [English](./docs/en/README.md)

</div>

---

## 简介 / Overview

本项目是「空荧酒馆·原神地图」后端的 Rust 实现，目标是与 Java 侧参考实现
([`genshin-map-cloud`](https://github.com/kongying-tavern/genshin-map-cloud))
的功能保持同步，并在性能、部署体验与类型安全上有所改进。

This project is the Rust rewrite of the "空荧酒馆 Genshin Map" backend. The goal
is feature parity with the Java reference implementation
([`genshin-map-cloud`](https://github.com/kongying-tavern/genshin-map-cloud))
while improving performance, deployment ergonomics, and type safety.

## 技术栈 / Tech Stack

| 层 / Layer | 技术 / Technology |
| --- | --- |
| Web 框架 / Framework | `axum` |
| ORM | `sea-orm` (PostgreSQL via `sqlx`) |
| 缓存 / Cache | `redis` |
| 对象存储 / Object storage | `minio` |
| 鉴权 / Auth | `jsonwebtoken` + `bcrypt` |
| 运行时 / Runtime | `tokio` |
| 日志 | `tracing` + `env_logger` |

## 快速开始 / Quick Start

在部署之前，请在项目根目录创建一个 `.env` 文件，存放数据库连接信息与 JWT
密钥，示例：

Before deploying, create a `.env` file in the project root with the database
configuration and the JWT secret, for example:

```env
DB_PASSWORD=<password>
JWT_SECRET=<output of: openssl rand -base64 48>
```

完整变量清单见下方 [环境变量](#环境变量--environment-variables) 章节。

See the [Environment Variables](#环境变量--environment-variables) section below
for the complete list.

正式开始前，请确保已安装 [`just`](https://github.com/casey/just)、`cargo` 与
`celestia-devtools`（见下方[开发工具链](#开发工具链--toolchain)）。使用
`just dev` 启动开发栈（Rust 后端 + Vue3 前端）前，需要先在 `.env` 中配置
`E2E_VUE_FRONTEND` 指向本地 Vue3 前端项目的绝对路径（从
[kongying-tavern/map_register_v3](https://github.com/kongying-tavern/map_register_v3)
克隆）。

Before starting, make sure [`just`](https://github.com/casey/just), `cargo`,
and `celestia-devtools` are installed (see
[Toolchain](#开发工具链--toolchain) below). To use `just dev` (Rust backend +
Vue3 frontend dev stack), set `E2E_VUE_FRONTEND` in `.env` to the absolute path
of your local Vue3 frontend project (cloned from
[kongying-tavern/map_register_v3](https://github.com/kongying-tavern/map_register_v3)).

```bash
just init          # 初始化开发环境 / initialize the dev environment
just hooks         # 安装 commit-msg 钩子 / install the commit-msg hook
just build         # 构建（release） / build (release)
just dev           # 启动开发栈（Rust + Vue）/ start dev stack (Rust + Vue)
just dev mock      # 启动 + Shirabe 浏览器 e2e 测试 / start + Shirabe e2e tests
just dev stop      # 停止 / stop
just dev status    # 状态 / check status
just bench         # 跑 criterion 基准（差异快照流水线）/ run criterion benches
```

## 开发工具链 / Toolchain

本仓库的开发辅助命令（gitmoji commit-msg 钩子、Markdown 格式化、cargo 缓存
守护、PR 合并校验等）来自
[`celestia-island/celestia-devtools`](https://github.com/celestia-island/celestia-devtools)。
`just init` 会引导安装；共享配方经 `just fetch` 暂存到 `/.just/`（已
gitignore、不入库），由 justfile 以 `import?` 可选引入——与 celestia-island
各仓库 0.7+ 的 staged 模型一致（PowerShell 5.1 floor 的 linewise 双壳规范）。

安装（每台机器一次）：

```bash
pip install git+https://github.com/celestia-island/celestia-devtools.git
# 或：clone 仓库后在仓库内执行 pip install -e .
```

`pr-merge`、`gh()` 代理函数、CI workflow 等用法见其 README。

The dev tooling in this repo (gitmoji commit-msg hook, Markdown formatting,
cargo cache guard, PR-merge validation, …) comes from
[`celestia-island/celestia-devtools`](https://github.com/celestia-island/celestia-devtools).
`just init` bootstraps it; the shared recipes are staged into `/.just/`
(gitignored, never committed) by `just fetch` and pulled in via an optional
`import?` — matching the celestia-island 0.7+ staged model (PowerShell 5.1
floor linewise shell doctrine).

Install once per machine:

```bash
pip install git+https://github.com/celestia-island/celestia-devtools.git
# or: clone the repo and run: pip install -e .
```

See its README for `pr-merge`, the `gh()` proxy function, and CI workflow
usage.

## 前端联动 / Frontend Integration

本后端实现与 Java 侧一致的 API 契约，直接服务空荧酒馆的前端项目（绝大多数
`/api/*` 路由已逐条对齐；Java 的 `route` / `punctuate` / `punctuate_audit`
域**有意不提供**——见 `docs/zh-Hans/guides/sync-with-java-roadmap.md`）：

| 前端仓库 | 关系 |
| --- | --- |
| [kongying-tavern/map_front_v3](https://github.com/kongying-tavern/map_front_v3)（空荧酒馆前端地图 v3，线上 v3.yuanshen.site） | **生产前端**：按 API 契约消费本后端，后端语言切换（Java → Rust）对前端透明。 |
| [kongying-tavern/map_register_v3](https://github.com/kongying-tavern/map_register_v3)（空荧后厨·地图数据综合管理应用） | **管理前端**：`just dev` 通过 `E2E_VUE_FRONTEND` 指向其本地克隆与本后端联调；图片上传走 `/api/res/upload/image`。 |

另外，`/cdn/*` 反向代理把前端静态资源透传给浏览器：默认上游
`https://v3.yuanshen.site`（可用 `CDN_UPSTREAM` 覆盖），图标经
`/cdn/img-proxy` 白名单转发，dadian 配置由 `CDN_DADIAN_CONFIG` 提供本地
兜底（`/cdn/dadian-preview.json.bz2`）。

This backend implements the same API contract as the Java side and serves the
Kongying Tavern frontend projects directly (the vast majority of `/api/*`
routes are aligned one by one; the Java `route` / `punctuate` /
`punctuate_audit` domains are **intentionally not provided** — see
`docs/zh-Hans/guides/sync-with-java-roadmap.md`):

| Frontend repo | Relationship |
| --- | --- |
| [kongying-tavern/map_front_v3](https://github.com/kongying-tavern/map_front_v3) (the v3 map frontend, live at v3.yuanshen.site) | **Production frontend**: consumes this backend through the API contract; switching the backend language (Java → Rust) is transparent to it. |
| [kongying-tavern/map_register_v3](https://github.com/kongying-tavern/map_register_v3) (空荧后厨, the map data management app) | **Admin frontend**: `just dev` points `E2E_VUE_FRONTEND` at its local clone for joint development; image uploads go through `/api/res/upload/image`. |

The `/cdn/*` reverse proxy also forwards frontend static assets to browsers:
the upstream defaults to `https://v3.yuanshen.site` (override with
`CDN_UPSTREAM`), icons pass through the whitelisted `/cdn/img-proxy`, and the
dadian config is served locally from `CDN_DADIAN_CONFIG`
(`/cdn/dadian-preview.json.bz2`).

## 环境变量 / Environment Variables

服务端直接读取进程环境变量；`just dev`、`scripts/*.py` 与 `docker compose`
会自动加载根目录 `.env`（模板见 `.env.example`）。

The server reads process environment variables directly; `just dev`,
`scripts/*.py`, and `docker compose` load the root `.env` file automatically
(template: `.env.example`).

| 变量 / Variable | 必填 / Required | 默认 / Default | 用途与用法 / Purpose & usage |
| --- | --- | --- | --- |
| `JWT_SECRET` | **是** / **Yes** | 无 / none | HS256 签名密钥，缺失或弱值（不足 32 字符 / 占位符）直接拒绝启动。生成：`openssl rand -base64 48`。<br>HS256 signing secret; the process refuses to start without it or with a weak value (shorter than 32 characters / a placeholder). Generate with `openssl rand -base64 48`. |
| `DB_HOST` | 否 / No | `127.0.0.1` | PostgreSQL 主机。/ PostgreSQL host. |
| `DB_PORT` | 否 / No | `5432` | PostgreSQL 端口；非法值启动报错。/ PostgreSQL port; invalid values fail startup. |
| `DB_USERNAME` | 否 / No | `genshin_map` | 数据库用户名。/ Database username. |
| `DB_PASSWORD` | 否* / No* | 空 / empty | 数据库密码，可含 `@` `:` 等特殊字符（自动百分号转义）；*生产环境必填。/ Database password; reserved characters (`@`, `:`, …) are percent-encoded automatically. *Required in production. |
| `DB_DATABASE` | 否 / No | `genshin_map` | 数据库名。/ Database name. |
| `DB_SCHEMA` | 否 / No | `genshin_map` | 表所在 schema（经连接 `search_path` 生效）。必须是纯 SQL 标识符，否则回退默认并告警。/ Schema for all tables (via the connection `search_path`). Must be a bare SQL identifier, otherwise the default is used with a warning. |
| `PORT` | 否 / No | `80` | HTTP 监听端口。/ HTTP listen port. |
| `APP_ENV` | 否 / No | `dev` | 运行环境标识，写入 `/oauth/token` 登录响应的 `env` 字段（Java active profile 契约；生产部署设 `prod`）。/ Environment identifier emitted as the `env` field of the `/oauth/token` login response (Java active-profile contract; set `prod` in production). |
| `LOG_DIR` | 否 / No | 未设置 / unset | 设置后日志同时追加写入 `<LOG_DIR>/genshin-cloud.log`（目录不存在时自动创建，stderr 输出保留）。/ When set, logs are also appended to `<LOG_DIR>/genshin-cloud.log` (the directory is created if missing; stderr output stays on). |
| `RUST_LOG` | 否 / No | `info` | 日志级别过滤，`env_logger` 指令语法（如 `debug`、`info,_router=warn`）。/ Log level filter in `env_logger` directive syntax (e.g. `debug`, `info,_router=warn`). |
| `SQLX_STATE_LOGGING` | 否 / No | `false` | 逐条 SQL 语句日志；默认关闭（慢语句 ≥ 1s 仍以 warn 输出），开启后语句日志为 debug 级。语句摘要含绑定参数，仅调试时开启。/ Per-statement SQL logging; off by default (statements ≥ 1 s still log at warn), debug-level when on. Bind parameters are included — debugging only. |
| `REDIS_HOST` | 否 / No | `127.0.0.1` | Redis 主机；未配置/不可达时后端降级运行。/ Redis host; the backend degrades gracefully when unreachable. |
| `REDIS_PORT` | 否 / No | `6379` | Redis 端口。/ Redis port. |
| `REDIS_USERNAME` | 否 / No | 空 / empty | Redis 用户名。/ Redis username. |
| `REDIS_PASSWORD` | 否 / No | 空 / empty | Redis 密码。/ Redis password. |
| `REDIS_REQUIRED` | 否 / No | `false` | 开启后 Redis 不可达时令牌校验与刷新（`oauth_parse_token` / `oauth_refresh_token`）直接拒绝（fail-closed），而非降级为仅验签名；登录失败计数与 IP 限流不受影响（恒降级为进程内）。仅 `1` / `true` / `yes` / `on`（大小写不敏感）开启，其余值关闭——下文所有布尔开关同此规则。/ When on, token parsing and refresh fail closed while Redis is unreachable instead of degrading to signature-only checks; login failure counting and IP rate limiting are not affected (they always fall back in-process). Only `1` / `true` / `yes` / `on` (case-insensitive) turn it on, every other value keeps it off — the same rule as every boolean switch below. |
| `MINIO_BASE_URL` | 否 / No | `http://localhost:9000` | 后端**内部**上传使用的 MinIO 地址。/ MinIO address used internally for uploads. |
| `MINIO_ACCESS_KEY` / `MINIO_SECRET_KEY` | 否 / No | 未设置 / unset | 未设置时跳过 MinIO，上传与去重探测接口返回 Java 文案（`服务器参数错误，无法上传图片` / `存储空间不存在，无法读取文件`）。/ When unset, MinIO is skipped and the upload / dedup-probe endpoints answer with the Java messages (`服务器参数错误，无法上传图片` / `存储空间不存在，无法读取文件`). |
| `MINIO_PUBLIC_BASE_URL` | 否 / No | `MINIO_BASE_URL` | 返回给客户端的文件 URL 使用的公网地址（CDN/反代改写地址时设置）。/ Public base for file URLs returned to clients; set it when a CDN/reverse proxy rewrites the public address. |
| `CDN_UPSTREAM` | 否 / No | `https://v3.yuanshen.site` | `/cdn` 反代上游。/ Upstream for the `/cdn` reverse proxy. |
| `CDN_DADIAN_CONFIG` | 否 / No | 内置空配置 / built-in empty config | 本地预生成 dadian 配置（bz2）路径，服务 `/cdn/dadian-preview.json.bz2`。/ Path of a locally pre-generated dadian config (bz2) served at `/cdn/dadian-preview.json.bz2`. |
| `ICON_PROXY_BASE` | 否 / No | 未设置 / unset | 设置后把开发期 MinIO 图床的图片地址改写为经本后端 `/cdn/img-proxy` 的地址（指向后端对外地址；空白或仅斜杠视同未设置）。读路径生效：图标列表 / 单个的 `url` 与 `urlVariants`、`icon_doc` 与 `tag_doc` 档案、标签单个 / 列表的 `url`、上传返回的 `fileUrl`。改写幂等——已是代理地址的不会再包一层，历史上被多层包裹的读取时收敛为一层；库里存的值不改写。/ When set, image URLs of the dev MinIO host are rewritten to go through this backend's `/cdn/img-proxy` (point it at the backend's public address; blank or slashes-only counts as unset). Applied on read: `url` and `urlVariants` of the icon list / single responses, the `icon_doc` and `tag_doc` archives, the tag single / list `url`, and the uploaded `fileUrl`. The rewrite is idempotent — an already-proxied address never gains a second layer and historically nested ones collapse to one on read; stored values are left alone. |
| `IP2REGION_XDB_PATH` | 否 / No | 未设置 / unset | ip2region v2 xdb 文件路径，用于解析 `POST /system/device/list` 响应里的 `ipRegion`（Java 从内嵌的 xdb 解析）。未设置、读取失败或未命中时回退为 Java 的未知地区对象（`isUnknown: true`、`country: "未知"`）。/ Path of an ip2region v2 xdb file used to resolve the `ipRegion` field of `POST /system/device/list` (Java resolves it from an xdb embedded in its jar). When unset, unreadable or on a miss it falls back to Java's unknown-region object (`isUnknown: true`, `country: "未知"`). |
| `CORS_ALLOW_ORIGIN` | 否 / No | 未设置 / unset | 逗号分隔的浏览器跨域白名单；未设置时不发 CORS 头（同源/Vite 代理仍可用）。/ Comma-separated browser-origin allowlist; when unset no CORS headers are sent (same-origin/Vite proxy still works). |
| `JWT_RSA_PRIVATE_KEY_PEM` | 否 / No | 未设置 / unset | 设置后 token 改用 RS256 签名，`/.well-known/jwks.json` 发布 RSA 公钥，签发的令牌头带 `kid`（`genshin-cloud-rsa-v1`）。/ When set, tokens are signed with RS256, the JWKS endpoint publishes the RSA public key, and issued tokens carry the signing key's `kid` (`genshin-cloud-rsa-v1`) in the header. |
| `JWT_RSA_VERIFY_KEYS` | 否 / No | 空 / empty | 轮换期的历史 RSA 公钥 PEM（逗号分隔），旧 token 保持可验证。/ Historical RSA public-key PEMs (comma-separated) kept verifiable during rotation. |
| `JWT_ACCEPT_HS256` | 否 / No | `false` | RS256 模式下是否仍接受 HS256 token（**仅本地调试**，线上禁止）。取值规则同 `REDIS_REQUIRED`。/ Whether HS256 tokens stay accepted in RS256 mode (**local/dev only**; never enable in production). Same value rule as `REDIS_REQUIRED`. |
| `WS_AUTH_REQUIRED` | 否 / No | `true` | WebSocket 握手是否要求有效 token（`Authorization: Bearer` 头或 `?token=` 查询参数，路径 userId 必须与 token 主体一致）。设为 `0` / `false` / `no` / `off` 仅用于恢复 Java 网关 pass-filter 语义（匿名连接，仅限迁移期/可信内网）。/ Require a valid token on the `/ws` handshake (via the `Authorization: Bearer` header or the `?token=` query parameter; the path userId must match the token subject). Set to `0` / `false` / `no` / `off` only to restore the Java gateway pass-filter semantics (anonymous connections; migration window / trusted internal network only). |
| `WS_SOCKETIO_PATH` | 否 / No | `/ws` | Socket.IO 兼容推送通道（socketioxide）的上下文路径，默认与 Java 的 `socketio.context` 一致（`/ws`），管理端 socket.io-client 直连 `VITE_WS_BASE`。与裸端点 `GET /ws/{userId}` 共用 `/ws`：engine.io 请求归 Socket.IO，其余仍走裸端点。设为 `/socket.io` 可恢复 2026-11-29 之前的 socket.io 生态默认路径。握手鉴权规则（`WS_AUTH_REQUIRED`）与裸端点相同。/ Context path of the Socket.IO-compatible push channel (socketioxide), defaulting to Java's `socketio.context` (`/ws`) so the admin frontend connects straight to `VITE_WS_BASE`. It shares `/ws` with the raw endpoint `GET /ws/{userId}`: engine.io requests go to Socket.IO, everything else still reaches the raw endpoint. Set `/socket.io` to keep the socket.io-ecosystem default used before 2026-11-29. Handshake auth (`WS_AUTH_REQUIRED`) is identical to the raw endpoint. |
| `SKIP_ACCESS_POLICY` | 否 / No | `false` | 开启后跳过 IP/UA 访问策略校验（开发期）。取值规则同 `REDIS_REQUIRED`。/ When on, skips the IP/User-Agent access-policy checks (dev only). Same value rule as `REDIS_REQUIRED`. |
| `WS_UPGRADE_RATE_LIMIT_PER_MINUTE` | 否 / No | `120` | Socket.IO 升级请求的每 IP 速率上限（次/分钟；`0` / 非法值回退默认）。升级请求在 101 之前先限速再鉴权，失败以裸状态码拒绝、不占文件描述符。/ Per-IP rate limit on Socket.IO upgrade requests per minute (`0` / invalid values fall back to the default). Upgrades are rate-limited and authenticated before the 101; a rejected request never holds a file descriptor. |
| `ARCHIVE_READ_RATE_LIMIT_PER_MINUTE` | 否 / No | `600` | 档案类（`*_doc`）端点的每 IP 读速率上限（次/分钟，进程内固定窗口；`0` / 非法值回退默认）。多实例部署时每个实例各有一份额度。/ Per-IP read limit for the `*_doc` archive endpoints (in-process fixed window; `0` / invalid values fall back to the default). Each replica keeps its own budget. |
| `WRITE_RATE_LIMIT_PER_MINUTE` | 否 / No | `600` | 写域（marker / marker_link / item / item_type / area / icon / icon_type / tag / tag_type）的每 IP 速率上限（次/分钟，进程内固定窗口；`0` / 非法值回退默认）。每次写都会把整份快照写进 `history` 并失效档案缓存，限流用于挡住脚本化紧循环。/ Per-IP rate limit for the content-editing writes (in-process fixed window; `0` / invalid values fall back to the default). Each write snapshots into `history` and invalidates the archive caches. |
| `CACHE_CLEAR_RATE_LIMIT_PER_MINUTE` | 否 / No | `30` | `/api/cache/*` 与 `/api/app/trigger/update` 的每 IP 速率上限（次/分钟，进程内固定窗口；`0` / 非法值回退默认）。这些端点会让全部档案缓存打冷并触发全表重算，限流用于挡住脚本化紧循环。/ Per-IP rate limit for the cache-refresh endpoints (`0` / invalid values fall back to the default). These endpoints cold-flush every archive cache and force full-table recomputation. |
| `TRUST_PROXY_HEADERS` | 否 / No | 未设置 / unset | 开启后信任反代的 `X-Real-IP` / `X-Forwarded-For`（nginx 反代后必须，否则访问策略与审计日志拿到反代地址）；取值非法时忽略并试下一个头，都不可用则回退连接地址。仅 `1` / `true` / `yes` / `on`（大小写不敏感）开启，其余值（含 `false` / `0` / 空串）一律不信任。/ When on, trust `X-Real-IP` / `X-Forwarded-For` from the reverse proxy (required behind nginx; otherwise access policy and audit logs see the proxy address); a malformed value is ignored and the next header is tried, falling back to the connection address. Only `1` / `true` / `yes` / `on` (case-insensitive) turn it on; every other value (including `false` / `0` / empty) keeps it off. |
| `INIT_ADMIN_USERNAME` / `INIT_ADMIN_PASSWORD` | 否 / No | `admin` / `admin123` | 仅 `cargo run --bin init_db` 首次播种开发者管理员时使用。/ Only used by `cargo run --bin init_db` when seeding the dev admin account. |
| `OAUTH_CLIENT_ID` / `OAUTH_CLIENT_SECRET` | 仅本地 / CI / `just dev` + e2e only | 空 / empty | `/oauth/token` 要求 OAuth **客户端**凭据（对照 `oauth_client_details` 表校验，Java Spring OAuth2 契约）。这两个值由 `scripts/init_db.py`（`just dev`）与 `scripts/seed_oauth_client.py` 用来播种匹配的客户端行，并由 `tests/python`、`scripts/e2e` 作为 Basic 头发送；服务端本身不读取它们，只看数据库行。须与前端 `VITE_API_AUTH_USERNAME` / `VITE_API_AUTH_PASSWORD` 一致；全新库没有客户端行时登录一律 401。/ OAuth **client** credentials for `/oauth/token` (verified against `oauth_client_details`, Java Spring OAuth2 contract). Consumed by the seeding scripts and the test harnesses — never by the server, which only reads the database row. Must match the frontend's `VITE_API_AUTH_*`; on a fresh database without a client row every login answers 401 (see `deploy/README.md`). |
| `E2E_VUE_FRONTEND` | 仅 `just dev` / `just dev` only | 无 / none | 本地 map_register_v3 前端项目绝对路径。/ Absolute path to the local map_register_v3 frontend project. |
| `E2E_USERNAME` / `E2E_PASSWORD` | 否 / No | 空 / empty | e2e 已鉴权断言使用的真实账号；未设置时对应测试**显式跳过**。/ A real backend account for authenticated e2e assertions; without it those tests SKIP explicitly. |
| `GCS_TEST_DB` | 否（仅测试）/ No (tests only) | 未设置 / unset | 未设置时真库集成测试跳过；**设置后连不上 Postgres 直接失败**（fail-closed，不再静默算通过）。开启时还启用**测试库门禁**：`DB_SCHEMA` 必须以 `gcs_test` / `migchain` 开头（防误删线上 `genshin_map` / `public` 表），且 `DB_HOST` 必须是回环地址（非回环需显式 `GCS_TEST_ALLOW_REMOTE=true`）。/ DB-backed integration tests skip when unset; **once set, Postgres connection failures panic** (fail-closed). When set, a test-schema guard also requires `DB_SCHEMA` to start with `gcs_test` or `migchain` and `DB_HOST` to be loopback (set `GCS_TEST_ALLOW_REMOTE=true` to override). |
| `GCS_TEST_ALLOW_REMOTE` | 否（仅测试）/ No (tests only) | 未设置 / unset | 仅 `GCS_TEST_DB` 开启时生效：设为 `true` 才允许 `DB_HOST` 指向非回环地址（默认拒绝，防误连共享库）。/ Only honoured when `GCS_TEST_DB` is set: `true` lets DB tests target a non-loopback host (off by default). |
| `GCS_TEST_REDIS` | 否（仅测试）/ No (tests only) | 未设置 / unset | 设置后 Redis 缺失、不可达或 `PING` 失败直接失败（fail-closed）；未设置时降级并打印提示。/ When set, a missing/unreachable Redis or failed `PING` panics (fail-closed); when unset the test degrades with a notice. |

### 真库集成测试 / Real-DB Integration Tests

- `res_db` 在开启 `GCS_TEST_DB` 时要求 MinIO 可达（缺失同样直接失败），需对照
  本地全栈 `tests/docker/docker-compose.e2e.yml` 运行；CI 的 `DB integration`
  job 不提供 MinIO，不跑 `res_db`。
- CI 的 `DB integration` job 携带 `GCS_TEST_DB=1 GCS_TEST_REDIS=1` 并显式设置
  `DB_HOST=127.0.0.1` / `REDIS_HOST=127.0.0.1`，在同一个库里按字母序一次调用
  运行十二个测试二进制：`user_db`、`api_db`、`redis_cache_db`、
  `write_integrity_db`、`write_validation`、`oauth_client_db`、
  `system_contract_db`、`tag_domain`、`score_parity_test`、
  `marker_create_validation`、`login_policy_db`、`migration_chain_test`。
  其 `DB_SCHEMA` 显式设为 `gcs_test_ci`（满足测试库门禁的前缀约定）。
- **在同一个 schema 里重复运行前**先重建 schema 并清空独占的 Redis：套件会留下
  行、序列状态和带 epoch 的结果缓存，第二轮可能假失败（CI 每次都是全新库）。
- **本地并行跑多个工作区时**：每个 runner 必须使用**独占的 `DB_SCHEMA`**
  （真库测试会删并重建所配置 schema 里的表）**以及独占的 Redis 实例**——
  后端把 BinaryMD5 档案结果缓存在硬编码的 Redis 1 号库（库号写死在
  `packages/database/src/lib.rs`，无环境变量可改），键形如
  `binmd5:result:{epoch}:…`，不同 schema 共用同一个 Redis 会互相读到对方的
  档案分页，造成假失败或假通过。
- Windows 上跑真库测试同样需走 IPv4 回环地址（`DB_HOST` / `REDIS_HOST` 缺省
  已是 `127.0.0.1`；若显式设置请用 `127.0.0.1` 而非 `localhost`）。

- `res_db` requires a reachable MinIO under `GCS_TEST_DB` (failing closed when
  missing); run it locally against `tests/docker/docker-compose.e2e.yml`. The
  CI `DB integration` job provisions no MinIO and excludes `res_db`.
- The CI `DB integration` job sets `GCS_TEST_DB=1 GCS_TEST_REDIS=1` with
  explicit `DB_HOST=127.0.0.1` / `REDIS_HOST=127.0.0.1` and `DB_SCHEMA=gcs_test_ci`
  and runs twelve test binaries in one invocation, alphabetically, against the
  same database: `user_db`, `api_db`, `redis_cache_db`, `write_integrity_db`,
  `write_validation`, `oauth_client_db`, `system_contract_db`, `tag_domain`,
  `score_parity_test`, `marker_create_validation`, `login_policy_db`, and
  `migration_chain_test`.
- **Test-schema guard**: with `GCS_TEST_DB` set, `DB_SCHEMA` must start with
  `gcs_test` or `migchain` (the suites drop and recreate tables), and `DB_HOST`
  must be loopback unless `GCS_TEST_ALLOW_REMOTE=true` is set. Locally use e.g.
  `DB_SCHEMA=gcs_test_local`; never point DB tests at `genshin_map` or `public`.
- **Before re-running in the same schema**, recreate the schema and flush the
  exclusive Redis: the suites leave rows, sequence state and epoch-keyed result
  caches behind, and a second round can fail spuriously (CI starts from a fresh
  database every time).
- **Running multiple local worktrees in parallel**: every runner needs an
  **exclusive `DB_SCHEMA`** (the tests drop and recreate tables in the
  configured schema) **and an exclusive Redis instance** — BinaryMD5 archive
  results are cached in Redis database `1` (hard-coded in
  `packages/database/src/lib.rs`, with no env override) under keys shaped
  `binmd5:result:{epoch}:…`; sharing one Redis across schemas cross-reads
  archive pages and causes false failures or false passes.
- On Windows, use the IPv4 loopback address (`DB_HOST` and `REDIS_HOST`
  already default to `127.0.0.1`; if setting them explicitly, use `127.0.0.1`
  rather than `localhost`).

## 工作区结构 / Workspace Layout

```text
packages/
  utils/      # 通用工具、数据结构 / shared utilities & data structures
  database/   # 数据库实体与连接 / DB entities & connection
  migration/  # sea-orm 数据库迁移工具 / sea-orm database migrations
  functions/  # 业务逻辑层 / business logic
  router/     # axum 路由与中间件 / axum routes & middlewares
tests/
  rust/       # 单元、契约与真库集成测试 / unit, contract & real-DB tests
```

## 文档 / Documentation

完整架构、设计决策与指南位于 `docs/` 目录（多语言）：

Full architecture, design decisions, and guides live under `docs/`
(multilingual):

- **[简体中文文档](./docs/zh-Hans/README.md)** — 架构、构建、API 参考、Java 同步路线图
- **[English docs](./docs/en/README.md)** — architecture, building, API reference, Java-sync roadmap

## 提交规范 / Commit Convention

本项目遵循 celestia-island 组织的 [gitmoji 提交规范](https://gitmoji.dev)。
所有提交信息（subject line）必须为**英文**，以 gitmoji 开头、首字母大写、
以句号结尾。钩子由
[`celestia-devtools`](https://github.com/celestia-island/celestia-devtools)
在 `git commit` 时强制校验。

This project follows the celestia-island org
[gitmoji convention](https://gitmoji.dev). All commit subjects must be in
**English**, starting with a gitmoji, capitalized, and ending with a period.
The [`celestia-devtools`](https://github.com/celestia-island/celestia-devtools)
commit-msg hook enforces this on every `git commit`.

详见 / See: [提交规范](./docs/zh-Hans/guides/commit-message-convention.md) /
[Commit Convention](./docs/en/guides/commit-message-convention.md)

## 迭代工作流 / Iteration Workflow

`master` 是唯一主线，受分支保护：**任何补丁都必须以 PR 形式合入**。
从最新 master 切主题分支（`feat/`、`fix/`、`test/`、`docs/`、`refactor/`、
`chore/`），PR 标题同样遵循 gitmoji 规范（squash 合并后 PR 标题即合并提交的主题），
CI 全绿后经 `celestia-devtools pr-merge`（或 `gh()` 代理函数）squash 合并，
合并后删除分支。历史 `dev` 分支已封存为 tag `archive/dev-snapshot`。

Master is the single protected mainline: **every patch lands via a PR**. Cut a
topic branch (`feat/`, `fix/`, `test/`, `docs/`, `refactor/`, `chore/`) from the
latest master, keep the PR title in the gitmoji format (it becomes the squash
merge subject), wait for green CI, then squash-merge via
`celestia-devtools pr-merge` (or the `gh()` proxy function) and delete the
branch. The historical `dev` branch is archived as tag `archive/dev-snapshot`.

迭代计划与未完成事项 backlog 见 / See [PLAN.md](./PLAN.md)。

## 许可证 / License

本项目为空荧酒馆（kongying-tavern）所有。详见仓库历史与上游 Java 项目。
