# 構建指南

> [← 返回索引](../README.md) · 架構請見 [架構概覽](./architecture.md)

## 前置條件

- **Rust 工具鏈**：由倉庫根 `rust-toolchain.toml` 鎖定爲 `stable`，並自帶

`rustfmt`、`clippy` 組件。首次進入倉庫時 `rustup` 會自動安裝。

- **[`just`](https://github.com/casey/just)**：所有構建/測試/鉤子命令的統一入口。
- **Docker**（僅本地調試需要）：用於一鍵拉起 Postgres、Redis、MinIO。
- **`celestia-devtools`**：提交規範與快取守護工具，來自
  [celestia-island/celestia-devtools](https://github.com/celestia-island/celestia-devtools)，
  安裝：`pip install git+https://github.com/celestia-island/celestia-devtools.git`
  （也可 clone 後 `pip install -e .`）。共享配方經 `just fetch` 暫存到已
  gitignore 的 `./.just/celestia-devtools.just`（不入庫），由 `justfile`
  以 `import?` 可選引入；可用 `just fetch` 或 `celestia-devtools init --force`
  重新整理。

## 常用命令

```bash
just init          # celestia-devtools init + cargo fetch（聯網一次，之後離線）
just hooks         # 安裝 commit-msg 鉤子（強制 gitmoji）
just build         # 構建 router（release；release 配置 LTO + opt-level=z）
just build --dev   # 調試構建
just build --clean # 先 cargo clean 再構建
just check         # cargo check --workspace --all-targets
just run           # 運行 _router 二進制
just dev           # 實時調試運行（拉起 Rust 後端 + Vue 前端）
just test          # 全工作區測試（--no-fail-fast）
just ci            # fmt-check + clippy + check + test（CI 等價）
just fmt           # cargo fmt + Markdown 格式化
```

`just fmt` / `just ci` 裡的 Markdown 與 Cargo.toml 排版來自 celestia-devtools 的
共享 recipe（`just fetch` 暫存到 gitignored 的 `.just/`）。**未暫存時**這兩個
recipe 不存在，`just fmt-check` 會報 `justfile does not contain recipe
`fmt-markdown``——此時用 `cargo fmt --all -- --check` 與 `cargo fmt --all`
代替，它們就是 CI 真正強制的部分；乾淨複製上 `fmt-check` 不可用是已知限制
（不阻塞，CI 的 hygiene job 會先 `celestia-devtools init` 再檢查）。

## `.env` 檔案

在倉庫根目錄建立 `.env`（供 `just dev`、`scripts/*.py` 與 `docker compose`
讀取；`_router` 行程本身直接讀取行程環境變數，沒有內建 `dotenv` 載入器，直接
執行 `just run` 或 `cargo run --bin _router` 前需先在 shell 匯出）。以下範例
與根目錄 `dev.compose.yml` 棧一致：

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
# REDIS_USERNAME=          # 可選
# REDIS_PASSWORD=          # 可選

# MinIO（S3 相容）
MINIO_BASE_URL=http://localhost:9000
MINIO_ACCESS_KEY=genshin_cloud
MINIO_SECRET_KEY=genshin_cloud

# Server
# PORT=80                  # 可選；預設 80
JWT_SECRET=<openssl rand -base64 48>
```

> `JWT_SECRET` 為必填項（行程啓動時校驗，缺失即拒絕啓動）。`DB_HOST` 與
> `REDIS_HOST` 預設回落為 `127.0.0.1` 而非 `localhost`：Windows 上 `localhost`
> 先解析為 `::1`，Docker Desktop 僅監聽 IPv4 的埠會使連線一直掛起到逾時而
> 不回退。MinIO 存取密鑰在使用物件儲存路徑時必填。完整變數清單與預設值見根
> `README.md` 的「環境變數」章節與 `.env.example`。

## OAuth 客戶端行（本地登入的前置）

`/oauth/token` 的每一類 grant 都要求 **OAuth 客戶端**憑據（Java Spring OAuth2
契約），對照 `oauth_client_details` 表校驗。表由遷移
`m20261129_000001_oauth_client_details` 建（`cargo run --bin init_db`），但遷移
**不播種**客戶端行——全新庫上沒有任何客戶端，登入一律 401。

在 `.env` 裏設置一對客戶端憑據，取值與前端 `.env` 的
`VITE_API_AUTH_USERNAME` / `VITE_API_AUTH_PASSWORD` 相同（本地用明顯的假值
即可）：

```env
OAUTH_CLIENT_ID=<fake-client-id>
OAUTH_CLIENT_SECRET=<fake-client-secret>
```

配置後 `just dev` 的初始化步驟（`scripts/init_db.py`）會在遷移之後自動寫入
匹配的行（冪等；`--check` 模式不寫）。也可以手動執行：

```bash
OAUTH_CLIENT_ID=<fake-client-id> OAUTH_CLIENT_SECRET=<fake-client-secret> \
  python scripts/seed_oauth_client.py
```

該腳本只往 loopback 庫寫、以 `{noop}` 編碼存儲，僅供本地 / CI；生產客戶端行
的寫法見 `deploy/README.md`。

## 本地依賴（docker-compose）

倉庫根目錄的 `dev.compose.yml`（**僅用於本地，非生產**）一鍵啓動三個服務：

| 服務 | 端口 | 憑據 |
| --- | --- | --- |
| Postgres | 5432 | 用戶/密碼/庫名均爲 `genshin_map` |
| Redis | 6379 | 無密碼 |
| MinIO | 9000（S3）/ 9001（控制檯） | `genshin_cloud` / `genshin_cloud` |

啓動：`docker compose -f dev.compose.yml up -d`。

## 真庫整合測試

`tests/rust/` 下的真庫測試在未設定 `GCS_TEST_DB` 時跳過，**設定後連不上
Postgres 直接失敗（fail-closed）**。依賴 Redis 的測試（`redis_cache_db` 與
`api_db` 的 OAuth 工作階段斷言）在設定 `GCS_TEST_REDIS` 時同樣 fail-closed，
未設定時降級並列印提示。`res_db` 在 `GCS_TEST_DB` 開啓時需要 MinIO（本地用
`tests/docker/docker-compose.e2e.yml` 全棧執行，CI 不執行）。本地並行跑多個
工作區時，每個 runner 必須使用**獨佔的 `DB_SCHEMA`**（測試會刪並重建所設定
schema 裏的表）**和獨佔的 Redis 實例**（BinaryMD5 結果快取在硬編碼的 Redis
1 號庫，見 `packages/database/src/lib.rs`，鍵形如 `binmd5:result:{epoch}:…`）。
Windows 上請保持 `DB_HOST` / `REDIS_HOST` 為 `127.0.0.1` 而非 `localhost`。

**測試庫門禁**：設定 `GCS_TEST_DB` 後，`DB_SCHEMA` 必須以 `gcs_test` 或
`migchain` 開頭（測試會刪並重建所設定 schema 裏的表，缺省會回退 `genshin_map`
——那正是線上共享 schema 的名字），且 `DB_HOST` 必須是回環位址（非回環需顯式
`GCS_TEST_ALLOW_REMOTE=true`）。本地請顯式設 `DB_SCHEMA=gcs_test_local`。

CI 的 `DB integration` job 在同一個庫裏（`DB_SCHEMA=gcs_test_ci`）按字母序一次
呼叫執行十二個真庫二進位目標（`api_db`、`login_policy_db`、
`marker_create_validation`、`migration_chain_test`、`oauth_client_db`、
`redis_cache_db`、`score_parity_test`、`system_contract_db`、`tag_domain`、
`user_db`、`write_integrity_db`、`write_validation`）。在這個順序下要守住兩條規則：用自增
id 播種、且前序套件用過顯式 id 時，自己把序列對齊到 `max(id) + 1`（`write_validation`
與 `marker_create_validation` 對 `sys_user` / `marker` 這樣做——`api_db` 用顯式
id 播種這兩張表且不推進序列）；不要依賴別的二進位目標恰好建好的表（`redis_cache_db`
用的是 `api_db` 建的 `area` 表），自己建。在同一個 schema 裏重複執行前先重建
schema 並清空 Redis——套件會留下行、序列狀態和帶 epoch 的結果快取。

## CI（GitHub Actions）

`.github/workflows/` 下共有 11 個工作流：

- **`rust.yml`**：`Build & Check`（`cargo fmt --check` / `check` /
  `clippy --workspace --all-targets -- -D warnings` / `build --release`），
  外加按根 `Cargo.toml` 聲明的 `rust-version = "1.94"` 做 `MSRV check`
  （下限來自 sqlx 0.9）。
- **`test.yml`**：`Test (ubuntu-latest)` 與 `Test (windows-latest)`（執行
  `--lib` / `--bins` / `--tests`）、`DB integration`（Postgres + Redis，
  `GCS_TEST_DB=1 GCS_TEST_REDIS=1`、顯式 `DB_HOST` / `REDIS_HOST = 127.0.0.1`，
  執行 `user_db`、`api_db`、`redis_cache_db`、`write_integrity_db`、
  `write_validation`、`oauth_client_db`、`system_contract_db`、`tag_domain`、
  `score_parity_test`、`marker_create_validation`、`login_policy_db`、
  `migration_chain_test` 十二個二進位目標，
  不含 `res_db`）、  `Python e2e` 回歸與 `Secrets Scan`（`trufflehog`）。
- **`commit-msg-lint.yml`**：自 2026-11-06 觸發策略起僅手動
  `workflow_dispatch` 執行，按 PR 號以 `celestia-devtools` 校驗提交主題。
- **`pr-title-check.yml`**：自 2026-11-06 觸發策略起僅手動
  `workflow_dispatch` 執行，按需校驗 PR 標題格式。
- **`deny.yml`**：`cargo-deny` 依賴安全/授權條款/來源檢查，另每週定時掃新公告。
- **`hygiene.yml`**：`actionlint`（workflow 語法）、`shellcheck`（shell 腳本）
  與 `justfile drift`（共享配方漂移檢測）。
- **`coverage.yml`**：`cargo-llvm-cov` 覆蓋率報告（僅供參考，不做閾值門禁）。
- **`bench.yml`**：Criterion 基準測試（配 Postgres、`GCS_TEST_DB=1` 與
  `DB_SCHEMA=gcs_test_bench`，資訊性；缺 `DB_SCHEMA` 會觸發測試庫門禁斷言）。
- **`ci-cache.yml`**：`CI Cache Policy` 檢查（`master` push 或手動觸發）。
- **`docker.yml`**：`Build image`（PR 上驗證構建；官方倉 `kongying-tavern`
  的 `master` push 與 `v*` tag 構建並推送 GHCR 生產映像檔）。
- **`docs.yml`**：`docs/**`（或 `docs.yml`）變更時檢出釘住的 `lagrange`
  v0.3.48 原始碼，先構建其 hikari shell 渲染器，再經它構建多語言文件並部署到
  GitHub Pages。

本地 `just ci` 即為 CI 的等價命令，提交前跑一遍可避免流水線紅燈。
