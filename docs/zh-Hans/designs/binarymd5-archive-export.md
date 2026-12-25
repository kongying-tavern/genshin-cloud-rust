<!-- markdownlint-disable MD033 MD041 -->

# BinaryMD5 归档导出管线

> [← 设计文档索引](./README.md) · 相关：[隐藏/特殊标记](./hidden-and-special-flags.md)

本文解释 Rust 后端的 `*_doc` 端点家族——为什么客户端冷启动要下载一大坨压缩
字节流、为什么要按 MD5 寻址、为什么 marker 的正式组要按 `id / 3000` 切页，以及
这套管线在 Rust 侧当前的对齐状态。源码位置：

- 公共压缩工具：`packages/functions/src/functions/api/binary_doc.rs`
- marker 归档：`packages/functions/src/functions/api/marker_doc.rs`
- 物品归档：`packages/functions/src/functions/api/item_doc.rs`
- 点位关联归档：`packages/functions/src/functions/api/marker_link_doc.rs`
- 图标 / 标签归档：`packages/functions/src/functions/api/icon_doc.rs` / `tag_doc.rs`

## 1. 为什么存在：冷启动的全量拉取问题

打开空荧酒馆地图客户端的瞬间，前端要拿到**全服所有点位、所有物品、所有点位关联**
才能渲染地图。这不是几十条数据——一个成熟版本的原神地图，光 marker（神瞳、宝箱、
奇馈宝箱、采集物、地笼、解谜机关……）就有数千上万个 POI，遍布蒙德、璃月、稻妻、
须弥、枫丹、纳塔、至冬等所有地区。逐条 JSON-over-HTTP 拉取（哪怕每页 100 条）
意味着几十上百个串行请求，首屏会卡到不可用。

所以后端提供的是 **GZIP 压缩的整体 JSON blob**：把一整组实体序列化成 JSON、压成
gzip、以压缩后字节的 MD5 作为键来寻址。客户端只需先拉一份「MD5 清单」（很小的
JSON 数组），比对本地已缓存的 MD5，**只下载发生变化的页**。这在三个层面受益：

- **压缩**：点位数据高度重复（坐标格式、物品 ID、图标 ID 都是小整数或短串），gzip

后体积通常能压到原 JSON 的 10%~20%，移动端流量友好；

- **增量**：MD5 内容寻址让客户端天然支持「只取变更页」——绝大多数冷启动其实是

热启动，本地 MD5 命中后一个字节都不用下；

- **幂等**：相同数据算出的 MD5 永远一致，CDN / 对象存储可直接按 MD5 键长缓存。

这对应 Java 侧的 `CompressUtils` + `DigestUtils` + Caffeine 缓存管线，是社区地图
工具冷启动性能的关键基础设施。

## 2. 压缩管线：序列化 → GZIP → MD5

核心三步在 `binary_doc.rs::serialize_compress_md5` 里，和 Java `CompressUtils`
严格对齐：

```rust
// 1. 序列化为 JSON（UTF-8 字节）
let json = serde_json::to_vec(data)?;
// 2. GZIP 压缩
let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
encoder.write_all(&json)?;
let compressed = encoder.finish()?;
// 3. 对【压缩后字节】算 MD5（小写 hex，32 字符）
let digest = md5::compute(&compressed);
let md5_hex = format!("{:x}", digest);
```

一个常被忽视但很关键的点：**MD5 是对压缩后字节算的，不是对原始 JSON 算的**。
这意味着 MD5 同时是「内容指纹」和「压缩产物」的键——客户端拿到 `list_page_bin/{md5}`
返回的字节流，可以直接 GZIP 解压得到原始 JSON，无需额外元数据。

## 3. 切页策略：按 hidden_flag 分组，marker 正式组再按 id/3000 分页

不同域的切页策略不同，但都围绕同一个目标：**让客户端能用最少的请求拿到最细粒度
的增量**。

### 3.1 marker（点位）——最复杂

marker 是数据量最大的域，切页策略在 `marker_doc.rs`：

1. 查所有未软删且至少有一条有效物品关联的点位（按 `id` 升序；每个点位的
   `itemList` 按 `itemId` 升序，对齐 Java `MarkerDaoImpl.getMarkerVoGroups`；
   `list_markers` 与差异快照保持各自原有的排序语义）；
1. **按生效 `hidden_flag` 分组**（经物品 / 地区两级 flag 覆盖后的分组键，
   `BTreeMap` 升序）——可见性隔离是第一优先级，详见
   [标记文档](./hidden-and-special-flags.md)。普通玩家只下 `Visible` 与
   `Suprise` 组，测试服玩家才下 `Beta` 组（Java 因 `CacheSplitterEnum` 的
   `TEST` / `BETA` 枚举名缺口静默丢弃了 `Beta` 分组；Rust 刻意导出 `Beta`
   分页，并按角色可见性仅对 `ADMIN` / `MAP_BETA` 下发）；
1. **正式组（`hidden_flag = Visible = 0`）再按 `id / 3000` 切页**——每个点位 id 落在
   `[0,3000)`、`[3000,6000)`、`[6000,9000)` … 哪个区间，就属于哪一页；
1. **其他 flag 组不切页**，整组一个 MD5（这些组数据量小，没必要切）；
1. 每页各自走「序列化 → GZIP → MD5」。

为什么正式组要按 `id / 3000` 切、而不是按个数等分？因为 id 是**稳定**的：一个点位
拿到 id 后永远属于同一页，新增点位只会在末尾产生新页或填入当前末页，**已存在的页
的 MD5 不会因为别处新增而漂移**。如果改成「每 3000 个一刀」的顺序等分，那么中间
插入一个点就会让后续所有页边界移动、MD5 全变，客户端的增量同步就退化成全量重下。
按 id 哈希到固定页是内容寻址缓存的标准技巧。

### 3.2 为什么是 3000

`MARKER_PAGE_SIZE = 3000`（`marker_doc.rs`）是在**页数（请求次数）**和**单页下载量**
之间取的平衡：

- 太小（比如 300）：页数太多，客户端首屏要发几十上百个请求，握手开销和尾延迟叠加；
- 太大（比如 30000）：单页 gzip blob 几 MB，任意一个点位的改动都让整页 MD5 变、

客户端要重下一大坨，增量失效。

3000 大致对应「单页 gzip 后几百 KB、全服 marker 几页到十几页」这个甜区。这个数和
Java 侧 `refreshMarkerBinaryList` 完全一致，**改它会同时动到前端增量同步协议**，
不是能随便调的参数。

### 3.3 item（物品）——按 flag 分组，不切页

`item_doc.rs`：物品数量远少于 marker，**按两级地区覆盖后的生效 `hidden_flag`
分组，每组就是一个页**（index 0），组内不再切。每页内 `typeIdList` 按
`typeId` 升序，`count` 只累加可被本组 flag 覆盖的桶（对齐 Java
`ItemDaoImpl.getItemVoGroups`）。与 `marker_doc` 一样，Rust 导出 `Beta`
分页，不复刻 Java `CacheSplitterEnum` 的枚举名缺口。

### 3.4 MarkerLinkage、icon 与 Tag——单 blob，不分页

`marker_link_doc.rs` 是**单 blob 变体**：整个数据集一个 MD5，不按 flag 分、不切页。
它还提供两个视图：

- `all_list_bin`：`{groupId: [MarkerLinkageVo]}`（已做 reverse 与路径坐标回填）；
- `all_graph_bin`：`{groupId: GraphVo{relations, relRefs, pathRefs}}`，服务端
  预计算好连线图供客户端渲染。关系 ID 使用全响应确定且全局唯一的 `c{seq}`
  计数器（Java 经 `AccumulatorCache.newId()` 为每条分配随机 UUID），保证同一份
  数据多次导出的 MD5 稳定。

`icon_doc.rs`（图标归档）与 `tag_doc.rs`（图标标签归档）同样是单 blob。其中
`icon_doc` 输出 Java `IconVo` 完整的 11 个字段（`version` / `id` /
`creatorId` / `createTime` / `updaterId` / `updateTime` / `tag` /
`typeIdList` / `url` / `urlVariants` / `description`，不再输出遗留 `name`）。
这几类数据量小且整体性强，所以一个 MD5 搞定。

## 4. 每域两个端点：MD5 清单 + 字节流

每个归档域对外暴露**成对的两个端点**，构成客户端增量同步协议：

| 端点 | 返回 | 用途 |
| --- | --- | --- |
| `list_page_bin_md5` | `[{ md5, time }]` 数组 | 客户端比对本地缓存，找出哪些页变了 |
| `list_page_bin/{md5}` | `application/octet-stream` 原始 gzip 字节 | 只下载变更页 |

`BinaryMd5Vo`（`binary_doc.rs`）的 `time` 字段是这一批页的生成时间戳（毫秒），
供客户端排序 / 展示「数据更新于」。客户端的同步流程：

```text
1. GET /marker_doc/list_page_bin_md5        →  [{md5:"a1b2..",time}, {md5:"c3d4..",time}, ...]
2. 比对本地 IndexedDB / 磁盘里缓存的 MD5 集合
3. 对每个本地没有 / 不一致的 md5：
       GET /marker_doc/list_page_bin/a1b2..  →  gzip 字节流
4. 解压、合并进本地数据集，更新 MD5 索引
```

marker 因为分了 flag 组 + id 页，清单里有多个 MD5；item 按 flag 组，每组一个；
`MarkerLinkage` / icon / Tag 等单 blob 域清单里只有一个 MD5（端点用 `all_bin` /
`all_list_bin` 等命名而非 `list_page_bin`，以示区别）。

## 5. Java vs Rust：缓存层的实现差异

Java 侧用 **Caffeine 的 `neverRefreshCacheManager`**：一旦某页的压缩字节算出来，
就以 MD5 为键缓存进 Caffeine，**永不主动失效**（数据变更靠显式调 cache 刷新端点
驱逐）。这样 `list_page_bin/{md5}` 命中的是内存里现成的字节流，零计算开销。

Rust 侧已在 `binary_doc.rs` 落地**双层缓存**，语义与 Java 对齐并扩展了跨副本能力：

- **进程内 moka 缓存**：页级 `BIN_CACHE`（容量 10000）缓存单页压缩字节；结果级

`RESULT_CACHE`（容量 64）缓存整个域的页集合，保证 `list_page_bin_md5` 热命中时
**零数据库查询**，不必重新全表扫描；

- **结果级缓存**：域页集合缓存在第二个 moka 缓存里（TTL 与页缓存一致，均为

3600s），`list_page_bin_md5` 热命中时无需重扫数据库；

- **epoch 版本化失效**：数据写入后由 `cache.rs` 的域刷新端点触发（见

[架构概览](../guides/architecture.md#会话存储与-minio-集成点)）：刷新时推进进程内的
epoch 计数（`binary_doc::cache_epoch`），它是每个缓存键的一部分，旧拷贝立即不可达，
无需逐键扫描删除。缓存按进程隔离（后端不需要 Redis）：多副本部署下每个副本各一份。

与 Java 的差异：Rust 缓存带 TTL（1 小时）兜底，防止刷新端点漏调时数据无限期陈旧；
Caffeine 则是纯单实例的进程内缓存、写入后只在刷新任务里整体重建。

## 6. 与 hidden_flag 的耦合（重要）

切页策略把 `hidden_flag` 当成第一级分组键，意味着**可见性过滤下沉到了归档层**：
普通玩家客户端根本不会看到 `Hidden`/`Beta`/`Suprise` 组的 MD5（前端按
`userDataLevel` 请求头只拉自己有权的那几组）。这是防剧透和测试服隔离的物理隔离——
不只是查询时过滤，而是连数据分片都不下发。详见
[隐藏/特殊标记文档](./hidden-and-special-flags.md#2-hidden_flag数据级可见性过滤)。

## 7. 与 Java 实现的对齐

| Java（`genshin-map-cloud`） | Rust |
| --- | --- |
| `CompressUtils` + `DigestUtils.md5` | `binary_doc::serialize_compress_md5` |
| `MarkerDaoImpl.refreshMarkerBinaryList` | `marker_doc::do_list_page_bin_md5` / `do_list_page_bin` |
| `ItemDaoImpl.refreshItemBinaryList` | `item_doc::do_list_page_bin_md5` / `do_list_page_bin` |
| `MarkerLinkageDocController` | `marker_link_doc::do_all_list_bin_md5` 等 |
| Caffeine `neverRefreshCacheManager` | moka 进程内页缓存 + 结果缓存（TTL 3600s，epoch 版本化失效，见[第 5 节](#5-java-vs-rust缓存层的实现差异)） |
| `BinaryMD5Vo { md5, time }` | `BinaryMd5Vo { md5, time }`（`serde camelCase`） |

切页边界（`id / 3000`）、flag 分组顺序与 JSON 键字母序对齐 Java，但压缩字节与
MD5 数值**不与 Java 一致**（Rust 显式输出 `"field": null` 而 Java 的
`JsonUtils.defaultWriteFeatures` 省略 null 键，且 GZIP 实现与时间戳格式不同；
同时 Rust 导出 Java 因 `CacheSplitterEnum` 缺口丢掉的 `Beta` 分页）。因此
MD5 仅在同一实现内稳定，不得跨后端复用为缓存键；前端按各自后端返回的 MD5 清单
增量同步即可，无需感知后端语言切换。

## 8. 已知简化与后续待办

- **冷启动的计算成本**：moka 双层缓存保证了热命中零数据库查询，但缓存

全冷（或 TTL 过期后的首个请求）时仍要全表扫描 + 全量压缩。可考虑把
「MD5 → 压缩字节」的映射在数据写入时就预算好落库，避免读时计算。

- **其他域的缓存刷新端点**：area / `item_common` / `icon_tag` / notice 尚无进程内

缓存层，`cache.rs` 中对应刷新端点目前是 no-op，待这些域引入缓存后接线。
