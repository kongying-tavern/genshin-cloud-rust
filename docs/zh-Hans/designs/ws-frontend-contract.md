# WebSocket 前端契约

状态：**已决策（2026-10-23）：socket.io 兼容模式** · 最近核实：2026-11-29

本文记录 Rust 后端推送通道的契约、前端仓库当前实际消费的情况、以及收敛
两者的可选路径。目的在于把事实摆全再决策——后端侧当时已定型并完成加固；
2026-10-23 起按文末决策推进 socket.io 兼容端点。

## Rust 后端提供什么

默认在 `/ws` 上下文另提供 Socket.IO 兼容通道（见文末「2026-11-29 上下文路径
对齐 `/ws`」），与下述裸端点共用鉴权、上限、背压与消息形状。

`GET /ws/{userId}` —— 对齐 Java `WebSocketEntrypoint` 协议的裸
（RFC 6455）WebSocket 端点：

- **握手默认鉴权**（`WS_AUTH_REQUIRED=false` 逃生阀可恢复 Java

pass-filter 语义，仅供可信网络）。token 走 `Authorization: Bearer` 头或
`?token=` 查询参数——浏览器 `new WebSocket(...)` 无法自定义请求头，
查询参数即浏览器端通道。路径 `userId` 必须与 token 主体一致；连接
注册键取认证身份，绝不信任裸路径。

- **连接上限与背压**：单用户至多 8 连接、全局 2048；每连接经容量 128

的有界通道接收事件——慢消费者队列满即被断开，而不是无限堆积内存。

- **消息形状**（Java `W<T>`）：`{"event": "...", "message": "",

"data": <T>, "time": "YYYY-MM-DD HH:MM:SS"}`。

- **心跳**：客户端发 `{"action":"Ping"}`，服务端定向回 `Pong` 事件。
- **事件族**：`NoticeAdded`、`MarkerAdded`、`MarkerLinkageDeleted`、

防抖合并的 `*BinaryPurged` 缓存失效广播（30 秒窗口）、以及
`UserKickedOut` 等定向账号事件。

## 前端实际消费什么（2026-09 核实）

- **`map_register_v3`**（管理端）经 **socket.io-client** 连接

（`transports: ['websocket']`）。socket.io 是自有握手协议（engine.io
帧，落在 `/socket.io/`），与裸 RFC 6455 端点**不兼容**——无论带不带
token 都无法直连 `/ws/{userId}`。

- **`map_front_v3`**（生产地图前端）**没有 WebSocket 使用**。

也就是说：当前没有任何前端在消费 Rust 推送端点。加固波次（鉴权、上限、
背压）施加在一个消费者全部在未来时点的端点上——而这恰恰是加固最便宜的
时机。

## 可选路径

1. **前端迁移到裸 WebSocket 契约**（推荐）。`map_register_v3` 的 socket

逻辑隔离在一个 worker（`src/worker/webSocket/socket.worker.ts`），把
socket.io-client 换成原生 `WebSocket` + 本文的 token 约定是受控改动。
后端零改动。

1. **后端补 socket.io 兼容端点**（如 Rust 侧 socket.io 实现）。前端不动，

但多维护一层协议表面——而且既有的 Java 对齐端点依旧没有消费者。

1. **暂时搁置该通道**直到出现消费者。零成本；端点已在 env 开关之后且

测试完备，这是软性默认而非移除。

## 建议

在 `map_register_v3` 切到 Rust 后端时选路径 1。决策权在前端维护者；本文
即交接文档。若未来出现无法带 token 的旧消费者，`WS_AUTH_REQUIRED` 逃生阀
专为迁移窗口保留。

## 2026-10-22 更新

- **socket.io 迁移已在 `origin/dev` 落地**（`map_register_v3` 2026-09 起，

`src/worker/webSocket/socket.worker.ts` 直接消费 socket.io opts、
`src/stores/socket/hooks/useSocket.ts` 以 path/query 打开连接）：上述
「socket.io-client 消费」判断升级为既成事实，路径 1/2 的取舍仍开放。

- 迁移前的本地树已按 token 约定修补（分支 `fix/ws-token-query`：

`getURL` 拼接 `?token=`）——该补丁对迁移后的 socket.io 通道无效，
仅服务仍运行裸 WS 版本前端的过渡窗口。

## 2026-10-23 决策

- **最终决策：socket.io 兼容模式（路径 2）**——维护者已确认：Rust 后端补

socket.io 兼容端点（含握手鉴权），前端保持 socket.io-client，不再迁移裸 WS。
本节取代上文「建议」（推荐路径 1）与 2026-10-22 更新中「取舍仍开放」的表述。

- 已按路径 1 准备的前端迁移（`map_register_v3` PR #168，裸 WS + `?token=` +

Ping/Pong，含 15 个单测）已撤回关闭，代码保留在 fork 分支
`feat/raw-ws-client` 备查。

## 2026-10-23 实现落地（#155）

- Rust 后端经 `socketioxide`（协议 v5 / EIO=4，开箱支持 `socket.io-client`

4.x）在 `WS_SOCKETIO_PATH`（默认 `/socket.io`）提供 Socket.IO 兼容通道：
鉴权与裸 WS 同规则（`WS_AUTH_REQUIRED` / token 双通道 / 主体一致性）；事件
以 `message` 事件、字符串载荷（`W<T>` 信封 JSON）推送；`rttcheck` 按 Java
语义回显时间戳；裸 WS `/ws/{userId}` 保留作过渡。

- 前端跟进（一行）：socket.io 连接 query 附带 `token`；未附带期间部署侧可

设 `WS_AUTH_REQUIRED=false`（Java 网关 pass-filter 等价）。裸 `/ws` 端点与
`WS_AUTH_REQUIRED` 逃生阀在新通道稳定后再决定去留。

## 2026-11-29 上下文路径对齐 `/ws`

对齐报告（2026-11-13，F-09）的阻塞项：Java 的推送通道连在 `/ws`，而 Rust
把 Socket.IO 挂在 socket.io 生态默认的 `/socket.io`——已定的 socket.io 契约
在前端实际使用的路径上够不着（12 个场景 `ws.connected`：Java `true`、Rust
`false`；实测 master 对 `GET /ws/` 与 `GET /ws/?EIO=4&transport=polling` 都回
501 Not Implemented）。本节取代「2026-10-23 实现落地」中的默认路径。

- **Java 侧事实**：`application-base.yml` → `socketio.context: /ws`；网关

路由 `Path=/ws,/ws/**` → `lb:ws://api-ws`；`SocketIOConfiguration` 在握手
缺 `userId` URL 参数时断开，并实现 `rttcheck`。

- **前端连接形态**：`io(origin, { path: '/ws', query: { userId },

transports: ['websocket'] })`（socket.io-client 4.x），即 engine.io 请求
`/ws/?EIO=4&transport=websocket&userId=…`；`VITE_WS_BASE` 以 `/ws` 结尾。

- **新默认**：`WS_SOCKETIO_PATH` 的默认值由 `/socket.io` 改为 `/ws`（未设置

或空白即默认；规整为以 `/` 开头、不以 `/` 结尾；至少一个路径段且不含
`?` / `#` / 空白，否则启动报错；生效路径在启动日志中打印为
`Socket.IO context path: …`）。**恢复旧默认**：设 `WS_SOCKETIO_PATH=/socket.io`
——仍使用旧路径的部署在升级时显式设置即可，客户端无需改动。

- **与裸端点的共存**：socketioxide 自身只按路径前缀分流，直接挂在 `/ws`

会把 `GET /ws/{userId}` 一并吞掉。因此在 Socket.IO 层外侧加了一个按请求
分流的上下文层（`routes/socketio.rs`，判定是纯函数 `target`）：

  1. 上下文本体（`/ws`、`/ws/`）恒归 Socket.IO；

  1. 更深的路径仅当带 engine.io 协议参数（`EIO` + `transport`，例如
     `/ws/<sid>/?EIO=4&transport=websocket&sid=…` 或轮询请求）才归 Socket.IO；

  1. 其余一律交给路由——裸端点 `GET /ws/{userId}`（含 `?token=` 通道）原样
     可达，鉴权、上限、心跳、事件均不变；上下文之外的路径不受影响（按
     路径段判定，`/wsfoo` 不属于 `/ws`）。

- **仅放行 WebSocket 升级；非升级请求返回 Java 网关 400**（2026-12-01 更新；
  报告场景 `ws.endpoint.probe`）：Java 网关将 `Path=/ws,/ws/**` 路由到
  `lb:ws://`，只转发 WebSocket 升级请求，其余所有 HTTP 请求（裸探测
  `GET /ws/`、轮询握手 `GET /ws/?EIO=4&transport=polling` 等）均由网关以
  WebFlux **400 + JSON**
  （`{"timestamp","path","status":400,"error":"Bad Request","message":"","requestId"}`）
  与 Spring Security 默认头直接应答。前端固定使用 `transports: ['websocket']`，
  因此不提供轮询传输。凡分流到 `Target::SocketIo` 但不带 WebSocket 升级头
  （`Connection: upgrade` + `Upgrade: websocket`）的请求均由上下文层直接返回
  该网关 400，不进入 socketioxide。

- **握手鉴权不放宽（有意偏离）**：通道换了路径，鉴权规则与 2026-10-23 决策

完全相同——`WS_AUTH_REQUIRED` 默认开启，token 经握手 URL 的 `?token=` 或
`Authorization: Bearer` 头传入，必须与 `userId` 一致，匿名身份拒绝，失败
一律断开。报告场景 `ws.handshake.without-token`（Java 经网关 pass-filter
匿名可连）因此仍是**有意偏离**。前端形态的握手（只带 `userId`）在
`WS_AUTH_REQUIRED=false` 或附带有效 token 时成功。注意 engine.io 与
socket.io 的 CONNECT 确认先于应用层鉴权（与 Java 的 connect listener 事后
断开同理），被拒的身份收不到任何推送。

- **分层位置（未变）**：上下文层由组合根（`main`）经 `routes::socketio_layer`

包在 `router()` 外侧，engine.io 101 升级应答不经过路由内的 60 秒超时、CORS、
安全响应头与访问日志层——与此前 `/socket.io` 的部署行为相同；本层合成的非升级
400 应答显式附带 Spring Security 5.3 默认安全头与禁缓存三件套（不带 `Date`
与 `Vary`）。

- **测试**：`routes/socketio.rs` 单测覆盖路径解析、分流矩阵与 WebSocket 升级

判定；`tests/rust/tests/http_layer_test.rs` 以 oneshot 驱动完整装配（`/ws/` 与
`/ws/<sid>/` 的 101 升级透传、裸探测与轮询请求的网关 400 + Spring 头、裸端点
不受影响、`WS_SOCKETIO_PATH` 覆盖）；`tests/python/test_ws_socketio.py` 指向
`/ws`，验证裸探测与轮询握手的网关 400、共存、握手鉴权、`message` 信封与
`rttcheck` 回环，需活体后端才能运行。
