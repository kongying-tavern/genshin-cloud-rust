# 架構概覽

> [← 返回索引](../README.md) · 構建請見 [構建指南](./building.md)

本項目是一個 `axum` + `sea-orm` 的單體後端，按四個 Cargo 包自底向上分層。依賴
方向嚴格單向：`router → functions → database → utils`，任何反向引用都會在編譯
期被發現。

## 四包分層

| 包 | 職責 | 關鍵內容 |
| --- | --- | --- |
| `utils` | 通用基礎 | DTO/VO 類型（`src/types/`、`src/models/`）、`SafeEntityTrait` 宏、JWT、`CommonResponse` 包裝 |
| `database` | 數據訪問 | sea-orm 實體，按域組織於 `src/models/<domain>/`，全局 `DB_CONN` 連接池 |
| `migration` | 資料庫遷移 | 獨立 `sea-orm-migration` 包（`_migration`，依賴 `database`），維護建表與增量遷移 |
| `functions` | 業務邏輯 | `src/functions/api/<domain>.rs` 提供 `do_*` 異步函數，編排實體讀寫與緩存 |
| `router` | 接入層 | axum 路由 `src/routes/api/<domain>/`、中間件（鑑權、IP 提取、User-Agent 提取）、二進制 `_router` |

## 請求流

```text
HTTP 請求
  │
  ▼
axum Router（tower 中間件鏈：tracing / CORS / ExtractAuthInfo）
  │
  ▼
路由處理函數  packages/router/src/routes/api/<domain>/<op>.rs
  │   提取 ExtractAuthInfo + Json/Path
  ▼
業務函數      packages/functions/src/functions/api/<domain>.rs :: do_*
  │   編排校驗、緩存查詢、實體讀寫
  ▼
SafeEntityTrait  packages/utils/src/db_operations.rs
  │   find_safety / update_safety / delete_safety（軟刪除 + 樂觀鎖）
  ▼
sea-orm ─► PostgreSQL（資料 + 令牌工作階段）      moka（進程內緩存）      minio（對象存儲）
```

對應的 mermaid 圖：

```mermaid
flowchart TD
    A[HTTP Request] --> B[axum Router + Middlewares]
    B --> C[Route Handler<br/>router/routes/api/&lt;domain&gt;]
    C --> D[Business Function<br/>functions/api/&lt;domain&gt;::do_*]
    D --> E{Cache hit?}
    E -- yes --> R[CommonResponse]
    E -- no --> F[SafeEntityTrait]
    F --> PG[(PostgreSQL)]
    F --> MN[(MinIO)]
    PG --> R
    MN --> R
    R --> Z[HTTP Response]
```

## SafeEntityTrait 模式

所有內容域實體通過 `impl_safe_operation!` 宏（`packages/utils/src/db_operations.rs`）
獲得安全操作：`find_safety`（過濾 `del_flag=false`）、`update_safety`（帶
`version` 樂觀鎖，`WHERE version = last_version` 並自增）、
`update_safety_strict`（同一語句直接執行，把 0 行結果轉成領域錯誤——更新型
handler 用它把並發衝突暴露給客戶端，按 id 刪除仍保持容忍：0 行=已刪除）、
`delete_safety`（置 `del_flag=true` 軟刪除）與 `restore_safety`（反向恢復
`del_flag=false`，用於重新提交已刪除的關聯）。`update_safety` 生成的 UPDATE
刻意不帶 `del_flag`（避免整行寫回誤復活已軟刪記錄），因此軟刪除必須走
`delete_safety`，復活必須走 `restore_safety`。宏還把
`ActiveModelBehavior::before_delete` 改爲直接報錯，從而在運行期禁止硬刪除。
這套模式是 Rust 側對 Java 側 `BaseEntity` + MyBatis-Plus 邏輯刪除/樂觀鎖的對齊實現。

## 會話存儲與 MinIO 集成點

- **會話存儲**（`token_store`，`SESSION_STORE`）：每個 access / refresh 令牌（`jti`）的服務端狀態。每次鑒權都要求 jti 仍在存儲裏，缺失即已吊銷（登出 / 踢人 / 改密 / 刷新輪換）；存儲無法應答時，`required` 的實現直接拒絕。同一個 `TokenStore` 端口有兩個實現：`pg`（預設；Kirino 的 PostgreSQL 會話 + 單次憑證存儲，走業務連接池，表 `rbac_sessions` / `kirino_subject_versions` / `oauth_refresh_tokens` 由遷移建好；重啟不丟會話，多副本一致，恆 fail-closed）、`memory`（單進程參考實現，僅測試）。

- **進程內緩存（不需要 Redis）**：登入 / IP 限流是有界的進程內固定窗口計數；BinaryMD5 檔案頁緩存在 moka 裏，鍵中帶 epoch 計數（`invalidate_all` 推進 epoch，見 [BinaryMD5 歸檔導出](../designs/binarymd5-archive-export.md)）。`packages/functions/src/functions/api/cache.rs` 暴露按域的緩存刷新端點（area、item、marker、`icon_tag`、notice 等），`router/src/routes/api/cache/` 對應路由。多副本部署下限流與緩存按副本獨立。

- **MinIO**：`router/src/routes/api/res/upload.rs` 處理資源上傳（圖標、圖片等）。

`bz2doc` 桶已預置，規劃中用於 BinaryMD5 歸檔存儲。

- **歸檔匯出（`*_doc`）**：`item_doc` / `marker_doc` / `marker_link_doc` / `icon_doc` / `tag_doc` 端點從
  PostgreSQL 即時生成 GZIP 壓縮的 JSON 資料，以壓縮位元組的 MD5 為鍵供客戶端
  增量同步（對應 Java 側 BinaryMD5 壓縮歸檔管線）。

本地預設位址為 `127.0.0.1:5432`（Postgres，會話表也在這個 schema 裏）；MinIO
保持預設 `http://localhost:9000`——配套的 `docker-compose` 棧見 `dev.compose.yml`。

## 設定開關

布林環境開關由同一張真值表解析（`packages/utils/src/env_flags.rs`）。預設關閉的
開關（`SKIP_ACCESS_POLICY`、`JWT_ACCEPT_HS256`、`TRUST_PROXY_HEADERS`）只有
`1` / `true` / `yes` / `on`（去首尾空白、大小寫不敏感）才開啟；預設開啟的
`WS_AUTH_REQUIRED` 只有 `0` / `false` / `no` / `off` 才關閉。其餘寫法一律保持預設
——`TRUST_PROXY_HEADERS=False` 不會靜默信任可偽造的請求標頭，`WS_AUTH_REQUIRED=No`
不會靜默跳過握手校驗。

`TRUST_PROXY_HEADERS` 開啟後依序從 `X-Real-IP`、`X-Forwarded-For` 取客戶端位址；
不是 IP 位址的值被忽略並試下一個候選，都不可用則回退連線位址。

圖片位址改寫（`ICON_PROXY_BASE`；觸發 host 來自 `ICON_PROXY_HOSTS`，預設為舊開發期
MinIO 圖床）位於 `functions/src/functions/api/mod.rs`，只在
建構回應時施加——圖標列表 / 單個 VO、`icon_doc` 與 `tag_doc` 檔案、標籤單個 / 列表
VO、上傳返回的 `fileUrl`——從不改寫庫裏的值，並且冪等：已經是 `/cdn/img-proxy`
形態的位址先解回來源再包裹，重複提交代理位址不會再嵌套一層。
