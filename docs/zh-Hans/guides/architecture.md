# 架构概览

> [← 返回索引](../README.md) · 构建请见 [构建指南](./building.md)

本项目是一个 `axum` + `sea-orm` 的单体后端，按四个 Cargo 包自底向上分层。依赖
方向严格单向：`router → functions → database → utils`，任何反向引用都会在编译
期被发现。

## 四包分层

| 包 | 职责 | 关键内容 |
| --- | --- | --- |
| `utils` | 通用基础 | DTO/VO 类型（`src/types/`、`src/models/`）、`SafeEntityTrait` 宏、JWT、`CommonResponse` 包装 |
| `database` | 数据访问 | sea-orm 实体，按域组织于 `src/models/<domain>/`，全局 `DB_CONN` 连接池 |
| `migration` | 数据库迁移 | 独立 `sea-orm-migration` 包（`_migration`，依赖 `database`），维护建表与增量迁移 |
| `functions` | 业务逻辑 | `src/functions/api/<domain>.rs` 提供 `do_*` 异步函数，编排实体读写与缓存 |
| `router` | 接入层 | axum 路由 `src/routes/api/<domain>/`、中间件（鉴权、IP 提取、User-Agent 提取）、二进制 `_router` |

## 请求流

```text
HTTP 请求
  │
  ▼
axum Router（tower 中间件链：tracing / CORS / ExtractAuthInfo）
  │
  ▼
路由处理函数  packages/router/src/routes/api/<domain>/<op>.rs
  │   提取 ExtractAuthInfo + Json/Path
  ▼
业务函数      packages/functions/src/functions/api/<domain>.rs :: do_*
  │   编排校验、缓存查询、实体读写
  ▼
SafeEntityTrait  packages/utils/src/db_operations.rs
  │   find_safety / update_safety / delete_safety（软删除 + 乐观锁）
  ▼
sea-orm ─► PostgreSQL（数据 + 令牌会话）      moka（进程内缓存）      minio（对象存储）
```

对应的 mermaid 图：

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

所有内容域实体通过 `impl_safe_operation!` 宏（`packages/utils/src/db_operations.rs`）
获得安全操作：`find_safety`（过滤 `del_flag=false`）、`update_safety`（带
`version` 乐观锁，`WHERE version = last_version` 并自增）、
`update_safety_strict`（同一语句直接执行，把 0 行结果转成领域错误——更新型
handler 用它把并发冲突暴露给客户端，删除按 id 仍保持容忍：0 行=已删除）、
`delete_safety`（置 `del_flag=true` 软删除）与 `restore_safety`（反向恢复
`del_flag=false`，用于重新提交已删除的关联）。`update_safety` 生成的 UPDATE
刻意不带 `del_flag`（避免整行写回误复活已软删记录），因此软删除必须走
`delete_safety`，复活必须走 `restore_safety`。宏还把
`ActiveModelBehavior::before_delete` 改为直接报错，从而在运行期禁止硬删除。
这套模式是 Rust 侧对 Java 侧 `BaseEntity` + MyBatis-Plus 逻辑删除/乐观锁的对齐实现。

## 会话存储与 MinIO 集成点

- **会话存储**（`token_store`，`SESSION_STORE`）：每个 access / refresh 令牌（`jti`）的服务端状态。每次鉴权都要求 jti 仍在存储里，缺失即已吊销（登出 / 踢人 / 改密 / 刷新轮换）；存储无法应答时，`required` 的实现直接拒绝。同一个 `TokenStore` 端口有两个实现：`pg`（默认；Kirino 的 PostgreSQL 会话 + 单次凭证存储，走业务连接池，表 `rbac_sessions` / `kirino_subject_versions` / `oauth_refresh_tokens` 由迁移建好；重启不丢会话，多副本一致，恒 fail-closed）、`memory`（单进程参考实现，仅测试）。

- **进程内缓存（不需要 Redis）**：登录 / IP 限流是有界的进程内固定窗口计数；BinaryMD5 档案页缓存在 moka 里，键中带 epoch 计数（`invalidate_all` 推进 epoch，见 [BinaryMD5 归档导出](../designs/binarymd5-archive-export.md)）。`packages/functions/src/functions/api/cache.rs` 暴露按域的缓存刷新端点（area、item、marker、`icon_tag`、notice 等），`router/src/routes/api/cache/` 对应路由。多副本部署下限流与缓存按副本独立。

- **MinIO**：`router/src/routes/api/res/upload.rs` 处理资源上传（图标、图片等）。

`bz2doc` 桶已预置，规划中用于 BinaryMD5 归档存储。

- **归档导出（`*_doc`）**：`item_doc` / `marker_doc` / `marker_link_doc` / `icon_doc` / `tag_doc` 端点从
  PostgreSQL 实时生成 GZIP 压缩的 JSON 数据，以压缩字节的 MD5 为键供客户端
  增量同步（对应 Java 侧 BinaryMD5 压缩归档管线）。

本地默认地址为 `127.0.0.1:5432`（Postgres，会话表也在这个 schema 里）；MinIO
保持默认 `http://localhost:9000`——配套的 `docker-compose` 栈见 `dev.compose.yml`。

## 配置开关

布尔环境开关由同一张真值表解析（`packages/utils/src/env_flags.rs`）。默认关闭的
开关（`SKIP_ACCESS_POLICY`、`JWT_ACCEPT_HS256`、`TRUST_PROXY_HEADERS`）只有
`1` / `true` / `yes` / `on`（去首尾空白、大小写不敏感）才开启；默认开启的
`WS_AUTH_REQUIRED` 只有 `0` / `false` / `no` / `off` 才关闭。其余写法一律保持默认
——`TRUST_PROXY_HEADERS=False` 不会静默信任可伪造的请求头，`WS_AUTH_REQUIRED=No`
不会静默跳过握手校验。

`TRUST_PROXY_HEADERS` 开启后依次从 `X-Real-IP`、`X-Forwarded-For` 取客户端地址；
不是 IP 地址的值被忽略并试下一个候选，都不可用则回退连接地址。

图片地址改写（`ICON_PROXY_BASE`；触发 host 来自 `ICON_PROXY_HOSTS`，默认为旧开发期
MinIO 图床）位于 `functions/src/functions/api/mod.rs`，只在
构建响应时施加——图标列表 / 单个 VO、`icon_doc` 与 `tag_doc` 档案、标签单个 / 列表
VO、上传返回的 `fileUrl`——从不改写库里的值，并且幂等：已经是 `/cdn/img-proxy`
形态的地址先解回源站再包裹，重复提交代理地址不会再嵌套一层。
