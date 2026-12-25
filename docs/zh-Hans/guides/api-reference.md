# API 参考概览

> [← 返回索引](../README.md) · 路由源码见 `packages/router/src/routes/`

本页列出 `_router` 二进制（axum）暴露的全部 API 域，按用途分组。这些端点均为
Java 侧控制器的 Rust 移植：路径、请求/响应结构与 Java 参考实现保持一致，仅
实现语言与传输细节不同。每个域对应 `functions/src/functions/api/<domain>.rs`
的业务函数与 `router/src/routes/api/<domain>/` 下的路由文件。

## 地图内容域

| 域 | 路径前缀 | 说明 |
| --- | --- | --- |
| area | `/area` | 地区树（含父子关系、末端标记、权限屏蔽） |
| icon | `/icon` | 地图图标资源及其元数据 |
| icon_type | `/icon_type` | 图标分类 |
| tag | `/tag` | 图标标签（把 `icon` 归到 `tag_type` 下） |
| tag_type | `/tag_type` | 标签分类（树形） |
| item | `/item` | 地图条目（item），含 copy/join 等聚合操作 |
| item_type | `/item_type` | 条目分类，含 move_type 排序 |
| item_common | `/item_common` | 条目公共属性 |
| marker | `/marker` | 打点（marker）的增删改查、single、tweak |
| marker_link | `/marker_link` | 打点之间的关联关系 |
| notice | `/notice` | 公告管理 |
| history | `/history` | 历史版本列表 |
| cache | `/cache` | 按域的缓存刷新（area/item/marker/icon_tag/notice 等）。每次调用会让**全部**档案结果键打冷并触发全表重算，因此整组（含 `/api/app/trigger/update`）按 IP 限流，默认 30 次/分钟（`CACHE_CLEAR_RATE_LIMIT_PER_MINUTE`）。 |
| app | `/app` | 触发应用更新（清空 BinaryMD5 缓存，客户端下次轮询重新拉取） |

## 归档与文档导出

| 域 | 路径前缀 | 说明 |
| --- | --- | --- |
| item_doc | `/item_doc` | 条目分页导出（bin 二进制 / md5 校验） |
| marker_doc | `/marker_doc` | 打点分页导出（bin / md5）、差异比对快照与全量导出 `list_markers`（protobuf+gzip） |
| marker_link_doc | `/marker_link_doc` | 打点关联导出 |
| icon_doc | `/icon_doc` | 图标归档导出（单 blob） |
| tag_doc | `/tag_doc` | 图标标签归档导出（单 blob） |
| res | `/res` | 资源上传（MinIO，对象键 = 客户端 filePath）与去重探测 `get`；两个端点均要求 MAP_PUNCTUATE 及以上角色 |

> `*_doc` 系列对应 Java 侧 BinaryMD5 压缩归档导出能力。比对两端档案时需注意：
> BETA（`hidden_flag = 2`）分组会作为独立分页导出给有权限的角色（Java 因
> `CacheSplitterEnum` 枚举名缺口静默丢弃了该组）；点位分页按点位 id 升序、
> 每个点位的 `itemList` 按 itemId 升序，且不含无有效物品关联的点位；物品分页的
> `typeIdList` 按 typeId 升序、`count` 只累加可被本组 flag 覆盖的桶；图标单
> blob 输出 Java `IconVo` 完整的 11 个字段（含 `tag`，不再输出遗留 `name`）；
> 连线图以确定且全局唯一的 `c1`、`c2`… 命名关系 id，确保同数据导出同 MD5。
> 档案 MD5 仅在同一实现内稳定，不得跨后端复用为缓存键。

## 评分

| 域 | 路径前缀 | 说明 |
| --- | --- | --- |
| score | `/score` | 评分数据与生成 |

## 系统域

挂在 `/system` 下（`router/src/routes/system/`）：

| 域 | 说明 |
| --- | --- |
| user | 用户管理 |
| role | 角色与权限 |
| device | 设备登记 |
| invitation | 邀请码 |
| action_log | 操作日志 |
| oauth | OAuth2 接入 |
| archive | 归档管理 |

## 可观测性

根级挂载（无鉴权，供探针与 Prometheus 抓取器使用）：

| 端点 | 说明 |
| --- | --- |
| `GET /health` | 存活/就绪探测：以 `SELECT 1` 探测 Postgres，探测会话存储（`SESSION_STORE`，回 `"sessionStore":{"kind":...,"ok":...}`）。DB 不可达 → 503 `{"status":"unavailable","db":false,...}`；会话存储为 `required`（`pg` 恒是）且不可达 → 503 `{"status":"unavailable",...}`；非 required 的存储不可达 → 200 `{"status":"degraded",...}`。没有 Redis。 |
| `GET /metrics` | Prometheus 文本（`text/plain; version=0.0.4`）：HTTP 请求计数 `http_requests_total{method,status}` 与延迟直方图 `http_request_duration_seconds{method}`。**仅接受部署网络来源**（回环 / RFC 1918 私网 / 100.64/10 / 链路本地，以及 IPv6 的回环 / fc00::/7 / fe80::/10）；公网来源一律裸 404，与 nginx 拦掉该路径不可区分。 |

HTTP 访问日志在 info 级输出 method、path、status 与耗时（target `genshin_cloud::access`）。

## 请求体约定与业务校验

area / marker / `marker_link` / device / invitation / score 域的 JSON 请求体按
Java（Jackson 2.12）语义解析，Java 后端接受的请求体这里同样接受：

- 字段缺省与显式 `null` 等价；未知字段忽略；
- 数字字符串按数值强制转换（`"5"` → 5，空串 / `"null"` → null，浮点截断取整）；
- 布尔字段同样接受 `"true"` / `"false"` 字符串（去空白、大小写不敏感），对齐
  Jackson 的 `BooleanDeserializer`——例如 `{"parentId":"-1","isTraverse":"true"}`
  会被接受；
- 只有 Jackson 同样拒绝的形态（非数字字符串、布尔、对象 / 数组、布尔字段上的
  其它字符串、越界整数、`DAY` 之外的时间颗粒度）才在反序列化阶段失败，请求被
  拒绝（同 Spring 的 400）。

Java 的业务校验在业务函数层执行，以 HTTP 200 +
`{error:true, errorStatus:500, message}` 返回 Java 原文案：
`父节点不能为空`、`指定的父节点无效`、`地区名称不能为空`、`地区代码不能为空`、
`地区不存在`（area）；`无效的关联节点ID`（端点缺省 / null / 非正数）、
`不能将点位关联到自身`、`关联数据不可为空`（`marker_link`）；
`该点位已更新，请重新提交`（点位更新缺 id 或版本过期）；`用户ID不能为空`
（device 列表）；`邀请码不能为空`、`用户名不能为空`、`错误的邀请码，请重试`
（invitation）；`无效的时间范围`、`无效的时间颗粒度`（score）。

各端点的行为说明：

- `POST /api/area/get/list`：`isTraverse=true` 自 `parentId`（缺省 `-1`）
  逐层遍历后代，每层都套用调用者的可见性过滤；`isTraverse=false` 只取
  `parentId`（缺省 `-1`）的直接子级。两者都按 `sortIndex` 降序，并带
  `users` 字典（创建人 + 更新人）。`isTraverse` 缺省保留旧版回答（全部可见
  地区），不复制 Java 的 500。
- `POST /api/area/get/{id}`：带同样的 `users` 字典。
- `POST /api/area/update`：请求体未携带的字段保持库中原值（Java
  `BeanUtils.copyNotNull`）；`version` 可选——携带但已过期时返回 `data:false`
  且不写库（Java `AreaService.updateArea` 的 `updateById == 1`），未携带时
  按库内当前版本做乐观锁条件更新；`id` 缺省或不存在返回业务错误 `地区不存在`。
- `PUT /api/area/add`：把公共物品（`item_area_public`）复制进新地区
  （Java `createArea`）。
- `DELETE /api/area/{id}`：在单一事务内递归软删子树地区、其下物品（按物品
  id 删——Java `deleteMarkerAndItemInArea` 误把 `areaIdList` 传给
  `deleteBatchIds`）、点位关联、独占点位并重算父级 `isFinal`（Java
  `@Transactional`）。
- `PUT /api/icon/add`：按 Java `IconService.createIcon` 校验标签——不做
  trim、空白报 `图标标签不能为空`，查重含已软删行且文案为
  `图标标签 [x]已存在`（无空格）；`urlVariants` 缺省落 `{}`。
- `POST /api/icon/update`：局部更新（Java `IconService.updateIcon`）——未
  携带或 `null` 的 `url` / `description` / `typeIdList` 保持库中原值，空白
  标签报 `图标标签不能为空`，查重只看其它未删除图标且文案为
  `图标标签 [x] 已存在`（有空格）；携带过期客户端 `version` 返回
  `data:false` 且不动图标行与分类关联；`id` 缺省或不存在报业务错误
  `Icon not found`。
- `POST /api/item/update/{editSame}`：局部更新，返回受影响的 `List<Long>`
  （`allItemIds`，前端经 `listItemById({ data: ids })` 消费）。`editSame`
  严格按 `== 1` 判定（`editSame = 2` 只改自身）；`itemIds` 为自身与按新
  name 命中的未删除同名物品按出现顺序去重；`typeIdList` 缺省或 `null` 时
  保持现有关联（Java 抛 NPE）；不存在的 id 保留在返回值里但不写库；
  `defaultCount` 提交即更新（Java 的 update 语句漏了该字段）。
- `POST /api/item_type/update` / `POST /api/icon_type/update`：业务字段全部
  可空，缺省或 `null` 保持库中原值；携带过期 `version` 拒写并返回业务错误
  `数据已更新，请刷新后重试`（HTTP 200 + `errorStatus: 500`，Java 静默不写
  却返回 `data:true`）；未提交 `parentId` 时不动原父级与新旧父级的
  `isFinal`。`PUT /api/item_type/add` 新建节点恒为末端（Java
  `withIsFinal(true)`）；`POST /api/item_type/move/-1` 可把子分类提升为根
  分类。
- `DELETE /api/item_common/delete/{itemId}`：仅当软删到一条未删除关联行
  （`rows_affected == 1`，Java `ItemCommonService.deleteCommonItem`）时返回
  `data:true`，重复删除或不存在返回 `data:false`。
- `PUT /api/marker/single`（新增点位）：`markerCreatorId` 恒为调用者（Java
  2026-08-13 修复）；`position` 必填——缺失或 `null` 返回业务错误
  `点位坐标不能为空`，不是「x,y 两个数字」返回 `点位坐标格式不正确`，两条都在
  任何写入之前拒绝（Java 没有这层校验，缺坐标的请求以 500 收场）。
  `POST /api/marker/single`：未携带的 `markerTitle` / `position` /
  `hiddenFlag` / `picture` / `pictureCreatorId` 保持原值；`itemList` 缺省或为
  `null` 时不动现有关联，显式提交的列表（含 `[]`）才全量替换。history 行、
  点位行与物品关联在同一事务内提交。
- `PUT /api/item/add`：`defaultContent` 为 `null` 或缺省时落 NULL，
  `defaultCount` 为 `null` 或缺省时落 1（列默认值，Java
  `ItemService.createItem`），`typeIdList` 为 `null` 或缺省时不建类型关联
  ——此前这三种形态被提取器以 400 拒绝；显式提交的非空列表仍校验
  `类型ID错误`。
- `PUT /api/tag/add` 答统一信封（`data` = 新标签 id），不再是裸 `{"id": N}`。
  `POST /api/tag/update`、`POST /api/tag_type/update` 为部分更新：缺省或
  `null` 保持原值；携带与库中不同的 `version` 返回业务错误
  `数据已更新，请刷新后重试`，缺省 / `null` 不校验。`POST /api/tag/get/list`
  的 `typeIdList`（按 `tag_type_link` 反查）与 `url`（经 `ICON_PROXY_BASE`
  改写）为真实值。`POST /api/tag_type/get/list`：`typeIdList` 优先且原样过滤
  （`[-1]` = 根、`[id]` = 直接子级、`[-1, 5]` = 根与 5 的子级），`parentId` 为
  单值回退，都缺省 = 根，空数组 = 空页。
  tag 域在 Java 侧不存在。
- `PUT /api/res/upload/image`：`filePath` 取 multipart 表单字段或 `?filePath=`
  查询参数（同时有值取表单字段）；只有名为 `file` 的文件字段参与上传。失败
  文案与校验顺序对齐 Java（HTTP 200 + `errorStatus: 500`）：
  `请上传有效图片文件` → `服务器参数错误，无法上传图片` → `文件路径不能为空` →
  `存储空间不存在，无法上传文件` → `当前文件已存在，请更换文件路径` →
  `文件上传失败`。Rust 加固（Java 无）：内容类型白名单 + 文件头校验、对象键
  清洗、单文件 16 MiB。`GET /api/res/get` 未命中返回空串 VO；bucket 缺失 /
  MinIO 未配置报 `存储空间不存在，无法读取文件`。
- `POST /api/marker/get/id`、`/get/list_byinfo`、`/get/list_byid` 与
  `DELETE /api/marker_link/delete`：ID 列表接受数字字符串，列表内的 null
  元素跳过。
- `POST /api/marker/get/page`：与 `list_byid` 同口径，分页只包含至少关联一条
  指向未删且可见 `item` 及其未删且可见 `area` 的链接的点位（Java
  `selectPageFilterByHiddenFlag` 的 `valid_id_list` 过滤）。Java 该接口本身
  返回 HTTP 500（其 Mapper 把 wrapper 片段与 `marker.hidden_flag` 直接拼接、
  缺 `and`），没有可用的 Java 基线可比；本仓库保持接口可用并带上该过滤。
- `POST /api/icon/get/single/{iconId}`：图标不存在时返回成功信封 + `data:null`
  （Java `IconService.getIcon` 返回 null），不是业务错误。
- `DELETE /api/icon/delete/{iconId}`：图标仍被未删除的物品 / 物品分类 / 地区
  引用时拒绝删除（HTTP 200 + `该图标已被引用，无法删除（物品 3、物品分类 1、
  地区 2）`，按此顺序只列非零的类别），不做任何写入；引用全部软删后才软删图标
  及其分类关联；图标不存在返回 `data:false`。这是有意偏离 Java（Java 不校验
  引用，删除后留下悬空 `iconId`）。
- `POST /system/device/list`：`userId` 必填；`deviceId` / `ipv4` 为模糊匹配
  （`LIKE`）。每条记录带 `ipRegion`（Java `ClientUtils.Region` 的 6 个键）：
  设置 `IP2REGION_XDB_PATH` 指向 ip2region v2 xdb 文件时据此解析，未设置、
  读取失败或未命中时为 Java 的未知地区对象（`isUnknown: true`、
  `country: "未知"`）。`POST /system/device/update`：`id` 缺省或不存在返回
  `data:false`；`status` 可选。
- `POST /system/invitation/info`：`code` 与 `username` 均必填；不符合 Java 签名
  格式 `sign1-sign2-uuid` 的邀请码返回 `错误的邀请码，请重试`（Java
  `validateInviteCode`，先于查库），格式正确但 `(code, username)` 未命中（属于
  其他用户名、已消费或从未签发）返回 `data:null`。`POST /system/invitation/consume`
  同样先做格式校验。`POST /system/invitation/update`：新建邀请时不采纳 `code`、
  一律签发 Java 格式的签名码，`code` 只有恰好属于被编辑的 `(code, username)`
  行时才保留；`roleId` 缺省落 VISITOR、`remark` 缺省落空串、`accessPolicy`
  缺省落空列表；`DELETE /system/invitation/{id}` 幂等（恒 `data:true`）。
- `PUT /api/notice/add` / `POST /api/notice/update`：`channel` 缺省、null
  或为空列表均返回 Java 业务错误 `公告频道不能为空`（HTTP 200，不是 400）；
  `add` 缺 `title` 写空串（Java 写 NULL 后排序 NPE）。`POST /api/notice/update`
  为局部更新——缺省或 `null` 的 `title` / `content` / `sortIndex` 保持原值，
  `validTimeStart` / `validTimeEnd` 始终显式写入（缺省或传 `null` 均清空，
  对齐 Java 的 `.set`；非空值解析失败回落为 `now`），`updaterId` 写当前
  操作者（Java `Notice.updaterId` 的 `fill = INSERT_UPDATE`）；更新或删除
  不存在的公告返回 `data:false` 而非报错（Java `1 == mapper 结果`）。列表的
  `transformer` 为自由字符串，未知取值忽略（对齐 Java
  `HtmlTransformerEnum.find` 未命中；`"Unity"` 转换未实装，原样返回内容）；
  列表的 `createTime` 恒为 `null`（Java `NoticeDto` 无此字段）。请求里的
  `version` 与库中版本不同时返回 `data:false` 且不写库（Java
  `OptimisticLockerInnerInterceptor`）；不带 `version` 不比较。
- `POST /api/history/get/list`：`createTimeStart` / `createTimeEnd` 按 Java
  `java.sql.Timestamp` 解析——整数按毫秒（接受全数字字符串），其余字符串按
  ISO-8601；JSON 浮点数、带小数点或指数的数字字符串、超出 int64 的数字
  返回 400（与 Jackson 一致）；超出可表示范围走内部错误（同 Java SQL
  datetime 溢出 → 500
  `请求失败`）。
- 用户存档（`/system/archive/*`）对齐 Java `SysUserArchiveService` 文案：
  `last/{slot}` 与 `history/{slot}` 槽位不存在均报 `存档不存在`；
  `PUT /system/archive/{slot}/{name}` 槽位已存在报
  `槽位下标冲突，请重新选择下标`（`createSlotAndSaveArchive`，不再覆盖）；
  `rename` / `delete` 保持 `槽位不存在`；`POST /system/archive/save/{slot}`
  对不存在槽位会创建（Java NPE）；`restore` 对缺失槽位报
  `存档为空，无历史存档`（Java NPE）。单条存档上限 **1 MiB**（解码后的存档
  字节数），超限返回业务错误「存档内容超过大小上限（1 MiB），请精简后再试」；
  `GET /system/archive/all_history` 一次返回该用户全部槽位的版本历史。
- `POST /system/action_log/list`：`extraData` 按任意 JSON 对象原样回显
  （Java `SysActionLog.extraData` 为 `Map<String, Object>`），共享库中 Java
  网关写入的 `DSP_ISSUE` 行（`{"sign","exp","traceTag"}`）不再导致整页报错。
- `GET /system/user/info/{id}`：非本人且角色低于 MAP_MANAGER 返回业务错误
  `权限不足，无法查看其他用户信息`（HTTP 200 + `errorStatus: 500`，不触发
  前端登出；Java `SysUserController.getUserInfo`）；不存在报 `用户不存在`；
  通过校验返回完整 12 字段 `SysUserVo`。
- `POST /system/user/update` 改他人资料返回业务错误
  `权限不足，无法更新其他用户信息`；`POST /system/user/update_password`
  改他人密码返回 `无法更改其他用户的密码！` 且无管理员例外（管理员改密走
  `update_password_by_admin`）。目标用户不存在时 `update`、
  `update_password` 与 `update_password_by_admin` 均报 `用户不存在`；旧密码
  错误按业务错误报 `密码错误`（Java `SysUserDao.getUserNotNull` /
  `SysUserService.updatePassword`）。
- `POST /system/user/info/userList` 收紧为仅 MAP_MANAGER 及以上可调（Java
  网关对任意登录用户开放）；排序键新增 `updateTime+` / `updateTime-`（Java
  `SysUserDao.searchPage`）。
- `POST /api/score/data` 与 `POST /api/score/generate`：查询范围对齐到 +08:00
  日历日（首日 00:00:00 至末日 23:59:59，Java `calculateSpan`）。仅当
  `scope == "PUNCTUATE"` 时执行生成或查询——其它 scope 生成不写库直接返回
  `ok`、查询返回空数组（Java `ScoreGenerateService` / `ScoreDataService`）。
  `data` 每行附带 6 字段 `user` 对象（`username` / `nickname` / `qq` /
  `phone` / `logo` / `remark`，均可空），包含已软删用户（Java
  `selectUserWithDelete`），用户不存在时 6 字段全为 `null`。`generate` 的差分
  口径对照 Java `ScoreGeneratePunctuateHelper`：null 与 0 / 空串等价后再比较，
  合成的收尾快照带全审计键，`chars` 恒含 `markerTitle` / `content`（距离 0
  也写），Levenshtein 按 UTF-16 码元计。`startTime` / `endTime` 超出可表示
  范围时饱和到数据库范围并返回 `ok`，不触碰任何行。日界按 +08:00 是 Rust 的
  有意选择（Java 取 JVM 默认时区）；切换时的清理步骤见 `deploy/README.md`
  第六节与同步路线图的 2026-12-09 第二波。

## HTTP 框架层约定

以下行为与具体业务域无关，由路由栈统一施加（`packages/router/src/framework.rs`
与 `packages/router/src/routes/mod.rs`），对齐 Java 侧 Spring Boot 2.3.12 +
Spring Security 5.3.9 的默认线上行为。

### 响应头

每个响应（任意状态码，含 404 / 405 / 超时）都带 Spring Security 的默认集：

| 头 | 值 |
| --- | --- |
| `X-Content-Type-Options` | `nosniff` |
| `X-Frame-Options` | `DENY` |
| `X-XSS-Protection` | 网关自产响应 `1 ; mode=block`；api-core 产出的响应 `1; mode=block`（分号前有无空格随生成组件而异，Java 两端实测如此） |
| `Referrer-Policy` | `no-referrer` |
| `Cache-Control` | `no-cache, no-store, max-age=0, must-revalidate` |
| `Pragma` | `no-cache` |
| `Expires` | `0` |

「网关自产」指安全过滤器的 401/403 拒绝、未路由网关 404、Socket.IO 网关 400 与
预检拒绝；「api-core 产出」指业务 handler、框架拒绝、api-core 404、`/oauth/token`
与自动 `OPTIONS` 等经路由产生的响应。

禁缓存三件套按整组判定：端点自己声明了 `Cache-Control` / `Pragma` / `Expires`
任一，三件都不再补写——`/oauth/token` 自带的 `Cache-Control: no-store` +
`Pragma: no-cache` 因此保持原样、不附带 `Expires`，与 Java 一致。

`Vary` 对齐 Java 实测规则：仅请求携带 `Origin` 不再给映射端点、鉴权拒绝
（401/403）或未路由网关 404 追加 `Vary`。CORS 预检响应（请求带 `Origin` 且
CORS 层返回了 `Access-Control-Allow-Methods`）与 api-core 侧 404 响应带
Java 的三条独立 `Vary` 头（`Origin`、`Access-Control-Request-Method`、
`Access-Control-Request-Headers`）；非预检跨域响应仅在实际输出
`Access-Control-Allow-Origin`（如配置 `CORS_ALLOW_ORIGIN` 或 `/cdn`）时附带
`Vary: origin`。

`Date` 头与 HTTP/1 分帧随 Java 组件归属分流：网关层直接生成的响应（安全过滤
器的 401/403 拒绝、未路由网关 404 与 Socket.IO 网关 400）**不带** `Date` 且
保留 `Content-Length`；其余路由产生的响应（业务 handler、框架拒绝、api-core
404、`/oauth/token`、`/health`、`/metrics`、`/cdn`）带标准 IMF-fixdate 形式
的 `Date`（如 `Tue, 01 Dec 2026 10:55:00 GMT`）；1xx 响应（裸 WebSocket 端点
的 101 升级）不带 `Date`。其中路由产出的非空 JSON 响
应（任意 `application/json` 参数如 `;charset=UTF-8`，不含 1xx/204/304）剥离
`Content-Length` 并以无定长流写出（HTTP/1 上由 hyper 走
`Transfer-Encoding: chunked`），网关自产 JSON 与非 JSON 响应（`*_doc` 二进
制、`/cdn` 代理的图片与 bz2、`/metrics`）保持 `Content-Length`；`/cdn` 回源若
拿到 JSON 类型的内容，同样按 JSON 规则分帧。

`Allow` 头仅在 **405** 响应（以及下文 Spring 自动 `OPTIONS` 的 200 应答）上发送
（服务级边界对 401/403 等其余响应一律剥
离），格式为大写 HTTP 方法名按字母序去重并以 `", "` 拼接（如 `GET, HEAD`、
`POST`）。

### `OPTIONS` 请求

`OPTIONS` 按 Java 的三岔行为应答，而不是一律 200：

- **bare `OPTIONS`**（`Origin` 与 `Access-Control-Request-Method` 未同时携带）
  不再被 CORS 层短路：与其它方法一样走鉴权与路由——受保护路径无令牌返回
  403、`/api` 下返回 401 + 裸 `Bearer`、未路由路径返回网关 404、`/ws` 上下文
  返回网关 400。
- bare `OPTIONS` 打在**已映射路由**上（该路由未注册 `OPTIONS`）时，得到
  Spring MVC 的自动 `OPTIONS` 应答：**200**、空体（`Content-Length: 0`、无
  `Content-Type`）、`Allow: <声明方法>,OPTIONS`（声明序、无空格——仅 POST 的
  路由给 `POST,OPTIONS`，仅 GET 的路由给 `GET,HEAD,OPTIONS`），并带常规的
  `Date` 与 Spring Security 头。以鉴权拒绝（401/403）或 404 收场的 bare
  `OPTIONS` 不带 `Allow`。
- **真 CORS 预检**（`OPTIONS` 且同时携带 `Origin` 与
  `Access-Control-Request-Method`）在未配置白名单时（默认部署；Java 从不放行
  跨域调用方）于路由之前被网关安全层拒绝：`/api` 下 **401** + 裸 `Bearer`
  challenge（无 `Vary`），其余一切路径（含未路由路径、公开端点与 `/ws`）
  **403** 空体 + 三条独立 `Vary`（`Origin`、`Access-Control-Request-Method`、
  `Access-Control-Request-Headers`）；两者均无 `Date`。配置了
  `CORS_ALLOW_ORIGIN` 时预检照旧由 CORS 层应答（可选的跨域能力保持不变）。

### 未匹配路由

未注册路径按 Java 网关路由表与鉴权顺序分三类应答：

- **受保护的网关路径**（`/api`、`/api/**`、`/system`、`/system/**`，含本仓库
  有意不提供的 Java 域 `/api/route/**`、`/api/punctuate/**`、
  `/api/punctuate_audit/**`；以及 **EXACT 精确路由** `/login`——它不在网关的
  pass-filter 内，无令牌时 `/login` 与 `/login/` 均回 403）：先按与映射端点
  相同的规则鉴权——缺失或空
  `Authorization` 在 `/api` 下返回 **401**（`WWW-Authenticate: Bearer`）、
  在其余路径下返回 **403**，无效令牌返回 **401**（`invalid_token`），均为空
  体且不带 `Date` / `Vary` / `Allow`；认证通过后再返回下方 api-core **404**。
- **已路由的公开路径**（`/v3`、`/swagger-ui` 为前缀路由；
  `/oauth/token`、`/oauth/authorize`、`/oauth/check_token` 为 **EXACT 精确
  路由**——网关只认路径本身或恰好多一个尾斜杠，更深的子路径如
  `/login/callback`、`/oauth/token/extra` 属未路由）：直接返回 api-core 侧的
  Spring Boot `BasicErrorController` **404**（带 `Date`、chunked 分帧，并附带
  三条独立 `Vary` 头 `Origin` / `Access-Control-Request-Method` /
  `Access-Control-Request-Headers`）：

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","status":404,"error":"Not Found","message":"","path":"/api/__parity_not_exists__"}
```

- **未路由路径**（其余全部路径，按路径段匹配，如 `/`、`/does-not-exist`、
  `/oauth/does-not-exist`、`/api-does-not-exist`）：返回 Spring Cloud Gateway
  （WebFlux）**404**（`message` 为 JSON `null`，保留 `Content-Length`，带
  Spring Security 默认头，不带 `Date` 与 `Vary`）：

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","path":"/does-not-exist","status":404,"error":"Not Found","message":null,"requestId":"5381f3bb-13"}
```

### 框架级请求拒绝

请求在进入处理函数之前就被框架拒绝时（JSON 无法反序列化、JSON 语法错误、
缺少 JSON content-type、路径存在但方法不匹配），响应体同样是上述 Spring
错误体：

| 情形 | 状态码 | `error` |
| --- | --- | --- |
| JSON 合法但字段类型不符 / 缺字段 | 400 | `Bad Request` |
| JSON 语法错误、路径 / 查询参数无法解析 | 400 | `Bad Request` |
| 缺少 `Content-Type: application/json` | 415 | `Unsupported Media Type` |
| 路径存在但方法不匹配 | 405（规整后的 `Allow` 头） | `Method Not Allowed` |

`message` 恒为空串（Java 侧自 Spring Boot 2.3 起默认不外泄异常文案）；原始的
axum 拒绝文案只写入服务端日志（WARN，target `genshin_cloud::framework`）。

业务层错误不走这条规则：`RouteError` 的 R 包装与 OAuth 错误体本身已是 JSON，
原样返回；鉴权的 401 / 403 与 408 超时也不改写。`/cdn` 代理不挂这层改写
——它的响应体属于上游，原样透传。

## 响应信封

除 OAuth、`*_doc` 二进制与可观测性端点外，所有接口都返回 Java `R<T>` 的
同构信封（`CommonResponse`，`packages/utils/src/models/wrapper.rs`）：

```json
{"error": false, "errorStatus": 200, "errorData": null, "message": "成功", "data": null, "users": {}, "time": "2026-11-13T09:14:37"}
```

- 成功：`message` 恒为「成功」，`errorStatus` 为 200。

- 失败：HTTP 200 + `error: true`（业务异常 `errorStatus` 500、参数校验
  501），`message` 为业务文案；鉴权失败走真实的 401 / 403 状态码。

- `time`：本地时间，截断至微秒精度（亚秒为 0 时无小数位、整毫秒 3 位、其余
  微秒 6 位，截断不补零，对齐 Java `LocalDateTime` / `DateTimeFormatter` 分组）。

- `users`：`{"<用户 id>": SysUserSmallVo}`，值固定为 `username` /
  `nickname` / `qq` / `phone` / `logo` / `remark` 六个字符串字段（可为
  null，没有 `id`）。只有下表中的端点填充它，取数范围是当前返回记录的
  **创建者 ∪ 最后编辑者**，且**含软删用户**（Java `selectUserWithDelete`）。

- 列表端点的 `data` 为 Java `PageListVo`：`{"record": [], "total": 0,
  "size": 10}`。未传分页参数即第 1 页 10 条；`current` / `size` 按 Java
  `Long` 解析（数字字符串强转、浮点截断，其余形态 400）。`size < 0` 为全量
  （Java 不拼 LIMIT 且 `total` 为 0；Rust 最多取 10000 行并返回真实 `total`
  ——登记偏离），`size = 0` 为空页，`current <= 1` 的偏移为 0；`size` 原样
  回显。公告列表例外，`size` 是当前页的记录数。`sort` 按 Java
  `List<String>` 解析：数字 / 布尔标量强转为文本，未知排序键与不带 `+` / `-`
  后缀的键忽略（不再 400），全部合法键按顺序生效。分类列表（`icon_type`、
  `item_type`、`tag_type`）的 `typeIdList` 非 null 时原样过滤：`[-1, 5]`
  同时返回根分类与 5 的子级，空数组返回空页。

| 填充 `users` 的端点 | 取数记录 |
| --- | --- |
| `POST /api/area/get/list`、`POST /api/area/get/{areaId}` | 返回的地区 / 单个地区 |
| `POST /api/history/get/list` | 当前页历史记录 |
| `POST /api/icon/get/list`、`POST /api/icon/get/single/{iconId}` | 当前页 / 单个图标 |
| `POST /api/icon_type/get/list` | 当前页图标分类 |
| `POST /api/item/get/list`、`POST /api/item/get/list_byid` | 当前页 / 命中的物品 |
| `POST /api/item_type/get/list/{self}`、`POST /api/item_type/get/list_all` | 当前页 / 全部物品类型 |
| `POST /api/notice/get/list` | 当前页公告——只含其**更新人**（Java 的 `NoticeVo.creatorId` 恒为 null：公告 DTO 没有该字段） |
| `POST /system/action_log/list` | 当前页操作日志 |
| `POST /system/invitation/list` | 当前页邀请 |
| `POST /api/marker/get/list_byinfo`、`/list_byid`、`/page` | 返回的点位 |

上表之外的端点 `users` 恒为 `{}`（`item_common`、用户列表与设备列表在 Java 侧
同样不填充）；其余历史差异见 [Java 同步路线图](./sync-with-java-roadmap.md)。

## 列表过滤的 `typeIdList`

`POST /api/item/get/list` 与 `POST /api/icon/get/list` 的 `typeIdList` 语义同
Java（`ItemMapper.selectPageItem` / `IconMapper.selectPageIcon`）：

| 请求 | 物品列表 | 图标列表 |
| --- | --- | --- |
| 字段缺省 | 不过滤 | 不过滤 |
| `[]` | 仍与 `item_type_link` 联表且要求关联未删除：只返回**至少有一条有效类型关联**的物品 | 不过滤 |
| `[t, …]` | 至少命中一个类型的记录；命中集为空返回空页 | 同左 |

## 鉴权

除少量公开端点外，所有路由经 `ExtractAuthInfo` 中间件提取 JWT 中的 `AuthInfo`，
业务函数据此做权限判定。鉴权细节见 `packages/utils/src/jwt.rs`。

公开端点（对齐 Java 网关 `pass-filter`）：`/oauth/token`、`/.well-known/jwks.json`、
`/system/invitation/info`、`/system/invitation/consume`、`/system/user/register/qq`、
`/health`、`/metrics`，以及 DSP 启用时的 `/dsp/verify`（见下节）。

### DSP（数据防护）

DSP 把「直接爬 CDN 资源」变成「先取得一份有时效的凭证」，移植自 Java
`site.yuanshen.genshin.core.dsp`，协议逐字节一致，可与 Java 校验段 / 同一个边缘
并存。`DSP_SIGNING_SECRET_KEY` 非空即启用，全部 `DSP_*` 在启动期校验，任一不合法
直接拒绝启动；留空即关闭（不下发、`/dsp/verify` 回 404）。

- **签发**：`POST /oauth/token` 成功（password 登录 / refresh 刷新）且响应的
  `userRoles` 命中 `DSP_ISSUE_ALLOWED_ROLES` 时，追加两条独立的 `Set-Cookie`：
  `<prefix>Payload=uid=<uid>&exp=<exp>` 与 `<prefix>Sign=<hex>`，其中
  `Sign = HMAC-SHA256(DSP_SIGNING_SECRET_KEY, <Payload 原文>)` 的小写 hex；
  `Max-Age` 与凭证寿命（`DSP_SIGNING_EXPIRY_SECONDS`）同值。签发失败只记 warn，
  登录照常成功；签发成功写一条 `DSP_ISSUE` 操作日志（extraData：`sign` / `exp` /
  `traceTag`）。
- **校验**：`POST /dsp/verify`，免鉴权（安全边界是第二段 HMAC）。请求体
  `{"payload":"uid=1&exp=…","timestamp":"1760000100","signature":"<64 位小写 hex>","kid":0}`，
  待签串为 `payload + "\n" + timestamp 原文`，密钥为 `kid mod 槽位数` 对应的
  `DSP_EDGE_TOKENS` 条目。判定顺序：字段齐全 → `kid ∈ [0, 2^53-1]` → 时间窗
  （`DSP_EDGE_CALLBACK_WINDOW_SECONDS`）→ 签名形态 → 第二段签名（常量时间比较）→
  载荷结构（`uid ≤ 2^53-1`、`exp < 10^11`）→ 过期容差
  （`DSP_EDGE_TICKET_TOLERANCE_SECONDS`）→ 业务判定。200 空体放行；任一不通过
  403 + `{"message":"<拒因>"}`；两者都带 `Cache-Control: no-store`。Content-Type
  不是 `application/json`、请求体不是合法 JSON 同样 403。

### 受保护端点的拒绝口径（对齐 Java 网关）

| 请求 | 状态码 | 响应体 | `WWW-Authenticate` |
| --- | --- | --- | --- |
| 无 `Authorization` 头访问 `/api/**` | 401 | 空 | `Bearer` |
| 无 `Authorization` 头访问其余受保护路径（`/system/**` 等） | 403 | 空 | 无 |
| `Authorization` 头存在但令牌无效 / 过期 / 已吊销 | 401 | 空 | `Bearer error="invalid_token", error_description="Invalid or expired token", error_uri="https://tools.ietf.org/html/rfc6750#section-3.1"` |
| 令牌有效但角色低于端点门槛 | 403 | 空 | 无 |

这些都是**空体、无 `Content-Type`** 的响应（Java `response.setComplete()` 形态），
与业务层的 `DomainError::BadRequest` / `Forbidden`（400 / 403 + R 包装）不同。
前两行分别来自 Java 的资源服务器入口点（`/api/**` 的 `.authenticated()`，在网关
过滤器之前执行）与网关 `TokenConvertFilter`；无效令牌的文案固定，不回显内部
解码细节。

> 与 Java 的有意差异：Java 网关对受保护路径上的 `Basic` 头直接放行
> （`TokenConvertFilter` 的 `token.contains("Basic")`）；本仓库一律要求有效 Bearer。

角色门槛对齐 Java 网关 `SecurityFilter` 的 sort 比较（角色数值越小权限越高）与
**线上 Nacos** `authorities-filter` 配置：

- **MAP_USER 及以上（`ExtractMapUser`，角色 ≤ 4）**：`/system/role/list`、
  `/system/user/info/**`、`/system/user/update`、
  `/system/user/update_password`、`/system/archive/**`、`/api/history/get/**`。
  VISITOR（角色 5）与匿名 `client_credentials` 令牌均返回空体 403；因前端对
  任何 401/403 都会登出，角色 5 的登录用户访问这些路径会被登出（与 Java 一致）。
- **MAP_MANAGER 及以上（`ExtractManager`，角色 ≤ 1）**：基础数据写操作、公告
  增删改（按线上 Nacos 配置放行；仓库内 Java `bootstrap.yml` 漂移且漏了
  `/api/notice/**`）以及 `POST /system/user/info/userList`（相对 Java 网关的
  任意登录用户放行做了更安全的有意收紧）。

### `/oauth/token` 的客户端鉴权

`/oauth/token` 上任意 HTTP 方法的请求都先校验 **OAuth 客户端**凭据，对照
`oauth_client_details` 表（Java `clients.withClientDetails(...)`），鉴权通过
后再检查 HTTP 方法——未携带凭据的非允许方法（如 `DELETE /oauth/token`）因此
返回与 `POST` 相同的 401 Basic challenge，认证通过后的非允许方法才返回 405
（`Method Not Allowed`）并附带 `Allow: GET, POST`。凭据可经两种通道携
带，优先级同 Java：

1. 请求参数 `client_id` / `client_secret`（query、`application/x-www-form-urlencoded`
   或 multipart 表单；Java `allowFormAuthenticationForClients()`）——带了
   `client_id` 就只走这条通道，参数鉴权失败不再回退到 Basic；
1. `Authorization: Basic base64(client_id:client_secret)`（管理前端的登录与刷新
   都用它）。

`Authorization` 是 `Bearer` 时先过资源服务器：令牌无效返回网关式 401（空体，
`WWW-Authenticate: Bearer error="invalid_token", …`）；令牌有效也不当作客户端
凭据，客户端鉴权照常执行。

密钥按 Spring 委托式 `PasswordEncoder` 校验：支持 `{noop}` 与 `{bcrypt}`
（`$2a$` / `$2b$` / `$2y$`）；无前缀或其它前缀一律判为无效客户端。
`authorized_grant_types` 不含所请求的 grant、或根本未配置时，一律返回 400
`unauthorized_client`。查询失败（表缺失、连接故障）一律拒绝签发（fail-closed）。

| 情形 | 状态码 | 响应体 |
| --- | --- | --- |
| 未携带客户端凭据 | 401 | Spring Boot 默认错误体 `{"timestamp","status":401,"error":"Unauthorized","message":"","path":"/oauth/token"}`，另带 `WWW-Authenticate: Basic realm="oauth2/client"` |
| Basic 头解不出 | 401 | 同上（Spring 丢弃该头，由入口点应答） |
| Basic 通道：客户端不存在 / 密钥错误 | 302 | 空体、`Location: http://<Host>/login`，保留 `WWW-Authenticate: Basic realm="oauth2/client"`（Spring 表单登录失败处理器） |
| 请求参数通道：`client_id` 不存在 | 401 | `{"error":"unauthorized","error_description":"客户端不存在"}`，另带 `WWW-Authenticate: Form realm="oauth2/client", error="unauthorized", error_description="客户端不存在"` |
| 请求参数通道：密钥错误 | 401 | `{"error":"invalid_client","error_description":"Bad client credentials"}`，另带 `WWW-Authenticate: Form realm="oauth2/client", error="invalid_client", error_description="Bad client credentials"` |
| 缺少 `grant_type`（含把表单字段放进 JSON 体的情况） | 400 | `{"error":"invalid_request","error_description":"Missing grant type"}` |
| 不支持的 grant | 400 | `{"error":"unsupported_grant_type","error_description":"Unsupported grant type: <grant>"}` |
| 请求的 `scope` 超出客户端登记范围 | 400 | `{"error":"invalid_scope","error_description":"Invalid scope: <未登记项>","scope":"<客户端登记值>"}` |
| 客户端未获授权使用该 grant | 400 | `{"error":"unauthorized_client","error_description":"Unauthorized grant type: <grant>"}` |
| `password` grant 缺 `username`（或为空） | 401 | `{"error":"unauthorized","error_description":"Source bean must be not null."}`，另带同一份摘要的 `Bearer error=…` challenge |
| `password` grant：用户不存在 / 口令错误 | 400 | `{"error":"invalid_grant","error_description":"Bad credentials"}` |
| `refresh_token` grant：缺 token / 无法解析 | 401 | `{"error":"invalid_token","error_description":"Cannot convert access token to JSON"}`，另带同一份摘要的 challenge |

参数取值同 Servlet 容器：query 优先、其次表单体（urlencoded 或 multipart），
同名参数取第一个。`/oauth/token` 的 **POST** 应答（令牌 JSON 与 OAuth2 错误体）
以 `Content-Length` 定长分帧，GET 应答与 Spring Boot 默认错误体仍是 chunked——
与 Java 实测的拆分一致。令牌端点的成功响应带 `Cache-Control: no-store`、
`Pragma: no-cache` 与 `Content-Type: application/json;charset=UTF-8`，不带
`Expires`；每个 OAuth2 错误体同样带 no-store 两件。JSON 体**不**被当作参数源
（与 Java 的 `request.getParameter` 一致）：前端的 refresh 把参数放在 query 里，
不受影响。

客户端行的部署方式见 `deploy/README.md`；本地 / CI 用
`scripts/seed_oauth_client.py` 播种假凭据。登录与刷新响应里的 `userRoles` 是
Java `RoleEnum` 的 code（`ADMIN` / `MAP_MANAGER` / `MAP_BETA` / `MAP_PUNCTUATE` /
`MAP_USER` / `VISITOR`），前端按它查权限掩码。
