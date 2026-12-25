# API 參考概覽

> [← 返回索引](../README.md) · 路由源碼見 `packages/router/src/routes/`

本頁列出 `_router` 二進制（axum）暴露的全部 API 域，按用途分組。這些端點均爲
Java 側控制器的 Rust 移植：路徑、請求/響應結構與 Java 參考實現保持一致，僅
實現語言與傳輸細節不同。每個域對應 `functions/src/functions/api/<domain>.rs`
的業務函數與 `router/src/routes/api/<domain>/` 下的路由文件。

## 地圖內容域

| 域 | 路徑前綴 | 說明 |
| --- | --- | --- |
| area | `/area` | 地區樹（含父子關係、末端標記、權限屏蔽） |
| icon | `/icon` | 地圖圖標資源及其元數據 |
| icon_type | `/icon_type` | 圖標分類 |
| tag | `/tag` | 圖標標籤（把 `icon` 歸到 `tag_type` 下） |
| tag_type | `/tag_type` | 標籤分類（樹形） |
| item | `/item` | 地圖條目（item），含 copy/join 等聚合操作 |
| item_type | `/item_type` | 條目分類，含 move_type 排序 |
| item_common | `/item_common` | 條目公共屬性 |
| marker | `/marker` | 打點（marker）的增刪改查、single、tweak |
| marker_link | `/marker_link` | 打點之間的關聯關係 |
| notice | `/notice` | 公告管理 |
| history | `/history` | 歷史版本列表 |
| cache | `/cache` | 按域的緩存刷新（area/item/marker/icon_tag/notice 等）。每次呼叫會讓**全部**檔案結果鍵打冷並觸發全表重算，因此整組（含 `/api/app/trigger/update`）按 IP 限流，預設 30 次/分鐘（`CACHE_CLEAR_RATE_LIMIT_PER_MINUTE`）。 |
| app | `/app` | 觸發應用更新（清空 BinaryMD5 緩存，客戶端下次輪詢重新拉取） |

## 歸檔與文檔導出

| 域 | 路徑前綴 | 說明 |
| --- | --- | --- |
| item_doc | `/item_doc` | 條目分頁導出（bin 二進制 / md5 校驗） |
| marker_doc | `/marker_doc` | 打點分頁導出（bin / md5）、差異比對快照與全量導出 `list_markers`（protobuf+gzip） |
| marker_link_doc | `/marker_link_doc` | 打點關聯導出 |
| icon_doc | `/icon_doc` | 圖標歸檔導出（單 blob） |
| tag_doc | `/tag_doc` | 圖標標籤歸檔導出（單 blob） |
| res | `/res` | 資源上傳（MinIO，物件鍵 = 客戶端 filePath）與去重探測 `get`；兩個端點均要求 MAP_PUNCTUATE 及以上角色 |

> `*_doc` 系列對應 Java 側 BinaryMD5 壓縮歸檔匯出能力。比對兩端檔案時需注意：
> BETA（`hidden_flag = 2`）分組會作為獨立分頁匯出給有權限的角色（Java 因
> `CacheSplitterEnum` 列舉名缺口靜默丟棄了該組）；點位分頁按點位 id 升序、
> 每個點位的 `itemList` 按 itemId 升序，且不含無有效物品關聯的點位；物品分頁的
> `typeIdList` 按 typeId 升序、`count` 只累加可被本組 flag 覆蓋的桶；圖示單
> blob 輸出 Java `IconVo` 完整的 11 個欄位（含 `tag`，不再輸出遺留 `name`）；
> 連線圖以確定且全域唯一的 `c1`、`c2`… 命名關係 id，確保同資料匯出同 MD5。
> 檔案 MD5 僅在同一實作內穩定，不得跨後端重用為快取鍵。

## 評分

| 域 | 路徑前綴 | 說明 |
| --- | --- | --- |
| score | `/score` | 評分數據與生成 |

## 系統域

掛在 `/system` 下（`router/src/routes/system/`）：

| 域 | 說明 |
| --- | --- |
| user | 用戶管理 |
| role | 角色與權限 |
| device | 設備登記 |
| invitation | 邀請碼 |
| action_log | 操作日誌 |
| oauth | OAuth2 接入 |
| archive | 歸檔管理 |

## 可觀測性

根級掛載（無鑑權，供探針與 Prometheus 抓取器使用）：

| 端點 | 說明 |
| --- | --- |
| `GET /health` | 存活／就緒探測：以 `SELECT 1` 探測 Postgres，探測會話存儲（`SESSION_STORE`，回 `"sessionStore":{"kind":...,"ok":...}`）。DB 不可達 → 503 `{"status":"unavailable","db":false,...}`；會話存儲為 `required`（`pg` 恆是）且不可達 → 503 `{"status":"unavailable",...}`；非 required 的存儲不可達 → 200 `{"status":"degraded",...}`。沒有 Redis。 |
| `GET /metrics` | Prometheus 文字（`text/plain; version=0.0.4`）：HTTP 請求計數 `http_requests_total{method,status}` 與延遲直方圖 `http_request_duration_seconds{method}`。**僅接受部署網路來源**（回環 / RFC 1918 私網 / 100.64/10 / 鏈路本地，以及 IPv6 的回環 / fc00::/7 / fe80::/10）；公網來源一律裸 404，與 nginx 攔掉該路徑不可區分。 |

HTTP 訪問日誌在 info 級輸出 method、path、status 與耗時（target `genshin_cloud::access`）。

## 請求體約定與業務校驗

area / marker / `marker_link` / device / invitation / score 域的 JSON 請求體按
Java（Jackson 2.12）語義解析，Java 後端接受的請求體這裡同樣接受：

- 欄位缺省與顯式 `null` 等價；未知欄位忽略；
- 數字字串按數值強制轉換（`"5"` → 5，空串 / `"null"` → null，浮點截斷取整）；
- 布林欄位同樣接受 `"true"` / `"false"` 字串（去空白、大小寫不敏感），對齊
  Jackson 的 `BooleanDeserializer`——例如 `{"parentId":"-1","isTraverse":"true"}`
  會被接受；
- 只有 Jackson 同樣拒絕的形態（非數字字串、布林、物件 / 陣列、布林欄位上的
  其它字串、越界整數、`DAY` 之外的時間顆粒度）才在反序列化階段失敗，請求被
  拒絕（同 Spring 的 400）。

Java 的業務校驗在業務函數層執行，以 HTTP 200 +
`{error:true, errorStatus:500, message}` 返回 Java 原文案（保留簡體字）：
`父节点不能为空`、`指定的父节点无效`、`地区名称不能为空`、`地区代码不能为空`、
`地区不存在`（area）；`无效的关联节点ID`（端點缺省 / null / 非正數）、
`不能将点位关联到自身`、`关联数据不可为空`（`marker_link`）；
`该点位已更新，请重新提交`（點位更新缺 id 或版本過期）；`用户ID不能为空`
（device 列表）；`邀请码不能为空`、`用户名不能为空`、`错误的邀请码，请重试`
（invitation）；`无效的时间范围`、`无效的时间颗粒度`（score）。

各端點的行為說明：

- `POST /api/area/get/list`：`isTraverse=true` 自 `parentId`（缺省 `-1`）
  逐層遍歷後代，每層都套用調用者的可見性過濾；`isTraverse=false` 只取
  `parentId`（缺省 `-1`）的直接子級。兩者都按 `sortIndex` 降序，並帶
  `users` 字典（建立人 + 更新人）。`isTraverse` 缺省保留舊版回答（全部可見
  地區），不複製 Java 的 500。
- `POST /api/area/get/{id}`：帶同樣的 `users` 字典。
- `POST /api/area/update`：請求體未攜帶的欄位保持庫中原值（Java
  `BeanUtils.copyNotNull`）；`version` 可選——攜帶但已過期時返回 `data:false`
  且不寫庫（Java `AreaService.updateArea` 的 `updateById == 1`），未攜帶時
  按庫內當前版本做樂觀鎖條件更新；`id` 缺省或不存在返回業務錯誤 `地区不存在`。
- `PUT /api/area/add`：把公共物品（`item_area_public`）複製進新地區
  （Java `createArea`）。
- `DELETE /api/area/{id}`：在單一事務內遞迴軟刪子樹地區、其下物品（按物品
  id 刪——Java `deleteMarkerAndItemInArea` 誤把 `areaIdList` 傳給
  `deleteBatchIds`）、點位關聯、獨佔點位並重算父級 `isFinal`（Java
  `@Transactional`）。
- `PUT /api/icon/add`：按 Java `IconService.createIcon` 校驗標籤——不做
  trim、空白報 `图标标签不能为空`，查重含已軟刪列且文案為
  `图标标签 [x]已存在`（無空格）；`urlVariants` 缺省落 `{}`。
- `POST /api/icon/update`：局部更新（Java `IconService.updateIcon`）——未
  攜帶或 `null` 的 `url` / `description` / `typeIdList` 保持庫中原值，空白
  標籤報 `图标标签不能为空`，查重只看其它未刪除圖示且文案為
  `图标标签 [x] 已存在`（有空格）；攜帶過期客戶端 `version` 返回
  `data:false` 且不動圖示列與分類關聯；`id` 缺省或不存在報業務錯誤
  `Icon not found`。
- `POST /api/item/update/{editSame}`：局部更新，返回受影響的 `List<Long>`
  （`allItemIds`，前端經 `listItemById({ data: ids })` 消費）。`editSame`
  嚴格按 `== 1` 判定（`editSame = 2` 只改自身）；`itemIds` 為自身與按新
  name 命中的未刪除同名物品按出現順序去重；`typeIdList` 缺省或 `null` 時
  保持現有關聯（Java 拋 NPE）；不存在的 id 保留在返回值裏但不寫庫；
  `defaultCount` 提交即更新（Java 的 update 語句漏了該欄位）。
- `POST /api/item_type/update` / `POST /api/icon_type/update`：業務欄位全部
  可空，缺省或 `null` 保持庫中原值；攜帶過期 `version` 拒寫並返回業務錯誤
  `数据已更新，请刷新后重试`（HTTP 200 + `errorStatus: 500`，Java 靜默不寫
  卻返回 `data:true`）；未提交 `parentId` 時不動原父級與新舊父級的
  `isFinal`。`PUT /api/item_type/add` 新建節點恆為末端（Java
  `withIsFinal(true)`）；`POST /api/item_type/move/-1` 可把子分類提升為根
  分類。
- `DELETE /api/item_common/delete/{itemId}`：僅當軟刪到一條未刪除關聯列
  （`rows_affected == 1`，Java `ItemCommonService.deleteCommonItem`）時返回
  `data:true`，重複刪除或不存在返回 `data:false`。
- `PUT /api/marker/single`（新增點位）：`markerCreatorId` 恆為調用者（Java
  2026-08-13 修復）；`position` 必填——缺失或 `null` 返回業務錯誤
  `点位坐标不能为空`，不是「x,y 兩個數字」返回 `点位坐标格式不正确`，兩條都在
  任何寫入之前拒絕（Java 沒有這層校驗，缺座標的請求以 500 收場）。
  `POST /api/marker/single`：未攜帶的 `markerTitle` / `position` /
  `hiddenFlag` / `picture` / `pictureCreatorId` 保持原值；`itemList` 缺省或為
  `null` 時不動現有關聯，顯式提交的列表（含 `[]`）才全量替換。history 行、
  點位行與物品關聯在同一事務內提交。
- `PUT /api/item/add`：`defaultContent` 為 `null` 或缺省時落 NULL，
  `defaultCount` 為 `null` 或缺省時落 1（欄位預設值，Java
  `ItemService.createItem`），`typeIdList` 為 `null` 或缺省時不建類型關聯
  ——此前這三種形態被提取器以 400 拒絕；顯式提交的非空列表仍校驗
  `类型ID错误`。
- `PUT /api/tag/add` 答統一信封（`data` = 新標籤 id），不再是裸 `{"id": N}`。
  `POST /api/tag/update`、`POST /api/tag_type/update` 為部分更新：缺省或
  `null` 保持原值；攜帶與庫中不同的 `version` 返回業務錯誤
  `数据已更新，请刷新后重试`，缺省 / `null` 不校驗。`POST /api/tag/get/list`
  的 `typeIdList`（按 `tag_type_link` 反查）與 `url`（經 `ICON_PROXY_BASE`
  改寫）為真實值。`POST /api/tag_type/get/list`：`typeIdList` 優先且原樣過濾
  （`[-1]` = 根、`[id]` = 直接子級、`[-1, 5]` = 根與 5 的子級），`parentId` 為
  單值回退，都缺省 = 根，空陣列 = 空頁。
  tag 域在 Java 側不存在。
- `PUT /api/res/upload/image`：`filePath` 取 multipart 表單欄位或 `?filePath=`
  查詢參數（同時有值取表單欄位）；只有名為 `file` 的檔案欄位參與上傳。失敗
  文案與校驗順序對齊 Java（HTTP 200 + `errorStatus: 500`）：
  `请上传有效图片文件` → `服务器参数错误，无法上传图片` → `文件路径不能为空` →
  `存储空间不存在，无法上传文件` → `当前文件已存在，请更换文件路径` →
  `文件上传失败`。Rust 加固（Java 無）：內容類型白名單 + 檔案頭校驗、物件鍵
  清洗、單檔 16 MiB。`GET /api/res/get` 未命中返回空字串 VO；bucket 缺失 /
  MinIO 未設定報 `存储空间不存在，无法读取文件`。
- `POST /api/marker/get/id`、`/get/list_byinfo`、`/get/list_byid` 與
  `DELETE /api/marker_link/delete`：ID 列表接受數字字串，列表內的 null
  元素跳過。
- `POST /api/marker/get/page`：與 `list_byid` 同口徑，分頁只包含至少關聯一條
  指向未刪且可見 `item` 及其未刪且可見 `area` 的連結的點位（Java
  `selectPageFilterByHiddenFlag` 的 `valid_id_list` 過濾）。Java 該介面本身
  返回 HTTP 500（其 Mapper 把 wrapper 片段與 `marker.hidden_flag` 直接拼接、
  缺 `and`），沒有可用的 Java 基線可比；本倉庫保持介面可用並帶上該過濾。
- `POST /api/icon/get/single/{iconId}`：圖示不存在時返回成功信封 + `data:null`
  （Java `IconService.getIcon` 返回 null），不是業務錯誤。
- `DELETE /api/icon/delete/{iconId}`：圖示仍被未刪除的物品 / 物品分類 / 地區
  引用時拒絕刪除（HTTP 200 + `该图标已被引用，无法删除（物品 3、物品分类 1、
  地区 2）`，按此順序只列非零的類別），不做任何寫入；引用全部軟刪後才軟刪圖示
  及其分類關聯；圖示不存在返回 `data:false`。這是有意偏離 Java（Java 不校驗
  引用，刪除後留下懸空 `iconId`）。
- `POST /system/device/list`：`userId` 必填；`deviceId` / `ipv4` 為模糊匹配
  （`LIKE`）。每條記錄帶 `ipRegion`（Java `ClientUtils.Region` 的 6 個鍵）：
  設定 `IP2REGION_XDB_PATH` 指向 ip2region v2 xdb 檔案時據此解析，未設定、
  讀取失敗或未命中時為 Java 的未知地區物件（`isUnknown: true`、
  `country: "未知"`）。`POST /system/device/update`：`id` 缺省或不存在返回
  `data:false`；`status` 可選。
- `POST /system/invitation/info`：`code` 與 `username` 均必填；不符合 Java 簽名
  格式 `sign1-sign2-uuid` 的邀請碼返回 `错误的邀请码，请重试`（Java
  `validateInviteCode`，先於查庫），格式正確但 `(code, username)` 未命中（屬於
  其他使用者名、已消費或從未簽發）返回 `data:null`。`POST /system/invitation/consume`
  同樣先做格式校驗。`POST /system/invitation/update`：建立邀請時不採納 `code`、
  一律簽發 Java 格式的簽名碼，`code` 只有剛好屬於被編輯的 `(code, username)`
  行時才保留；`roleId` 缺省落 VISITOR、`remark` 缺省落空字串、`accessPolicy`
  缺省落空列表；`DELETE /system/invitation/{id}` 冪等（恆 `data:true`）。
- `PUT /api/notice/add` / `POST /api/notice/update`：`channel` 缺省、null
  或為空列表均返回 Java 業務錯誤 `公告频道不能为空`（HTTP 200，不是 400）；
  `add` 缺 `title` 寫空字串（Java 寫 NULL 後排序 NPE）。`POST /api/notice/update`
  為局部更新——缺省或 `null` 的 `title` / `content` / `sortIndex` 保持原值，
  `validTimeStart` / `validTimeEnd` 始終顯式寫入（缺省或傳 `null` 均清空，
  對齊 Java 的 `.set`；非空值解析失敗回落為 `now`），`updaterId` 寫當前
  操作者（Java `Notice.updaterId` 的 `fill = INSERT_UPDATE`）；更新或刪除
  不存在的公告返回 `data:false` 而非報錯（Java `1 == mapper 結果`）。列表的
  `transformer` 為自由字串，未知取值忽略（對齊 Java
  `HtmlTransformerEnum.find` 未命中；`"Unity"` 轉換未實裝，原樣返回內容）；
  列表的 `createTime` 恆為 `null`（Java `NoticeDto` 無此欄位）。請求裏的
  `version` 與庫中版本不同時返回 `data:false` 且不寫庫（Java
  `OptimisticLockerInnerInterceptor`）；不帶 `version` 不比較。
- `POST /api/history/get/list`：`createTimeStart` / `createTimeEnd` 按 Java
  `java.sql.Timestamp` 解析——整數按毫秒（接受全數字字串），其餘字串按
  ISO-8601；JSON 浮點數、帶小數點或指數的數字字串、超出 int64 的數字
  返回 400（與 Jackson 一致）；超出可表示範圍走內部錯誤（同 Java SQL
  datetime 溢位 → 500
  `请求失败`）。
- 使用者存檔（`/system/archive/*`）對齊 Java `SysUserArchiveService` 文案：
  `last/{slot}` 與 `history/{slot}` 槽位不存在均報 `存档不存在`；
  `PUT /system/archive/{slot}/{name}` 槽位已存在報
  `槽位下标冲突，请重新选择下标`（`createSlotAndSaveArchive`，不再覆蓋）；
  `rename` / `delete` 保持 `槽位不存在`；`POST /system/archive/save/{slot}`
  對不存在槽位會建立（Java NPE）；`restore` 對缺失槽位報
  `存档为空，无历史存档`（Java NPE）。單條存檔上限 **1 MiB**（解碼後的存檔
  位元組數），超限回傳業務錯誤「存档内容超过大小上限（1 MiB），请精简后再试」；
  `GET /system/archive/all_history` 一次回傳該使用者全部槽位的版本歷史。
- `POST /system/action_log/list`：`extraData` 按任意 JSON 物件原樣回顯
  （Java `SysActionLog.extraData` 為 `Map<String, Object>`），共用庫中 Java
  閘道寫入的 `DSP_ISSUE` 列（`{"sign","exp","traceTag"}`）不再導致整頁報錯。
- `GET /system/user/info/{id}`：非本人且角色低於 MAP_MANAGER 返回業務錯誤
  `权限不足，无法查看其他用户信息`（HTTP 200 + `errorStatus: 500`，不觸發
  前端登出；Java `SysUserController.getUserInfo`）；不存在報 `用户不存在`；
  通過校驗返回完整 12 欄位 `SysUserVo`。
- `POST /system/user/update` 改他人資料返回業務錯誤
  `权限不足，无法更新其他用户信息`；`POST /system/user/update_password`
  改他人密碼返回 `无法更改其他用户的密码！` 且無管理員例外（管理員改密走
  `update_password_by_admin`）。目標用戶不存在時 `update`、
  `update_password` 與 `update_password_by_admin` 均報 `用户不存在`；舊密碼
  錯誤按業務錯誤報 `密码错误`（Java `SysUserDao.getUserNotNull` /
  `SysUserService.updatePassword`）。
- `POST /system/user/info/userList` 收緊為僅 MAP_MANAGER 及以上可調（Java
  閘道對任意登入使用者開放）；排序鍵新增 `updateTime+` / `updateTime-`（Java
  `SysUserDao.searchPage`）。
- `POST /api/score/data` 與 `POST /api/score/generate`：查詢範圍對齊到 +08:00
  日曆日（首日 00:00:00 至末日 23:59:59，Java `calculateSpan`）。僅當
  `scope == "PUNCTUATE"` 時執行生成或查詢——其它 scope 生成不寫庫直接返回
  `ok`、查詢返回空陣列（Java `ScoreGenerateService` / `ScoreDataService`）。
  `data` 每列附帶 6 欄位 `user` 物件（`username` / `nickname` / `qq` /
  `phone` / `logo` / `remark`，均可空），包含已軟刪使用者（Java
  `selectUserWithDelete`），使用者不存在時 6 欄位全為 `null`。`generate` 的差分
  口徑對照 Java `ScoreGeneratePunctuateHelper`：null 與 0 / 空字串等價後再比較，
  合成的收尾快照帶全審計鍵，`chars` 恆含 `markerTitle` / `content`（距離 0
  也寫），Levenshtein 按 UTF-16 碼元計。`startTime` / `endTime` 超出可表示
  範圍時飽和到資料庫範圍並返回 `ok`，不觸碰任何行。日界按 +08:00 是 Rust 的
  有意選擇（Java 取 JVM 預設時區）；切換時的清理步驟見 `deploy/README.md`
  第六節與同步路線圖的 2026-12-09 第二波。

## HTTP 框架層約定

以下行為與具體業務域無關，由路由棧統一施加（`packages/router/src/framework.rs`
與 `packages/router/src/routes/mod.rs`），對齊 Java 側 Spring Boot 2.3.12 +
Spring Security 5.3.9 的默認線上行為。

### 響應頭

每個響應（任意狀態碼，含 404 / 405 / 超時）都帶 Spring Security 的默認集：

| 頭 | 值 |
| --- | --- |
| `X-Content-Type-Options` | `nosniff` |
| `X-Frame-Options` | `DENY` |
| `X-XSS-Protection` | 閘道自產響應 `1 ; mode=block`；api-core 產出的響應 `1; mode=block`（分號前有無空格隨生成元件而異，Java 兩端實測如此） |
| `Referrer-Policy` | `no-referrer` |
| `Cache-Control` | `no-cache, no-store, max-age=0, must-revalidate` |
| `Pragma` | `no-cache` |
| `Expires` | `0` |

「閘道自產」指安全過濾器的 401/403 拒絕、未路由閘道 404、Socket.IO 閘道 400 與
預檢拒絕；「api-core 產出」指業務 handler、框架拒絕、api-core 404、`/oauth/token`
與自動 `OPTIONS` 等經路由產生的響應。

禁緩存三件套按整組判定：端點自己聲明了 `Cache-Control` / `Pragma` / `Expires`
任一，三件都不再補寫——`/oauth/token` 自帶的 `Cache-Control: no-store` +
`Pragma: no-cache` 因此保持原樣、不附帶 `Expires`，與 Java 一致。

`Vary` 對齊 Java 實測規則：僅請求攜帶 `Origin` 不再給映射端點、鑑權拒絕
（401/403）或未路由網關 404 追加 `Vary`。CORS 預檢響應（請求帶 `Origin` 且
CORS 層返回了 `Access-Control-Allow-Methods`）與 api-core 側 404 響應帶
Java 的三條獨立 `Vary` 頭（`Origin`、`Access-Control-Request-Method`、
`Access-Control-Request-Headers`）；非預檢跨域響應僅在實際輸出
`Access-Control-Allow-Origin`（如配置 `CORS_ALLOW_ORIGIN` 或 `/cdn`）時附帶
`Vary: origin`。

`Date` 標頭與 HTTP/1 分幀隨 Java 元件歸屬分流：網關層直接生成的響應（安全過濾
器的 401/403 拒絕、未路由網關 404 與 Socket.IO 網關 400）**不帶** `Date` 且
保留 `Content-Length`；其餘路由產生的響應（業務 handler、框架拒絕、api-core
404、`/oauth/token`、`/health`、`/metrics`、`/cdn`）帶標準 IMF-fixdate 形式
的 `Date`（如 `Tue, 01 Dec 2026 10:55:00 GMT`）；1xx 響應（裸 WebSocket 端點
的 101 升級）不帶 `Date`。其中路由產出的非空 JSON 響
應（任意 `application/json` 參數如 `;charset=UTF-8`，不含 1xx/204/304）剝離
`Content-Length` 並以無定長流寫出（HTTP/1 上由 hyper 走
`Transfer-Encoding: chunked`），閘道自產 JSON 與非 JSON 響應（`*_doc` 二進
制、`/cdn` 代理的圖片與 bz2、`/metrics`）保持 `Content-Length`；`/cdn` 回源若
拿到 JSON 類型的內容，同樣按 JSON 規則分幀。

`Allow` 標頭僅在 **405** 響應（以及下文 Spring 自動 `OPTIONS` 的 200 應答）上發送
（服務級邊界對 401/403 等其餘響應一律剝
離），格式為大寫 HTTP 方法名按字母序去重並以 `", "` 拼接（如 `GET, HEAD`、
`POST`）。

### `OPTIONS` 請求

`OPTIONS` 按 Java 的三岔行為應答，而不是一律 200：

- **bare `OPTIONS`**（`Origin` 與 `Access-Control-Request-Method` 未同時攜帶）
  不再被 CORS 層短路：與其它方法一樣走鑑權與路由——受保護路徑無權杖返回
  403、`/api` 下返回 401 + 裸 `Bearer`、未路由路徑返回閘道 404、`/ws` 上下文
  返回閘道 400。
- bare `OPTIONS` 打在**已映射路由**上（該路由未註冊 `OPTIONS`）時，得到
  Spring MVC 的自動 `OPTIONS` 應答：**200**、空體（`Content-Length: 0`、無
  `Content-Type`）、`Allow: <宣告方法>,OPTIONS`（宣告序、無空格——僅 POST 的
  路由給 `POST,OPTIONS`，僅 GET 的路由給 `GET,HEAD,OPTIONS`），並帶常規的
  `Date` 與 Spring Security 標頭。以鑑權拒絕（401/403）或 404 收場的 bare
  `OPTIONS` 不帶 `Allow`。
- **真 CORS 預檢**（`OPTIONS` 且同時攜帶 `Origin` 與
  `Access-Control-Request-Method`）在未設定白名單時（預設部署；Java 從不放行
  跨域呼叫方）於路由之前被閘道安全層拒絕：`/api` 下 **401** + 裸 `Bearer`
  challenge（無 `Vary`），其餘一切路徑（含未路由路徑、公開端點與 `/ws`）
  **403** 空體 + 三條獨立 `Vary`（`Origin`、`Access-Control-Request-Method`、
  `Access-Control-Request-Headers`）；兩者均無 `Date`。設定了
  `CORS_ALLOW_ORIGIN` 時預檢照舊由 CORS 層應答（可選的跨域能力保持不變）。

### 未匹配路由

未註冊路徑按 Java 網關路由表與鑑權順序分三類應答：

- **受保護的閘道路徑**（`/api`、`/api/**`、`/system`、`/system/**`，含本倉庫
  有意不提供的 Java 域 `/api/route/**`、`/api/punctuate/**`、
  `/api/punctuate_audit/**`；以及 **EXACT 精確路由** `/login`——它不在閘道的
  pass-filter 內，無權杖時 `/login` 與 `/login/` 均回 403）：先按與映射端點
  相同的規則鑑權——缺失或空
  `Authorization` 在 `/api` 下返回 **401**（`WWW-Authenticate: Bearer`）、
  在其餘路徑下返回 **403**，無效令牌返回 **401**（`invalid_token`），均為空
  體且不帶 `Date` / `Vary` / `Allow`；認證通過後再返回下方 api-core **404**。
- **已路由的公開路徑**（`/v3`、`/swagger-ui` 為前綴路由；
  `/oauth/token`、`/oauth/authorize`、`/oauth/check_token` 為 **EXACT 精確
  路由**——閘道只認路徑本身或恰好多一個尾斜線，更深的子路徑如
  `/login/callback`、`/oauth/token/extra` 屬未路由）：直接返回 api-core 側的
  Spring Boot `BasicErrorController` **404**（帶 `Date`、chunked 分幀，並附帶
  三條獨立 `Vary` 標頭 `Origin` / `Access-Control-Request-Method` /
  `Access-Control-Request-Headers`）：

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","status":404,"error":"Not Found","message":"","path":"/api/__parity_not_exists__"}
```

- **未路由路徑**（其餘全部路徑，按路徑段匹配，如 `/`、`/does-not-exist`、
  `/oauth/does-not-exist`、`/api-does-not-exist`）：返回 Spring Cloud Gateway
  （WebFlux）**404**（`message` 為 JSON `null`，保留 `Content-Length`，帶
  Spring Security 默認頭，不帶 `Date` 與 `Vary`）：

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","path":"/does-not-exist","status":404,"error":"Not Found","message":null,"requestId":"5381f3bb-13"}
```

### 框架級請求拒絕

請求在進入處理函數之前就被框架拒絕時（JSON 無法反序列化、JSON 語法錯誤、
缺少 JSON content-type、路徑存在但方法不匹配），響應體同樣是上述 Spring
錯誤體：

| 情形 | 狀態碼 | `error` |
| --- | --- | --- |
| JSON 合法但字段類型不符 / 缺字段 | 400 | `Bad Request` |
| JSON 語法錯誤、路徑 / 查詢參數無法解析 | 400 | `Bad Request` |
| 缺少 `Content-Type: application/json` | 415 | `Unsupported Media Type` |
| 路徑存在但方法不匹配 | 405（規整後的 `Allow` 頭） | `Method Not Allowed` |

`message` 恆為空串（Java 側自 Spring Boot 2.3 起默認不外洩異常文案）；原始的
axum 拒絕文案只寫入服務端日誌（WARN，target `genshin_cloud::framework`）。

業務層錯誤不走這條規則：`RouteError` 的 R 包裝與 OAuth 錯誤體本身已是 JSON，
原樣返回；鑑權的 401 / 403 與 408 超時也不改寫。`/cdn` 代理不掛這層改寫
——它的響應體屬於上游，原樣透傳。

## 響應信封

除 OAuth、`*_doc` 二進制與可觀測性端點外，所有接口都返回 Java `R<T>` 的
同構信封（`CommonResponse`，`packages/utils/src/models/wrapper.rs`）：

```json
{"error": false, "errorStatus": 200, "errorData": null, "message": "成功", "data": null, "users": {}, "time": "2026-11-13T09:14:37"}
```

- 成功：`message` 恆為「成功」，`errorStatus` 為 200。

- 失敗：HTTP 200 + `error: true`（業務異常 `errorStatus` 500、參數校驗
  501），`message` 為業務文案；鑑權失敗走真實的 401 / 403 狀態碼。

- `time`：本地時間，截斷至微秒精度（亞秒為 0 時無小數位、整毫秒 3 位、其餘
  微秒 6 位，截斷不補零，對齊 Java `LocalDateTime` / `DateTimeFormatter` 分組）。

- `users`：`{"<用戶 id>": SysUserSmallVo}`，值固定為 `username` /
  `nickname` / `qq` / `phone` / `logo` / `remark` 六個字符串欄位（可為
  null，沒有 `id`）。只有下表中的端點填充它，取數範圍是當前返回記錄的
  **建立者 ∪ 最後編輯者**，且**含軟刪用戶**（Java `selectUserWithDelete`）。

- 列表端點的 `data` 為 Java `PageListVo`：`{"record": [], "total": 0,
  "size": 10}`。未傳分頁參數即第 1 頁 10 條；`current` / `size` 按 Java
  `Long` 解析（數字字串強轉、浮點截斷，其餘形態 400）。`size < 0` 為全量
  （Java 不拼 LIMIT 且 `total` 為 0；Rust 最多取 10000 行並返回真實 `total`
  ——登記偏離），`size = 0` 為空頁，`current <= 1` 的偏移為 0；`size` 原樣
  回顯。公告列表例外，`size` 是當前頁的記錄數。`sort` 按 Java
  `List<String>` 解析：數字 / 布林純量強轉為文字，未知排序鍵與不帶 `+` / `-`
  後綴的鍵忽略（不再 400），全部合法鍵依序生效。分類列表（`icon_type`、
  `item_type`、`tag_type`）的 `typeIdList` 非 null 時原樣過濾：`[-1, 5]`
  同時返回根分類與 5 的子級，空陣列返回空頁。

| 填充 `users` 的端點 | 取數記錄 |
| --- | --- |
| `POST /api/area/get/list`、`POST /api/area/get/{areaId}` | 返回的地區 / 單個地區 |
| `POST /api/history/get/list` | 當前頁歷史記錄 |
| `POST /api/icon/get/list`、`POST /api/icon/get/single/{iconId}` | 當前頁 / 單個圖標 |
| `POST /api/icon_type/get/list` | 當前頁圖標分類 |
| `POST /api/item/get/list`、`POST /api/item/get/list_byid` | 當前頁 / 命中的物品 |
| `POST /api/item_type/get/list/{self}`、`POST /api/item_type/get/list_all` | 當前頁 / 全部物品類型 |
| `POST /api/notice/get/list` | 當前頁公告——只含其**更新人**（Java 的 `NoticeVo.creatorId` 恆為 null：公告 DTO 沒有該欄位） |
| `POST /system/action_log/list` | 當前頁操作日誌 |
| `POST /system/invitation/list` | 當前頁邀請 |
| `POST /api/marker/get/list_byinfo`、`/list_byid`、`/page` | 返回的點位 |

上表之外的端點 `users` 恆為 `{}`（`item_common`、用戶列表與裝置列表在 Java 側
同樣不填充）；其餘歷史差異見 [Java 同步路線圖](./sync-with-java-roadmap.md)。

## 列表過濾的 `typeIdList`

`POST /api/item/get/list` 與 `POST /api/icon/get/list` 的 `typeIdList` 語義同
Java（`ItemMapper.selectPageItem` / `IconMapper.selectPageIcon`）：

| 請求 | 物品列表 | 圖標列表 |
| --- | --- | --- |
| 欄位缺省 | 不過濾 | 不過濾 |
| `[]` | 仍與 `item_type_link` 聯表且要求關聯未刪除：只返回**至少有一條有效類型關聯**的物品 | 不過濾 |
| `[t, …]` | 至少命中一個類型的記錄；命中集為空返回空頁 | 同左 |

## 鑑權

除少量公開端點外，所有路由經 `ExtractAuthInfo` 中間件提取 JWT 中的 `AuthInfo`，
業務函數據此做權限判定。鑑權細節見 `packages/utils/src/jwt.rs`。

公開端點（對齊 Java 網關 `pass-filter`）：`/oauth/token`、`/.well-known/jwks.json`、
`/system/invitation/info`、`/system/invitation/consume`、`/system/user/register/qq`、
`/health`、`/metrics`，以及 DSP 啟用時的 `/dsp/verify`（見下節）。

### DSP（資料防護）

DSP 把「直接爬 CDN 資源」變成「先取得一份有時效的憑證」，移植自 Java
`site.yuanshen.genshin.core.dsp`，協議逐位元組一致，可與 Java 校驗段 / 同一個邊緣
並存。`DSP_SIGNING_SECRET_KEY` 非空即啟用，全部 `DSP_*` 在啟動期校驗，任一不合法
直接拒絕啟動；留空即關閉（不下發、`/dsp/verify` 回 404）。

- **簽發**：`POST /oauth/token` 成功（password 登入 / refresh 重新整理）且響應的
  `userRoles` 命中 `DSP_ISSUE_ALLOWED_ROLES` 時，追加兩條獨立的 `Set-Cookie`：
  `<prefix>Payload=uid=<uid>&exp=<exp>` 與 `<prefix>Sign=<hex>`，其中
  `Sign = HMAC-SHA256(DSP_SIGNING_SECRET_KEY, <Payload 原文>)` 的小寫 hex；
  `Max-Age` 與憑證壽命（`DSP_SIGNING_EXPIRY_SECONDS`）同值。簽發失敗只記 warn，
  登入照常成功；簽發成功寫一條 `DSP_ISSUE` 操作日誌（extraData：`sign` / `exp` /
  `traceTag`）。
- **校驗**：`POST /dsp/verify`，免鑑權（安全邊界是第二段 HMAC）。請求體
  `{"payload":"uid=1&exp=…","timestamp":"1760000100","signature":"<64 位小寫 hex>","kid":0}`，
  待簽串為 `payload + "\n" + timestamp 原文`，密鑰為 `kid mod 槽位數` 對應的
  `DSP_EDGE_TOKENS` 條目。判定順序：欄位齊全 → `kid ∈ [0, 2^53-1]` → 時間窗
  （`DSP_EDGE_CALLBACK_WINDOW_SECONDS`）→ 簽名形態 → 第二段簽名（常數時間比較）→
  載荷結構（`uid ≤ 2^53-1`、`exp < 10^11`）→ 過期容差
  （`DSP_EDGE_TICKET_TOLERANCE_SECONDS`）→ 業務判定。200 空體放行；任一不通過
  403 + `{"message":"<拒因>"}`；兩者都帶 `Cache-Control: no-store`。Content-Type
  不是 `application/json`、請求體不是合法 JSON 同樣 403。

### 受保護端點的拒絕口徑（對齊 Java 網關）

| 請求 | 狀態碼 | 響應體 | `WWW-Authenticate` |
| --- | --- | --- | --- |
| 無 `Authorization` 頭訪問 `/api/**` | 401 | 空 | `Bearer` |
| 無 `Authorization` 頭訪問其餘受保護路徑（`/system/**` 等） | 403 | 空 | 無 |
| `Authorization` 頭存在但令牌無效 / 過期 / 已撤銷 | 401 | 空 | `Bearer error="invalid_token", error_description="Invalid or expired token", error_uri="https://tools.ietf.org/html/rfc6750#section-3.1"` |
| 令牌有效但角色低於端點門檻 | 403 | 空 | 無 |

這些都是**空體、無 `Content-Type`** 的響應（Java `response.setComplete()` 形態），
與業務層的 `DomainError::BadRequest` / `Forbidden`（400 / 403 + R 包裝）不同。
前兩行分別來自 Java 的資源伺服器入口點（`/api/**` 的 `.authenticated()`，在網關
過濾器之前執行）與網關 `TokenConvertFilter`；無效令牌的文案固定，不回顯內部
解碼細節。

> 與 Java 的有意差異：Java 網關對受保護路徑上的 `Basic` 頭直接放行
> （`TokenConvertFilter` 的 `token.contains("Basic")`）；本倉庫一律要求有效 Bearer。

角色門檻對齊 Java 閘道 `SecurityFilter` 的 sort 比較（角色數值越小權限越高）與
**線上 Nacos** `authorities-filter` 設定：

- **MAP_USER 及以上（`ExtractMapUser`，角色 ≤ 4）**：`/system/role/list`、
  `/system/user/info/**`、`/system/user/update`、
  `/system/user/update_password`、`/system/archive/**`、`/api/history/get/**`。
  VISITOR（角色 5）與匿名 `client_credentials` 權杖均返回空體 403；因前端對
  任何 401/403 都會登出，角色 5 的登入使用者存取這些路徑會被登出（與 Java 一致）。
- **MAP_MANAGER 及以上（`ExtractManager`，角色 ≤ 1）**：基礎資料寫操作、公告
  增刪改（按線上 Nacos 設定放行；倉庫內 Java `bootstrap.yml` 漂移且漏了
  `/api/notice/**`）以及 `POST /system/user/info/userList`（相對 Java 閘道的
  任意登入使用者放行做了更安全的有意收緊）。

### `/oauth/token` 的客戶端鑑權

`/oauth/token` 上任意 HTTP 方法的請求都先校驗 **OAuth 客戶端**憑據，對照
`oauth_client_details` 表（Java `clients.withClientDetails(...)`），鑑權通過
後再檢查 HTTP 方法——未攜帶憑據的非允許方法（如 `DELETE /oauth/token`）因此
返回與 `POST` 相同的 401 Basic challenge，認證通過後的非允許方法才返回 405
（`Method Not Allowed`）並附帶 `Allow: GET, POST`。憑據可經兩種通道攜
帶，優先級同 Java：

1. 請求參數 `client_id` / `client_secret`（query、`application/x-www-form-urlencoded`
   或 multipart 表單；Java `allowFormAuthenticationForClients()`）——帶了
   `client_id` 就只走這條通道，參數鑑權失敗不再回退到 Basic；
1. `Authorization: Basic base64(client_id:client_secret)`（管理前端的登入與刷新
   都用它）。

`Authorization` 是 `Bearer` 時先過資源伺服器：令牌無效返回閘道式 401（空體，
`WWW-Authenticate: Bearer error="invalid_token", …`）；令牌有效也不當作客戶端
憑據，客戶端鑑權照常執行。

密鑰按 Spring 委託式 `PasswordEncoder` 校驗：支持 `{noop}` 與 `{bcrypt}`
（`$2a$` / `$2b$` / `$2y$`）；無前綴或其它前綴一律判為無效客戶端。
`authorized_grant_types` 不含所請求的 grant、或根本未配置時，一律返回 400
`unauthorized_client`。查詢失敗（表缺失、連接故障）一律拒絕簽發（fail-closed）。

| 情形 | 狀態碼 | 響應體 |
| --- | --- | --- |
| 未攜帶客戶端憑據 | 401 | Spring Boot 預設錯誤體 `{"timestamp","status":401,"error":"Unauthorized","message":"","path":"/oauth/token"}`，另帶 `WWW-Authenticate: Basic realm="oauth2/client"` |
| Basic 頭解不出 | 401 | 同上（Spring 丟棄該頭，由入口點應答） |
| Basic 通道：客戶端不存在 / 密鑰錯誤 | 302 | 空體、`Location: http://<Host>/login`，保留 `WWW-Authenticate: Basic realm="oauth2/client"`（Spring 表單登入失敗處理器） |
| 請求參數通道：`client_id` 不存在 | 401 | `{"error":"unauthorized","error_description":"客户端不存在"}`，另帶 `WWW-Authenticate: Form realm="oauth2/client", error="unauthorized", error_description="客户端不存在"` |
| 請求參數通道：密鑰錯誤 | 401 | `{"error":"invalid_client","error_description":"Bad client credentials"}`，另帶 `WWW-Authenticate: Form realm="oauth2/client", error="invalid_client", error_description="Bad client credentials"` |
| 缺少 `grant_type`（含把表單字段放進 JSON 體的情況） | 400 | `{"error":"invalid_request","error_description":"Missing grant type"}` |
| 不支持的 grant | 400 | `{"error":"unsupported_grant_type","error_description":"Unsupported grant type: <grant>"}` |
| 請求的 `scope` 超出客戶端登記範圍 | 400 | `{"error":"invalid_scope","error_description":"Invalid scope: <未登記項>","scope":"<客戶端登記值>"}` |
| 客戶端未獲授權使用該 grant | 400 | `{"error":"unauthorized_client","error_description":"Unauthorized grant type: <grant>"}` |
| `password` grant 缺 `username`（或為空） | 401 | `{"error":"unauthorized","error_description":"Source bean must be not null."}`，另帶同一份摘要的 `Bearer error=…` challenge |
| `password` grant：使用者不存在 / 口令錯誤 | 400 | `{"error":"invalid_grant","error_description":"Bad credentials"}` |
| `refresh_token` grant：缺 token / 無法解析 | 401 | `{"error":"invalid_token","error_description":"Cannot convert access token to JSON"}`，另帶同一份摘要的 challenge |

參數取值同 Servlet 容器：query 優先、其次表單體（urlencoded 或 multipart），
同名參數取第一個。`/oauth/token` 的 **POST** 應答（令牌 JSON 與 OAuth2 錯誤體）
以 `Content-Length` 定長分幀，GET 應答與 Spring Boot 預設錯誤體仍是 chunked——
與 Java 實測的拆分一致。令牌端點的成功響應帶 `Cache-Control: no-store`、
`Pragma: no-cache` 與 `Content-Type: application/json;charset=UTF-8`，不帶
`Expires`；每個 OAuth2 錯誤體同樣帶 no-store 兩件。JSON 體**不**被當作參數源
（與 Java 的 `request.getParameter` 一致）：前端的刷新把參數放在 query 裡，
不受影響。

客戶端行的部署方式見 `deploy/README.md`；本地 / CI 用
`scripts/seed_oauth_client.py` 播種假憑據。登入與刷新響應裡的 `userRoles` 是
Java `RoleEnum` 的 code（`ADMIN` / `MAP_MANAGER` / `MAP_BETA` / `MAP_PUNCTUATE` /
`MAP_USER` / `VISITOR`），前端按它查權限掩碼。
