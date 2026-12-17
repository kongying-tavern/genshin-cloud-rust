# 构建指南

> [← 返回索引](../README.md) · 架构请见 [架构概览](./architecture.md)

## 前置条件

- **Rust 工具链**：由仓库根 `rust-toolchain.toml` 锁定为 `stable`，并自带

`rustfmt`、`clippy` 组件。首次进入仓库时 `rustup` 会自动安装。

- **[`just`](https://github.com/casey/just)**：所有构建/测试/钩子命令的统一入口。
- **Docker**（仅本地调试需要）：用于一键拉起 Postgres、Redis、MinIO。
- **`celestia-devtools`**：提交规范与缓存守护工具，来自
  [celestia-island/celestia-devtools](https://github.com/celestia-island/celestia-devtools)，
  安装：`pip install git+https://github.com/celestia-island/celestia-devtools.git`
  （也可 clone 后 `pip install -e .`）。共享配方经 `just fetch` 暂存到已
  gitignore 的 `./.just/celestia-devtools.just`（不入库），由 `justfile`
  以 `import?` 可选引入；可用 `just fetch` 或 `celestia-devtools init --force`
  刷新。

## 常用命令

```bash
just init          # celestia-devtools init + cargo fetch（联网一次，之后离线）
just hooks         # 安装 commit-msg 钩子（强制 gitmoji）
just build         # 构建 router（release；release 配置 LTO + opt-level=z）
just build --dev   # 调试构建
just build --clean # 先 cargo clean 再构建
just check         # cargo check --workspace --all-targets
just run           # 运行 _router 二进制
just dev           # 实时调试运行（拉起 Rust 后端 + Vue 前端）
just test          # 全工作区测试（--no-fail-fast）
just ci            # fmt-check + clippy + check + test（CI 等价）
just fmt           # cargo fmt + Markdown 格式化
```

`just fmt` / `just ci` 里的 Markdown 与 Cargo.toml 排版来自 celestia-devtools 的
共享 recipe（`just fetch` 暂存到 gitignored 的 `.just/`）。**未暂存时**这两个
recipe 不存在，`just fmt-check` 会报 `justfile does not contain recipe
\`fmt-markdown\``——此时用 `cargo fmt --all -- --check` 与 `cargo fmt --all`
代替，它们就是 CI 真正强制的部分；本仓库的 `fmt-check` 在未暂存 `.just/` 的
干净克隆上不可用是已知限制（不阻塞，CI 的 hygiene job 会先 `celestia-devtools
init` 再检查）。

## `.env` 文件

在仓库根目录创建 `.env`（供 `just dev`、`scripts/*.py` 与 `docker compose`
读取；`_router` 进程本身直接读取进程环境变量，没有内建 `dotenv` 加载器，直接
执行 `just run` 或 `cargo run --bin _router` 前需先在 shell 导出）。以下示例
与根目录 `dev.compose.yml` 栈一致：

```env
# PostgreSQL
DB_HOST=127.0.0.1
DB_PORT=5432
DB_USERNAME=genshin_map
DB_PASSWORD=genshin_map
DB_DATABASE=genshin_map

# Redis
REDIS_HOST=127.0.0.1
REDIS_PORT=6379
# REDIS_USERNAME=          # 可选
# REDIS_PASSWORD=          # 可选

# MinIO（S3 兼容）
MINIO_BASE_URL=http://localhost:9000
MINIO_ACCESS_KEY=genshin_cloud
MINIO_SECRET_KEY=genshin_cloud

# Server
# PORT=80                  # 可选；默认 80
JWT_SECRET=<openssl rand -base64 48>
```

> `JWT_SECRET` 为必填项（进程启动时校验，缺失即拒绝启动）。`DB_HOST` 与
> `REDIS_HOST` 缺省回落为 `127.0.0.1` 而非 `localhost`：Windows 上 `localhost`
> 先解析为 `::1`，Docker Desktop 仅监听 IPv4 的端口会使连接一直挂起到超时而
> 不回退。MinIO 访问密钥在使用对象存储路径时必填。完整变量清单与默认值见根
> `README.md` 的「环境变量」章节与 `.env.example`。

## OAuth 客户端行（本地登录的前置）

`/oauth/token` 的每一类 grant 都要求 **OAuth 客户端**凭据（Java Spring OAuth2
契约），对照 `oauth_client_details` 表校验。表由迁移
`m20261129_000001_oauth_client_details` 建（`cargo run --bin init_db`），但迁移
**不播种**客户端行——全新库上没有任何客户端，登录一律 401。

在 `.env` 里设置一对客户端凭据，取值与前端 `.env` 的
`VITE_API_AUTH_USERNAME` / `VITE_API_AUTH_PASSWORD` 相同（本地用明显的假值
即可）：

```env
OAUTH_CLIENT_ID=<fake-client-id>
OAUTH_CLIENT_SECRET=<fake-client-secret>
```

配置后 `just dev` 的初始化步骤（`scripts/init_db.py`）会在迁移之后自动写入
匹配的行（幂等；`--check` 模式不写）。也可以手动执行：

```bash
OAUTH_CLIENT_ID=<fake-client-id> OAUTH_CLIENT_SECRET=<fake-client-secret> \
  python scripts/seed_oauth_client.py
```

该脚本只往 loopback 库写、以 `{noop}` 编码存储，仅供本地 / CI；生产客户端行
的写法见 `deploy/README.md`。

## 本地依赖（docker-compose）

仓库根目录的 `dev.compose.yml`（**仅用于本地，非生产**）一键启动三个服务：

| 服务 | 端口 | 凭据 |
| --- | --- | --- |
| Postgres | 5432 | 用户/密码/库名均为 `genshin_map` |
| Redis | 6379 | 无密码 |
| MinIO | 9000（S3）/ 9001（控制台） | `genshin_cloud` / `genshin_cloud` |

启动：`docker compose -f dev.compose.yml up -d`。

## 真库集成测试

`tests/rust/` 下的真库测试在未设置 `GCS_TEST_DB` 时跳过，**设置后连不上
Postgres 直接失败（fail-closed）**。依赖 Redis 的测试（`redis_cache_db` 与
`api_db` 的 OAuth 会话断言）在设置 `GCS_TEST_REDIS` 时同样 fail-closed，
未设置时降级并打印提示。`res_db` 在 `GCS_TEST_DB` 开启时需要 MinIO（本地用
`tests/docker/docker-compose.e2e.yml` 全栈运行，CI 不运行）。本地并行跑多个
工作区时，每个 runner 必须使用**独占的 `DB_SCHEMA`**（测试会删并重建所配置
schema 里的表）**和独占的 Redis 实例**（BinaryMD5 结果缓存在硬编码的 Redis
1 号库，见 `packages/database/src/lib.rs`，键形如 `binmd5:result:{epoch}:…`）。
Windows 上请保持 `DB_HOST` / `REDIS_HOST` 为 `127.0.0.1` 而非 `localhost`。

**测试库门禁**：设置 `GCS_TEST_DB` 后，`DB_SCHEMA` 必须以 `gcs_test` 或
`migchain` 开头（测试会取消并重建所配置 schema 里的表，缺省会回退 `genshin_map`
——那正是线上共享 schema 的名字），且 `DB_HOST` 必须是回环地址（非回环需显式
`GCS_TEST_ALLOW_REMOTE=true`）。本地请显式设 `DB_SCHEMA=gcs_test_local`。

CI 的 `DB integration` job 在同一个库里（`DB_SCHEMA=gcs_test_ci`）按字母序一次
调用运行十二个真库二进制（`api_db`、`login_policy_db`、
`marker_create_validation`、`migration_chain_test`、`oauth_client_db`、
`redis_cache_db`、`score_parity_test`、`system_contract_db`、`tag_domain`、
`user_db`、`write_integrity_db`、`write_validation`）。在这个顺序下要守住两条规则：用自增
id 播种、且前序套件用过显式 id 时，自己把序列对齐到 `max(id) + 1`（`write_validation`
与 `marker_create_validation` 对 `sys_user` / `marker` 这样做——`api_db` 用显式
id 播种这两张表且不推进序列）；不要依赖别的二进制恰好建好的表（`redis_cache_db` 用的
是 `api_db` 建的 `area` 表），自己建。在同一个 schema 里重复运行前先重建 schema
并清空 Redis——套件会留下行、序列状态和带 epoch 的结果缓存。

## CI（GitHub Actions）

`.github/workflows/` 下共有 11 个工作流：

- **`rust.yml`**：`Build & Check`（`cargo fmt --check` / `check` /
  `clippy --workspace --all-targets -- -D warnings` / `build --release`），
  外加按根 `Cargo.toml` 声明的 `rust-version = "1.94"` 做 `MSRV check`
  （下限来自 sqlx 0.9）。
- **`test.yml`**：`Test (ubuntu-latest)` 与 `Test (windows-latest)`（运行
  `--lib` / `--bins` / `--tests`）、`DB integration`（Postgres + Redis，
  `GCS_TEST_DB=1 GCS_TEST_REDIS=1`、显式 `DB_HOST` / `REDIS_HOST = 127.0.0.1`，
  运行 `user_db`、`api_db`、`redis_cache_db`、`write_integrity_db`、
  `write_validation`、`oauth_client_db`、`system_contract_db`、`tag_domain`、
  `score_parity_test`、`marker_create_validation`、`login_policy_db`、
  `migration_chain_test` 十二个二进制，不含 `res_db`）、  `Python e2e` 回归与 `Secrets Scan`（`trufflehog`）。
- **`commit-msg-lint.yml`**：自 2026-11-06 触发策略起仅手动
  `workflow_dispatch` 运行，按 PR 号以 `celestia-devtools` 校验提交主题。
- **`pr-title-check.yml`**：自 2026-11-06 触发策略起仅手动
  `workflow_dispatch` 运行，按需校验 PR 标题格式。
- **`deny.yml`**：`cargo-deny` 依赖安全/许可证/来源检查，另每周定时扫新公告。
- **`hygiene.yml`**：`actionlint`（workflow 语法）、`shellcheck`（shell 脚本）
  与 `justfile drift`（共享配方漂移检测）。
- **`coverage.yml`**：`cargo-llvm-cov` 覆盖率报告（仅供参考，不做阈值门禁）。
- **`bench.yml`**：Criterion 基准测试（配 Postgres、`GCS_TEST_DB=1` 与
  `DB_SCHEMA=gcs_test_bench`，信息性；缺 `DB_SCHEMA` 会触发测试库门禁断言）。
- **`ci-cache.yml`**：`CI Cache Policy` 检查（`master` push 或手动触发）。
- **`docker.yml`**：`Build image`（PR 上验证构建；官方仓 `kongying-tavern`
  的 `master` push 与 `v*` tag 构建并推送 GHCR 生产镜像）。
- **`docs.yml`**：`docs/**`（或 `docs.yml`）变更时检出钉住的 `lagrange`
  v0.3.48 源码，先构建其 hikari shell 渲染器，再经它构建多语言文档并部署到
  GitHub Pages。

本地 `just ci` 即为 CI 的等价命令，提交前跑一遍可避免流水线红灯。
