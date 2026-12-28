# Java 同步路线图

> [← 返回索引](../README.md) · 单域移植步骤见 [域同步模板](./domain-sync-template.md)

Rust 后端的目标是与 Java 参考实现 `genshin-map-cloud` 功能对齐。Java 侧的
大致范围：约 30 个控制器、约 20 个实体，覆盖地图内容域（area/icon/item/marker
及其 type/tag 变体、notice/route/history）与系统域（user/role/device/invitation/
`action_log`），以及 OAuth2/JWKS 鉴权、BinaryMD5 压缩归档导出、打点（punctuate）
审批流、评分（score）生成等能力。

移植按七个优先级批次推进，每批尽量做到可独立合并、可独立冒烟测试。

## 移植优先级

| 批次 | 域 / 特性 | 关键实体与能力 | 复杂度 | 状态 |
| --- | --- | --- | --- | --- |
| 1 | **area + marker** | `area`、`marker` 实体；CRUD + 软删除 + 乐观锁；`SafeEntityTrait` 宏定型 | 中 | **已完成** — 作为参考样板 |
| 2 | **icon / item / tag 系列** | `icon`、`icon_type`、`item`、`item_type`、`item_common`、`tag`、`tag_type`；含 copy/join/move_type、`specialFlag` 过滤 | 中高 — 实体多、关联复杂 | **已完成**（`item_doc` 等由 api_db 测试覆盖） |
| 3 | **notice / history（route 除外）** | `notice`（validity 排序规则）、`history`。Java 的 `route` 域**有意不移植**：`route` 公共模型留在 `models/common/` 以保持 schema 对齐，但 `/api/route` 端点不提供 | 低中 — 结构相对独立 | **已完成** |
| 4 | **打点审批流 + 评分** | `punctuate`、`punctuate_audit`（pass/reject/delete，含角色校验与事务化晋升）、`score`（data/generate，字段级加权） | 高 — 状态机 + 生成逻辑 | **打点审批流已弃用**（暂存表 `marker_punctuate` 随 schema 保留）；`score` 已完成 |
| 5 | **系统域** | `user`、`role`、`device`、`invitation`、`action_log`、`archive`（rename/delete_slot 已补齐） | 中 — 鉴权与权限耦合 | **已完成** — 登录设备登记 + access_policy 校验已接线 |
| 6 | **BinaryMD5 归档导出** | `item_doc`、`marker_doc`、`marker_link_doc` 的 bin/md5 端点；GZIP 压缩 + 双层缓存（moka 进程内 + Redis 二级，TTL 3600s） | 高 — 二进制协议还原 | **已完成** |
| 7 | **OAuth2 / JWKS** | `oauth` 路由（password / QQ / client_credentials）、`/.well-known/jwks.json`、access_policy 检查、scope 映射 | 高 — 安全敏感 | **已完成** — RS256 签名与 RSA JWKS；**JWK 轮换**经 `JWT_RSA_VERIFY_KEYS` 实现（历史公钥保持可验证并随 JWKS 发布；由 `tests/rust/tests/jwks_rotation_test.rs` 覆盖）；HS256 模式下 JWKS 返回空 key set（不泄露 HMAC 密钥） |

## 当前状态

- 全部七个批次主体已落地，五层贯通（实体 → DTO → 业务 → 路由 → 测试）。
  真库业务断言分布在 `api_db_test.rs`、`write_validation_test.rs`、
  `write_integrity_db_test.rs`、`redis_cache_db_test.rs`、`user_db_test.rs` 与
  `oauth_client_db_test.rs`、`system_contract_db_test.rs`、`tag_domain_test.rs`、
  `score_parity_test.rs` 与 `marker_create_validation_test.rs`（CI `DB integration`
  job 携带
  `GCS_TEST_DB=1 GCS_TEST_REDIS=1` 运行，连不上 Postgres / Redis 时直接失败
  fail-closed），另加本地全栈含 MinIO 运行的 `res_db_test.rs`：覆盖 area
  增删查与事务化级联删除、写路径局部更新 / 校验 / 乐观锁、`item_doc` /
  `marker_doc` / `icon_doc` / `marker_link` 连线图 / `score`、`item_common`
  删除、OAuth 客户端 / 策略 / 设备 / QQ 登录、JWKS、缓存稳定与刷新。
  （打点审批流已弃用，`punctuate`/`punctuate_audit` 路由与模型已移除。）

- `SafeEntityTrait` + `impl_safe_operation!` 宏稳定，新域套用模板即可。

## 已知差距（与 Java 的剩余差异）

- HS256 模式下 JWKS 为空 key set（签名密钥不对外公布）；JWK 轮换仅 RS256 模式提供（见批次 7，覆盖于 `tests/rust/tests/jwks_rotation_test.rs`）。
- **有意不移植**（对齐套件会把它们列为差异，因为 Java 侧有应答）：
  `/api/route` 端点（实体保留以维持 schema 对齐）、`/api/punctuate` 与
  `/api/punctuate_audit`（审批流已弃用，暂存表保留）、`/v3/api-docs`。
- **Java 在套件覆盖的部分端点上直接返回 HTTP 500**（2026-12-02 在运行中的
  Java 栈实测，响应体是 Spring Boot 默认错误体
  `{error,message,path,status,timestamp}`）：空体或全 null 字段的
  `POST /api/area/get/list`、`POST /api/marker/get/page`（Mapper SQL 缺一个
  `and`）、`POST /api/item/get/list_byid` 传 `[]`、`POST /system/invitation/list`、
  `POST /system/action_log/list`、`GET /api/res/get`、`/api/jwk/...` 以及负数
  id 的 `/api/marker/get/list_byid`。这些是 Java 自身的缺陷，本仓库按文档化的
  成功 / 业务错误形态应答；因此这些用例仍列在差异里，但基线是失败的 Java 侧，
  不是 Rust 回归。
- 数据库 schema 与真实库的偏差待数据验证（`marker_linkage` 空值列、

`sys_user_archive` 结构绑定等）。

- 文档翻译：`docs/` 仅保留 en / zh-Hans / zh-Hant 三种语言并同步维护。

## 2026-10 对齐波次（Java 冻结仓 + map_register_v3 最新前端）

对照 Java `dev-single`（2026-09 冻结）与 `map_register_v3` `origin/dev`
（2026-09-23，alova + 静态 protobuf 解码器）逐端点复审后补齐的差异：

- **`GET /api/marker_doc/list_markers`**：全量点位导出（GZIP 的

`MarkerVoList` protobuf，含 creator/updater 用户小表，软删用户包含在
内 —— Java `selectUserWithDelete` 契约）。前端 4.19+ 以静态 protobuf
解码器消费；与 `list_diff_snapshot` 共用两级缓存与失效通道。

- **`GET /api/res/get`**：由 no-op 桩改为真实实现（Java

`ResourceService.getResource`）——`?filePath=` 探测 MinIO 对象，
命中返回 `{filePath, fileUrl}`，未命中返回空串 VO；这是前端
`getOrUploadImage` 去重上传的第一跳。

- **`PUT /api/res/upload/image`**：对象键改为**客户端 filePath**（Java

契约：同路径复用、重复上传报「当前文件已存在，请更换文件路径」），
附带路径安全校验（拒绝 `..` 穿越 / 绝对路径 / 非 `[A-Za-z0-9._-/]`
字符）。旧实现的 `uploads/{uuid}.{ext}` 随机键使去重语义不可能成立。

- **`DELETE /api/cache/icon`**：补齐 Java `CacheController` 契约

（body `List<Long>` 图标 ID 列表，空列表 = 全量清除）。前端 4.6.24 起
`cleanIconCache(number[])` 已从 `iconTag` 迁移至此；`/iconTag` 与
`/icon_tag` 旧通道保留兼容。

- **icon 域 VO 对齐**：`name` → `tag`（Java `IconVo.tag`，旧前端误用

`name`），并补齐 `creatorId/createTime/updaterId/updateTime/typeIdList/`
`urlVariants/description` 全字段；搜索请求同步接受 `tag`（alias 兼容
`name`）。

- **`POST /api/marker/get/list_byid`**：接受双形态请求体 —— 裸 ID 数组

（旧前端）与 `{"markerIdList":[…]}` 对象（Java `@RequestBody`
`MarkerSearchVo`，openapi 生成的新前端）。

- **信封补齐**：`users` 映射补 qq/phone/logo/remark 全字段（去掉了多余

的 id）；item / icon 列表接入 `users`（创建者昵称列）；全部分页域补
`PageListVo.size` 字段。

- **`POST|GET /oauth/token`**：补齐 GET 方法与

`application/x-www-form-urlencoded` body 通道（Java Spring OAuth2 的
GET/POST × query/form 全兼容）；multipart（FormData 登录）与 query
（refresh）通道维持不变。

- **`/system/invitation/info`**：返回 `{code, username}` 精简 VO（Java

`SysUserInvitationSmallVo`），不再把原始实体（含 `access_policy`、
`del_flag`）序列化给公开调用方。

- **`HistoryOperationType`** 补 `IconTag=5`（Java `HistoryEnum.ICONTAG`）。
- **`POST /api/marker/single`**（新增）请求字段放宽为 serde 缺省

（`markerTitle/itemList/markerCreatorId/hiddenFlag`），对齐
Java 对 null 的容忍，消除新前端可选字段的 422 风险。（`position` 曾在此列；
2026-12-09 第二波起新增点位必须带合法坐标，见下文。）

## 2026-10 第二波（遗留项落实）

- **history 写路径补齐**：marker 更新/删除/tweak 与 item 更新/删除现在

落 history 行（记录**变更前**状态的 camelCase DTO JSON，含 md5）；
此前 Rust 只读不写，history 列表与 score 生成均无数据源。

- **score 生成对齐 Java 算法**：相邻历史对差分（fields 按字段计次、

chars 按 `markerTitle`/content 的 Levenshtein 距离）、首尾比对条目合成
（新建点位取首个关联物品、末值取区间后首条历史或点位现状）、记账归属
「前一条创建者 × Asia/Shanghai 日桶」。

- **图片直链统一改写**：`ICON_PROXY_BASE` 现对 icon 响应、res 的

`fileUrl` 与 `tag_doc` 一并生效（开发期 MinIO 图床无 CORS 头）。生效范围与
幂等语义见下文 2026-12-09 第二波，以那里为准。

- **`item_type` 更新请求** hiddenFlag 放宽为 serde 缺省（Java null 容忍）。
- **WS 契约更新**：确认最新前端已迁 socket.io（见 ws-frontend-contract

的 2026-10-22 更新）；迁移前本地树的 `?token=` 补丁在前端仓
`fix/ws-token-query` 分支。

- **WS 迁移决策落地**：后端经 `socketioxide` 提供 Socket.IO 兼容通道，
  契约与鉴权规则见 ws-frontend-contract 2026-10-23 决策。

- **WS 上下文路径对齐**：Socket.IO 通道默认改挂 Java 的上下文路径 `/ws`
  （`WS_SOCKETIO_PATH` 默认值，2026-11-29 前为 `/socket.io`），与裸端点
  `GET /ws/{userId}` 按请求分流；鉴权不放宽，Java 匿名可连仍是有意偏离。
  见 ws-frontend-contract 2026-11-29 节。

## 2026-11 写入路径校验对齐（前端一致性报告）

前端一致性报告（2026-11-13，针对线上 Rust 构建的 130 个场景）指出写入 /
业务路径会把 Java 后端接受的请求拒绝或答错。本轮对照冻结的 Java
`dev-single`（Jackson 2.12 请求语义）逐项补齐：

- **请求体按 Jackson 语义解析**（area / marker / `marker_link` / device /
  invitation / score 域）：字段缺省与显式 `null` 等价，未知字段忽略，数字
  字符串按数值强制转换（`"5"` → 5，空串 / `"null"` → null，浮点截断取整）。
  只有 Jackson 同样拒绝的形态才在反序列化阶段失败。助手函数位于
  `_utils::models::marker::jackson`。

- **Java 业务校验与原文案一并移植**（`DomainError::Business`，即 HTTP 200 +
  信封）：area 的 `父节点不能为空` / `指定的父节点无效` / `地区名称不能为空` /
  `地区代码不能为空` / `地区不存在`；`marker_link` 的 `无效的关联节点ID`
  （端点缺省 / null / ≤ 0）/ `不能将点位关联到自身` / `关联数据不可为空`；
  device 的 `用户ID不能为空`；invitation 的 `邀请码不能为空` / `用户名不能为空` /
  `错误的邀请码，请重试`；score 的 `无效的时间范围` / `无效的时间颗粒度`。

- **`POST /api/area/get/list`** 对齐 Java `listArea`：`isTraverse=true` 自
  `parentId`（缺省 `-1`）逐层遍历后代，每层都套用调用者的可见性过滤；
  `isTraverse=false` 只取 `parentId`（缺省 `-1`）的直接子级；两者都按
  `sortIndex` 降序（稳定排序）。挂在不存在父级上的孤儿地区、不可见地区的
  整棵子树因此不再出现在列表里。`isTraverse` 缺省保留旧行为（返回全部可见
  地区），不复制 Java 的 NPE 500。

- **`users` 字典**：`POST /api/area/get/{id}` 与 `POST /api/area/get/list`
  带创建人 + 更新人（Java `UserAppenderService`）。

- **`POST /api/area/update`**：请求体未携带的字段保持库中原值（Java
  `BeanUtils.copyNotNull`），不再被默认值 0 覆盖；`version` 可选。把地区挪到
  另一个父级时，旧父级的 `isFinal` 改按**挪动之前**的子级数量重算（Java
  `recalculateAreaIsFinal(parentId, true)`）：唯一子级被挪走的旧父级会重新
  变成末端——此前它会永远停留在非末端。

- **`PUT /api/area/add`**：把公共物品（`item_area_public`）复制进新地区
  （Java `createArea`）；与 Java 一致，复制品是不带类型关联的新物品行。

- **`PUT /api/marker/single`**：`markerCreatorId` 恒写当前登录用户（Java
  2026-08-13 修复），请求值被忽略。**`POST /api/marker/single`**：未携带的
  `markerTitle` / `position` / `hiddenFlag` / `picture` / `pictureCreatorId`
  保持原值；`itemList` 缺省 / null
  不动现有关联（Java `saveMarkers`，显式列表含 `[]` 才全量替换）；`id` 缺省
  返回 `该点位已更新，请重新提交`，不再是 422。history 行、点位行与物品关联
  在同一事务内提交（Java `@Transactional`），被乐观锁拒绝的更新不会留下
  history；tweak 端点同理。

- **ID 列表**（`areaIdList` / `itemIdList` / `typeIdList` / `markerIdList`、
  `list_byid` 的裸数组、`marker_link/delete` 的 ids）接受数字字符串，列表内
  的 null 元素跳过。

- **`POST /system/device/list`**：`userId` 必填；`deviceId` / `ipv4` 与 Java
  一致为模糊匹配（`LIKE`）。**`POST /system/device/update`**：`id` 缺省或
  设备不存在返回 `data:false`；`status` 可选。

- **`POST /system/invitation/info`**：先校验 `code` 再校验 `username`；邀请码
  存在但属于其他用户名时返回 `data:null`。`/update` 的 `roleId` 缺省落
  VISITOR、`remark` 缺省落空串、`accessPolicy` 缺省落空列表；
  `DELETE /system/invitation/{id}` 幂等（恒 `data:true`）。

- **`POST /api/score/data` 与 `/generate`**：查询范围对齐到 +08:00 日历日
  （Java `calculateSpan`），首尾两个不完整日不再被丢弃。（更正：Rust 是有意按
  +08:00 对齐，Java 的日界取自 JVM 默认时区——容器部署即 UTC；见下文
  2026-12-09 第二波。）

有意不复制（Java 的缺陷或崩溃）：`isTraverse` 缺省、点位 `id` 缺省、点位
`itemList` 缺省、地区不存在时的更新 / 删除——Java 均为 NPE 500；地区名过长时
返回 200 + `请求失败` 而非 500。

2026-12-02 起有意偏离：`DELETE /api/icon/delete/{iconId}` 拒绝删除仍被引用的
图标——未删除的物品 / 物品分类 / 地区里任一 `icon_id` 指向它时，返回 HTTP 200 +
`该图标已被引用，无法删除（物品 3、物品分类 1、地区 2）`（按此固定顺序只列非零
的类别），不做任何写入；引用全部软删后才允许删除。`icon_type_link` 是图标自身
的分类归属，随图标一起软删；遗留 `tag` 表是图标的旧目录项，不参与判定。Java 的
`deleteIcon` 不校验引用（其级联还误按 `icon_type_link.id` 删除），删除后物品 /
分类 / 地区留下悬空 `iconId`，而图标文档只含未删除的图标，受影响条目在客户端
拿不到图标定义。此前本文档把它写成「有意偏离」，实际从未有过该守卫（2026-12-01
核实并更正，2026-12-02 经确认补实现）。这是对齐套件 `invariant.icon.dangling-ref`
与 `cross-entity.test.ts` 对应用例上的有意差异，需在前端侧登记豁免。

~~本轮之后仍未闭合的跟进项：地区更新不校验客户端 `version`~~ ——2026-12-09
闭合：`POST /api/area/update` 现按客户端 `version` 条件更新，过期返回
`data:false`（见下方 2026-12-09 波次）。

### 2026-12-02 全量重放确认的其余刻意偏差

同日以对齐套件全量重放（151 条用例采集 181 个观测快照，双端各自 151/151 通过）
复核后，以下差异是**有意保留**的 Rust 行为，不是待修缺陷；前端侧需按 PLAN.md
的口径登记豁免：

- **access token 有效期 30 分钟**（`EXPIRED_APPEND_DURATION`），自 2026-12-24
  起与 Java `JwtAccessToken`（`expires_in: 1800`）同节律。此前的 15 天放宽按
  维护者结论撤回：DSP 票据寿命必须 ≥ access token 有效期，而设计意图是票据
  随令牌刷新而刷新，所以 token 必须保持 30 分钟节律（15 天的 token 要么让
  用户卡在边缘 403 而前端收不到 401 不会刷新，要么把票据寿命放大到 15 天）。
  前端沿用 Java 时代的 30 分钟刷新逻辑，无需改动。
- **refresh 轮换吊销旧 access token**：Redis 可达时刷新以 `GETDEL` 原子轮换，
  旧 refresh 立即作废、配对的旧 access 同时吊销。Java 刷新后旧 access 仍有效
  （对齐场景 `auth.protected.valid-token` 上 Java 200 / Rust 401）。前端必须在
  刷新成功后替换本地 access token。
- **响应不带网关会话 cookie**：Java 的公开入口是 Spring Cloud Gateway，令牌响应
  会被网关追加 `Set-Cookie: KSP-Sign=…` / `KSP-Payload=uid=…&exp=…`（网关侧
  登录票据，用于后续请求的会话粘滞）；Rust 是直接暴露的后端、无状态 JWT，不写
  这类 cookie（登录 / 刷新 / 前端登录用例上的 `set-cookie` 差异）。前端不使用
  这两个 cookie。
- **`/.well-known/jwks.json` 可直接取到**：Java api-core 自身实现了
  `JwkController`（直连 13081 返回 200），但网关 13080 未路由该路径，公开入口
  因此 404；Rust 在公开入口直接返回 key set。这是审计与网关退出后的必备端点。
- **`list_byid` 接受裸数组与空数组**：`/api/marker/get/list_byid` 的 Java 签名只收
  `MarkerSearchVo` 对象（裸 `[]` 反序列化失败 → 400），`/api/item/get/list_byid`
  的 Java 签名只收 `List<Long>`（空数组进 MyBatis `IN ()` → 500）；Rust 两种形态
  都接受，空数组返回 200 + 空列表。两个后端对非空数组的语义一致，前端无需依赖
  这两个错误码。
- **`WWW-Authenticate` 文案固定**：无效令牌的挑战固定为
  `Bearer error="invalid_token", error_description="Invalid or expired token", …`，
  不回显 Java 的解码异常细节（`Missing dot delimiter(s)` 等）。

同一轮重放里，以下差异**不修**（Java 自身缺陷/崩溃，见上文「有意不复制」）：
26 个 Java 500 崩溃场景、`/api/route/**` 与 `/api/punctuate/**` 两个未移植域
（Rust 404）。其余差异为运行期随机 id / runId 前缀与比对噪声。

### 2026-12-08 二进制档案复核补充的两条基线缺陷

同日对 `marker_doc` / `item_doc` 两个档案域做逐字节复核时，确认 Java 侧有两处
**自身不确定 / 自身陈旧**的行为，Rust 不复刻：

- **`list_markers` 的 `itemList` 顺序在 Java 侧不确定**。`MarkerDaoImpl`
  有两个 itemList 生产路径：`refreshMarkerBinaryList` 经 `getMarkerVoGroups`
  显式 `.sorted(comparingLong(itemId))`；而 `list_markers` / `list_byid` 经
  `listMarkerById` **完全不排序**，`generateMarkerItemInfo` 用
  `parallelStream().compute(...)` 往 `ConcurrentHashMap` 累积，顺序随线程调度
  变化。实测同一份数据 Java 对 marker 120 返回 `[2509, 119]`，而库内按
  `marker_item_link.id` 是 `[119, 2509]`（反序）。Rust 固定按关联行主键升序
  输出，保证自身字节可复现；不能也不应去对齐一个未定义顺序。前端
  `ArchiveSelector` 取 `itemList[0].itemId` 推断存档缩略图地区，该取值在
  Java 侧本就不稳定，属于基线缺陷。
- **Java 的 `item_doc` / `marker_doc` 档案静默丢弃 BETA 分组**。Java 把每个
  `hidden_flag` 分组切页的入口是 `CacheSplitterEnum.findSplitter(hiddenFlag)`，
  按**枚举名**匹配分片器：`HiddenFlagEnum` 的取值是
  `NORMAL/INVISIBLE/BETA/EASTER_EGG`，而 `CacheSplitterEnum` 只声明了
  `NORMAL/INVISIBLE/TEST/EASTER_EGG`（`ItemCacheSplitter.splitTest` /
  `MarkerCacheSplitter.splitTest` 只在位置上对应 flag 2，名字对不上）。
  `refreshItemBinaryList` / `refreshMarkerBinaryList` 在 `findSplitter` 返回
  null 时跳过该组，BETA 分页因此永远写不进 Caffeine、也不出现在 md5 清单里
  ——同一份数据实测 Java `item_doc` 只有 3,845 条，而库内活数据 4,115 条，
  缺的正是 270 条的 BETA 组。Rust 按 flag id 键控分页并导出 BETA 分页
  （按调用者角色的可见性过滤下发：仅 ADMIN 与 MAP_BETA 可见，对应 Java
  `RoleEnum.userDataLevel` 的同一受众设计），因此**分页数与条目数合理地
  不同**。这是 Java 侧未修复的缺陷；比对档案内容时仍须先对齐两侧的数据
  快照时点。（本文档早先把这一差距误归因为「Java 缓存是进程启动时的快照」
  ——不成立：Caffeine 陈旧同样会让条目变少，但缺的分组来自分片器名字缺口，
  2026-12-09 已在 Java 源码中核实。）
- **档案分页 MD5 不可跨实现复用**。即使字段顺序已按 fastjson2 的字母序输出，
  两端字节流仍有三处已知差异：

  - **null 处理不同**。Java 的档案统一经
    `JSON.toJSONString(..., JsonUtils.defaultWriteFeatures)` 序列化，该特性集
    没有 `WriteNulls`，null 字段的键**整个从 JSON 里省略**；Rust 的
    `serialize_compress_md5`（serde）则显式输出键和 `null`。对 JS 消费方来说
    唯一的区别在解构默认值上：`undefined`（Java）会取默认值，`null`（Rust）
    不会。Rust 当前保留显式 null 形态——这是已知差异，不是一致。
  - Java `ItemVo.createTime` / `updateTime` 是 `String`（历史行偶有数字）。
  - GZIP 实现与压缩级别也不同。

  Rust 的 MD5 只保证同一实现内稳定；前端缓存键不得跨后端复用一个档案 MD5。

> 2026-12-08 的修复把 `marker_doc` 的可见性口径收敛到与 JSON 端点同一份
> `valid_marker_ids_query`（补 `marker_item_link` / `item` / `area` 三表软删
> 与 `area.hidden_flag`），修复后 `list_markers` 的点位集合与 Java 完全一致
> （101,920 = 101,920，解码后字节数同为 24,139,153）。

## 2026-11 信封对齐波次（Java → Rust 双环境比对）

以 2026-11-13 的 Java → Rust 双环境比对报告为输入，对照 Java 源码逐端点

复核响应信封、`users` 字典与列表 `data` 形态后补齐的差异（信封契约详见

[API 参考概览](./api-reference.md#响应信封)）：

- **成功 `message`**：`CommonResponse` 成功信封的 `message` 由空串改为

Java `Codes.SUCCESS` 的固定文案「成功」；错误信封沿用各自的业务文案。

- **`users` 取数口径**：统一为 Java `UserAppenderService` —— 当前返回

记录的**创建者 ∪ 最后编辑者**（此前多数端点只取创建者，公告列表取的是

过滤后的全集），且不再过滤软删用户（Java `selectUserWithDelete`）。

新接入 `POST /api/icon/get/single/{iconId}` 与 `POST /api/icon_type/get/list`。

- **列表默认分页**：无参请求统一为第 1 页 10 条（Java `PageSearchDto`）。

此前 `POST /api/icon/get/list` 在分页参数缺省时返回全量图标却标

`size: 10`，`POST /api/history/get/list` 默认取 20 条。

- **隐式排序**：Java 没有 ORDER BY 的查询（history、icon、`icon_type`、

公告）不再附加 Rust 自拟的排序，无参请求取到的行集与 Java 一致；
`POST /api/item/get/list` 补上 Java 的 `ORDER BY …, id ASC` 稳定键，
`POST /api/item/get/list_byid` 按 `sortIndex` 倒序。公告列表实现 Java 的

多键比较器排序（此前恒按 `sortIndex` 倒序并忽略请求的 `sort`），并修正

`channels: []`、`getValid: false`、空白 `title` 的过滤语义。

- **`POST /api/marker/get/id` 的结果顺序（第二轮评测 P3，登记偏离）**：Java 的
  查询没有 ORDER BY，行序取决于堆序、可能随请求变化；Rust 有意按 id 升序返回
  确定性行集。该 id 列表的已知用途不依赖行序。

- **`typeIdList` 过滤**：`POST /api/item/get/list` 在 `typeIdList: []`（前端

未选类型时的默认请求）时返回空页；Java 此时仍与 `item_type_link` 联表并

要求关联未删除。现为：缺省不过滤、`[]` 取至少有一条有效类型关联的物品、

非空按类型过滤（命中集为空仍是空页）；图标列表的空列表同 Java 视为

不过滤。契约见 [API 参考概览](./api-reference.md#列表过滤的-typeidlist)。

- **元素字段集**：去掉 Java VO 没有的 `delFlag`（history、`icon_type`）与

`iconTag`（item）；`countSplit` 恒为 `{}`，物品列表的 `count` 无关联时
为 0；用户列表与邀请列表记录补齐 Java `SysUserVo` / `SysUserInvitationVo`

的全字段（`version` / `updaterId` / `updateTime`）；
`POST /api/item_common/get/list` 的记录改为 Java

`ItemAreaPublicVo`（`id` 是关联行 ID，不再是物品 ID）。

- **角色列表**：`GET /system/role/list` 的 `sort` 恒为 `null`（Java

`CglibUtil.copy` 不拷贝 `int → Integer` 的属性），测试打点员的 `code` 由

`MAP_NEIGUI` 改为 Java `RoleEnum.MAP_BETA`（前端 `RoleTypeEnum` 按此

查权限掩码表）。

本波次未处理、留待跟进：邀请列表的 `code` / `username` 在 Java 侧是模糊
匹配；公告的 `transformer`（HTML → Unity 富文本）尚未实现。（`item_type` /
`area` 列表的 `users` 字典与用户列表的 `username` 模糊搜索已补齐；~~各分页域
200 条的 `size` 上限会截断前端按 500 条/页发起的全量同步~~ ——2026-12-09
第二波闭合：上限改为登记在案的 10000 行防护上限，见下文「分页与列表过滤」。）

## 2026-12-01 业务层线协议对齐波次

- **邀请码标量强转与消费校验顺序**：`Invitation*Request` 字符串字段经
  `jackson::optional_string` 兼容 JSON 数字与布尔强转（对齐 Jackson 2.12）；
  `POST /system/invitation/consume` 改为先校验 `username` 空白、再校验 `code`
  空白、再做 `validateInviteCode` 格式校验、最后按 `(code, username)` 命中邀请
  记录，文案与顺序与 Java 一致。
- **邀请码格式**：生成与校验对齐 Java `SysUserInvitationDaoImpl`——
  `sign1-sign2-uuid`，`sign1` 为 `"site." + uuid` 的 sha256、`sign2` 为
  `uuid + ".yuanshen"` 的 md5，各自截短；两个后端共用一张邀请表，任一侧签发的
  码都能通过另一侧的校验。`POST /system/invitation/update` 新建邀请时不采纳
  请求里的 `code`、一律签发新码，与 Java 以新实体落库的行为一致；`code` 只有
  恰好属于被编辑的 `(code, username)` 行时才保留（本仓库原先原样存入调用方
  给的 code，留空时签发 12 位 hex 码）。`POST /system/invitation/info`
  对非签名格式的码返回 `错误的邀请码，请重试`（原先只要库里有就接受），格式正确
  但 `(code, username)` 未命中时返回 `data:null`（原先另行查库判断码是否存在）。
  `consume` 建出的用户改为沿用邀请上的 `remark` 与 `accessPolicy`（未配置或
  JSON `null` 存 `[]`）、空白 `nickname` 存空串、邀请无角色时回落 VISITOR
  （对齐 Java `consumeInvitation`）。
- **用户注册（`/system/user/register/qq` 与 `/system/user/register`）**：缺省或
  `null` 的 `username` / `password` 进入业务层按 Java 文案返回 HTTP 200 错误；
  `register/qq` 补齐 Java 校验链（空白校验 → 纯 ASCII `[1-9]\d{4,10}` 格式 →
  查重 → GBK 解码的腾讯 QQ 头像接口核验 → 以 `username = qq`、拉取的 `nickname`、
  `q1.qlogo.cn` 头像与 `MAP_USER` 角色落库，忽略请求中的 `logo`/`remark`/
  `accessPolicy`）。注：腾讯头像接口目前返回 `need login`，因此 Java 与 Rust
  两侧的 QQ 注册当前均会在第 4 步被拒。刻意保留的 Rust 安全加固：每 IP 限流
  （最先执行）与 `ensure_password_policy`（≥ 8 字符，置于 Java 空白/格式校验之后）。
- **`POST /api/marker/get/list_byid`**：补齐 Java `MarkerMapper.xml` 的
  `valid_id_list` 联表过滤，仅返回至少关联一条未删且可见 `item` 与未删且可见
  `area` 的点位。
- **`POST /api/marker/get/page`**：补上同一份 `valid_id_list` 过滤（Java
  `selectPageFilterByHiddenFlag`），物品全部不可见的点位不再出现在分页里。
  Java 该接口本身返回 HTTP 500（2026-11-13 报告实测；其 Mapper 把
  `${ew.customSqlSegment}` 与 `marker.hidden_flag` 直接拼接、缺 `and`），
  没有可用的 Java 基线可比——过滤条件按该 SQL 的语义实现，分页接口保持可用。
- **`marker_linkage.link_action`**：协议与存储改为可空自由字符串（`Option<String>`），
  未知值（如 `"LINE"`）无损读写且不再 400；写入对齐 Java
  `StrUtil.blankToDefault(linkAction, "")`——缺省、null 与纯空白一律存空串
  （不写 NULL：本仓库早期 `init_db` 建出的该列是 NOT NULL），读侧仍容忍 NULL；
  构图逻辑按 Java 跳过未知/空白/空值。
- **`*BinaryPurged` 尾沿防抖与缓存事件**：`ws_broadcast_debounced` 改为 30s
  尾沿防抖（对齐 Java `DebounceExecutor`）；新增点位不再广播
  `MarkerLinkageBinaryPurged`；不再广播 Java 与前端都没有的
  `IconTagBinaryPurged`——`DELETE /api/cache/iconTag`（`icon` 缓存的别名）
  与本仓库遗留的 tag / `tag_type` 写接口统一改广播 `IconBinaryPurged`；
  `/api/cache/*` 的清除广播同样经去抖（Java `CacheController` 也是经
  `CacheService` 的去抖通道发出）。
- **OAuth token `message`**：`password` 与 `refresh_token` 授权在设备/IP 策略
  未命中时返回 `"账户登录设备或IP存在波动，请注意账号安全"`，否则返回 `""`
  （对齐 Java `AuthorizationServerConfiguration`）。
- **`marker::do_delete` 历史事务化**：删除前快照与 `Deleted` 历史行移入删除事务内写入。
- **响应 VO 字段集逐一对齐 Java**：`AreaVO`、`ItemTypeVO`、`MarkerItemLinkVo`
  移除 Java VO 不存在的 `iconTag`（同步省去多余的 `tag` 表全表扫描）；`MarkerVO`
  移除 `delFlag`；`MarkerLinkVO` 移除 `creatorId` 并补回可空 `extra`（无值时显式
  输出 `"extra": null`）。`marker_doc` JSON 归档页、`marker_link_doc` 列表归档包
  以及点位历史快照中的 `itemList` 同步消除多余字段并与 Java 对齐。
- **`POST /system/action_log/list`**：`SysActionLogVo` 补齐 `version` / `creatorId`
  / `updaterId` 并按 Java `SysActionLogController` 填充 `users` 字典；`action`
  改为自由字符串（对齐 Java `SysActionLogSearchVo` / `SysActionLogVo`：请求
  参数支持标量强转、空白值不过滤，响应原样回传库内动作名，共享库里其它系统
  写入的 `DSP_ISSUE` 等行不再解码失败），未知动作按等值查询返回标准
  `PageListVo` 而非自造 `{note: ...}`；本仓库的登录日志写入值固定为 `"LOGIN"`。
- **`POST /system/device/list`**：`SysUserDeviceVo` 补齐 `version` / `creatorId`
  / `updaterId` 与 6 键 `ipRegion`（对齐 Java `ClientUtils.Region`；配置可选
  环境变量 `IP2REGION_XDB_PATH` 时以纯 Rust 查询 ip2region v2 xdb，未配置或未命中
  时回退 Java 未知地区对象 `{isUnknown: true, country: "未知", ...}`）。
- **`POST /system/user/info/userList` 搜索过滤**：`nickname` 与 `username` 统一改为
  转义通配符的子串 `LIKE '%...%'`（空白值不过滤），`roleIds: []` 与 `null` 均视为
  不过滤（对齐 Java `SysUserDao.searchPage`）。
- **`GET /api/res/get` 与 `PUT /api/res/upload/image`**：统一返回 `ResourceUploadVo`；
  未命中或未提供有效路径时返回 `{"filePath": "", "fileUrl": ""}`（不再返回 `{}`）。

## 2026-12-09 写路径、档案与积分对齐波次（第一波修复）

对照 Java 源码逐端点核实的契约修复，以及 Java 自身行为有误时的刻意偏差。
每条写清端点、Java 怎么做（类名 + 方法）、Rust 怎么做、为什么。

### 写路径（area / icon / icon_type / item_type / item / item_common）

- **乐观锁策略**（`area/update`、`icon/update`、`item_type/update`、
  `icon_type/update`）：请求携带 `version` 时按客户端版本做条件更新——
  `area/update` / `icon/update` 版本不符返回 `data:false` 且不写库（Java
  `AreaService.updateArea` / `IconService.updateIcon` 的
  `updateById(...) == 1`）。**未携带** `version` 时 Rust 沿用库内当前版本
  做条件更新并自增（Java 的 `OptimisticLockerInnerInterceptor` 在实体
  version 为 null 时不校验也不递增——只有 `icon/update` 会遇到新实体；其余
  端点先查库再 `copyNotNull`，实际本来就按库内版本条件更新）。理由：并发
  写入不能静默互相丢更新。
- **`item_type/update` / `icon_type/update` 携带过期 `version`**：Java
  `ItemTypeService.updateItemType` / `IconTypeService.updateIconType` 忽略
  `updateById` 影响行数——不写库却返回 `data:true`；Rust 拒写并返回业务
  错误「数据已更新，请刷新后重试」（HTTP 200 + `errorStatus: 500`；不用
  403——前端对任何 401/403 都会登出）。
- **`item_type/update` / `icon_type/update` 未提交 `parentId`**：Java 的
  `!Objects.equals(entity.getParentId(), dto.getParentId())` 把「缺省」
  误判为变化，会把原父级错误地标成末端（`recalculate*IsFinal(parentId,
  true)`）；Rust 只在显式提交了不同的 `parentId` 时才联动新旧父级的
  `isFinal`。
- **`item/update/{editSame}`**（Java `ItemService.updateItem`）：
  - `typeIdList` 缺省或为 `null`：Java `new HashSet<>(null)` 抛 NPE → 500；
    Rust 保持现有关联不动。
  - `editSame == 1` 且自身物品已与同名集合重合：Java 的 `itemIds` 不去重——
    返回 `[id, id, …]`、重复写 history、重复插 `item_type_link`；Rust 按
    出现顺序去重。
  - 提交了库里不存在的 `id`：Java 不报错（`selectList` 查不到就跳过）但
    返回值仍含该 id；Rust 同样不报错、返回值保留该 id，但类型关联只对
    真实存在的物品写。
  - `defaultCount`：Java `updateItem` 的 `.set(...)` 列表漏了这个字段，
    编辑永不生效；Rust 提交了就更新。
  - Rust 的 `itemIds` 恰为 `[自身 id] + 按请求里新 name 查到的未删除同名
    物品`，路由对 `editSame` 做严格 `== 1` 判定（Java 是
    `editSame.equals(1)`，`editSame = 2` 只改自身）。返回 `List<Long>` 的
    `allItemIds`（与 Java 及前端 `listItemById({ data: ids })` 一致）。
- **`icon/update` 版本过期**：Java 先改 `icon_type_link` 再发现版本不符
  返回 `false`——而返回 `false` 不触发 `@Transactional` 回滚，分类关联
  已被改掉；Rust 先比对版本，过期即不改图标行与分类关联，返回
  `data:false`。
- **`area/update` / `icon/update` 的 `id` 缺省或不存在**：Java `selectOne`
  返回 null 后 NPE → 500；Rust 返回业务错误「地区不存在」/ `Icon not
  found`。
- **`DELETE /api/area/{id}` 级联删除**：Java 的 `deleteMarkerAndItemInArea`
  误把 `areaIdList` 传给 `deleteBatchIds`（把地区 id 当物品 id 删）；Rust
  按物品 id 软删，并且整条级联（子树地区、物品、点位关联、独占点位、父级
  `isFinal` 重算）在同一事务里提交（Java `deleteArea` 有 `@Transactional`；
  Rust 此前没有事务）。
- **`item_type/add`** 新建节点恒为末端（Java `addItemType.withIsFinal(true)`）；
  **`item_type/move/-1`** 可把子分类提升为根分类（Java `moveItemType` 不要求
  目标存在）。
- **icon 标签校验（对齐修复，非偏差）**：`icon/add` 标签不做 trim、空白报
  「图标标签不能为空」、查重包含已软删行（Java `getIcon(tagName, true)`）、
  文案「图标标签 [x]已存在」（无空格）；`icon/update` 查重只看未删除的
  其它图标（`getIcon(tagName, false)`）、文案「图标标签 [x] 已存在」（有
  空格）；`urlVariants` 缺省落 `{}`（Java
  `JsonUtils.merge(new HashMap<>(), …)`）。
- **局部更新语义（对齐 Java，契约更新）**：`icon/update`、
  `icon_type/update`、`item_type/update`、`item/update` 的业务字段全部
  可空——缺省或 `null` 表示保持库中原值（Java `BeanUtils.copyNotNull` /
  MyBatis-Plus `NOT_NULL` 策略）。
- **`item_common/delete/{itemId}`** 返回是否真的删掉了一行（未删除的关联行
  `rows_affected == 1`）；重复删除或不存在返回 `data:false`（与 Java
  `ItemCommonService.deleteCommonItem` 的 `delete(...) == 1` 一致）。
- **`icon_type/add` 缺省 `parentId`**（对齐修复）：Java
  `IconTypeService.addIconType` 对 null 的 id 与 null 的父级报
  「图标类型ID不允许与父ID相同，会造成自身父子」；Rust 原先静默建出一个无名
  根分类。现在缺省与显式 `null` 都返回该业务错误。
- **业务更新的 `update_time`**（缺陷修复）：每次 `update_safety` 写入都会
  刷新 `update_time`，且只作用于未软删的行（`del_flag = false`），与
  MyBatis-Plus 的 `updateFill` 与逻辑删除过滤一致。`Entity::update` 不会
  调用 `before_save` 钩子，此前更新后 `update_time` 一直是创建时间；读取之后
  被并发软删的行现在按乐观锁冲突「数据已更新，请刷新后重试」返回。

### 二进制档案与积分

- `item_doc` / `marker_doc` 保留 BETA 分页：Java 因 `CacheSplitterEnum` 的名字
  缺口丢掉该分组（见上文 2026-12-08 节）；Rust 不复刻该缺陷。
- **`marker_doc` 分页档案**：点位按 id 升序；每个点位的 `itemList` 按 itemId
  升序（Java `getMarkerVoGroups` 显式 `.sorted(comparingLong(itemId))`）；
  没有有效物品关联的点位不进档案（Java 同样过滤 `itemList` 为空的点位）；
  `list_markers` 与差异快照的顺序语义不变。
- **`item_doc`**：`typeIdList` 按 typeId 升序；`count` 只累加可被本组 flag
  覆盖的桶（Java `getItemVoGroups`）。
- **`icon_doc`** 输出 Java `IconVo` 的 11 个字段（`version` / `id` /
  `creatorId` / `createTime` / `updaterId` / `updateTime` / `tag` /
  `typeIdList` / `url` / `urlVariants` / `description`），不再输出遗留的
  `name`。
- **`marker_link` 连线图**的关系 id 用确定且全局唯一的 `c{seq}`（原先每组从
  `c0` 重新编号，同组不同 action 的关联在 `relRefs` 里互相覆盖）；Java 每条
  用随机 UUID（`AccumulatorCache.newId()` → `IdUtil.fastSimpleUUID()`），
  Rust 改用确定性计数器，保证同一份数据多次导出的 md5 稳定。
- **档案行序确定**（缺陷修复）：`icon_doc`、`tag_doc`、`marker_link_doc`
  （列表与连线图）以及 `marker_doc` 背后的连线查询都按主键升序读取，
  `marker_link` 的 `TRIGGER_ALL` / `TRIGGER_ANY` 缓存按首次出现顺序合并。
  不带 `ORDER BY` 时行序取决于物理布局，同一份数据的 md5 可能在两个进程
  之间不同（Java 同样没有 `ORDER BY`，继承同样的物理顺序）。
- **积分审计字段**（缺陷修复）：`score_stat.creator_id` / `updater_id` 记
  生成者（操作者），`user_id` 记贡献者（Java
  `ScoreGeneratePunctuateHelper.getScoreData`）。Rust 原先把贡献者写进这
  三列，贡献者不是用户（id 为 `0`）时违反 `fk-score_stat-creator_id`。
- **score**：仅 `scope == "PUNCTUATE"` 时生成 / 查询；其它 scope 生成不写库
  返回 `ok`、查询返回空数组（与 Java `ScoreGenerateService` /
  `ScoreDataService` 一致）。`score/data` 每行附带 6 字段的
  `SysUserSmallVo`（`username` / `nickname` / `qq` / `phone` / `logo` /
  `remark`），包含已软删用户（Java `UserAppenderService` /
  `selectUserWithDelete` 口径）；用户不存在时 6 字段全为 `null`。
- **档案 md5 的口径**：字段按 key 字母序序列化、null 键显式输出（Java
  省略 null 键——见上文 2026-12-08 节）；md5 **只在同一实现内稳定**，
  不能跨实现当缓存键。

### 运行与测试

- **`DB_HOST` / `REDIS_HOST` 缺省值从 `localhost` 改为 `127.0.0.1`**：
  Windows 上 `localhost` 先解析成 `::1`，Docker Desktop 发布的端口常常只
  监听 IPv4，连接会挂到超时而不是回退。MinIO 的缺省地址不变（HTTP 客户端
  自行在地址族之间回退）。
- **真库测试门控**：
  - `GCS_TEST_DB` 未设置时真库测试跳过；**设置后连不上 Postgres 直接
    失败**（不再静默算通过）；
  - 新增 `GCS_TEST_REDIS`：设置后 Redis 缺失 / 不可达 / PING 失败同样直接
    失败；未设置时降级并打印提示；
  - `res_db` 需要 MinIO；CI 的 `DB integration` job 不跑它；
  - CI 的 `DB integration` job 现在带 `GCS_TEST_DB=1 GCS_TEST_REDIS=1` 并
    显式设置 `DB_HOST` / `REDIS_HOST` 与 `DB_SCHEMA=gcs_test_ci`，一次调用按
    字母序跑十二个二进制（`user_db`、`api_db`、`redis_cache_db`、
    `write_integrity_db`、`write_validation`、`oauth_client_db`、
    `system_contract_db`，以及第二波加入的 `tag_domain`、`score_parity_test`、
    `marker_create_validation`，其后的 `login_policy_db`，以及随测试库门禁加入的
    `migration_chain_test`）；
  - 本地并行跑多个工作区时，每个 runner 必须用独占的 `DB_SCHEMA`（这些
    测试会删并重建所配置 schema 里的表）**和独占的 Redis 实例**：后端把
    档案结果缓存在 Redis 的 1 号库（库号在 `packages/database/src/lib.rs`
    里写死，没有环境变量可改），键形如 `binmd5:result:{epoch}:…`；不同
    schema 共用一个 Redis 会互相读到对方的档案分页，造成假失败或假通过；
  - Windows 上跑真库测试同样要能连上 IPv4 回环地址（缺省主机已是
    `127.0.0.1`；若显式设置请用 `127.0.0.1` 而不是 `localhost`）。
- **绑定宽度（贡献者规则）**：sqlx 按连接、按 SQL 文本缓存预编译语句，
  命中后不再核对参数类型。因此同一句 SQL 的不同调用点必须绑定相同宽度：
  裸字面量 `-1` 是 `int4`，`i64` 的 id 是 `int8`，在某条连接上先执行的那种
  宽度会让之后另一种宽度的调用一直失败（"incorrect binary data format in
  bind parameter N"），直到连接池回收该连接。`icon_type` / `item_type` /
  `tag_type` 的根分类列表与它们的修改正好是这样一对（表现为间歇性 500）。
  规则：与列比较的整数必须带该列的 Rust 类型（`-1i64`、`0i32`）。
  `source_guard` 测试解析整个工作区并拒绝裸字面量或宽度不符的字面量；
  `write_integrity_db` 在单条物理连接上钉住该故障。

## 2026-12-09 鉴权与系统域对齐波次

- **公告富文本转换器 `transformer: "Unity"` 未实装**：Java 的
  `H2UnityTransformer`（jsoup 白名单清洗 + 标签映射的完整管线，
  `helper/transformer/` 下 20 个文件）会把 HTML 转成 Unity 富文本；Rust 在
  转换器未知**以及** `Unity` 时都原样返回内容——「未知转换器内容不变」与
  Java `HtmlTransformerEnum.find` 未命中的行为一致，但 `Unity` 这条路径
  两端输出不同（Java 返回转换后文本，Rust 返回原始 HTML）。仍列为待跟进
  （见上文 2026-11 信封波次的留待跟进清单）。
- **公告 `add` 缺 `title`** 写空串；Java 插入 NULL，随后列表按 title 排序
  （`String.CASE_INSENSITIVE_ORDER`）时 NPE。
- **`POST /system/archive/save/{slot}`** 对不存在的槽位会创建（Java
  `saveArchive` 对 null 实体 NPE → 500）。
- **`restore` 对缺失槽位**报「存档为空，无历史存档」（Java
  `restoreArchive` 该路径 NPE → 500）。
- **`update_safety_strict` 乐观锁冲突返回业务错误「数据已更新，请刷新后
  重试」**——Java 侧对应行为是 `data:false`（area / icon update 携带过期
  客户端版本时）或不写库却返回 `data:true`（`item_type` / `icon_type`）。第一波
  写路径条目里 Java 本身返回 `data:false` 的场景（area / icon 携带客户端
  version）保持 Java 口径；其余冲突路径（未携带 version、`item_type` /
  `icon_type` 的全部过期）走该业务错误。
- **公告有效期字段解析失败时回落为 `now`**（Java Jackson 给 400）；既有
  行为，登记备查。
- **网关配置漂移与公告写权限**：仓库里的 Java `bootstrap.yml` 没有
  `/api/notice/**` → MAP_MANAGER 的条目，线上 Nacos 配置有；Rust 按**线上
  配置**把公告增删改放行给 MAP_MANAGER（`ExtractManager`）。以线上配置为
  准。
- **访客门槛（`ExtractMapUser`）**：`/system/role/list`、
  `/system/user/info/**`、`/system/user/update`、
  `/system/user/update_password`、`/system/archive/**`、
  `/api/history/get/**` 现在对 VISITOR（角色 5）与匿名（`client_credentials`）
  令牌返回空体 403（对齐 Java 网关 `SecurityFilter` 的 sort 比较）；函数层
  的 `require_non_anonymous` 保留作纵深防御。**前端影响**：前端对任何
  401/403 都会登出——角色 5 的登录用户访问这些路径会被登出，Java 行为
  相同。
- **`POST /system/user/info/userList` 收紧到 MAP_MANAGER**：Java 网关对任何
  登录用户开放（返回全体用户的手机 / QQ / 备注）；Rust 收紧——更安全的
  有意收紧，在此补登记。
- **`GET /system/user/info/{id}`**：非本人且角色低于 MAP_MANAGER → 业务
  错误「权限不足，无法查看其他用户信息」（HTTP 200 + `errorStatus: 500`，
  不是 403、不触发登出；对齐 Java `SysUserController.getUserInfo`）；用户
  不存在 → 「用户不存在」（Java `SysUserDao.getUserNotNull` 文案）；通过
  校验后返回完整 12 字段 `SysUserVo`（含 `version` / `updaterId` /
  `updateTime` / `qq` / `phone` / `accessPolicy`），控制器层不再做字段
  脱敏。
- **`POST /system/user/update` 改他人资料** → 业务错误「权限不足，无法更新
  其他用户信息」（不再是真实 403）；**`POST /system/user/update_password`
  改他人密码** → 「无法更改其他用户的密码！」且**没有 Admin 例外**（Java
  同样没有例外；管理员改密走 `update_password_by_admin`）。
- **用户写路径文案对齐 Java**（`SysUserDao.getUserNotNull`、
  `SysUserService.updatePassword`）：更新、改密、管理员重置时目标用户不存在
  都报「用户不存在」（此前是 "User not found"）；旧密码错误按业务错误报
  「密码错误」（此前是真实 400）；`update_password` 先判「他人」规则再做
  密码强度检查，与 `SysUserController.updatePassword` 的判定顺序一致。
- **公告写语义**（对齐 `NoticeService`）：`add` / `update` 的 `channel`
  缺省 / null / 空列表都报「公告频道不能为空」（业务错误，不是 400）；
  `update` 是部分更新（缺省或 `null` 的 `title` / `content` / `sortIndex`
  保持原值，而 `validTimeStart` / `validTimeEnd` 始终显式写入、缺省或传
  `null` 均清空——Java 唯二显式 `.set` 的列）；`update` 写 `updaterId`
  为当前操作者（Java `Notice.updaterId` 带 `fill = INSERT_UPDATE`）；删除或
  更新不存在的公告返回 `data:false` 而不是报错（Java `1 == mapper 结果`）；
  列表 `transformer` 是自由字符串，未知取值忽略；列表里公告 `createTime`
  恒为 `null`（Java 的 `NoticeDto` 没有这个字段）。请求里的 `version` 按
  Java `OptimisticLockerInnerInterceptor` 的语义参与：与库中版本不同返回
  `data:false` 且不写库（前端回传整个 `NoticeVo`）；不带 `version` 不比较。
- **`POST /api/history/get/list` 时间过滤按毫秒解析**：
  `createTimeStart` / `createTimeEnd` 在 Java 是 `java.sql.Timestamp` 字段
  （`HistorySearchDto`），Jackson 的 `_parseDate` 只接受三种形态：整数
  （毫秒，须在 int64 内）、全数字字符串（毫秒）与日期时间字符串
  （ISO-8601，含纯日期）；JSON 浮点数、带小数点或指数的数字字符串、超出
  int64 的数字在反序列化期失败（400），与 Java 一致。此前 Rust 按秒解析
  （传毫秒区间静默得到空页）。在 int64 内但超出可表示范围的值走内部错误
  （Java 同样是 SQL datetime 溢出 → 500「请求失败」）。
- **存档文案对齐**（Java `SysUserArchiveService`）：`last/{slot}` 与
  `history/{slot}` 槽位不存在都报「存档不存在」（此前 `last` 返回
  `data:null`、`history` 报「槽位不存在」）；`PUT /system/archive/{slot}/
  {name}` 槽位已存在报「槽位下标冲突，请重新选择下标」（Java
  `createSlotAndSaveArchive`；此前 Rust 是覆盖写历史）；`rename` / `delete`
  的「槽位不存在」不变。
- **`POST /system/action_log/list` 的 `extraData` 任意 JSON 回显**：Java 的
  `SysActionLog.extraData` 是 `Map<String, Object>`；共享库里有 Java 网关
  写入的 `DSP_ISSUE` 行（`{"sign","exp","traceTag"}`），此前 Rust 按强类型
  解码会让含该记录的整页列表报错。
- **`POST /system/user/info/userList` 排序键新增 `updateTime+` /
  `updateTime-`**（Java `SysUserDao.searchPage` 的 SortConfig 注册了 id /
  nickname / createTime / updateTime 四组；此前 Rust 反序列化 400）。

## 2026-12-09 第二波修复（配置陷阱 / 标签域 / 积分算法 / 点位与物品 / 资源上传 / 登录访问策略）

对照第二轮评测（2026-12-08）逐项核实 Java 冻结仓源码后的修复，以及 Java 自身行为
有误或 Rust 另有加固时的登记。tag 域在 Java 侧不存在，它的一致性基准是相邻域
（`icon` / `icon_type`）。

### 配置陷阱

- **布尔开关共用一张真值表**（`packages/utils/src/env_flags.rs`）：默认关闭的开关
  只有 `1` / `true` / `yes` / `on`（去首尾空白、大小写不敏感）才开启，其余写法一律
  保持关闭——`REDIS_REQUIRED`、`SKIP_ACCESS_POLICY`、`JWT_ACCEPT_HS256`、
  `TRUST_PROXY_HEADERS`；默认开启的 `WS_AUTH_REQUIRED` 只有 `0` / `false` / `no` /
  `off` 才关闭。此前前三个开关只认小写的 `true`（`REDIS_REQUIRED=TRUE` 会在 Redis
  不可达时静默降级而不是 fail-closed），而 `TRUST_PROXY_HEADERS` 只要存在（哪怕值是
  `false` 或空串）就信任代理头，客户端可以伪造来源地址。
- **代理头解析**（`TRUST_PROXY_HEADERS` 开启时）：依次取 `X-Real-IP`、
  `X-Forwarded-For`，不是 IP 地址的值（如 `not-an-ip`）忽略并试下一个，都不可用则
  回退连接地址——此前非法值直接变成 HTTP 500。相对 Java
  `ClientUtils.getClientIpv4` 的刻意差异：查头顺序相反（Java 先 `X-Forwarded-For`）；
  Java 还读 `Proxy-Client-IP` / `WL-Proxy-Client-IP` / `HTTP_CLIENT_IP` /
  `HTTP_X_FORWARDED_FOR` 四个同样可伪造的头，Rust 只认两个；Java 只认 IPv4，Rust
  也接受 IPv6。
- **`REDIS_REQUIRED` 的作用域**：只管 `oauth_parse_token` / `oauth_refresh_token`。
  登录失败计数与 IP 限流不读它——Redis 不可用时恒降级为进程内 map。
- **`RUST_LOG` 生效**：日志按 `env_logger` 指令过滤（如 `debug`、`info,_router=warn`），
  未设置时为 `info`；此前级别写死，`RUST_LOG=debug` 无效。`LOG_DIR` 的文件输出不变。
- **部署脚本与模板**：`deploy/deploy.sh` 去掉 `HOST_PORT` 首尾空白，`::` / `[::]:`
  绑定与 `0.0.0.0:` 一样打印回环访问地址，健康检查改用进程 substitution 读
  `docker compose ps`（`pipefail` 下 `grep -q` 提前退出会把健康容器误判为不健康）；
  `deploy/docker-compose.yml` 的 `REDIS_HOST` / `REDIS_PORT` 可经 `deploy/.env`
  覆盖为外部 Redis；两个 `.env.example` 的注释按实际运行行为重写，示例地址一律用
  占位域名；`just run` 加载根目录 `.env`（shell 环境变量优先，`.env` 不存在时忽略，
  只作用于 `run`）。
- **各 crate 继承 workspace 的包字段**（`authors` / `edition` / `publish` /
  `rust-version`），声明的 MSRV 对每个 crate 生效。
- **文档站构建**：`docs.yml` 不再下载最新版 lagrange 预编译二进制，改为检出固定的
  v0.3.48 源码并构建其 `packages/webui` 渲染器（见构建指南）。

### JSON 标量形态与几条 P3 登记

2026-12-08 的报告把几处 wire 形态差异归为 P3。它们都不改变行为，登记在这里是为了
让跟进清单对「哪些仍然不同」保持诚实。

- **标量写法**：`linkageId` 在 Java 是空串、Rust 是 `null`；`item` 列表的
  `typeIdList` 在 Java 是 `null`、Rust 是 `[]`；毫秒时间戳 Rust 写成
  `1700000000000.0`、Java 写整数（解析结果相同）。公告 `createTime` 一项已收敛：
  两端都输出 `null`（Java 的 `NoticeDto` 没有该字段；本清单初版把方向写反了）。
  真实前端不依赖这些区别。
- **关联行审计列**：`*_link` 行的 `create_time` 为 NULL 时，Rust 补出
  `updateTime = createTime` 并显式输出 `null`，Java 则两者都不出现。
- **`accessPolicy` 前缀**：Java 写的行存裸枚举名（`same_last_ip`）；Rust 两种写法
  都反序列化，序列化时始终给带前缀的契约形态（`ip:same_last_ip`）。Java 客户端
  读 Rust 响应拿到的是它本来就能理解的值。
- **匿名令牌的拒绝形态**：在网关级划给 MAP_USER 的端点（`/api/history/get/**`、
  存档、角色列表、积分生成等已挂访客门槛的路由），Rust 现在同样回空体 403，
  与 Java 一致；200 + 业务信封的形态只剩仍在业务层做匿名拒绝的少数端点
  （`require_non_anonymous` 纵深防御，如 `icon_type` / `item_common` / cache 列表）。
  两端都拒绝了请求。
- **令牌 claims**：Rust 令牌只带 `sub` / `jti` / `iss` / `aud` / `iat` / `exp` /
  `token_type`。Java 另有 `user_name` / `authorities` / `userId` / `env`。Rust
  部署里没有任何东西读它们（前端用登录响应体、从不解码 JWT），但把 Rust 令牌喂给
  Java 网关时，它找不到用以授权的 claims —— 这种混合部署不受支持，Java 的 `env`
  门禁在 Rust 侧也没有对应物。

### 一处第二轮评测不成立的结论：档案的 Content-Type

2026-12-08 的报告把每个 `*_doc` 端点写成「Java 返回 `application/json`、Rust
返回 `application/octet-stream`」。核对冻结的 Java 源码：没有任何档案 controller
声明 `produces`，而每个档案处理函数都返回 `byte[]` —— Spring 对这种返回类型的
默认就是 `application/octet-stream`，与 Rust 发出的完全一致。真正返回
`application/json` 的是 `*_bin_md5` / `*_graph_bin_md5` 这几个列表端点，它们在
Java 返回 `R<List<BinaryMD5Vo>>`，Rust 也是同样的 JSON 信封。两端的分界线画在
同一个位置，所以这一条从跟进表里划掉，而不是「修掉」。

### 2026-12-10 上线时发现的两个部署陷阱

- **compose `env_file` 里的多行 PEM 根本解析不了。** 该格式不支持跨行的值，
  所以 `JWT_RSA_PRIVATE_KEY_PEM` 一直是单行、换行写成字面 `\n`——后端拿到的是
  `\` 和 `n` 两个字符，解析失败后**静默回退 HS256**（日志里是
  `failed to parse RSA private key PEM ... falling back to HS256`，
  `/.well-known/jwks.json` 返回 `{"keys":[]}`）。没有任何请求会失败，部署看起来
  一切正常，实际签的却是 HMAC 令牌。现在两个 PEM 变量在读取时就会解码转义，
  单行写法直接可用、不需要任何包装脚本；验收一次上线看 JWKS 里有没有
  `genshin-cloud-rsa-v1` 即可。
- **饱和保护不等于「离谱窗口很便宜」。** startTime / endTime 超出可表示范围时
  确实会饱和到 `0001-01-02` / `9999-01-01`，这正是它不再静默改写「今天」的原因
  ——但这样得到的窗口罩住了全部历史，处理函数会真的把它扫完，真实数据量下会撞上
  60 秒请求超时并回 408。不要拿它当批量清理手段；要清就按行软删（见
  `deploy/README.md` 第六节）。

### 标签域（tag / tag_type）

Java 侧没有这两个域；以下是把它们拉到与 `icon` / `icon_type` 相同契约的变更。
方法不匹配时 Rust 在 axum 路由层先回 405（带规整的 `Allow` 头），Java 网关则在
鉴权之后才判定方法、低权限角色先拿到 403——该域为 Rust 独有，这一顺序差异无
安全影响，登记备查。

- **`PUT /api/tag/add`** 改答统一信封 `R<Long>`（`data` = 新标签 id），不再是裸
  `{"id": N}`。**破坏性 wire 变更**——管理端前端不调用该路由。
- **`POST /api/tag/update`、`POST /api/tag_type/update`** 是部分更新：缺省或 `null`
  的字段保持库中原值；`version` 可选，携带且与库内不同返回业务错误「数据已更新，
  请刷新后重试」，缺省 / `null` 不校验（Java `OptimisticLockerInnerInterceptor` 对
  null version 的语义）。`tag_type/update` 补记 `updater_id`；标签改名时
  `tag_type_link.tag_name` 同步重写。
- **`POST /api/tag/get/list`** 的 `typeIdList`（按 `tag_type_link` 反查）与 `url`
  （图标地址，经 `ICON_PROXY_BASE` 改写）现在有真实值，此前恒为空数组 / 空串；
  `typeIdList` 过滤的命中集为空时同样过滤（返回空页）；同页里同名的标签行共用同一
  份 `typeIdList`。**`POST /api/tag/get/single/{name}`** 的 `url` 同样改写。
- **`POST /api/tag_type/get/list`** 的父级条件只有一个来源：`typeIdList` 优先且
  原样过滤（`[-1]` = 根分类、`[id]` = 该节点的直接子级、`[-1, 5]` = 根分类与 5 的
  子级，`[0]` 不命中任何行），`parentId` 是单值回退，两者都缺省 = 根分类，空数组
  = 空页。此前两个条件会 AND 成恒空的谓词。`isTraverse` 接受但忽略（Java
  `listIconType` 同样没有这个字段）。
- **`DELETE /api/cache/iconTag`**（含 `/icon_tag` 别名）现在真正失效二进制档案的
  进程内缓存与 Redis 结果缓存——此前只广播 WS 事件，客户端在 TTL 到期前一直拿到
  旧的 `tag_doc` md5。`tags` 参数只能整体失效（blob 是整包）。
- **`DELETE /api/tag/{tagName}`**：`tag_type_link` 软删行补记 `updater_id` /
  `update_time`。

### 积分生成算法（`POST /api/score/generate`）

逐项对照 Java `ScoreGeneratePunctuateHelper` 后的修正。打点榜单不再有幻影计数，
`totalCount` 系统性下降是修正的预期结果，不是数据丢失。

- **null 归一化后再比较**（对齐修复）：Java 把每条 history 反序列化成 `MarkerDto`，
  比较前经 `getDiffConfig` 的 ActionsPre 处理——`hiddenFlag` / `refreshTime` 的
  null 落 0，文本字段的 null 落空串，数字 / 布尔转成字符串形式。此前 Rust 保留
  null：Java 时代（键缺失）与 Rust 时代（显式 null）混存的 history 让 `null` 对
  `0`、`null` 对 `""` 也被计成一次修改。审计字段不在处理范围内，保持原样（`null`
  对有值仍计一次）。
- **合成的收尾快照带全四个审计键**（对齐修复）：Java `getFinalizeHistory` 用
  `BeanUtils.copy(marker, MarkerDto)` 生成没有后续 history 的收尾记录，
  `creatorId` / `createTime` / `updaterId` / `updateTime` 都参与比较。此前 Rust
  合成的快照只有 11 个键，每个没有后续 history 的点位都在最后一对上多出四次幻影
  修改。
- **`chars` 恒含 `markerTitle` / `content` 两个键**（对齐修复）：Java 对每一对相邻
  记录都无条件累加这两个键（距离 0 也会落键）；此前 Rust 只在距离大于 0 时累加，
  `score/data` 里可能出现空的 `chars`。
- **Levenshtein 按 UTF-16 码元计**（对齐修复）：Java `DiffUtils.Levenshtein`
  遍历的是 UTF-16 码元，增删一个星平面字符（emoji、扩展 B 汉字）计 2。😀 与 😂 的
  距离是 1（共用高位代理）。纯 BMP 文本的距离不变。
- **`startTime` / `endTime` 超出可表示范围**（缺陷修复）：此前解析失败会回落成
  「现在」，一个离谱的 generate 请求会清掉并重写「今天」前后的 `score_stat` 桶。
  现在饱和到数据库可表示的范围（`0001-01-02` / `9999-01-01`，各留一天给 +08:00
  日界对齐），返回 `ok`，不清不写任何行。
- **时区口径（登记）**：Rust 全程按 +08:00 日界（与前端日期选择器一致）。Java 的
  日界取自 JVM 默认时区（`TimeUtils.toFirstSecondOfDay` 用
  `Calendar.getInstance()`）；按仓库自带的 Docker 部署（未给 api 容器设 `TZ`）
  JVM 是 UTC，前端选的 +08 `[D 00:00, D+1 00:00)` 实际生效窗口是 +08
  `[D 08:00, D+2 08:00)`，`score_stat` 的时间字面值也不同。**上文 2026-11 波次里
  「对齐到 +08:00 日历日（Java `calculateSpan`）」把 Java 描述成了按 +08:00
  对齐，以本条为准。**（测试服务器是否另设 `TZ` 未核实。）
- **切换时的一次性清理（运维）**：库里残留的 Java 时代 `score_stat` 行，Rust 再
  生成时清不掉（clear 条件按 +08:00 窗口），宽区间查询会重复计数。切换时按前端的
  两天窗口 `[K, K+1]` 调一次 `POST /api/score/generate`，其中 `K` 是那一行
  `span_start_time` 的 UTC 日期（Java 的 DAY 桶是 `K 00:00:00Z ..
  K 23:59:59Z`）：这次请求的清除窗口是
  `[(K-1) 16:00Z, (K+1) 15:59:59Z]`，正好罩住该行；Java 行被软删，Rust 按同一批
  数据重写 +08:00 的桶。不要把窗口整体后移一天——起点会落在 Java 行之后，
  清不掉它。
  盘点 Java 行：

  ```sql
  -- 只读盘点：Java 写的行（本后端写的行 span_start_time 恒为 UTC 16:00:00）
  SELECT * FROM score_stat
  WHERE scope = 'PUNCTUATE' AND span = 'DAY' AND del_flag = false
    AND extract(hour FROM span_start_time) <> 16;
  ```

  步骤另见 `deploy/README.md` 第六节。
- 登记维持：history `content` 不是合法 JSON 对象时 Java 整次生成失败（NPE），Rust
  按空对象继续；`score/data` 读取上限 100k 行；`user_id` 为 null 时落 0。
- 新增真库对照测试 `score_parity_test.rs`：手工推算的最小数据集逐键比对 Java 投影。

### 点位新增、物品新增、令牌头

- **`PUT /api/marker/single`（新增点位）必须带合法坐标**：`position` 缺失或
  `null` 返回业务错误「点位坐标不能为空」；不是「x,y 两个有限数字」返回「点位坐标
  格式不正确」。两条都在任何 SQL 之前拒绝、零写入。Java 没有这层校验：缺坐标的
  请求在 Java 上以 500 收场（空 body 在 `itemList.parallelStream()` 上 NPE；库列
  `position NOT NULL` 无默认值），Java 契约里不存在无坐标落库。**上文 2026-10
  波次里「请求字段放宽为 serde 缺省」中的 `position` 一项自本波起作废**，其余字段
  （`markerTitle` / `itemList` / `markerCreatorId` / `hiddenFlag`）不变。
- **`PUT /api/item/add` 的 null 语义**（对齐 Jackson）：`defaultContent` 为 `null`
  或缺省落 NULL（此前提取器 400）；`defaultCount` 为 `null` 或缺省落 1（Java 落
  列默认值 1，此前 Rust 落 0）；`typeIdList` 为 `null` 或缺省不建类型关联（此前
  400）。显式非空列表仍校验「类型ID错误」。
- **RS256 令牌头带 `kid`**（RFC 7515 §4.1.4）：当前签名钥
  `genshin-cloud-rsa-v1`，外部验证方可据此在 JWKS 里选钥；HS256 模式不带 `kid`。
  Java 的 JWS 头只有 `{"alg":"RS256"}`。
- **公告列表的 `transformer` 是自由字符串**：未知取值忽略、内容原样返回（Java
  `HtmlTransformerEnum.find` 未命中 → null）。第一波已修，本波补了不依赖数据库的
  回归测试。
- 维持登记：`transformer=Unity` 富文本转换仍未移植（见上文「鉴权与系统域对齐
  波次」）；相邻的 Jackson 标量强转差异（真实前端不发这些形态）：
  `ItemAddRequest.areaId` 数字字符串 Java 200 / Rust 400、`markerTitle` 数字标量
  Java 强转 / Rust 400、公告 `channel` 未知字符串 Java 接受 / Rust 400；公告
  `title` 缺省 Rust 落空串 vs Java 500。

### 资源上传与图片代理改写

- **`PUT /api/res/upload/image`**（对齐 Java `ResourceController.uploadImage` 与
  `ResourceService.uploadImage`）：
  - `filePath` 同时接受 multipart 表单字段与 `?filePath=` 查询参数（Java
    `@ModelAttribute` 两个通道都绑定）；两者同时有值时取表单字段——这是 Rust 的
    取舍，不是 Java 行为。
  - 只有名为 `file` 的文件字段参与上传（Java `@RequestParam("file")`），其余文件
    字段忽略。
  - 失败文案与校验顺序对齐 Java（HTTP 200 + `errorStatus: 500`）：缺文件 →
    「请上传有效图片文件」；MinIO 未配置 → 「服务器参数错误，无法上传图片」；
    `filePath` 空白 → 「文件路径不能为空」；bucket 缺失 → 「存储空间不存在，无法
    上传文件」；同路径已存在 → 「当前文件已存在，请更换文件路径」；写入失败 →
    「文件上传失败」。MinIO 错误细节只进服务端日志。
- **`GET /api/res/get`**：bucket 缺失 / MinIO 未配置 → 「存储空间不存在，无法读取
  文件」；**角色门槛从任意已登录用户收紧到 MAP_PUNCTUATE**——Java 网关
  `bootstrap.yml` 的 MAP_PUNCTUATE 组含 `/api/res/**`（不分方法），与 upload 一致。
  评测的权限矩阵没有覆盖这个端点，线上 Nacos 网关配置是否与仓库一致未核实；
  前端对 401/403 会登出，若线上配置确实放行更低角色，这里会造成行为差异。
- **`ICON_PROXY_BASE` 图片地址改写**（Rust 独有，Java 无对应物；上文 2026-10 第二波
  的说明自本波起以这里为准）：
  - 未设置 / 空白 / 仅斜杠 = 关闭。输出形态
    `{ICON_PROXY_BASE}/cdn/img-proxy?u=<源 URL>`。触发条件是地址含 `ICON_PROXY_HOSTS`
    （逗号分隔；默认为开发期 MinIO 图床——无 CORS 头，浏览器端 fetch 会被拦截；
    设置后替换默认列表，迁移到 RustFS 等新对象存储时把新旧 host 一并列出）中的
    任一 host；触发 host 同时都在 `/cdn/img-proxy` 的白名单内（router 单测钉住）。
  - **幂等**：已是代理形态的地址先解回源站再按当前 base 重新包裹，不会二次包裹。
    管理端把上传返回的 `fileUrl` 原样当图标地址提交后，读回的仍是恰好一层；
    历史上被包裹多层的地址在读取时自愈（至多 4 层收敛为一层，更深的病态嵌套原样
    返回）。
  - 生效点（都是读路径；写路径不改写，库里存客户端提交的原样地址）：① 图标列表 /
    单个的 `url` 与 `urlVariants` 各字符串值；② `icon_doc` 二进制档案；③ `tag_doc`
    二进制档案的 `tag.url` 与标签单个 / 列表的 `url`；④ 上传返回的 `fileUrl`。
  - 档案改写发生在 blob 构建期并随档案缓存，改 base 后旧档案最长滞留一个 TTL
    （1 小时）。
- **刻意偏离（Rust 加固）**：上传的 MIME 白名单（png / jpeg / gif / webp）+ 文件头
  魔数校验——Java 对 content type 无任何限制，任意文件都能落到对象存储的公开域名
  下直出（存储型 XSS）；对象键清洗（拒绝 `..` 穿越、反斜杠、控制字符，前导 `/`
  规范化掉）；单文件上限 16 MiB（Java 约 10 MiB）；`res/get` 遇到非 404 的存储
  错误显式报「读取文件失败」——Java `objectExists` 吞掉一切异常返回 false。
- 登记为差异：图片 bucket 在 Rust 固定为 `images`（启动时自动建桶并挂匿名读
  策略），Java 由配置 `MINIO_BUCKET_IMAGE` 决定。

- **启动期建桶的竞态修复**：`build_minio_conn` 此前只要 `create_bucket` 失败就放弃
  MinIO。两个进程同时初始化同一个桶（两个副本同时启动）时，后到的那个会带着
  「未配置 MinIO」的状态运行，所有上传一直报「服务器参数错误，无法上传图片」
  直到重启。现在建桶失败后会复查一次，桶已存在即视为就绪（随后的匿名读策略
  是幂等的 PUT）。

- **已存在桶的匿名读策略**：此前策略只在 `create_bucket` 之后挂，首次启动前就已
  存在的桶（如迁移到其他 S3 兼容存储时用 `mc mirror` 恢复的桶）永远挂不上，图片
  直链一律 403。现在每次启动都读取已存在桶的策略：完全没有策略才挂匿名读；
  已有策略——无论是已授予全桶匿名 `s3:GetObject`，还是运维的 IP 白名单 / CDN
  专用规则——一律**原样保留**，不授予匿名读时只告警。已存在桶的策略失败不会
  禁用 MinIO（上传照常），只有新建桶仍 fail-closed。

### 分页与列表过滤

所有分页端点统一经 `Pagination::resolve()`（`packages/utils/src/models/wrapper.rs`）
求解窗口，此前各端点各写一套、并把 `size` 截到 200——前端按 500 条 / 页发起的
全量同步因此被截断。

- **字段解析**（对齐 Jackson `Long`）：`current` / `size` 接受整数与数字字符串
  （`"50"`、`"-1"`），空串 / `"null"` 视为缺省，浮点截断取整（`1.5` → 1）；其余
  形态（布尔、数组、对象、非数字文本、越界数值）返回真实 400。与其它请求模型
  的整数字段共用同一个解析器（`jackson::optional_i64`）。
- **窗口规则**（对齐 MyBatis-Plus `Page` + `PaginationInnerInterceptor`）：缺省
  第 1 页 10 条（`PageSearchDto`）；`current <= 1` 偏移为 0，否则
  `(current - 1) × limit`；`size = 0` 为空页（`LIMIT 0`）。
- **`size < 0`**：Java 不拼 LIMIT（全量）并跳过 count（`total` 恒为 0）。Rust 的
  **刻意偏离**：全量最多取 `MAX_PAGE_SIZE = 10_000` 行（`/api/history/get/list`
  这类几十万行的表，无防护的负数 size 会把进程内存打爆），`total` 始终是真实
  总数。负数 size 就是「全量不分页」，`current` 也不参与偏移——Java 在该分支
  根本不拼分页 SQL，若按 `(current-1)*10000` 计算会静默跳过若干万行甚至返回
  空页。响应里的 `size` 原样回显请求值（Java `PageListVo.size =
  Page.getSize()`）；公告列表例外，`size` 是当前页的记录数。
- **超过 `MAX_PAGE_SIZE` 的正数**：按 10000 行取（Java 无上限——登记偏离）。
- **分类列表的 `typeIdList`**（对齐 `IconTypeService.listIconType` /
  `ItemTypeService.listItemType`）：非 null 时数组**原样**进 `IN (...)`——
  `icon_type` 与 `tag_type` 按 `parent_id`，`item_type`（`self = 0`）按 `id`。
  `[-1, 5]` 同时返回根分类与 5 的子级（此前滤掉非正数后只剩 5 的子级）；
  `item_type` `self = 0` 传 `[-1]` 是空页（此前跳过过滤返回全表）。空数组返回
  空页且不发查询（Java 拼出 `IN ()` 的非法 SQL → 500，不复刻）。`item_type`
  `self = 1` 保留自指顶层扩展（PR #104）。`self` 其他取值（只认 0 / 1）在
  Java 两个分支都不进，返回 `new Page<>()` 的空页（`total` 0、`size` 10）；
  `self = 0` 且列表为 null / 空时同样回 `size` 10（不是请求值）。
  `tag_type` 列表与之同口径。
- **排序键**（对齐 `PgsqlUtils.toSortConfigurations`）：`sort` 按 Java
  `List<String>` 解析——数字 / 布尔标量强转为文本、null 元素跳过；未注册的键、
  不带 `+` / `-` 后缀的键一律忽略（此前 `userList` / `actionLog` / `history` /
  `item` / `notice` / `device` 列表对未知键或数字元素直接 400；`invitation`
  列表在改走同一解析器之前也一样）；全部合法键按
  顺序生效（`item` 列表此前只用第一个键）。`actionLog` 列表的 `createTime±`
  被忽略——Java 的 SortConfig 没有注册它。
- 登记：设备 / 日志 / 邀请列表的 Java DTO 没有字段缺省值，缺参时
  `new Page<>(null, null)` 拆箱 NPE（HTTP 500）；Rust 不复刻该崩溃，同样回落
  第 1 页 10 条。

### 登录访问策略

对照 `SysUserDeviceService.checkDeviceAccess` 与 `AccessPolicyTester` 逐行走查后的
修正。`sys_user_device` 的列不变，改的是写进去的值。

- **设备行以 `(user_id, ipv4, device_id)` 键控**：每对 `(IP, UA)` 一行（Java
  行为）。已存在的行不再用新 IP 覆写；新行 `status = 0`、`last_login_time` 为
  null。行已存在时，登录只写 `last_login_time`。管理端设备面板因此会比以前多出
  卡片；旧数据（按 user + UA 建、IP 被反复覆写的行）就是普通历史行，无需迁移。
- **`status` 是 Java 的三态**：0 未知 / 1 有效（只有 `pass_allow_*` 把它算作白名单
  命中）/ 2 禁用（`block_disallow_*` 唯一的拦截对象）。此前 Rust 把所有非零状态都
  当禁用，`pass_allow_*` 则完全没生效。
- **聚合按 Java 的单变量顺序折叠**：OR 型 `previous | passed`、AND 型
  `previous & passed`，AND 失败立即返回。这是 Java 原样的顺序敏感语义（AND 通过后
  再来一个 OR 失败仍折出 true），不做「重新解释」。`accessPaths` 记录每条已判定的
  策略 `{policy, passed}`，在第一个失败的 AND 策略处截断。
- **空策略列表直接放行**（Java `CollUtil.isEmpty` 提前返回）。
- **`lastLoginDevice`** 取 `last_login_time` 非空且最新的行；并列取 id 较小者
  （Java 按 id 升序 + 稳定排序）。
- **登录审计**：`is_error` 的含义是「设备策略未通过」，不是「密码错误」；
  `extraData.accessPaths` 带逐策略结果。密码错误 / 限流 / 用户不存在的失败登录仍
  写一行 `is_error = true` 的 LOGIN 日志——这是 Rust 的审计加固，Java 没有。
- **改密**（`checkPasswordParamEmpty`）：`password` / `oldPassword` 为 null、
  空串或缺省 → 业务错误「密码不允许为空」，在权限校验之后、弱密码策略之前判定。
  管理员重置通道同样先判空再查用户。注册（`/system/user/register/qq`）忽略请求里
  的 `accessPolicy` / `logo` / `remark`，`remark` 落 NULL，`creatorId` /
  `updaterId` 记操作者，对齐 Java `registerQQ`。
- **登记差异**：三个地区策略（`ip:same_last_region` / `ip:pass_allow_region` /
  `ip:block_disallow_region`）未实现、继续放行（需要 ip2region 库与 MD5 地区
  hash）；User-Agent 没有 Java 的 500 字符截断；IPv6 源地址原样入库（Java 校验
  点分四段、否则记 `N/A`）；设备行登记失败不拦截登录（记 warn）；未知用户的审计行
  `creator_id = 0`。
- **refresh**：Rust 只做策略判定（影响响应 `message`），不登记设备行、不写 LOGIN
  审计行。Java 的 refresh 是否也走 token enhancer 离线无法定谳（本地没有
  spring-security-oauth2 的 jar）。`refresh_only_judges_without_registering` 锁定
  当前行为；线上若确认 Java 也写，该测试随实现一起改。
- 新增 `login_policy_db` 套件（真库，12 个用例）覆盖策略链、三态 status、
  `(IP, UA)` 键控、审计 `accessPaths`、refresh 只判定与空密码文案。

### 运行与测试

- **CI `DB integration` job 现在跑十二个二进制**（一次调用、按字母序、同一个库）：
  `api_db`、`login_policy_db`、`marker_create_validation`、`migration_chain_test`、
  `oauth_client_db`、`redis_cache_db`、`score_parity_test`、`system_contract_db`、
  `tag_domain`、`user_db`、`write_integrity_db`、`write_validation`。
- **同库顺序运行时的两条规则**：① 以自增 id 播种前先把序列对齐到 `max(id) + 1`
  ——`api_db` 用显式 id 播种 `sys_user` / `marker` 且不推进序列，紧随其后的自增
  插入会撞主键（`write_validation` 与 `marker_create_validation` 都这样做）；
  ② 不要依赖其他套件建好的表（`redis_cache_db` 用的是 `api_db` 建的 `area` 表）。
- 本地复现：每次都重建独占 schema 并 `FLUSHALL` 独占 Redis——套件会留下行、序列
  状态和带 epoch 的结果缓存，同库连跑第二轮可能假失败（CI 每次都是全新库，不受
  影响）。
- 各测试目标的用途见 `tests/rust/Cargo.toml` 里每个 `[[test]]` 的注释；新增的
  `config_traps_test`、`icon_proxy_test`、`pagination_test` 不需要数据库，
  `login_policy_db` 是真库套件（`res_db` 因需要 MinIO 不进程 CI）。

## 2026-12-11 第三波修复（按类别审计的发现）

2026-12-08 报告的 45 条已经闭合，但换用「这一类缺陷还在哪儿」的视角重读代码后，
又查出六处报告未覆盖的缺陷。本波逐条修复，并各配一条回归测试。

- **`itemList` 批量调整** —— 前端提供「删除条目 / 保留条目」，Java 也注册了
  `(itemList, removeItem)` / `(itemList, preserveItem)`，但 Rust 枚举没有这两个
  变体，整个请求在反序列化阶段就被 400 拒绝、根本到不了处理函数。现已补齐两个
  变体，并复用文本侧 `RemoveLeft` / `TrimLeft` 的同语义实现。
- **`area` 写路径从不失效档案缓存** —— `item_doc` / `marker_doc` 按「地区覆盖后的
  生效 flag」分组，而覆盖表正取自地区的 `is_final` / `hidden_flag`，但 `area.rs`
  一次失效调用都没有。`do_add` / `do_update` / `do_delete` 现均在提交后失效，
  与 item / icon / marker 一致。
- **`delete_safety` / `restore_safety` 不刷新 `update_time`** —— 软删也是一次修改，
  但此前只有显式 `update_safety` 会盖章，删除动作在按时间排序的审计里不可见。
  两者现均盖章，与 `update_safety` 对齐。
- **弱密码回真实 400** —— Java 根本没有强度策略，而 alova 在解析响应体之前就按
  `statusText` 抛出，客户端只能看到 "Bad Request"、拿不到具体原因。策略保留
  （属 Rust 加固），但改回业务信封。
- **`icon_type` / `tag_type` 在 `commit` 之后重算父级 `is_final`** —— 一旦失败就会
  永久留下「子级已删、父级仍非末端」且无从回滚。重算已移进事务，且不再吞错。
- **`item_type` 删除的 BFS 快照在事务外读取** —— 读与删之间新建的子类型会成为
  孤儿。快照现在直接在事务上加载。

顺带查到、并有意保留的两处加固（现予登记，不再是静默偏离）：邀请码不可授予
Admin（`invitation.rs`）、非管理员改自己资料时 `role_id` / `accessPolicy` 被忽略
（`user.rs`）——Java 侧这两处都允许自提权。

## 2026-12-14 第四波修复（剩余 P3 项）

第三轮审计剩下的所有条目，本轮全部修掉或登记：

- **关联表保留审计轨迹。** `icon_type_link` 的重写改为软删旧行（不再物理删除），
  `tag/delete` 按 id 删除时也像按名删除那样先清 `tag_type_link`。两张关联表从此
  与其它关联表口径一致，两个标签删除入口也留下同一种终态。
- **`device/update` 改严格更新。** 行被并发软删时按乐观锁冲突报业务错误，不再
  静默返回 `data:true`。
- **父子环防护。** `area`、`icon_type/update`、`item_type/move` 均拒绝「把节点
  移动到自己的后代下」。Java 只挡自指，A→B→A 照样能造出来；本实现的检查沿祖先
  链上溯并带 visited 集合，库里已存在的脏环也不会让它死循环。
- **`tag/add` 补校验。** 空白名、重名、不存在的 `icon_id` 一律拒绝（该域 Java 侧
  不存在，此前三者都放行）。
- **公告频道改为自由字符串。** Java 的 `channel` 是 `List<String>`；Rust 原先是
  封闭枚举，未知频道回读被丢弃、写入被 400。现改为字符串新类型，未知值原样往返。
- **登记而不改动：**
  - **VO 键序。** 十个核心 VO 与 Java 字段完全一致，只是序列化顺序不同（Lombok
    声明序 vs Rust 声明序）。JSON 对象无序，只影响字节级比对。
  - **`marker.extra` 的 null 语义。** 缺省或显式 `null` 都会清空已存对象，与其
    它字段「缺省保持原值」相反。这是 Java `JsonUtils.merge` 的等价行为（把入参
    对象的每个字段都写回，含 null），属有意的不对称。
  - **`item_type` 列表的自指根。** 根类型查询的过滤条件是
    `parent_id IN (…) OR parent_id = id`，即把自指的顶层行也算进来。这是前端
    树契约（`typeManager` 用 `[-1]` 取根）依赖的行为。

## 2026-12-15 第五波修复（第八轮盲审的剩余 P3 与遗留项）

第八轮盲审的 P1 / 全部 P2 已在 PR #180 闭环（升级前鉴权、传输层限速、nofile、
CDN 重定向、SQL 日志、single-flight）。本波清理剩下的 P3，并登记本波引入的
三处行为变化：

- **时间戳一律以整数出线**（P3-02）。Java 侧 `createTime` / `updateTime` 等是
  `Timestamp`，fastjson2 写成毫秒 `Long`（`1686500671185`）；Rust 侧同一数值是
  `f64`，此前被 `serde_json` 写成 `1686500671185.0`。现在全部 VO 的毫秒时间字段
  （`*_time`、`time`、`lastLoginTime`、`validTimeStart` / `End` 等 38 处，含
  `ScoreSample.time`）按整数序列化；带小数或超出 i64 的值保持浮点形态。
  反序列化不变（请求侧仍按 Jackson 口径接受数字与数字字符串）。
- **`/api/history/get/list` 的 `total` 与页内容一致**（P3-03）。历史快照的可见
  性只能在内存里过滤——SQL 侧 `content::jsonb->>'hiddenFlag'` 计数的实测代价是
  普通 count 的 80 倍（46 万行：18ms → 1.6s），不能下推。因此：匹配行不超过
  500 时把候选全部取出、按可见序列重新分页，`total` 是**可见行数**；更大的结果集
  退回「按未过滤偏移取一页、页内过滤」，`total` 保持 Java 口径（含被滤除行）。
- **单条存档上限 1 MiB**（P3-08）。此前只受全局 16 MiB 请求体限制，5 槽 × 5 条
  × 16 MiB ≈ 400 MiB/用户。超限按业务错误拒绝；线上最大单条存档约 3 KB，正常
  存档不受影响。Java 无此上限——登记偏离。
- **档案读取每 IP 限流 600 次/分钟**（P2-05 余项，`*_doc` 全部端点）。进程内
  固定窗口计数（不走 Redis：热命中要保持零 DB 零 Redis），可用
  `ARCHIVE_READ_RATE_LIMIT_PER_MINUTE` 调整；多实例部署时每个实例各有一份额度。
  结果缓存的容量改为由真实键清单推导（4 个固定键 + 3 种可见性 × 4 个分键 = 16，
  取 4 倍余量 64），不会再因缓存过小而互相驱逐。
- **`/metrics` 只接受部署网络来源**（P3-01）。回环、RFC 1918、100.64/10、链路本地
  放行，公网来源得到与 nginx 拦截一致的裸 404。
- **本地限流表封顶 10000 条**（P3-05），到顶时淘汰最接近过期的条目。
- **迁移链有了自动化测试**（P3-10）：`migration_chain_test` 在临时 schema 里跑
  `up` 全量 → `up` 幂等 → `down` 全量，并用 `init_db --check` 的同一套漂移判定
  断言结果；CI 的 `DB integration` job 已跑该测试。
- 上一波已修的 P3-04 / 06 / 07 / 09 / 11 见 PR #180。

## 2026-12-16 第六波修复（第九轮盲审）

第九轮盲审（全服务端盲扫）的 3 条 P1 与主要 P2 在 PR #182 闭环。本波登记
四处对外可见的行为变化，其余均为内部加固：

- **`/cdn` 不再接受可构造的上游**（P1-01）。`nest_service` 已剥掉前缀，handler 又
  `trim_start_matches("/cdn")` 一次，于是 `/cdn/cdn@api.github.com/zen` 被拼成
  `https://upstream@host/`，服务端真的去 GET 并把响应回传（线上实证）。现在上游
  用 `Url::parse` + `set_path` 构造，host 只能来自 `CDN_UPSTREAM`，并拒绝带
  userinfo 或非 http(s) 的配置。
- **历史与关联图按「生效可见性」过滤**（P1-02 / P1-03）。点位历史的可见性原先
  只看快照里原始的 `hiddenFlag`，被 item / area 覆盖成隐藏的点位历史仍可读；
  `marker_link` 的 `visible_marker_ids` / `path_marker_coords` 同样只看原始 flag，
  生效隐藏的点位坐标与拓扑会泄漏。现在两者与 JSON 端点共用
  `effectively_visible_marker_ids`。
- **写路径有大小上限**（P2）。点位 `content` / `picture` / `videoPath` 单字段
  64 KiB、`extra` 16 KiB；超限按业务错误拒绝。Java 无此上限——登记偏离（线上
  真实极值约 10 KB）。
- **缓存清除端点每 IP 限流 30 次/分钟**（P2，`/api/cache/*` 与
  `/api/app/trigger/update`）。每次清除会让全部档案结果键打冷并触发全表重算，
  限流挡住「一个管理员令牌 → 整库扫描」的放大。可用
  `CACHE_CLEAR_RATE_LIMIT_PER_MINUTE` 调整；多实例各有一份额度。

**一处有意的回退（D1-P2-04）**：曾试着把写路径的「立即全量失效」改成 30s 尾沿
去抖（对齐 WS 广播窗口），实测被 `area_writes_invalidate_binary_doc_cache` 拦下
——「写后立刻失效」是读后写一致性的硬契约，去抖会让写方刚改完的内容在窗口内
仍从缓存返回。批次里已完整回退（`invalidate_all_debounced` /
`invalidate_doc_cache_debounced` 删除，写路径的立即失效调用全部恢复——
`invalidate_doc_cache` 26 处 + `invalidate_item_doc_cache` 10 处），
只保留 epoch 取键与 `redis_epoch` 区分 Err/Ok(None) 这两项无副作用的修正。
性能代价（写负载下缓存反复打冷）留作后续优化项，需先解决「写后立即可见」的
表达方式再谈。

内部加固（无外部行为变化）：审计日志的 `User-Agent` 截断到 500 字符、`ipv4` 列
加宽到 45 支持 IPv6；会话吊销在 Redis 不可用时不再静默成功；`sys_user` 信封对
Visitor / MapUser 隐去 `qq` / `phone` / `remark`；公告有效期解析失败改为报错而非
回落到 `now`；结果缓存与进程内缓存都按 Redis epoch 取键，`redis_epoch` 区分
「读失败」与「未设置」；`score/generate` 限制 366 天窗口并串行化；`deploy.sh`
用 `docker inspect` 精确判定 healthy 并在每条 `up` 路径传 `IMAGE_TAG`；
`seed_demo.py` 加回环地址与清库确认守卫、全程单事务；测试库加 schema 门禁
（`GCS_TEST_DB` 下拒绝 `public`，要求 `DB_SCHEMA` 以 `gcs_test` / `migchain` 开头，
并拒绝非回环 `DB_HOST`，除非 `GCS_TEST_ALLOW_REMOTE=true`）；`tag` / `item_type_link` /
`item_area_public` / `tag_type_link` 加部分唯一索引。

## 2026-12-25 第七波修复（第十三轮盲审）

第十三轮盲审（对 2026-12-24 无 Redis / PG TokenStore / DSP 新架构的盲扫）零 P1，
两条 P2 均为「只增不减」的慢烧项，本波闭环：

- **会话表过期清理**（P2）。`rbac_sessions` / `oauth_refresh_tokens` 只增不减：
  无任何读路径会删过期行，匿名 `client_credentials` 每次发签还固定留下两行永
  不可认领的记录（响应不带 `refresh_token`、refresh 端点对 sub=0 直接拒绝）。
  现在组合根起一个周期任务（启动 1 分钟后首轮，此后每小时，停机即退出）调用
  `TokenStore::sweep_expired()`（PG 走 Kirino 的 `cleanup_expired` /
  `sweep(now)`，进程内实现按过期点清表）；`client_credentials` 只写 access 会话。
- **结果缓存单飞锁不再按 epoch 取键**（P2）。`COMPUTE_LOCKS` 的键原是带 epoch
  前缀的缓存键，而 epoch 随每次内容写入推进——每次写后的首轮读都会在新前缀下
  建一批永不回收的锁条目（按写入量单调增长的内存泄漏）。锁键改回不带前缀的
  逻辑键（基数有界；epoch 复查仍在，语义不变）。
- **新增两个每 IP 限流**：`/cdn` 代理（`CDN_RATE_LIMIT_PER_MINUTE`，默认 300）
  与 `POST /dsp/verify`（`DSP_VERIFY_RATE_LIMIT_PER_MINUTE`，默认 300）——两者
  都未鉴权可达、`nest_service` 与 DSP 路由都在 `api/mod.rs` 的限流层之外。
- **图片代理端口收紧**：白名单仍按 host 匹配，但只放行 scheme 默认端口
  （http:80 / https:443），白名单站的任意端口不再可被 `/cdn` 代理访问。
- **登录按账号维度限流**（防分布式喷洒）：同一登录名 15 分钟内累计凭据失败
  ≥ 10 次即按「密码错误」同文案拒绝，不论来源 IP；成功登录清零，内部故障
  不计入。
- **小修**：`Host` 头拼 302 Location 前做 host[:port] 形态校验；`init_db`
  播种 dev 管理员必须显式设置 `INIT_ADMIN_PASSWORD`（拒绝内置 `admin123`）；
  迁移 CLI 在建表类子命令前取会话级咨询锁串行化并发 `up`；档案/邀请/关联写入
  的并发 23505 统一映射为业务文案；档案页缓存的容量改为按字节加权（256 MiB）；
  `marker_doc` 三处全量编码尾巴挪进 `spawn_blocking`；DSP 两条拒因文案对齐
  Java 分支。

## 跟进事项

- 上述差距项排入迭代 backlog（见根目录 `PLAN.md`），

随 master-based PR 流程逐项合入。

2026-12-09 第二波留下的待办：线上确认 Java 网关（Nacos）对 `/api/res/**` 的
角色组；确认测试服务器 Java 容器的 `TZ`；`transformer=Unity` 富文本转换；图片
bucket 可配置化；Java 的 refresh 是否也登记设备行并写 LOGIN 日志（离线无法
定谳）；三个地区策略（`ip:same_last_region` / `ip:pass_allow_region` /
`ip:block_disallow_region`）当前仍放行。
