# Java 同步路線圖

> [← 返回索引](../README.md) · 單域移植步驟見 [域同步模板](./domain-sync-template.md)

Rust 後端的目標是與 Java 參考實現 `genshin-map-cloud` 功能對齊。Java 側的
大致範圍：約 30 個控制器、約 20 個實體，覆蓋地圖內容域（area/icon/item/marker
及其 type/tag 變體、notice/route/history）與系統域（user/role/device/invitation/
`action_log`），以及 OAuth2/JWKS 鑑權、BinaryMD5 壓縮歸檔導出、打點（punctuate）
審批流、評分（score）生成等能力。

移植按七個優先級批次推進，每批儘量做到可獨立合併、可獨立冒煙測試。

## 移植優先級

| 批次 | 域 / 特性 | 關鍵實體與能力 | 複雜度 | 狀態 |
| --- | --- | --- | --- | --- |
| 1 | **area + marker** | `area`、`marker` 實體；CRUD + 軟刪除 + 樂觀鎖；`SafeEntityTrait` 宏定型 | 中 | **已完成** — 作爲參考樣板 |
| 2 | **icon / item / tag 系列** | `icon`、`icon_type`、`item`、`item_type`、`item_common`、`tag`、`tag_type`；含 copy/join/move_type、`specialFlag` 過濾 | 中高 — 實體多、關聯複雜 | **已完成**（`item_doc` 等由 api_db 測試覆蓋） |
| 3 | **notice / history（route 除外）** | `notice`（validity 排序規則）、`history`。Java 的 `route` 域**有意不移植**：`route` 公共模型留在 `models/common/` 以保持 schema 對齊，但 `/api/route` 端點不提供 | 低中 — 結構相對獨立 | **已完成** |
| 4 | **打點審批流 + 評分** | `punctuate`、`punctuate_audit`（pass/reject/delete，含角色校驗與事務化晉升）、`score`（data/generate，字段級加權） | 高 — 狀態機 + 生成邏輯 | **打點審批流已棄用**（暫存表 `marker_punctuate` 隨 schema 保留）；`score` 已完成 |
| 5 | **系統域** | `user`、`role`、`device`、`invitation`、`action_log`、`archive`（rename/delete_slot 已補齊） | 中 — 鑑權與權限耦合 | **已完成** — 登錄設備登記 + access_policy 校驗已接線 |
| 6 | **BinaryMD5 歸檔導出** | `item_doc`、`marker_doc`、`marker_link_doc` 的 bin/md5 端點；GZIP 壓縮 + 雙層緩存（moka 進程內 + Redis 二級，TTL 3600s） | 高 — 二進制協議還原 | **已完成** |
| 7 | **OAuth2 / JWKS** | `oauth` 路由（password / QQ / client_credentials）、`/.well-known/jwks.json`、access_policy 檢查、scope 映射 | 高 — 安全敏感 | **已完成** — RS256 簽名與 RSA JWKS；**JWK 輪換**經 `JWT_RSA_VERIFY_KEYS` 實現（歷史公鑰保持可驗證並隨 JWKS 發佈；由 `tests/rust/tests/jwks_rotation_test.rs` 覆蓋）；HS256 模式下 JWKS 返回空 key set（不泄露 HMAC 密鑰） |

## 當前狀態

- 全部七個批次主體已落地，五層貫通（實體 → DTO → 業務 → 路由 → 測試）。
  真庫業務斷言分佈在 `api_db_test.rs`、`write_validation_test.rs`、
  `write_integrity_db_test.rs`、`redis_cache_db_test.rs`、`user_db_test.rs` 與
  `oauth_client_db_test.rs`、`system_contract_db_test.rs`、`tag_domain_test.rs`、
  `score_parity_test.rs` 與 `marker_create_validation_test.rs`（CI `DB integration`
  job 攜帶
  `GCS_TEST_DB=1 GCS_TEST_REDIS=1` 執行，連不上 Postgres / Redis 時直接失敗
  fail-closed），另加本地全棧含 MinIO 執行的 `res_db_test.rs`：覆蓋 area
  增刪查與事務化級聯刪除、寫路徑局部更新 / 校驗 / 樂觀鎖、`item_doc` /
  `marker_doc` / `icon_doc` / `marker_link` 連線圖 / `score`、`item_common`
  刪除、OAuth 客戶端 / 策略 / 裝置 / QQ 登入、JWKS、快取穩定與刷新。
  （打點審批流已棄用，`punctuate`/`punctuate_audit` 路由與模型已移除。）

- `SafeEntityTrait` + `impl_safe_operation!` 宏穩定，新域套用模板即可。

## 已知差距（與 Java 的剩餘差異）

- HS256 模式下 JWKS 為空 key set（簽名密鑰不對外公佈）；JWK 輪換僅 RS256 模式提供（見批次 7，覆蓋於 `tests/rust/tests/jwks_rotation_test.rs`）。
- **有意不移植**（對齊套件會把它們列為差異，因為 Java 側有應答）：
  `/api/route` 端點（實體保留以維持 schema 對齊）、`/api/punctuate` 與
  `/api/punctuate_audit`（審批流已棄用，暫存表保留）、`/v3/api-docs`。
- **Java 在套件覆蓋的部分端點上直接返回 HTTP 500**（2026-12-02 在執行中的
  Java 棧實測，響應體是 Spring Boot 預設錯誤體
  `{error,message,path,status,timestamp}`）：空體或全 null 欄位的
  `POST /api/area/get/list`、`POST /api/marker/get/page`（Mapper SQL 缺一個
  `and`）、`POST /api/item/get/list_byid` 傳 `[]`、`POST /system/invitation/list`、
  `POST /system/action_log/list`、`GET /api/res/get`、`/api/jwk/...` 以及負數
  id 的 `/api/marker/get/list_byid`。這些是 Java 自身的缺陷，本倉庫按文件化的
  成功 / 業務錯誤形態應答；因此這些用例仍列在差異裡，但基線是失敗的 Java 側，
  不是 Rust 回歸。
- 資料庫 schema 與真實庫的偏差待資料驗證（`marker_linkage` 空值列、

`sys_user_archive` 結構綁定等）。

- 文件翻譯：`docs/` 僅保留 en / zh-Hans / zh-Hant 三種語言並同步維護。

## 2026-10 對齊波次（Java 凍結倉 + map_register_v3 最新前端）

對照 Java `dev-single`（2026-09 凍結）與 `map_register_v3` `origin/dev`
（2026-09-23，alova + 靜態 protobuf 解碼器）逐端點復審後補齊的差異（詳見
zh-Hans 版逐條記錄）：

- `GET /api/marker_doc/list_markers`：全量點位導出（GZIP 的

`MarkerVoList` protobuf + creator/updater 使用者小表）。

- `GET /api/res/get` 與 `PUT /api/res/upload/image`：去重上傳契約

（物件鍵 = 客戶端 filePath，重複上傳顯式報錯）。

- `DELETE /api/cache/icon`：補齊 Java `CacheController` 契約；

`iconTag` 舊通道保留。

- icon 域 VO `name` → `tag` 並補齊全欄位。
- `POST /api/marker/get/list_byid` 接受雙形態請求體。
- 信封補齊：`users` 全欄位、item/icon 列表接入、分頁補 `size`。
- oauth token 補 GET 方法與 urlencoded body 通道。
- 邀請碼查詢返回精簡 VO；`HistoryOperationType` 補 IconTag=5；

marker 新增請求欄位放寬為 serde 缺省（`markerTitle/itemList/markerCreatorId/hiddenFlag`，
不含 `position`；見 2026-12-09 第二波）。

## 2026-10 第二波（遺留項落實）

- **history 寫路徑補齊**：marker 更新/刪除/tweak 與 item 更新/刪除現在

落 history 行（記錄**變更前**狀態的 camelCase DTO JSON，含 md5）。

- **score 生成對齊 Java 演算法**：相鄰歷史對差分（fields 按欄位計次、

chars 按 `markerTitle`/content 的 Levenshtein 距離）、首尾比對條目合成、
記帳歸屬「前一條建立者 × Asia/Shanghai 日桶」。

- **圖片直鏈統一改寫**：`ICON_PROXY_BASE` 現對 icon 響應、res 的

`fileUrl` 與 `tag_doc` 一併生效（開發期 MinIO 圖床無 CORS 標頭）。生效範圍與
冪等語義見下文 2026-12-09 第二波，以那裏為準。

- **`item_type` 更新請求** hiddenFlag 放寬為 serde 缺省。
- **WS 契約更新**：確認最新前端已遷 socket.io；遷移前本地樹的

`?token=` 補丁在前端倉 `fix/ws-token-query` 分支。

- **WS 遷移決策落地**：後端經 `socketioxide` 提供 Socket.IO 兼容通道，
  契約與鑑權規則見 ws-frontend-contract 決策。

- **WS 上下文路徑對齊**：Socket.IO 通道預設改掛 Java 的上下文路徑 `/ws`
  （`WS_SOCKETIO_PATH` 預設值，2026-11-29 前為 `/socket.io`），與裸端點
  `GET /ws/{userId}` 按請求分流；鑑權不放寬，Java 匿名可連仍是有意偏離。
  見 ws-frontend-contract 2026-11-29 節。

## 2026-11 寫入路徑校驗對齊（前端一致性報告）

前端一致性報告（2026-11-13，針對線上 Rust 構建的 130 個場景）指出寫入 /
業務路徑會把 Java 後端接受的請求拒絕或答錯。本輪對照凍結的 Java
`dev-single`（Jackson 2.12 請求語義）逐項補齊：

- **請求體按 Jackson 語義解析**（area / marker / `marker_link` / device /
  invitation / score 域）：欄位缺省與顯式 `null` 等價，未知欄位忽略，數字
  字串按數值強制轉換（`"5"` → 5，空串 / `"null"` → null，浮點截斷取整）。
  只有 Jackson 同樣拒絕的形態才在反序列化階段失敗。助手函數位於
  `_utils::models::marker::jackson`。

- **Java 業務校驗與原文案一併移植**（`DomainError::Business`，即 HTTP 200 +
  信封；介面返回的文案與 Java 逐字一致，以下保留 Java 原文的簡體字）：
  area 的 `父节点不能为空` / `指定的父节点无效` / `地区名称不能为空` /
  `地区代码不能为空` / `地区不存在`；`marker_link` 的 `无效的关联节点ID`
  （端點缺省 / null / ≤ 0）/ `不能将点位关联到自身` / `关联数据不可为空`；
  device 的 `用户ID不能为空`；invitation 的 `邀请码不能为空` / `用户名不能为空` /
  `错误的邀请码，请重试`；score 的 `无效的时间范围` / `无效的时间颗粒度`。

- **`POST /api/area/get/list`** 對齊 Java `listArea`：`isTraverse=true` 自
  `parentId`（缺省 `-1`）逐層遍歷後代，每層都套用調用者的可見性過濾；
  `isTraverse=false` 只取 `parentId`（缺省 `-1`）的直接子級；兩者都按
  `sortIndex` 降序（穩定排序）。掛在不存在父級上的孤兒地區、不可見地區的
  整棵子樹因此不再出現在列表裡。`isTraverse` 缺省保留舊行為（返回全部可見
  地區），不複製 Java 的 NPE 500。

- **`users` 字典**：`POST /api/area/get/{id}` 與 `POST /api/area/get/list`
  帶建立人 + 更新人（Java `UserAppenderService`）。

- **`POST /api/area/update`**：請求體未攜帶的欄位保持庫中原值（Java
  `BeanUtils.copyNotNull`），不再被預設值 0 覆蓋；`version` 可選。把地區挪到
  另一個父級時，舊父級的 `isFinal` 改按**挪動之前**的子級數量重算（Java
  `recalculateAreaIsFinal(parentId, true)`）：唯一子級被挪走的舊父級會重新
  變成末端——此前它會永遠停留在非末端。

- **`PUT /api/area/add`**：把公共物品（`item_area_public`）複製進新地區
  （Java `createArea`）；與 Java 一致，複製品是不帶類型關聯的新物品行。

- **`PUT /api/marker/single`**：`markerCreatorId` 恆寫當前登入使用者（Java
  2026-08-13 修復），請求值被忽略。**`POST /api/marker/single`**：未攜帶的
  `markerTitle` / `position` / `hiddenFlag` / `picture` / `pictureCreatorId`
  保持原值；`itemList` 缺省 / null
  不動現有關聯（Java `saveMarkers`，顯式列表含 `[]` 才全量替換）；`id` 缺省
  返回 `该点位已更新，请重新提交`，不再是 422。history 行、點位行與物品關聯
  在同一事務內提交（Java `@Transactional`），被樂觀鎖拒絕的更新不會留下
  history；tweak 端點同理。

- **ID 列表**（`areaIdList` / `itemIdList` / `typeIdList` / `markerIdList`、
  `list_byid` 的裸陣列、`marker_link/delete` 的 ids）接受數字字串，列表內的
  null 元素跳過。

- **`POST /system/device/list`**：`userId` 必填；`deviceId` / `ipv4` 與 Java
  一致為模糊匹配（`LIKE`）。**`POST /system/device/update`**：`id` 缺省或
  設備不存在返回 `data:false`；`status` 可選。

- **`POST /system/invitation/info`**：先校驗 `code` 再校驗 `username`；邀請碼
  存在但屬於其他使用者名時返回 `data:null`。`/update` 的 `roleId` 缺省落
  VISITOR、`remark` 缺省落空串、`accessPolicy` 缺省落空列表；
  `DELETE /system/invitation/{id}` 冪等（恆 `data:true`）。

- **`POST /api/score/data` 與 `/generate`**：查詢範圍對齊到 +08:00 日曆日
  （Java `calculateSpan`），首尾兩個不完整日不再被丟棄。（更正：Rust 是有意按
  +08:00 對齊，Java 的日界取自 JVM 預設時區——容器部署即 UTC；見下文
  2026-12-09 第二波。）

有意不複製（Java 的缺陷或崩潰）：`isTraverse` 缺省、點位 `id` 缺省、點位
`itemList` 缺省、地區不存在時的更新 / 刪除——Java 均為 NPE 500；地區名過長時
返回 200 + `请求失败` 而非 500。

2026-12-02 起有意偏離：`DELETE /api/icon/delete/{iconId}` 拒絕刪除仍被引用的
圖示——未刪除的物品 / 物品分類 / 地區裡任一 `icon_id` 指向它時，返回 HTTP 200 +
`该图标已被引用，无法删除（物品 3、物品分类 1、地区 2）`（按此固定順序只列非零
的類別），不做任何寫入；引用全部軟刪後才允許刪除。`icon_type_link` 是圖示自身
的分類歸屬，隨圖示一起軟刪；遺留 `tag` 表是圖示的舊目錄項，不參與判定。Java 的
`deleteIcon` 不校驗引用（其級聯還誤按 `icon_type_link.id` 刪除），刪除後物品 /
分類 / 地區留下懸空 `iconId`，而圖示文件只含未刪除的圖示，受影響條目在客戶端
拿不到圖示定義。此前本文檔把它寫成「有意偏離」，實際從未有過該守衛（2026-12-01
核實並更正，2026-12-02 經確認補實現）。這是對齊套件 `invariant.icon.dangling-ref`
與 `cross-entity.test.ts` 對應用例上的有意差異，需在前端側登記豁免。

~~本輪之後仍未閉合的跟進項：地區更新不校驗客戶端 `version`~~ ——2026-12-09
閉合：`POST /api/area/update` 現按客戶端 `version` 條件更新，過期返回
`data:false`（見下方 2026-12-09 波次）。

### 2026-12-02 全量重放確認的其餘刻意偏差

同日以對齊套件全量重放（151 條用例採集 181 個觀測快照，雙端各自 151/151 通過）
復核後，以下差異是**有意保留**的 Rust 行為，不是待修缺陷；前端側需按 PLAN.md
的口徑登記豁免：

- **access token 有效期 30 分鐘**（`EXPIRED_APPEND_DURATION`），自 2026-12-24
  起與 Java `JwtAccessToken`（`expires_in: 1800`）同節律。此前的 15 天放寬按
  維護者結論撤回：DSP 票據壽命必須 ≥ access token 有效期，而設計意圖是票據
  隨令牌刷新而刷新，所以 token 必須保持 30 分鐘節律（15 天的 token 要麼讓
  用戶卡在邊緣 403 而前端收不到 401 不會刷新，要麼把票據壽命放大到 15 天）。
  前端沿用 Java 時代的 30 分鐘刷新邏輯，無需改動。
- **refresh 輪換吊銷舊 access token**：Redis 可達時刷新以 `GETDEL` 原子輪換，
  舊 refresh 立即作廢、配對的舊 access 同時吊銷。Java 刷新後舊 access 仍有效
  （對齊場景 `auth.protected.valid-token` 上 Java 200 / Rust 401）。前端必須在
  刷新成功後替換本地 access token。
- **響應不帶網關會話 cookie**：Java 的公開入口是 Spring Cloud Gateway，令牌響應
  會被網關追加 `Set-Cookie: KSP-Sign=…` / `KSP-Payload=uid=…&exp=…`（網關側
  登錄票據，用於後續請求的會話粘滯）；Rust 是直接暴露的後端、無狀態 JWT，不寫
  這類 cookie（登錄 / 刷新 / 前端登錄用例上的 `set-cookie` 差異）。前端不使用
  這兩個 cookie。
- **`/.well-known/jwks.json` 可直接取到**：Java api-core 自身實現了
  `JwkController`（直連 13081 返回 200），但網關 13080 未路由該路徑，公開入口
  因此 404；Rust 在公開入口直接返回 key set。這是審計與網關退出後的必備端點。
- **`list_byid` 接受裸數組與空數組**：`/api/marker/get/list_byid` 的 Java 簽名只收
  `MarkerSearchVo` 對象（裸 `[]` 反序列化失敗 → 400），`/api/item/get/list_byid`
  的 Java 簽名只收 `List<Long>`（空數組進 MyBatis `IN ()` → 500）；Rust 兩種形態
  都接受，空數組返回 200 + 空列表。兩個後端對非空數組的語義一致，前端無需依賴
  這兩個錯誤碼。
- **`WWW-Authenticate` 文案固定**：無效令牌的挑戰固定為
  `Bearer error="invalid_token", error_description="Invalid or expired token", …`，
  不回顯 Java 的解碼異常細節（`Missing dot delimiter(s)` 等）。

同一輪重放裡，以下差異**不修**（Java 自身缺陷/崩潰，見上文「有意不複製」）：
26 個 Java 500 崩潰場景、`/api/route/**` 與 `/api/punctuate/**` 兩個未移植域
（Rust 404）。其餘差異為運行期隨機 id / runId 前綴與比對噪聲。

### 2026-12-08 二進位檔案複核補充的兩條基線缺陷

同日對 `marker_doc` / `item_doc` 兩個檔案域做逐位元組複核時，確認 Java 側有兩處
**自身不確定 / 自身陳舊**的行為，Rust 不複刻：

- **`list_markers` 的 `itemList` 順序在 Java 側不確定**。`MarkerDaoImpl`
  有兩個 itemList 生產路徑：`refreshMarkerBinaryList` 經 `getMarkerVoGroups`
  顯式 `.sorted(comparingLong(itemId))`；而 `list_markers` / `list_byid` 經
  `listMarkerById` **完全不排序**，`generateMarkerItemInfo` 用
  `parallelStream().compute(...)` 往 `ConcurrentHashMap` 累積，順序隨執行緒
  排程變化。實測同一份資料 Java 對 marker 120 回傳 `[2509, 119]`，而庫內按
  `marker_item_link.id` 是 `[119, 2509]`（反序）。Rust 固定按關聯列主鍵升序
  輸出，保證自身位元組可重現；不能也不應去對齊一個未定義順序。前端
  `ArchiveSelector` 取 `itemList[0].itemId` 推斷存檔縮圖地區，該取值在
  Java 側本就不穩定，屬於基線缺陷。
- **Java 的 `item_doc` / `marker_doc` 檔案靜默丟棄 BETA 分組**。Java 把每個
  `hidden_flag` 分組切頁的入口是 `CacheSplitterEnum.findSplitter(hiddenFlag)`，
  按**列舉名**匹配分片器：`HiddenFlagEnum` 的取值是
  `NORMAL/INVISIBLE/BETA/EASTER_EGG`，而 `CacheSplitterEnum` 只宣告了
  `NORMAL/INVISIBLE/TEST/EASTER_EGG`（`ItemCacheSplitter.splitTest` /
  `MarkerCacheSplitter.splitTest` 只在位置上對應 flag 2，名稱對不上）。
  `refreshItemBinaryList` / `refreshMarkerBinaryList` 在 `findSplitter` 返回
  null 時跳過該組，BETA 分頁因此永遠寫不進 Caffeine、也不出現在 md5 清單裏
  ——同一份資料實測 Java `item_doc` 只有 3,845 筆，而庫內活資料 4,115 筆，
  缺的正是 270 筆的 BETA 組。Rust 按 flag id 鍵控分頁並匯出 BETA 分頁
  （按呼叫者角色的可見性過濾下發：僅 ADMIN 與 MAP_BETA 可見，對應 Java
  `RoleEnum.userDataLevel` 的同一受眾設計），因此**分頁數與筆數合理地
  不同**。這是 Java 側未修復的缺陷；比對檔案內容時仍須先對齊兩側的資料
  快照時點。（本文件早先把這一差距誤歸因爲「Java 快取是行程啓動時的快照」
  ——不成立：Caffeine 陳舊同樣會讓筆數變少，但缺的分組來自分片器名稱缺口，
  2026-12-09 已在 Java 原始碼中核實。）
- **檔案分頁 MD5 不可跨實作重用**。即使欄位順序已按 fastjson2 的字母序輸出，
  兩端位元組流仍有三處已知差異：

  - **null 處理不同**。Java 的檔案統一經
    `JSON.toJSONString(..., JsonUtils.defaultWriteFeatures)` 序列化，該特性集
    沒有 `WriteNulls`，null 欄位的鍵**整個從 JSON 裏省略**；Rust 的
    `serialize_compress_md5`（serde）則顯式輸出鍵和 `null`。對 JS 消費方來說
    唯一的區別在解構預設值上：`undefined`（Java）會取預設值，`null`（Rust）
    不會。Rust 目前保留顯式 null 形態——這是已知差異，不是一致。
  - Java `ItemVo.createTime` / `updateTime` 是 `String`（歷史列偶有數字）。
  - GZIP 實作與壓縮等級也不同。

  Rust 的 MD5 只保證同一實作內穩定；前端快取鍵不得跨後端重用一個檔案 MD5。

> 2026-12-08 的修復把 `marker_doc` 的可見性口徑收斂到與 JSON 端點同一份
> `valid_marker_ids_query`（補 `marker_item_link` / `item` / `area` 三表軟刪
> 與 `area.hidden_flag`），修復後 `list_markers` 的點位集合與 Java 完全一致
> （101,920 = 101,920，解碼後位元組數同為 24,139,153）。

## 2026-11 信封對齊波次（Java → Rust 雙環境比對）

以 2026-11-13 的 Java → Rust 雙環境比對報告為輸入，對照 Java 源碼逐端點

復核響應信封、`users` 字典與列表 `data` 形態後補齊的差異（信封契約詳見

[API 參考概覽](./api-reference.md#響應信封)）：

- **成功 `message`**：`CommonResponse` 成功信封的 `message` 由空串改為

Java `Codes.SUCCESS` 的固定文案「成功」；錯誤信封沿用各自的業務文案。

- **`users` 取數口徑**：統一為 Java `UserAppenderService` —— 當前返回

記錄的**建立者 ∪ 最後編輯者**（此前多數端點只取建立者，公告列表取的是

過濾後的全集），且不再過濾軟刪用戶（Java `selectUserWithDelete`）。

新接入 `POST /api/icon/get/single/{iconId}` 與 `POST /api/icon_type/get/list`。

- **列表預設分頁**：無參請求統一為第 1 頁 10 條（Java `PageSearchDto`）。

此前 `POST /api/icon/get/list` 在分頁參數缺省時返回全量圖標卻標

`size: 10`，`POST /api/history/get/list` 預設取 20 條。

- **隱式排序**：Java 沒有 ORDER BY 的查詢（history、icon、`icon_type`、

公告）不再附加 Rust 自擬的排序，無參請求取到的行集與 Java 一致；
`POST /api/item/get/list` 補上 Java 的 `ORDER BY …, id ASC` 穩定鍵，
`POST /api/item/get/list_byid` 按 `sortIndex` 倒序。公告列表實現 Java 的

多鍵比較器排序（此前恆按 `sortIndex` 倒序並忽略請求的 `sort`），並修正

`channels: []`、`getValid: false`、空白 `title` 的過濾語義。

- **`POST /api/marker/get/id` 的結果順序（第二輪評測 P3，登記偏離）**：Java 的
  查詢沒有 ORDER BY，列序取決於堆序、可能隨請求變化；Rust 有意按 id 升序返回
  確定性行列集。該 id 列表的已知用途不依賴列序。

- **`typeIdList` 過濾**：`POST /api/item/get/list` 在 `typeIdList: []`（前端

未選類型時的預設請求）時返回空頁；Java 此時仍與 `item_type_link` 聯表並

要求關聯未刪除。現為：缺省不過濾、`[]` 取至少有一條有效類型關聯的物品、

非空按類型過濾（命中集為空仍是空頁）；圖標列表的空列表同 Java 視為

不過濾。契約見 [API 參考概覽](./api-reference.md#列表過濾的-typeidlist)。

- **元素欄位集**：去掉 Java VO 沒有的 `delFlag`（history、`icon_type`）與

`iconTag`（item）；`countSplit` 恆為 `{}`，物品列表的 `count` 無關聯時

為 0；用戶列表與邀請列表記錄補齊 Java `SysUserVo` / `SysUserInvitationVo`

的全欄位（`version` / `updaterId` / `updateTime`）；
`POST /api/item_common/get/list` 的記錄改為 Java

`ItemAreaPublicVo`（`id` 是關聯行 ID，不再是物品 ID）。

- **角色列表**：`GET /system/role/list` 的 `sort` 恆為 `null`（Java

`CglibUtil.copy` 不拷貝 `int → Integer` 的屬性），測試打點員的 `code` 由

`MAP_NEIGUI` 改為 Java `RoleEnum.MAP_BETA`（前端 `RoleTypeEnum` 按此

查權限掩碼表）。

本波次未處理、留待跟進：邀請列表的 `code` / `username` 在 Java 側是模糊
匹配；公告的 `transformer`（HTML → Unity 富文本）尚未實現。（`item_type` /
`area` 列表的 `users` 字典與用戶列表的 `username` 模糊搜尋已補齊；~~各分頁域
200 條的 `size` 上限會截斷前端按 500 條/頁發起的全量同步~~ ——2026-12-09
第二波閉合：上限改為登記在案的 10000 行防護上限，見下文「分頁與列表過濾」。）

## 2026-12-01 業務層線協議對齊波次

- **邀請碼標量強轉與消費校驗順序**：`Invitation*Request` 字串欄位經
  `jackson::optional_string` 相容 JSON 數字與布林強轉（對齊 Jackson 2.12）；
  `POST /system/invitation/consume` 改為先校驗 `username` 空白、再校驗 `code`
  空白、再做 `validateInviteCode` 格式校驗、最後按 `(code, username)` 命中邀請
  記錄，文案與順序與 Java 一致。
- **邀請碼格式**：產生與校驗對齊 Java `SysUserInvitationDaoImpl`——
  `sign1-sign2-uuid`，`sign1` 為 `"site." + uuid` 的 sha256、`sign2` 為
  `uuid + ".yuanshen"` 的 md5，各自截短；兩個後端共用一張邀請表，任一側簽發的
  碼都能通過另一側的校驗。`POST /system/invitation/update` 建立邀請時不採納
  請求裡的 `code`、一律簽發新碼，與 Java 以新實體落庫的行為一致；`code` 只有
  剛好屬於被編輯的 `(code, username)` 行時才保留（本倉庫原先原樣存入呼叫方
  給的 code，留空時簽發 12 位 hex 碼）。`POST /system/invitation/info`
  對非簽名格式的碼返回 `错误的邀请码，请重试`（原先只要庫裡有就接受），格式正確
  但 `(code, username)` 未命中時返回 `data:null`（原先另行查庫判斷碼是否存在）。
  `consume` 建出的使用者改為沿用邀請上的 `remark` 與 `accessPolicy`（未設定或
  JSON `null` 存 `[]`）、空白 `nickname` 存空字串、邀請無角色時回落 VISITOR
  （對齊 Java `consumeInvitation`）。
- **用戶註冊（`/system/user/register/qq` 與 `/system/user/register`）**：缺省或
  `null` 的 `username` / `password` 進入業務層按 Java 文案返回 HTTP 200 錯誤；
  `register/qq` 補齊 Java 校驗鏈（空白校驗 → 純 ASCII `[1-9]\d{4,10}` 格式 →
  查重 → GBK 解碼的騰訊 QQ 頭像介面核驗 → 以 `username = qq`、拉取的 `nickname`、
  `q1.qlogo.cn` 頭像與 `MAP_USER` 角色落庫，忽略請求中的 `logo`/`remark`/
  `accessPolicy`）。註：騰訊頭像介面目前返回 `need login`，因此 Java 與 Rust
  兩側的 QQ 註冊當前均會在第 4 步被拒。刻意保留的 Rust 安全加固：每 IP 限流
  （最先執行）與 `ensure_password_policy`（≥ 8 字元，置於 Java 空白/格式校驗之後）。
- **`POST /api/marker/get/list_byid`**：補齊 Java `MarkerMapper.xml` 的
  `valid_id_list` 聯表過濾，僅返回至少關聯一條未刪且可見 `item` 與未刪且可見
  `area` 的點位。
- **`POST /api/marker/get/page`**：補上同一份 `valid_id_list` 過濾（Java
  `selectPageFilterByHiddenFlag`），物品全部不可見的點位不再出現在分頁裡。
  Java 該介面本身返回 HTTP 500（2026-11-13 報告實測；其 Mapper 把
  `${ew.customSqlSegment}` 與 `marker.hidden_flag` 直接拼接、缺 `and`），
  沒有可用的 Java 基線可比——過濾條件按該 SQL 的語義實現，分頁介面保持可用。
- **`marker_linkage.link_action`**：協議與儲存改為可空自由字串（`Option<String>`），
  未知值（如 `"LINE"`）無損讀寫且不再 400；寫入對齊 Java
  `StrUtil.blankToDefault(linkAction, "")`——缺省、null 與純空白一律存空字串
  （不寫 NULL：本倉庫早期 `init_db` 建出的該欄是 NOT NULL），讀側仍容忍 NULL；
  構圖邏輯按 Java 跳過未知/空白/空值。
- **`*BinaryPurged` 尾沿防抖與快取事件**：`ws_broadcast_debounced` 改為 30s
  尾沿防抖（對齊 Java `DebounceExecutor`）；新增點位不再廣播
  `MarkerLinkageBinaryPurged`；不再廣播 Java 與前端都沒有的
  `IconTagBinaryPurged`——`DELETE /api/cache/iconTag`（`icon` 快取的別名）
  與本倉庫遺留的 tag / `tag_type` 寫介面統一改廣播 `IconBinaryPurged`；
  `/api/cache/*` 的清除廣播同樣經去抖（Java `CacheController` 也是經
  `CacheService` 的去抖通道發出）。
- **OAuth token `message`**：`password` 與 `refresh_token` 授權在裝置/IP 策略
  未命中時返回 `"账户登录设备或IP存在波动，请注意账号安全"`，否則返回 `""`
  （對齊 Java `AuthorizationServerConfiguration`）。
- **`marker::do_delete` 歷史事務化**：刪除前快照與 `Deleted` 歷史列移入刪除事務內寫入。
- **回應 VO 欄位集逐一對齊 Java**：`AreaVO`、`ItemTypeVO`、`MarkerItemLinkVo`
  移除 Java VO 不存在的 `iconTag`（同步省去多餘的 `tag` 表全表掃描）；`MarkerVO`
  移除 `delFlag`；`MarkerLinkVO` 移除 `creatorId` 並補回可空 `extra`（無值時顯式
  輸出 `"extra": null`）。`marker_doc` JSON 歸檔頁、`marker_link_doc` 列表歸檔包
  以及點位歷史快照中的 `itemList` 同步消除多餘欄位並與 Java 對齊。
- **`POST /system/action_log/list`**：`SysActionLogVo` 補齊 `version` / `creatorId`
  / `updaterId` 並按 Java `SysActionLogController` 填充 `users` 字典；`action`
  改為自由字串（對齊 Java `SysActionLogSearchVo` / `SysActionLogVo`：請求
  參數支援標量強轉、空白值不過濾，回應原樣回傳庫內動作名，共享庫裡其它系統
  寫入的 `DSP_ISSUE` 等行不再解碼失敗），未知動作按等值查詢返回標準
  `PageListVo` 而非自造 `{note: ...}`；本倉庫的登入日誌寫入值固定為 `"LOGIN"`。
- **`POST /system/device/list`**：`SysUserDeviceVo` 補齊 `version` / `creatorId`
  / `updaterId` 與 6 鍵 `ipRegion`（對齊 Java `ClientUtils.Region`；設定可選
  環境變數 `IP2REGION_XDB_PATH` 時以純 Rust 查詢 ip2region v2 xdb，未設定或未命中
  時回退 Java 未知地區物件 `{isUnknown: true, country: "未知", ...}`）。
- **`POST /system/user/info/userList` 搜尋過濾**：`nickname` 與 `username` 統一改為
  轉義萬用字元的子字串 `LIKE '%...%'`（空白值不過濾），`roleIds: []` 與 `null` 均視為
  不過濾（對齊 Java `SysUserDao.searchPage`）。
- **`GET /api/res/get` 與 `PUT /api/res/upload/image`**：統一返回 `ResourceUploadVo`；
  未命中或未提供有效路徑時返回 `{"filePath": "", "fileUrl": ""}`（不再返回 `{}`）。

## 2026-12-09 寫路徑、檔案與積分對齊波次（第一波修復）

對照 Java 原始碼逐端點核實的契約修復，以及 Java 自身行為有誤時的刻意偏差。
每條寫清端點、Java 怎麼做（類別名 + 方法）、Rust 怎麼做、爲什麼。

### 寫路徑（area / icon / icon_type / item_type / item / item_common）

- **樂觀鎖策略**（`area/update`、`icon/update`、`item_type/update`、
  `icon_type/update`）：請求攜帶 `version` 時按客戶端版本做條件更新——
  `area/update` / `icon/update` 版本不符返回 `data:false` 且不寫庫（Java
  `AreaService.updateArea` / `IconService.updateIcon` 的
  `updateById(...) == 1`）。**未攜帶** `version` 時 Rust 沿用庫內當前版本
  做條件更新並自增（Java 的 `OptimisticLockerInnerInterceptor` 在實體
  version 爲 null 時不校驗也不遞增——只有 `icon/update` 會遇到新實體；其餘
  端點先查庫再 `copyNotNull`，實際本來就按庫內版本條件更新）。理由：並發
  寫入不能靜默互相丟更新。
- **`item_type/update` / `icon_type/update` 攜帶過期 `version`**：Java
  `ItemTypeService.updateItemType` / `IconTypeService.updateIconType` 忽略
  `updateById` 影響列數——不寫庫卻返回 `data:true`；Rust 拒寫並返回業務
  錯誤「数据已更新，请刷新后重试」（HTTP 200 + `errorStatus: 500`；不用
  403——前端對任何 401/403 都會登出）。
- **`item_type/update` / `icon_type/update` 未提交 `parentId`**：Java 的
  `!Objects.equals(entity.getParentId(), dto.getParentId())` 把「缺省」
  誤判爲變化，會把原父級錯誤地標成末端（`recalculate*IsFinal(parentId,
  true)`）；Rust 只在顯式提交了不同的 `parentId` 時才聯動新舊父級的
  `isFinal`。
- **`item/update/{editSame}`**（Java `ItemService.updateItem`）：
  - `typeIdList` 缺省或爲 `null`：Java `new HashSet<>(null)` 拋 NPE → 500；
    Rust 保持現有關聯不動。
  - `editSame == 1` 且自身物品已與同名集合重合：Java 的 `itemIds` 不去重——
    返回 `[id, id, …]`、重複寫 history、重複插 `item_type_link`；Rust 按
    出現順序去重。
  - 提交了庫裏不存在的 `id`：Java 不報錯（`selectList` 查不到就跳過）但
    返回值仍含該 id；Rust 同樣不報錯、返回值保留該 id，但類型關聯只對
    真實存在的物品寫。
  - `defaultCount`：Java `updateItem` 的 `.set(...)` 列表漏了這個欄位，
    編輯永不生效；Rust 提交了就更新。
  - Rust 的 `itemIds` 恰爲 `[自身 id] + 按請求裏新 name 查到的未刪除同名
    物品`，路由對 `editSame` 做嚴格 `== 1` 判定（Java 是
    `editSame.equals(1)`，`editSame = 2` 只改自身）。返回 `List<Long>` 的
    `allItemIds`（與 Java 及前端 `listItemById({ data: ids })` 一致）。
- **`icon/update` 版本過期**：Java 先改 `icon_type_link` 再發現版本不符
  返回 `false`——而返回 `false` 不觸發 `@Transactional` 回滾，分類關聯
  已被改掉；Rust 先比對版本，過期即不改圖標列與分類關聯，返回
  `data:false`。
- **`area/update` / `icon/update` 的 `id` 缺省或不存在**：Java `selectOne`
  返回 null 後 NPE → 500；Rust 返回業務錯誤「地区不存在」/ `Icon not
  found`。
- **`DELETE /api/area/{id}` 級聯刪除**：Java 的 `deleteMarkerAndItemInArea`
  誤把 `areaIdList` 傳給 `deleteBatchIds`（把地區 id 當物品 id 刪）；Rust
  按物品 id 軟刪，並且整條級聯（子樹地區、物品、點位關聯、獨佔點位、父級
  `isFinal` 重算）在同一事務裏提交（Java `deleteArea` 有 `@Transactional`；
  Rust 此前沒有事務）。
- **`item_type/add`** 新建節點恆爲末端（Java `addItemType.withIsFinal(true)`）；
  **`item_type/move/-1`** 可把子分類提升爲根分類（Java `moveItemType` 不要求
  目標存在）。
- **icon 標籤校驗（對齊修復，非偏差）**：`icon/add` 標籤不做 trim、空白報
  「图标标签不能为空」、查重包含已軟刪列（Java `getIcon(tagName, true)`）、
  文案「图标标签 [x]已存在」（無空格）；`icon/update` 查重只看未刪除的
  其它圖標（`getIcon(tagName, false)`）、文案「图标标签 [x] 已存在」（有
  空格）；`urlVariants` 缺省落 `{}`（Java
  `JsonUtils.merge(new HashMap<>(), …)`）。
- **局部更新語義（對齊 Java，契約更新）**：`icon/update`、
  `icon_type/update`、`item_type/update`、`item/update` 的業務欄位全部
  可空——缺省或 `null` 表示保持庫中原值（Java `BeanUtils.copyNotNull` /
  MyBatis-Plus `NOT_NULL` 策略）。
- **`item_common/delete/{itemId}`** 返回是否真的刪掉了一列（未刪除的關聯列
  `rows_affected == 1`）；重複刪除或不存在返回 `data:false`（與 Java
  `ItemCommonService.deleteCommonItem` 的 `delete(...) == 1` 一致）。
- **`icon_type/add` 缺省 `parentId`**（對齊修復）：Java
  `IconTypeService.addIconType` 對 null 的 id 與 null 的父級報
  「图标类型ID不允许与父ID相同，会造成自身父子」；Rust 原先靜默建出一個無名
  根分類。現在缺省與顯式 `null` 都返回該業務錯誤。
- **業務更新的 `update_time`**（缺陷修復）：每次 `update_safety` 寫入都會
  刷新 `update_time`，且只作用於未軟刪的列（`del_flag = false`），與
  MyBatis-Plus 的 `updateFill` 與邏輯刪除過濾一致。`Entity::update` 不會
  調用 `before_save` 鉤子，此前更新後 `update_time` 一直是建立時間；讀取之後
  被並發軟刪的列現在按樂觀鎖衝突「数据已更新，请刷新后重试」返回。

### 二進位檔案與積分

- `item_doc` / `marker_doc` 保留 BETA 分頁：Java 因 `CacheSplitterEnum` 的名稱
  缺口丟掉該分組（見上文 2026-12-08 節）；Rust 不復刻該缺陷。
- **`marker_doc` 分頁檔案**：點位按 id 升序；每個點位的 `itemList` 按 itemId
  升序（Java `getMarkerVoGroups` 顯式 `.sorted(comparingLong(itemId))`）；
  沒有有效物品關聯的點位不進檔案（Java 同樣過濾 `itemList` 爲空的點位）；
  `list_markers` 與差異快照的順序語義不變。
- **`item_doc`**：`typeIdList` 按 typeId 升序；`count` 只累加可被本組 flag
  覆蓋的桶（Java `getItemVoGroups`）。
- **`icon_doc`** 輸出 Java `IconVo` 的 11 個欄位（`version` / `id` /
  `creatorId` / `createTime` / `updaterId` / `updateTime` / `tag` /
  `typeIdList` / `url` / `urlVariants` / `description`），不再輸出遺留的
  `name`。
- **`marker_link` 連線圖**的關係 id 用確定且全域唯一的 `c{seq}`（原先每組從
  `c0` 重新編號，同組不同 action 的關聯在 `relRefs` 裏互相覆蓋）；Java 每條
  用隨機 UUID（`AccumulatorCache.newId()` → `IdUtil.fastSimpleUUID()`），
  Rust 改用確定性計數器，保證同一份資料多次匯出的 md5 穩定。
- **檔案列序確定**（缺陷修復）：`icon_doc`、`tag_doc`、`marker_link_doc`
  （列表與連線圖）以及 `marker_doc` 背後的連線查詢都按主鍵升序讀取，
  `marker_link` 的 `TRIGGER_ALL` / `TRIGGER_ANY` 快取按首次出現順序合併。
  不帶 `ORDER BY` 時列序取決於實體佈局，同一份資料的 md5 可能在兩個行程
  之間不同（Java 同樣沒有 `ORDER BY`，繼承同樣的實體順序）。
- **積分稽核欄位**（缺陷修復）：`score_stat.creator_id` / `updater_id` 記
  產生者（操作者），`user_id` 記貢獻者（Java
  `ScoreGeneratePunctuateHelper.getScoreData`）。Rust 原先把貢獻者寫進這
  三欄，貢獻者不是用戶（id 爲 `0`）時違反 `fk-score_stat-creator_id`。
- **score**：僅 `scope == "PUNCTUATE"` 時生成 / 查詢；其它 scope 生成不寫庫
  返回 `ok`、查詢返回空陣列（與 Java `ScoreGenerateService` /
  `ScoreDataService` 一致）。`score/data` 每列附帶 6 欄位的
  `SysUserSmallVo`（`username` / `nickname` / `qq` / `phone` / `logo` /
  `remark`），包含已軟刪用戶（Java `UserAppenderService` /
  `selectUserWithDelete` 口徑）；用戶不存在時 6 欄位全爲 `null`。
- **檔案 md5 的口徑**：欄位按 key 字母序序列化、null 鍵顯式輸出（Java
  省略 null 鍵——見上文 2026-12-08 節）；md5 **只在同一實作內穩定**，
  不能跨實作當快取鍵。

### 執行與測試

- **`DB_HOST` / `REDIS_HOST` 預設值從 `localhost` 改爲 `127.0.0.1`**：
  Windows 上 `localhost` 先解析成 `::1`，Docker Desktop 發布的埠常常只
  監聽 IPv4，連線會掛到逾時而不是回退。MinIO 的預設位址不變（HTTP 客戶端
  自行在位址族之間回退）。
- **真庫測試門控**：
  - `GCS_TEST_DB` 未設定時真庫測試跳過；**設定後連不上 Postgres 直接
    失敗**（不再靜默算通過）；
  - 新增 `GCS_TEST_REDIS`：設定後 Redis 缺失 / 不可達 / PING 失敗同樣直接
    失敗；未設定時降級並列印提示；
  - `res_db` 需要 MinIO；CI 的 `DB integration` job 不跑它；
  - CI 的 `DB integration` job 現在帶 `GCS_TEST_DB=1 GCS_TEST_REDIS=1` 並
    顯式設定 `DB_HOST` / `REDIS_HOST` 與 `DB_SCHEMA=gcs_test_ci`，一次呼叫按
    字母序跑十二個二進位目標（`user_db`、`api_db`、`redis_cache_db`、
    `write_integrity_db`、`write_validation`、`oauth_client_db`、
    `system_contract_db`，以及第二波加入的 `tag_domain`、`score_parity_test`、
    `marker_create_validation`，其後的 `login_policy_db`，以及隨測試庫門禁加入的
    `migration_chain_test`）；
  - 本地並行跑多個工作區時，每個 runner 必須用獨佔的 `DB_SCHEMA`（這些
    測試會刪並重建所設定 schema 裏的表）**和獨佔的 Redis 實例**：後端把
    檔案結果快取在 Redis 的 1 號庫（庫號在 `packages/database/src/lib.rs`
    裏寫死，沒有環境變數可改），鍵形如 `binmd5:result:{epoch}:…`；不同
    schema 共用一個 Redis 會互相讀到對方的檔案分頁，造成假失敗或假通過；
  - Windows 上跑真庫測試同樣要能連上 IPv4 回環位址（預設主機已是
    `127.0.0.1`；若顯式設定請用 `127.0.0.1` 而不是 `localhost`）。
- **繫結寬度（貢獻者規則）**：sqlx 按連線、按 SQL 文字快取預編譯語句，
  命中後不再核對參數型別。因此同一句 SQL 的不同呼叫點必須繫結相同寬度：
  裸字面量 `-1` 是 `int4`，`i64` 的 id 是 `int8`，在某條連線上先執行的那種
  寬度會讓之後另一種寬度的呼叫一直失敗（"incorrect binary data format in
  bind parameter N"），直到連線池回收該連線。`icon_type` / `item_type` /
  `tag_type` 的根分類列表與它們的修改正好是這樣一對（表現爲間歇性 500）。
  規則：與欄位比較的整數必須帶該欄位的 Rust 型別（`-1i64`、`0i32`）。
  `source_guard` 測試解析整個工作區並拒絕裸字面量或寬度不符的字面量；
  `write_integrity_db` 在單條實體連線上釘住該故障。

## 2026-12-09 鑑權與系統域對齊波次

- **公告富文字轉換器 `transformer: "Unity"` 未實裝**：Java 的
  `H2UnityTransformer`（jsoup 白名單清洗 + 標籤映射的完整管線，
  `helper/transformer/` 下 20 個檔案）會把 HTML 轉成 Unity 富文字；Rust 在
  轉換器未知**以及** `Unity` 時都原樣返回內容——「未知轉換器內容不變」與
  Java `HtmlTransformerEnum.find` 未命中的行爲一致，但 `Unity` 這條路徑
  兩端輸出不同（Java 返回轉換後文字，Rust 返回原始 HTML）。仍列爲待跟進
  （見上文 2026-11 信封波次的留待跟進清單）。
- **公告 `add` 缺 `title`** 寫空字串；Java 插入 NULL，隨後列表按 title 排序
  （`String.CASE_INSENSITIVE_ORDER`）時 NPE。
- **`POST /system/archive/save/{slot}`** 對不存在的槽位會建立（Java
  `saveArchive` 對 null 實體 NPE → 500）。
- **`restore` 對缺失槽位**報「存档为空，无历史存档」（Java
  `restoreArchive` 該路徑 NPE → 500）。
- **`update_safety_strict` 樂觀鎖衝突返回業務錯誤「数据已更新，请刷新后
  重试」**——Java 側對應行爲是 `data:false`（area / icon update 攜帶過期
  客戶端版本時）或不寫庫卻返回 `data:true`（`item_type` / `icon_type`）。第一波
  寫路徑條目裏 Java 本身返回 `data:false` 的場景（area / icon 攜帶客戶端
  version）保持 Java 口徑；其餘衝突路徑（未攜帶 version、`item_type` /
  `icon_type` 的全部過期）走該業務錯誤。
- **公告有效期欄位解析失敗時回落爲 `now`**（Java Jackson 給 400）；既有
  行爲，登記備查。
- **閘道配置漂移與公告寫權限**：倉庫裏的 Java `bootstrap.yml` 沒有
  `/api/notice/**` → MAP_MANAGER 的條目，線上 Nacos 配置有；Rust 按**線上
  配置**把公告增刪改放行給 MAP_MANAGER（`ExtractManager`）。以線上配置爲
  準。
- **訪客門檻（`ExtractMapUser`）**：`/system/role/list`、
  `/system/user/info/**`、`/system/user/update`、
  `/system/user/update_password`、`/system/archive/**`、
  `/api/history/get/**` 現在對 VISITOR（角色 5）與匿名（`client_credentials`）
  權杖返回空體 403（對齊 Java 閘道 `SecurityFilter` 的 sort 比較）；函式層
  的 `require_non_anonymous` 保留作縱深防禦。**前端影響**：前端對任何
  401/403 都會登出——角色 5 的登入用戶存取這些路徑會被登出，Java 行爲
  相同。
- **`POST /system/user/info/userList` 收緊到 MAP_MANAGER**：Java 閘道對任何
  登入用戶開放（返回全體用戶的手機 / QQ / 備註）；Rust 收緊——更安全的
  有意收緊，在此補登記。
- **`GET /system/user/info/{id}`**：非本人且角色低於 MAP_MANAGER → 業務
  錯誤「权限不足，无法查看其他用户信息」（HTTP 200 + `errorStatus: 500`，
  不是 403、不觸發登出；對齊 Java `SysUserController.getUserInfo`）；用戶
  不存在 → 「用户不存在」（Java `SysUserDao.getUserNotNull` 文案）；通過
  校驗後返回完整 12 欄位 `SysUserVo`（含 `version` / `updaterId` /
  `updateTime` / `qq` / `phone` / `accessPolicy`），控制器層不再做欄位
  脫敏。
- **`POST /system/user/update` 改他人資料** → 業務錯誤「权限不足，无法更新
  其他用户信息」（不再是真實 403）；**`POST /system/user/update_password`
  改他人密碼** → 「无法更改其他用户的密码！」且**沒有 Admin 例外**（Java
  同樣沒有例外；管理員改密走 `update_password_by_admin`）。
- **用戶寫路徑文案對齊 Java**（`SysUserDao.getUserNotNull`、
  `SysUserService.updatePassword`）：更新、改密、管理員重設時目標用戶不存在
  都報「用户不存在」（此前是 "User not found"）；舊密碼錯誤按業務錯誤報
  「密码错误」（此前是真實 400）；`update_password` 先判「他人」規則再做
  密碼強度檢查，與 `SysUserController.updatePassword` 的判定順序一致。
- **公告寫語義**（對齊 `NoticeService`）：`add` / `update` 的 `channel`
  缺省 / null / 空列表都報「公告频道不能为空」（業務錯誤，不是 400）；
  `update` 是部分更新（缺省或 `null` 的 `title` / `content` / `sortIndex`
  保持原值，而 `validTimeStart` / `validTimeEnd` 始終顯式寫入、缺省或傳
  `null` 均清空——Java 唯二顯式 `.set` 的欄）；`update` 寫 `updaterId`
  爲當前操作者（Java `Notice.updaterId` 帶 `fill = INSERT_UPDATE`）；刪除或
  更新不存在的公告返回 `data:false` 而不是報錯（Java `1 == mapper 結果`）；
  列表 `transformer` 是自由字串，未知取值忽略；列表裏公告 `createTime`
  恆爲 `null`（Java 的 `NoticeDto` 沒有這個欄位）。請求裏的 `version` 按
  Java `OptimisticLockerInnerInterceptor` 的語義參與：與庫中版本不同返回
  `data:false` 且不寫庫（前端回傳整個 `NoticeVo`）；不帶 `version` 不比較。
- **`POST /api/history/get/list` 時間過濾按毫秒解析**：
  `createTimeStart` / `createTimeEnd` 在 Java 是 `java.sql.Timestamp` 欄位
  （`HistorySearchDto`），Jackson 的 `_parseDate` 只接受三種形態：整數
  （毫秒，須在 int64 內）、全數字字串（毫秒）與日期時間字串（ISO-8601，
  含純日期）；JSON 浮點數、帶小數點或指數的數字字串、超出 int64 的數字在
  反序列化期失敗（400），與 Java 一致。此前 Rust 按秒解析（傳毫秒區間靜默
  得到空頁）。在 int64 內但超出可表示範圍的值走內部錯誤（Java 同樣是 SQL
  datetime 溢位 → 500「请求失败」）。
- **存檔文案對齊**（Java `SysUserArchiveService`）：`last/{slot}` 與
  `history/{slot}` 槽位不存在都報「存档不存在」（此前 `last` 返回
  `data:null`、`history` 報「槽位不存在」）；`PUT /system/archive/{slot}/
  {name}` 槽位已存在報「槽位下标冲突，请重新选择下标」（Java
  `createSlotAndSaveArchive`；此前 Rust 是覆蓋寫歷史）；`rename` / `delete`
  的「槽位不存在」不變。
- **`POST /system/action_log/list` 的 `extraData` 任意 JSON 回顯**：Java 的
  `SysActionLog.extraData` 是 `Map<String, Object>`；共用庫裏有 Java 閘道
  寫入的 `DSP_ISSUE` 列（`{"sign","exp","traceTag"}`），此前 Rust 按強類型
  解碼會讓含該記錄的整頁列表報錯。
- **`POST /system/user/info/userList` 排序鍵新增 `updateTime+` /
  `updateTime-`**（Java `SysUserDao.searchPage` 的 SortConfig 註冊了 id /
  nickname / createTime / updateTime 四組；此前 Rust 反序列化 400）。

## 2026-12-09 第二波修復（配置陷阱 / 標籤域 / 積分演算法 / 點位與物品 / 資源上傳 / 登入存取策略）

對照第二輪評測（2026-12-08）逐項核實 Java 凍結倉原始碼後的修復，以及 Java 自身
行為有誤或 Rust 另有加固時的登記。tag 域在 Java 側不存在，它的一致性基準是相鄰域
（`icon` / `icon_type`）。

### 配置陷阱

- **布林開關共用一張真值表**（`packages/utils/src/env_flags.rs`）：預設關閉的開關
  只有 `1` / `true` / `yes` / `on`（去首尾空白、大小寫不敏感）才開啟，其餘寫法一律
  保持關閉——`REDIS_REQUIRED`、`SKIP_ACCESS_POLICY`、`JWT_ACCEPT_HS256`、
  `TRUST_PROXY_HEADERS`；預設開啟的 `WS_AUTH_REQUIRED` 只有 `0` / `false` / `no` /
  `off` 才關閉。此前前三個開關只認小寫的 `true`（`REDIS_REQUIRED=TRUE` 會在 Redis
  不可達時靜默降級而不是 fail-closed），而 `TRUST_PROXY_HEADERS` 只要存在（哪怕值是
  `false` 或空字串）就信任代理標頭，客戶端可以偽造來源位址。
- **代理標頭解析**（`TRUST_PROXY_HEADERS` 開啟時）：依序取 `X-Real-IP`、
  `X-Forwarded-For`，不是 IP 位址的值（如 `not-an-ip`）忽略並試下一個，都不可用則
  回退連線位址——此前非法值直接變成 HTTP 500。相對 Java
  `ClientUtils.getClientIpv4` 的刻意差異：查標頭順序相反（Java 先
  `X-Forwarded-For`）；Java 還讀 `Proxy-Client-IP` / `WL-Proxy-Client-IP` /
  `HTTP_CLIENT_IP` / `HTTP_X_FORWARDED_FOR` 四個同樣可偽造的標頭，Rust 只認兩個；
  Java 只認 IPv4，Rust 也接受 IPv6。
- **`REDIS_REQUIRED` 的作用範圍**：只管 `oauth_parse_token` /
  `oauth_refresh_token`。登入失敗計數與 IP 限流不讀它——Redis 不可用時恆降級為
  行程內 map。
- **`RUST_LOG` 生效**：日誌按 `env_logger` 指令過濾（如 `debug`、
  `info,_router=warn`），未設定時為 `info`；此前級別寫死，`RUST_LOG=debug`
  無效。`LOG_DIR` 的檔案輸出不變。
- **部署腳本與範本**：`deploy/deploy.sh` 去掉 `HOST_PORT` 首尾空白，`::` /
  `[::]:` 綁定與 `0.0.0.0:` 一樣列印回環存取位址，健康檢查改用行程 substitution
  讀 `docker compose ps`（`pipefail` 下 `grep -q` 提前退出會把健康容器誤判為不
  健康）；`deploy/docker-compose.yml` 的 `REDIS_HOST` / `REDIS_PORT` 可經
  `deploy/.env` 覆寫為外部 Redis；兩個 `.env.example` 的註釋按實際執行行為重寫，
  範例位址一律用佔位網域；`just run` 載入根目錄 `.env`（shell 環境變數優先，
  `.env` 不存在時忽略，只作用於 `run`）。
- **各 crate 繼承 workspace 的套件欄位**（`authors` / `edition` / `publish` /
  `rust-version`），宣告的 MSRV 對每個 crate 生效。
- **文件站建置**：`docs.yml` 不再下載最新版 lagrange 預編譯二進位，改為檢出固定的
  v0.3.48 原始碼並建置其 `packages/webui` 渲染器（見建置指南）。

### JSON 純量形態與幾條 P3 登記

2026-12-08 的報告把幾處 wire 形態差異歸為 P3。它們都不改變行為，登記在這裡是為了
讓跟進清單對「哪些仍然不同」保持誠實。

- **純量寫法**：`linkageId` 在 Java 是空字串、Rust 是 `null`；`item` 列表的
  `typeIdList` 在 Java 是 `null`、Rust 是 `[]`；毫秒時間戳 Rust 寫成
  `1700000000000.0`、Java 寫整數（解析結果相同）。公告 `createTime` 一項已收斂：
  兩端都輸出 `null`（Java 的 `NoticeDto` 沒有該欄位；本清單初版把方向寫反了）。
  真實前端不依賴這些區別。
- **關聯列稽核欄位**：`*_link` 列的 `create_time` 為 NULL 時，Rust 補出
  `updateTime = createTime` 並顯式輸出 `null`，Java 則兩者都不出現。
- **`accessPolicy` 前綴**：Java 寫的列存裸列舉名（`same_last_ip`）；Rust 兩種寫法
  都反序列化，序列化時始終給帶前綴的契約形態（`ip:same_last_ip`）。Java 用戶端
  讀 Rust 回應拿到的是它本來就能理解的值。
- **匿名權杖的拒絕形態**：在閘道級劃給 MAP_USER 的端點（`/api/history/get/**`、
  存檔、角色列表、積分生成等已掛訪客門檻的路由），Rust 現在同樣回空體 403，
  與 Java 一致；200 + 業務信封的形態只剩仍在業務層做匿名拒絕的少數端點
  （`require_non_anonymous` 縱深防禦，如 `icon_type` / `item_common` / cache 列表）。
  兩端都拒絕了請求。
- **權杖 claims**：Rust 權杖只帶 `sub` / `jti` / `iss` / `aud` / `iat` / `exp` /
  `token_type`。Java 另有 `user_name` / `authorities` / `userId` / `env`。Rust
  部署裡沒有任何東西讀它們（前端用登入回應體、從不解碼 JWT），但把 Rust 權杖餵給
  Java 閘道時，它找不到用以授權的 claims —— 這種混合部署不受支援，Java 的 `env`
  閘禁在 Rust 側也沒有對應物。

### 一處第二輪評測不成立的結論：檔案的 Content-Type

2026-12-08 的報告把每個 `*_doc` 端點寫成「Java 回 `application/json`、Rust 回
`application/octet-stream`」。核對凍結的 Java 原始碼：沒有任何檔案 controller
宣告 `produces`，而每個檔案處理函式都回 `byte[]` —— Spring 對這種回傳型別的
預設就是 `application/octet-stream`，與 Rust 送出的完全一致。真正回
`application/json` 的是 `*_bin_md5` / `*_graph_bin_md5` 這幾個列表端點，它們在
Java 回 `R<List<BinaryMD5Vo>>`，Rust 也是同樣的 JSON 信封。兩端的界線畫在
同一個位置，所以這一條從跟進表裡劃掉，而不是「修掉」。

### 2026-12-10 上線時發現的兩個部署陷阱

- **compose `env_file` 裡的多行 PEM 根本解析不了。** 該格式不支援跨行的值，
  所以 `JWT_RSA_PRIVATE_KEY_PEM` 一直是單行、換行寫成字面 `\n`——後端拿到的是
  `\` 和 `n` 兩個字元，解析失敗後**靜默回退 HS256**（日誌裡是
  `failed to parse RSA private key PEM ... falling back to HS256`，
  `/.well-known/jwks.json` 回 `{"keys":[]}`）。沒有任何請求會失敗，部署看起來
  一切正常，實際簽的卻是 HMAC 令牌。現在兩個 PEM 變數在讀取時就會解碼轉義，
  單行寫法直接可用、不需要任何包裝指令碼；驗收一次上線看 JWKS 裡有沒有
  `genshin-cloud-rsa-v1` 即可。
- **飽和保護不等於「離譜視窗很便宜」。** startTime / endTime 超出可表示範圍時
  確實會飽和到 `0001-01-02` / `9999-01-01`，這正是它不再靜默改寫「今天」的原因
  ——但這樣得到的視窗罩住了全部歷史，處理函式會真的把它掃完，真實資料量下會撞上
  60 秒請求逾時並回 408。不要拿它當批次清理手段；要清就按列軟刪（見
  `deploy/README.md` 第六節）。

### 標籤域（tag / tag_type）

Java 側沒有這兩個域；以下是把它們拉到與 `icon` / `icon_type` 相同契約的變更。
方法不匹配時 Rust 在 axum 路由層先回 405（帶規整的 `Allow` 頭），Java 閘道則在
鑑權之後才判定方法、低權限角色先拿到 403——該域為 Rust 獨有，這一順序差異無
安全影響，登記備查。

- **`PUT /api/tag/add`** 改答統一信封 `R<Long>`（`data` = 新標籤 id），不再是裸
  `{"id": N}`。**破壞性 wire 變更**——管理端前端不呼叫該路由。
- **`POST /api/tag/update`、`POST /api/tag_type/update`** 是部分更新：缺省或
  `null` 的欄位保持庫中原值；`version` 可選，攜帶且與庫內不同返回業務錯誤
  「数据已更新，请刷新后重试」，缺省 / `null` 不校驗（Java
  `OptimisticLockerInnerInterceptor` 對 null version 的語義）。
  `tag_type/update` 補記 `updater_id`；標籤改名時 `tag_type_link.tag_name` 同步
  重寫。
- **`POST /api/tag/get/list`** 的 `typeIdList`（按 `tag_type_link` 反查）與
  `url`（圖標位址，經 `ICON_PROXY_BASE` 改寫）現在有真實值，此前恆為空陣列 /
  空字串；`typeIdList` 過濾的命中集為空時同樣過濾（返回空頁）；同頁裏同名的標籤
  行共用同一份 `typeIdList`。**`POST /api/tag/get/single/{name}`** 的 `url`
  同樣改寫。
- **`POST /api/tag_type/get/list`** 的父級條件只有一個來源：`typeIdList` 優先且
  原樣過濾（`[-1]` = 根分類、`[id]` = 該節點的直接子級、`[-1, 5]` = 根分類與 5
  的子級，`[0]` 不命中任何行），`parentId` 是單值回退，兩者都缺省 = 根分類，空
  陣列 = 空頁。此前兩個條件會 AND 成恆空的謂詞。`isTraverse` 接受但忽略（Java
  `listIconType` 同樣沒有這個欄位）。
- **`DELETE /api/cache/iconTag`**（含 `/icon_tag` 別名）現在真正失效二進位檔案的
  行程內快取與 Redis 結果快取——此前只廣播 WS 事件，客戶端在 TTL 到期前一直拿到
  舊的 `tag_doc` md5。`tags` 參數只能整體失效（blob 是整包）。
- **`DELETE /api/tag/{tagName}`**：`tag_type_link` 軟刪行補記 `updater_id` /
  `update_time`。

### 積分生成演算法（`POST /api/score/generate`）

逐項對照 Java `ScoreGeneratePunctuateHelper` 後的修正。打點榜單不再有幻影計數，
`totalCount` 系統性下降是修正的預期結果，不是資料遺失。

- **null 歸一化後再比較**（對齊修復）：Java 把每條 history 反序列化成 `MarkerDto`，
  比較前經 `getDiffConfig` 的 ActionsPre 處理——`hiddenFlag` / `refreshTime` 的
  null 落 0，文字欄位的 null 落空字串，數字 / 布林轉成字串形式。此前 Rust 保留
  null：Java 時代（鍵缺失）與 Rust 時代（顯式 null）混存的 history 讓 `null` 對
  `0`、`null` 對 `""` 也被計成一次修改。審計欄位不在處理範圍內，保持原樣
  （`null` 對有值仍計一次）。
- **合成的收尾快照帶全四個審計鍵**（對齊修復）：Java `getFinalizeHistory` 用
  `BeanUtils.copy(marker, MarkerDto)` 生成沒有後續 history 的收尾記錄，
  `creatorId` / `createTime` / `updaterId` / `updateTime` 都參與比較。此前 Rust
  合成的快照只有 11 個鍵，每個沒有後續 history 的點位都在最後一對上多出四次幻影
  修改。
- **`chars` 恆含 `markerTitle` / `content` 兩個鍵**（對齊修復）：Java 對每一對相鄰
  記錄都無條件累加這兩個鍵（距離 0 也會落鍵）；此前 Rust 只在距離大於 0 時累加，
  `score/data` 裏可能出現空的 `chars`。
- **Levenshtein 按 UTF-16 碼元計**（對齊修復）：Java `DiffUtils.Levenshtein`
  遍歷的是 UTF-16 碼元，增刪一個星平面字元（emoji、擴充 B 漢字）計 2。😀 與 😂
  的距離是 1（共用高位代理）。純 BMP 文字的距離不變。
- **`startTime` / `endTime` 超出可表示範圍**（缺陷修復）：此前解析失敗會回落成
  「現在」，一個離譜的 generate 請求會清掉並重寫「今天」前後的 `score_stat` 桶。
  現在飽和到資料庫可表示的範圍（`0001-01-02` / `9999-01-01`，各留一天給 +08:00
  日界對齊），返回 `ok`，不清不寫任何行。
- **時區口徑（登記）**：Rust 全程按 +08:00 日界（與前端日期選擇器一致）。Java 的
  日界取自 JVM 預設時區（`TimeUtils.toFirstSecondOfDay` 用
  `Calendar.getInstance()`）；按倉庫自帶的 Docker 部署（未給 api 容器設 `TZ`）
  JVM 是 UTC，前端選的 +08 `[D 00:00, D+1 00:00)` 實際生效視窗是 +08
  `[D 08:00, D+2 08:00)`，`score_stat` 的時間字面值也不同。**上文 2026-11 波次裏
  「對齊到 +08:00 日曆日（Java `calculateSpan`）」把 Java 描述成了按 +08:00
  對齊，以本條為準。**（測試伺服器是否另設 `TZ` 未核實。）
- **切換時的一次性清理（維運）**：庫裏殘留的 Java 時代 `score_stat` 行，Rust 再
  生成時清不掉（clear 條件按 +08:00 視窗），寬區間查詢會重複計數。切換時按前端的
  兩天視窗 `[K, K+1]` 調一次 `POST /api/score/generate`，其中 `K` 是那一行
  `span_start_time` 的 UTC 日期（Java 的 DAY 桶是 `K 00:00:00Z ..
  K 23:59:59Z`）：這次請求的清除視窗是
  `[(K-1) 16:00Z, (K+1) 15:59:59Z]`，正好罩住該行；Java 行被軟刪，Rust 按同一批
  資料重寫 +08:00 的桶。不要把視窗整體後移一天——起點會落在 Java 行之後，
  清不掉它。盤點 Java 行：

  ```sql
  -- 唯讀盤點：Java 寫的行（本後端寫的行 span_start_time 恆為 UTC 16:00:00）
  SELECT * FROM score_stat
  WHERE scope = 'PUNCTUATE' AND span = 'DAY' AND del_flag = false
    AND extract(hour FROM span_start_time) <> 16;
  ```

  步驟另見 `deploy/README.md` 第六節。
- 登記維持：history `content` 不是合法 JSON 物件時 Java 整次生成失敗（NPE），Rust
  按空物件繼續；`score/data` 讀取上限 100k 行；`user_id` 為 null 時落 0。
- 新增真庫對照測試 `score_parity_test.rs`：手工推算的最小資料集逐鍵比對 Java
  投影。

### 點位新增、物品新增、令牌標頭

- **`PUT /api/marker/single`（新增點位）必須帶合法座標**：`position` 缺失或
  `null` 返回業務錯誤「点位坐标不能为空」；不是「x,y 兩個有限數字」返回「点位坐标
  格式不正确」。兩條都在任何 SQL 之前拒絕、零寫入。Java 沒有這層校驗：缺座標的
  請求在 Java 上以 500 收場（空 body 在 `itemList.parallelStream()` 上 NPE；庫
  欄 `position NOT NULL` 無預設值），Java 契約裏不存在無座標落庫。
  **上方 2026-10 波次「請求欄位放寬為 serde 缺省」條目裏的 `position` 一項
  自本波起作廢**；其餘四個欄位（`markerTitle` / `itemList` /
  `markerCreatorId` / `hiddenFlag`）不變。
- **`PUT /api/item/add` 的 null 語義**（對齊 Jackson）：`defaultContent` 為
  `null` 或缺省落 NULL（此前提取器 400）；`defaultCount` 為 `null` 或缺省落 1
  （Java 落欄位預設值 1，此前 Rust 落 0）；`typeIdList` 為 `null` 或缺省不建
  類型關聯（此前 400）。顯式非空列表仍校驗「类型ID错误」。
- **RS256 令牌標頭帶 `kid`**（RFC 7515 §4.1.4）：目前簽名鑰
  `genshin-cloud-rsa-v1`，外部驗證方可據此在 JWKS 裏選鑰；HS256 模式不帶
  `kid`。Java 的 JWS 標頭只有 `{"alg":"RS256"}`。
- **公告列表的 `transformer` 是自由字串**：未知取值忽略、內容原樣返回（Java
  `HtmlTransformerEnum.find` 未命中 → null）。第一波已修，本波補了不依賴資料庫
  的回歸測試。
- 維持登記：`transformer=Unity` 富文字轉換仍未移植（見上文「鑑權與系統域對齊
  波次」）；相鄰的 Jackson 純量強轉差異（真實前端不發這些形態）：
  `ItemAddRequest.areaId` 數字字串 Java 200 / Rust 400、`markerTitle` 數字純量
  Java 強轉 / Rust 400、公告 `channel` 未知字串 Java 接受 / Rust 400；公告
  `title` 缺省 Rust 落空字串 vs Java 500。

### 資源上傳與圖片代理改寫

- **`PUT /api/res/upload/image`**（對齊 Java `ResourceController.uploadImage` 與
  `ResourceService.uploadImage`）：
  - `filePath` 同時接受 multipart 表單欄位與 `?filePath=` 查詢參數（Java
    `@ModelAttribute` 兩個通道都綁定）；兩者同時有值時取表單欄位——這是 Rust 的
    取捨，不是 Java 行為。
  - 只有名為 `file` 的檔案欄位參與上傳（Java `@RequestParam("file")`），其餘檔案
    欄位忽略。
  - 失敗文案與校驗順序對齊 Java（HTTP 200 + `errorStatus: 500`）：缺檔案 →
    「请上传有效图片文件」；MinIO 未設定 → 「服务器参数错误，无法上传图片」；
    `filePath` 空白 → 「文件路径不能为空」；bucket 缺失 → 「存储空间不存在，无法
    上传文件」；同路徑已存在 → 「当前文件已存在，请更换文件路径」；寫入失敗 →
    「文件上传失败」。MinIO 錯誤細節只進伺服器日誌。
- **`GET /api/res/get`**：bucket 缺失 / MinIO 未設定 → 「存储空间不存在，无法读取
  文件」；**角色門檻從任意已登入使用者收緊到 MAP_PUNCTUATE**——Java 閘道
  `bootstrap.yml` 的 MAP_PUNCTUATE 組含 `/api/res/**`（不分方法），與 upload
  一致。評測的權限矩陣沒有覆蓋這個端點，線上 Nacos 閘道設定是否與倉庫一致未
  核實；前端對 401/403 會登出，若線上設定確實放行更低角色，這裏會造成行為差異。
- **`ICON_PROXY_BASE` 圖片位址改寫**（Rust 獨有，Java 無對應物；上文 2026-10
  第二波的說明自本波起以這裏為準）：
  - 未設定 / 空白 / 僅斜線 = 關閉。輸出形態
    `{ICON_PROXY_BASE}/cdn/img-proxy?u=<來源 URL>`。觸發條件是位址含 `ICON_PROXY_HOSTS`
    （逗號分隔；預設為開發期 MinIO 圖床——無 CORS 標頭，瀏覽器端 fetch 會被攔截；
    設定後替換預設列表，遷移到 RustFS 等新物件儲存時把新舊 host 一併列出）中的
    任一 host；觸發 host 同時都在 `/cdn/img-proxy` 的白名單內（router 單測釘住）。
  - **冪等**：已是代理形態的位址先解回來源再按目前 base 重新包裹，不會二次包裹。
    管理端把上傳返回的 `fileUrl` 原樣當圖標位址提交後，讀回的仍是恰好一層；
    歷史上被包裹多層的位址在讀取時自癒（至多 4 層收斂為一層，更深的病態嵌套原樣
    返回）。
  - 生效點（都是讀路徑；寫路徑不改寫，庫裏存客戶端提交的原樣位址）：① 圖標
    列表 / 單個的 `url` 與 `urlVariants` 各字串值；② `icon_doc` 二進位檔案；
    ③ `tag_doc` 二進位檔案的 `tag.url` 與標籤單個 / 列表的 `url`；④ 上傳返回的
    `fileUrl`。
  - 檔案改寫發生在 blob 建置期並隨檔案快取，改 base 後舊檔案最長滯留一個 TTL
    （1 小時）。
- **刻意偏離（Rust 加固）**：上傳的 MIME 白名單（png / jpeg / gif / webp）+ 檔案
  頭魔數校驗——Java 對 content type 無任何限制，任意檔案都能落到物件儲存的公開
  網域下直出（儲存型 XSS）；物件鍵清洗（拒絕 `..` 穿越、反斜線、控制字元，前導
  `/` 正規化掉）；單檔上限 16 MiB（Java 約 10 MiB）；`res/get` 遇到非 404 的
  儲存錯誤顯式報「读取文件失败」——Java `objectExists` 吞掉一切例外返回 false。
- 登記為差異：圖片 bucket 在 Rust 固定為 `images`（啟動時自動建桶並掛匿名讀
  策略），Java 由設定 `MINIO_BUCKET_IMAGE` 決定。

- **啟動期建桶的競態修復**：`build_minio_conn` 此前只要 `create_bucket` 失敗就放棄
  MinIO。兩個行程同時初始化同一個桶（兩個副本同時啟動）時，後到的那個會帶著
  「未設定 MinIO」的狀態執行，所有上傳一直報「服务器参数错误，无法上传图片」
  直到重啟。現在建桶失敗後會複查一次，桶已存在即視為就緒（隨後的匿名讀策略
  是冪等的 PUT）。

- **已存在桶的匿名讀策略**：此前策略只在 `create_bucket` 之後掛，首次啟動前就已
  存在的桶（如遷移到其他 S3 相容儲存時用 `mc mirror` 還原的桶）永遠掛不上，圖片
  直鏈一律 403。現在每次啟動都讀取已存在桶的策略：完全沒有策略才掛匿名讀；
  已有策略——無論是已授予全桶匿名 `s3:GetObject`，還是運維的 IP 白名單 / CDN
  專用規則——一律**原樣保留**，不授予匿名讀時只告警。已存在桶的策略失敗不會
  停用 MinIO（上傳照常），只有新建桶仍 fail-closed。

### 分頁與列表過濾

所有分頁端點統一經 `Pagination::resolve()`（`packages/utils/src/models/wrapper.rs`）
求解視窗，此前各端點各寫一套、並把 `size` 截到 200——前端按 500 條 / 頁發起的
全量同步因此被截斷。

- **欄位解析**（對齊 Jackson `Long`）：`current` / `size` 接受整數與數字字串
  （`"50"`、`"-1"`），空字串 / `"null"` 視為缺省，浮點截斷取整（`1.5` → 1）；
  其餘形態（布林、陣列、物件、非數字文字、越界數值）返回真實 400。與其它請求
  模型的整數欄位共用同一個解析器（`jackson::optional_i64`）。
- **視窗規則**（對齊 MyBatis-Plus `Page` + `PaginationInnerInterceptor`）：缺省
  第 1 頁 10 條（`PageSearchDto`）；`current <= 1` 偏移為 0，否則
  `(current - 1) × limit`；`size = 0` 為空頁（`LIMIT 0`）。
- **`size < 0`**：Java 不拼 LIMIT（全量）並跳過 count（`total` 恆為 0）。Rust 的
  **刻意偏離**：全量最多取 `MAX_PAGE_SIZE = 10_000` 行（`/api/history/get/list`
  這類幾十萬行的表，無防護的負數 size 會把行程記憶體打爆），`total` 始終是真實
  總數。負數 size 就是「全量不分頁」，`current` 也不參與偏移——Java 在該分支
  根本不拼分頁 SQL，若按 `(current-1)*10000` 計算會靜默跳過若干萬行甚至返回
  空頁。回應裏的 `size` 原樣回顯請求值（Java `PageListVo.size =
  Page.getSize()`）；公告列表例外，`size` 是當前頁的記錄數。
- **超過 `MAX_PAGE_SIZE` 的正數**：按 10000 行取（Java 無上限——登記偏離）。
- **分類列表的 `typeIdList`**（對齊 `IconTypeService.listIconType` /
  `ItemTypeService.listItemType`）：非 null 時陣列**原樣**進 `IN (...)`——
  `icon_type` 與 `tag_type` 按 `parent_id`，`item_type`（`self = 0`）按 `id`。
  `[-1, 5]` 同時返回根分類與 5 的子級（此前濾掉非正數後只剩 5 的子級）；
  `item_type` `self = 0` 傳 `[-1]` 是空頁（此前跳過過濾返回全表）。空陣列返回
  空頁且不發查詢（Java 拼出 `IN ()` 的非法 SQL → 500，不複刻）。`item_type`
  `self = 1` 保留自指頂層擴充（PR #104）。`self` 其他取值（只認 0 / 1）在
  Java 兩個分支都不進，返回 `new Page<>()` 的空頁（`total` 0、`size` 10）；
  `self = 0` 且列表為 null / 空時同樣回 `size` 10（不是請求值）。
  `tag_type` 列表與之同口徑。
- **排序鍵**（對齊 `PgsqlUtils.toSortConfigurations`）：`sort` 按 Java
  `List<String>` 解析——數字 / 布林純量強轉為文字、null 元素跳過；未註冊的鍵、
  不帶 `+` / `-` 後綴的鍵一律忽略（此前 `userList` / `actionLog` / `history` /
  `item` / `notice` / `device` 列表對未知鍵或數字元素直接 400；`invitation`
  列表在改走同一解析器之前也一樣）；全部合法鍵按
  順序生效（`item` 列表此前只用第一個鍵）。`actionLog` 列表的 `createTime±`
  被忽略——Java 的 SortConfig 沒有註冊它。
- 登記：裝置 / 日誌 / 邀請列表的 Java DTO 沒有欄位缺省值，缺參時
  `new Page<>(null, null)` 拆箱 NPE（HTTP 500）；Rust 不複刻該崩潰，同樣回落
  第 1 頁 10 條。

### 登入存取策略

對照 `SysUserDeviceService.checkDeviceAccess` 與 `AccessPolicyTester` 逐行走查後
的修正。`sys_user_device` 的欄位不變，改的是寫進去的值。

- **裝置列以 `(user_id, ipv4, device_id)` 鍵控**：每對 `(IP, UA)` 一列（Java
  行為）。已存在的列不再用新 IP 覆寫；新列 `status = 0`、`last_login_time` 為
  null。列已存在時，登入只寫 `last_login_time`。管理端裝置面板因此會比以前多出
  卡片；舊資料（按 user + UA 建、IP 被反覆覆寫的列）就是普通歷史列，無需遷移。
- **`status` 是 Java 的三態**：0 未知 / 1 有效（只有 `pass_allow_*` 把它算作白名單
  命中）/ 2 禁用（`block_disallow_*` 唯一的攔截對象）。此前 Rust 把所有非零狀態都
  當禁用，`pass_allow_*` 則完全沒生效。
- **聚合按 Java 的單變數順序折疊**：OR 型 `previous | passed`、AND 型
  `previous & passed`，AND 失敗立即返回。這是 Java 原樣的順序敏感語意（AND 通過後
  再來一個 OR 失敗仍折出 true），不做「重新解釋」。`accessPaths` 記錄每條已判定的
  策略 `{policy, passed}`，在第一個失敗的 AND 策略處截斷。
- **空策略列表直接放行**（Java `CollUtil.isEmpty` 提前返回）。
- **`lastLoginDevice`** 取 `last_login_time` 非空且最新的列；並列取 id 較小者
  （Java 按 id 升冪 + 穩定排序）。
- **登入稽核**：`is_error` 的含義是「裝置策略未通過」，不是「密碼錯誤」；
  `extraData.accessPaths` 帶逐策略結果。密碼錯誤 / 限流 / 使用者不存在的失敗登入仍
  寫一列 `is_error = true` 的 LOGIN 日誌——這是 Rust 的稽核加固，Java 沒有。
- **改密**（`checkPasswordParamEmpty`）：`password` / `oldPassword` 為 null、
  空字串或缺省 → 業務錯誤「密码不允许为空」，在權限校驗之後、弱密碼策略之前判定。
  管理員重設通道同樣先判空再查使用者。註冊（`/system/user/register/qq`）忽略請求
  裏的 `accessPolicy` / `logo` / `remark`，`remark` 落 NULL，`creatorId` /
  `updaterId` 記操作者，對齊 Java `registerQQ`。
- **登記差異**：三個地區策略（`ip:same_last_region` / `ip:pass_allow_region` /
  `ip:block_disallow_region`）未實作、繼續放行（需要 ip2region 庫與 MD5 地區
  hash）；User-Agent 沒有 Java 的 500 字元截斷；IPv6 來源位址原樣入庫（Java 校驗
  點分四段、否則記 `N/A`）；裝置列登記失敗不攔截登入（記 warn）；未知使用者的稽核
  列 `creator_id = 0`。
- **refresh**：Rust 只做策略判定（影響回應 `message`），不登記裝置列、不寫 LOGIN
  稽核列。Java 的 refresh 是否也走 token enhancer 離線無法定讞（本地沒有
  spring-security-oauth2 的 jar）。`refresh_only_judges_without_registering` 鎖定
  當前行為；線上若確認 Java 也寫，該測試隨實作一起改。
- 新增 `login_policy_db` 套件（真庫，12 個用例）覆蓋策略鏈、三態 status、
  `(IP, UA)` 鍵控、稽核 `accessPaths`、refresh 只判定與空密碼文案。

### 執行與測試

- **CI `DB integration` job 現在跑十二個二進位目標**（一次呼叫、按字母序、同一個
  庫）：`api_db`、`login_policy_db`、`marker_create_validation`、
  `migration_chain_test`、`oauth_client_db`、`redis_cache_db`、
  `score_parity_test`、`system_contract_db`、`tag_domain`、`user_db`、
  `write_integrity_db`、`write_validation`。
- **同庫順序執行時的兩條規則**：① 以自增 id 播種前先把序列對齊到 `max(id) + 1`
  ——`api_db` 用顯式 id 播種 `sys_user` / `marker` 且不推進序列，緊隨其後的自增
  插入會撞主鍵（`write_validation` 與 `marker_create_validation` 都這樣做）；
  ② 不要依賴其他套件建好的表（`redis_cache_db` 用的是 `api_db` 建的 `area`
  表）。
- 本地重現：每次都重建獨佔 schema 並 `FLUSHALL` 獨佔 Redis——套件會留下行、序列
  狀態和帶 epoch 的結果快取，同庫連跑第二輪可能假失敗（CI 每次都是全新庫，不受
  影響）。
- 各測試目標的用途見 `tests/rust/Cargo.toml` 裏每個 `[[test]]` 的註釋；新增的
  `config_traps_test`、`icon_proxy_test`、`pagination_test` 不需要資料庫，
  `login_policy_db` 是真庫套件（`res_db` 因需要 MinIO 不進 CI）。

## 2026-12-11 第三波修復（按類別審計的發現）

2026-12-08 報告的 45 條已經閉合，但改用「這一類缺陷還在何處」的視角重讀程式碼後，
又查出六處報告未覆蓋的缺陷。本波逐條修復，並各配一條回歸測試。

- **`itemList` 批量調整** —— 前端提供「刪除條目 / 保留條目」，Java 也註冊了
  `(itemList, removeItem)` / `(itemList, preserveItem)`，但 Rust 列舉沒有這兩個
  變體，整個請求在反序列化階段就被 400 拒絕、根本到不了處理函式。現已補齊兩個
  變體，並複用文字側 `RemoveLeft` / `TrimLeft` 的同語意實作。
- **`area` 寫路徑從不失效檔案快取** —— `item_doc` / `marker_doc` 按「地區覆蓋後的
  生效 flag」分組，而覆蓋表正取自地區的 `is_final` / `hidden_flag`，但 `area.rs`
  一次失效呼叫都沒有。`do_add` / `do_update` / `do_delete` 現均在提交後失效，
  與 item / icon / marker 一致。
- **`delete_safety` / `restore_safety` 不刷新 `update_time`** —— 軟刪也是一次修改，
  但此前只有顯式 `update_safety` 會蓋章，刪除動作在按時間排序的稽核裡不可見。
  兩者現均蓋章，與 `update_safety` 對齊。
- **弱密碼回真實 400** —— Java 根本沒有強度策略，而 alova 在解析回應體之前就按
  `statusText` 拋出，用戶端只能看到 "Bad Request"、拿不到具體原因。策略保留
  （屬 Rust 加固），但改回業務信封。
- **`icon_type` / `tag_type` 在 `commit` 之後重算父級 `is_final`** —— 一旦失敗就會
  永久留下「子級已刪、父級仍非末端」且無從回滾。重算已移進交易，且不再吞錯。
- **`item_type` 刪除的 BFS 快照在交易外讀取** —— 讀與刪之間新建的子類型會成為
  孤兒。快照現在直接在交易上載入。

順帶查到、並有意保留的兩處加固（現予登記，不再是靜默偏離）：邀請碼不可授予
Admin（`invitation.rs`）、非管理員改自己資料時 `role_id` / `accessPolicy` 被忽略
（`user.rs`）——Java 側這兩處都允許自提權。

## 2026-12-14 第四波修復（剩餘 P3 項）

第三輪審計剩下的所有條目，本輪全部修掉或登記：

- **關聯表保留稽核軌跡。** `icon_type_link` 的重寫改為軟刪舊列（不再實體刪除），
  `tag/delete` 按 id 刪除時也像按名刪除那樣先清 `tag_type_link`。兩張關聯表從此
  與其它關聯表口徑一致，兩個標籤刪除入口也留下同一種終態。
- **`device/update` 改嚴格更新。** 列被並發軟刪時按樂觀鎖衝突報業務錯誤，不再
  靜默回傳 `data:true`。
- **父子環防護。** `area`、`icon_type/update`、`item_type/move` 均拒絕「把節點
  移動到自己的後代下」。Java 只擋自指，A→B→A 照樣能造出來；本實作的檢查沿祖先
  鏈上溯並帶 visited 集合，庫裡已存在的髒環也不會讓它死迴圈。
- **`tag/add` 補校驗。** 空白名、重名、不存在的 `icon_id` 一律拒絕（該域 Java 側
  不存在，此前三者都放行）。
- **公告頻道改為自由字串。** Java 的 `channel` 是 `List<String>`；Rust 原先是
  封閉列舉，未知頻道回讀被丟棄、寫入被 400。現改為字串新型別，未知值原樣往返。
- **登記而不改動：**
  - **VO 鍵序。** 十個核心 VO 與 Java 欄位完全一致，只是序列化順序不同（Lombok
    宣告序 vs Rust 宣告序）。JSON 物件無序，只影響位元組級比對。
  - **`marker.extra` 的 null 語意。** 缺省或顯式 `null` 都會清空已存物件，與其
    它欄位「缺省保持原值」相反。這是 Java `JsonUtils.merge` 的等價行為（把入參
    物件的每個欄位都寫回，含 null），屬有意的不對稱。
  - **`item_type` 列表的自指根。** 根類型查詢的過濾條件是
    `parent_id IN (…) OR parent_id = id`，即把自指的頂層列也算進來。這是前端
    樹契約（`typeManager` 用 `[-1]` 取根）依賴的行為。

## 2026-12-25 第七波修復（第十三輪盲審）

第十三輪盲審（對 2026-12-24 無 Redis / PG TokenStore / DSP 新架構的盲掃）零 P1，
兩條 P2 均為「只增不減」的慢燒項，本波閉環：

- **會話表過期清理**（P2）。`rbac_sessions` / `oauth_refresh_tokens` 只增不減：
  無任何讀路徑會刪過期行，匿名 `client_credentials` 每次發簽還固定留下兩行永
  不可認領的記錄（響應不帶 `refresh_token`、refresh 端點對 sub=0 直接拒絕）。
  現在組合根起一個週期任務（啟動 1 分鐘後首輪，此後每小時，停機即退出）呼叫
  `TokenStore::sweep_expired()`（PG 走 Kirino 的 `cleanup_expired` /
  `sweep(now)`，進程內實現按過期點清表）；`client_credentials` 只寫 access 會話。
- **結果緩存單飛鎖不再按 epoch 取鍵**（P2）。`COMPUTE_LOCKS` 的鍵原是帶 epoch
  前綴的緩存鍵，而 epoch 隨每次內容寫入推進——每次寫後的首輪讀都會在新前綴下
  建一批永不回收的鎖條目（按寫入量單調增長的記憶體洩漏）。鎖鍵改回不帶前綴的
  邏輯鍵（基數有界；epoch 復查仍在，語義不變）。
- **新增兩個每 IP 限流**：`/cdn` 代理（`CDN_RATE_LIMIT_PER_MINUTE`，默認 300）
  與 `POST /dsp/verify`（`DSP_VERIFY_RATE_LIMIT_PER_MINUTE`，默認 300）——兩者
  都未鑑權可達、`nest_service` 與 DSP 路由都在 `api/mod.rs` 的限流層之外。
- **圖片代理端口收緊**：白名單仍按 host 匹配，但只放行 scheme 默認端口
  （http:80 / https:443），白名單站的任意端口不再可被 `/cdn` 代理訪問。
- **登入按帳號維度限流**（防分布式噴灑）：同一登入名 15 分鐘內累計憑據失敗
  ≥ 10 次即按「密碼錯誤」同文案拒絕，不論來源 IP；成功登入清零，內部故障
  不計入。
- **小修**：`Host` 頭拼 302 Location 前做 host[:port] 形狀校驗；`init_db`
  播種 dev 管理員必須顯式設定 `INIT_ADMIN_PASSWORD`（拒絕內建 `admin123`）；
  遷移 CLI 在建表類子命令前取會話級諮詢鎖串行化並發 `up`；檔案/邀請/關聯寫入
  的並發 23505 統一映射為業務文案；檔案頁緩存的容量改為按字節加權（256 MiB）；
  `marker_doc` 三處全量編碼尾巴挪進 `spawn_blocking`；DSP 兩條拒因文案對齊
  Java 分支。

## 跟進事項

- 上述差距項排入迭代 backlog（見根目錄 `PLAN.md`），

隨 master-based PR 流程逐項合入。

2026-12-09 第二波留下的待辦：線上確認 Java 閘道（Nacos）對 `/api/res/**` 的
角色組；確認測試伺服器 Java 容器的 `TZ`；`transformer=Unity` 富文字轉換；圖片
bucket 可設定化；Java 的 refresh 是否也登記裝置列並寫 LOGIN 日誌（離線無法
定讞）；三個地區策略（`ip:same_last_region` / `ip:pass_allow_region` /
`ip:block_disallow_region`）目前仍放行。
