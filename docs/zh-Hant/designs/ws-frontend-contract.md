# WebSocket 前端契約

狀態：**已決策（2026-10-23）：socket.io 相容模式** · 最近核實：2026-11-29

本文記錄 Rust 後端推送通道的契約、前端倉庫目前實際消費的情況、以及收斂
兩者的可選路徑。目的在於把事實擺全再決策——後端側當時已定形並完成加固；
2026-10-23 起按文末決策推進 socket.io 相容端點。

## Rust 後端提供什麼

預設在 `/ws` 上下一併提供 Socket.IO 相容通道（見文末「2026-11-29 上下文
路徑對齊 `/ws`」），與下述裸端點共用鑑權、上限、背壓與訊息形狀。

`GET /ws/{userId}` —— 對齊 Java `WebSocketEntrypoint` 協定的裸
（RFC 6455）WebSocket 端點：

- **握手預設鑑權**（`WS_AUTH_REQUIRED=false` 逃生閥可恢復 Java

pass-filter 語義，僅供可信網路）。token 走 `Authorization: Bearer` 標頭
或 `?token=` 查詢參數——瀏覽器 `new WebSocket(...)` 無法自訂請求標頭，
查詢參數即瀏覽器端通道。路徑 `userId` 必須與 token 主體一致；連線
註冊鍵取認證身分，絕不信任裸路徑。

- **連線上限與背壓**：單使用者至多 8 連線、全域 2048；每連線經容量 128

的有界通道接收事件——慢消費者佇列滿即被斷開，而不是無限堆積記憶體。

- **訊息形狀**（Java `W<T>`）：`{"event": "...", "message": "",

"data": <T>, "time": "YYYY-MM-DD HH:MM:SS"}`。

- **心跳**：客戶端送 `{"action":"Ping"}`，伺服器定向回 `Pong` 事件。
- **事件族**：`NoticeAdded`、`MarkerAdded`、`MarkerLinkageDeleted`、

防抖合併的 `*BinaryPurged` 快取失效廣播（30 秒視窗）、以及
`UserKickedOut` 等定向帳號事件。

## 前端實際消費什麼（2026-09 核實）

- **`map_register_v3`**（管理端）經 **socket.io-client** 連線

（`transports: ['websocket']`）。socket.io 是自有交握協定（engine.io
幀，落在 `/socket.io/`），與裸 RFC 6455 端點**不相容**——無論帶不帶
token 都無法直連 `/ws/{userId}`。

- **`map_front_v3`**（生產地圖前端）**沒有 WebSocket 使用**。

也就是說：目前沒有任何前端在消費 Rust 推送端點。加固波次（鑑權、上限、
背壓）施加在一個消費者全部在未來時點的端點上——而這恰恰是加固最便宜的
時機。

## 可選路徑

1. **前端遷移到裸 WebSocket 契約**（建議）。`map_register_v3` 的 socket

邏輯隔離在一個 worker（`src/worker/webSocket/socket.worker.ts`），把
socket.io-client 換成原生 `WebSocket` + 本文的 token 約定是受控改動。
後端零改動。

1. **後端補 socket.io 相容端點**（如 Rust 側 socket.io 實作）。前端不動，

但多維護一層協定表面——而且既有的 Java 對齊端點依舊沒有消費者。

1. **暫時擱置該通道**直到出現消費者。零成本；端點已在 env 開關之後且

測試完備，這是軟性預設而非移除。

## 建議

在 `map_register_v3` 切到 Rust 後端時選路徑 1。決策權在前端維護者；本文
即交接文件。若未來出現無法帶 token 的舊消費者，`WS_AUTH_REQUIRED` 逃生閥
專為遷移視窗保留。

## 2026-10-22 更新

- socket.io 遷移已在 `origin/dev` 落地（`map_register_v3` 2026-09 起）：

「socket.io-client 消費」判斷升級為既成事實，路徑 1/2 的取捨仍開放。

- 遷移前的本地樹已按 token 約定修補（分支 `fix/ws-token-query`：`getURL`

拼接 `?token=`）——僅服務仍執行裸 WS 版本前端的過渡視窗。

## 2026-10-23 決策

- **最終決策：socket.io 相容模式（路徑 2）**——維護者已確認：Rust 後端補

socket.io 相容端點（含握手鑑權），前端保持 socket.io-client，不再遷移裸 WS。
本節取代上文「建議」（推薦路徑 1）與 2026-10-22 更新中「取捨仍開放」的表述。

- 已按路徑 1 準備的前端遷移（`map_register_v3` PR #168，裸 WS + `?token=` +

Ping/Pong，含 15 個單測）已撤回關閉，程式碼保留在 fork 分支
`feat/raw-ws-client` 備查。

## 2026-10-23 實現落地（#155）

- Rust 後端經 `socketioxide`（協議 v5 / EIO=4，開箱支援 `socket.io-client`

4.x）於 `WS_SOCKETIO_PATH`（默認 `/socket.io`）提供 Socket.IO 相容通道：
鑑權與裸 WS 同規則（`WS_AUTH_REQUIRED` / token 雙通道 / 主體一致性）；事件
以 `message` 事件、字符串載荷（`W<T>` 信封 JSON）推送；`rttcheck` 按 Java
語義回顯時間戳；裸 WS `/ws/{userId}` 保留作過渡。

- 前端跟進（一行）：socket.io 連線 query 附帶 `token`；未附帶期間部署側可

設 `WS_AUTH_REQUIRED=false`（Java 網關 pass-filter 等價）。裸 `/ws` 端點與
`WS_AUTH_REQUIRED` 逃生閥在新通道穩定後再決定去留。

## 2026-11-29 上下文路徑對齊 `/ws`

對齊報告（2026-11-13，F-09）的阻塞項：Java 的推送通道連在 `/ws`，而 Rust
把 Socket.IO 掛在 socket.io 生態預設的 `/socket.io`——已定的 socket.io 契約
在前端實際使用的路徑上夠不著（12 個情境 `ws.connected`：Java `true`、Rust
`false`；實測 master 對 `GET /ws/` 與 `GET /ws/?EIO=4&transport=polling` 都回
501 Not Implemented）。本節取代「2026-10-23 實現落地」中的預設路徑。

- **Java 側事實**：`application-base.yml` → `socketio.context: /ws`；網關

路由 `Path=/ws,/ws/**` → `lb:ws://api-ws`；`SocketIOConfiguration` 在交握
缺 `userId` URL 參數時斷開，並實作 `rttcheck`。

- **前端連線形態**：`io(origin, { path: '/ws', query: { userId },

transports: ['websocket'] })`（socket.io-client 4.x），即 engine.io 請求
`/ws/?EIO=4&transport=websocket&userId=…`；`VITE_WS_BASE` 以 `/ws` 結尾。

- **新預設**：`WS_SOCKETIO_PATH` 的預設值由 `/socket.io` 改為 `/ws`（未設定

或空白即預設；規整為以 `/` 開頭、不以 `/` 結尾；至少一個路徑段且不含
`?` / `#` / 空白，否則啟動報錯；生效路徑在啟動日誌中列印為
`Socket.IO context path: …`）。**恢復舊預設**：設 `WS_SOCKETIO_PATH=/socket.io`
——仍使用舊路徑的部署在升級時顯式設定即可，用戶端無需改動。

- **與裸端點的共存**：socketioxide 自身只按路徑前綴分流，直接掛在 `/ws`

會把 `GET /ws/{userId}` 一併吞掉。因此在 Socket.IO 層外側加了一個按請求
分流的上下文層（`routes/socketio.rs`，判定是純函式 `target`）：

  1. 上下文本體（`/ws`、`/ws/`）恆歸 Socket.IO；

  1. 更深的路徑僅當帶 engine.io 協定參數（`EIO` + `transport`，例如
     `/ws/<sid>/?EIO=4&transport=websocket&sid=…` 或輪詢請求）才歸 Socket.IO；

  1. 其餘一律交給路由——裸端點 `GET /ws/{userId}`（含 `?token=` 通道）原樣
     可達，鑑權、上限、心跳、事件均不變；上下文之外的路徑不受影響（按
     路徑段判定，`/wsfoo` 不屬於 `/ws`）。

- **僅放行 WebSocket 升級；非升級請求回傳 Java 網關 400**（2026-12-01 更新；
  報告情境 `ws.endpoint.probe`）：Java 網關將 `Path=/ws,/ws/**` 路由至
  `lb:ws://`，僅轉發 WebSocket 升級請求，其餘所有 HTTP 請求（裸探測
  `GET /ws/`、輪詢交握 `GET /ws/?EIO=4&transport=polling` 等）均由網關以
  WebFlux **400 + JSON**
  （`{"timestamp","path","status":400,"error":"Bad Request","message":"","requestId"}`）
  與 Spring Security 預設標頭直接回應。前端固定使用 `transports: ['websocket']`，
  因此不提供輪詢傳輸。凡分流至 `Target::SocketIo` 但未攜帶 WebSocket 升級標頭
  （`Connection: upgrade` + `Upgrade: websocket`）的請求均由上下文層直接回傳
  該網關 400，不進入 socketioxide。

- **交握鑑權不放寬（有意偏離）**：通道換了路徑，鑑權規則與 2026-10-23 決策

完全相同——`WS_AUTH_REQUIRED` 預設開啟，token 經交握 URL 的 `?token=` 或
`Authorization: Bearer` 標頭傳入，必須與 `userId` 一致，匿名身分拒絕，失敗
一律斷開。報告情境 `ws.handshake.without-token`（Java 經網關 pass-filter
匿名可連）因此仍是**有意偏離**。前端形態的交握（只帶 `userId`）在
`WS_AUTH_REQUIRED=false` 或附帶有效 token 時成功。注意 engine.io 與
socket.io 的 CONNECT 確認先於應用層鑑權（與 Java 的 connect listener 事後
斷開同理），被拒的身分收不到任何推送。

- **分層位置（未變）**：上下文層由組合根（`main`）經 `routes::socketio_layer`

包在 `router()` 外側，engine.io 101 升級回應不經過路由內的 60 秒逾時、CORS、
安全回應標頭與存取日誌層——與此前 `/socket.io` 的部署行為相同；本層合成的非升級
400 回應顯式附帶 Spring Security 5.3 預設安全標頭與禁快取三件套（不帶 `Date`
與 `Vary`）。

- **測試**：`routes/socketio.rs` 單測覆蓋路徑解析、分流矩陣與 WebSocket 升級

判定；`tests/rust/tests/http_layer_test.rs` 以 oneshot 驅動完整裝配（`/ws/` 與
`/ws/<sid>/` 的 101 升級透傳、裸探測與輪詢請求的網關 400 + Spring 標頭、裸端點
不受影響、`WS_SOCKETIO_PATH` 覆蓋）；`tests/python/test_ws_socketio.py` 指向
`/ws`，驗證裸探測與輪詢交握的網關 400、共存、交握鑑權、`message` 信封與
`rttcheck` 回環，需活體後端才能執行。
