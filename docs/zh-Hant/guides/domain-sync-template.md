# 域同步模板（Java → Rust）

> [← 返回索引](../README.md) · 全局進度見 [Java 同步路線圖](./sync-with-java-roadmap.md)

從 Java 側移植一個業務域到 Rust，需按下列**五層**依次落地。每一層都有固定位置與
命名約定，遵循約定後域與域之間結構一致、易於審查。以 `area` 域爲貫穿示例。

## 五層模式

| 層 | 位置 | 內容 |
| --- | --- | --- |
| 1. 實體 | `packages/database/src/models/<domain>/` | sea-orm `Entity`/`Model`/`Column`，套用 `impl_safe_operation!` |
| 2. DTO/VO | `packages/utils/src/types/` 與 `src/models/` | 請求/響應結構（`XxxListRequest`、`XxxVO`、`CommonResponse`） |
| 3. 業務 | `packages/functions/src/functions/api/<domain>.rs` | `do_list` / `do_get` / `do_add` / `do_update` 等異步函數 |
| 4. 路由 | `packages/router/src/routes/api/<domain>/` | axum 處理函數 + `mod.rs` 註冊 `Router` |
| 5. 測試 | `tests/rust/tests/<domain>/` | 端到端冒煙測試 |

## area 域迷你示例

**第 1 層 · 實體** `packages/database/src/models/area/area.rs`：

```rust
# [derive(Clone, Debug, DeriveEntityModel, Deserialize, Serialize)]
# [sea_orm(table_name = "area", schema_name = "genshin_map")]
pub struct Model {
    pub version: i64,                       // 樂觀鎖
    #[sea_orm(primary_key)] pub id: i64,
    pub del_flag: bool,                     // 軟刪除
    pub name: String,
    pub parent_id: i64,
    // ...其餘字段
}
impl_safe_operation! { /* 列出 update_time/del_flag 列 */ }
```

**第 2 層 · DTO** `packages/utils/src/models/`：定義 `AreaListRequest`、
`AreaVO`、`AreaListResponse`，並以 `CommonResponse<T>` 統一包裝。

**第 3 層 · 業務** `packages/functions/src/functions/api/area.rs`：

```rust
pub async fn do_list(auth: AuthInfo, payload: AreaListRequest)
    -> Result<CommonResponse<AreaListResponse>>
{
    let rows = area_model::Entity::find_safety()      // 自動過濾 del_flag
        .filter(area_model::Column::ParentId.eq(payload.parent_id))
        .all(&*DB_CONN).await?;
    // 映射爲 VO、裝進 CommonResponse
}
```

**第 4 層 · 路由** `packages/router/src/routes/api/area/list.rs` + `mod.rs`：

```rust
pub async fn list(ExtractAuthInfo(auth): ExtractAuthInfo,
                  Json(payload): Json<AreaListRequest>)
    -> Result<impl IntoResponse, (StatusCode, String)> {
    match _functions::functions::api::area::do_list(auth, payload).await {
        Ok(v) => Ok((StatusCode::OK, Json(v))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, format!("{e}"))),
    }
}
// mod.rs: .route("/get/list", post(list::list)) ...
```

**第 5 層 · 測試** `tests/rust/tests/area/area_domain_test.rs`：純編譯期與中繼資料
斷言（校驗表名與 `hidden_flag` / `version` 欄位），無需資料庫連線。需要真實
資料庫的整合測試位於 `tests/rust/tests/*_db_test.rs` 與
`write_validation_test.rs`：未設定 `GCS_TEST_DB` 時跳過，**設定後連不上
Postgres 直接失敗（fail-closed）**；依賴 Redis 的測試（`redis_cache_db` 及
`api_db` 的 OAuth 工作階段斷言）在設定 `GCS_TEST_REDIS` 時同樣 fail-closed
（未設定時降級並列印提示）；`res_db` 在 `GCS_TEST_DB` 開啓時需要 MinIO，由
本地 `tests/docker/docker-compose.e2e.yml` 全棧執行，CI 的 `DB integration`
job 不執行它。

## 檢查清單

- [ ] 實體經 `impl_safe_operation!` 獲得軟刪除 + 樂觀鎖
- [ ] 與欄位比較的整數帶該欄位的 Rust 型別（`-1i64` / `0i32`）：sqlx 按
  SQL 文字快取預編譯語句，同一句 SQL 背後出現兩種寬度會在連線池的連線上
  失敗——`source_guard` 測試拒絕裸字面量
- [ ] 分頁端點統一經 `Pagination::resolve()` 取視窗，不自行截斷 `size` 或計算
  偏移；排序鍵按 Java `List<String>` 解析，未知鍵忽略
- [ ] 真庫用例在同庫順序執行下成立：用自增 id 播種前先對齊序列；用例依賴的表
  自己建，不指望排在前面的二進位目標恰好建過
- [ ] DTO 在 `utils` 包，業務層不直接返回 sea-orm `Model`
- [ ] 路由統一用 `ExtractAuthInfo` + `CommonResponse`
- [ ] 冒煙測試覆蓋至少 list/get/add/update/delete 五個路徑
- [ ] commit subject 符合 gitmoji 規範
