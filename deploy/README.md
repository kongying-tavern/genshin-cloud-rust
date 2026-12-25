# 线上试部署说明（后端）

## 一、镜像（GitHub Actions 自动构建）

- 仓库：`ghcr.io/kongying-tavern/genshin-cloud-rust`
- master push → 自动构建并推送 `latest` + `sha-<短哈希>`
- 打 tag（`git tag v1.2.3 && git push --tags`）→ 额外推送 `1.2.3` / `1.2` / `1` / `latest`
- PR 只构建不推送
- 镜像内含 `_router`（服务进程）与 `_migration`（schema 迁移 CLI，默认 `status` 只读）
- 发布 GitHub Release（推 `v*` tag）后可自动部署到目标机器：见第七节

## 二、部署（目标服务器）

```bash
# 1. 准备（首次）
git clone https://github.com/langyo/genshin-cloud-rust.git   # 或仅拷贝 deploy/ 目录
cd deploy
cp .env.example .env
# 编辑 .env：DB_* / MINIO_* / JWT_SECRET / HOST_PORT 必填
# 注意：deploy.sh 不跑数据库迁移；全新库请先按第五节建表并写入 OAuth 客户端行

# 2. 部署（默认 latest）
./deploy.sh

# 3. 回滚到指定构建
./deploy.sh sha-abc1234

# 4. 运维
docker compose ps
docker compose logs -f gcs-backend
docker compose restart gcs-backend
```

> `deploy.sh` 在服务健康后会把本次部署的 tag 写回 `.env` 的 `IMAGE_TAG`（已有则替换，
> 没有则追加）。后续任何 `docker compose up -d`（或容器被重建）都固定在该版本，
> 不会静默回退到 `:latest`；换版本仍用 `./deploy.sh <tag>`。
> `docker-compose.yml` 为 `gcs-backend` 设置了 `ulimits.nofile = 65536`（容器默认
> soft limit 只有 1024，低于全局 WebSocket 连接上限 2048）。首次升级到含此项的
> compose 后需**重建**容器才生效：`./deploy.sh <tag> --force`，然后用
> `docker exec gcs-backend sh -c 'ulimit -n'` 确认输出 65536。

### 多行 PEM 变量（`JWT_RSA_PRIVATE_KEY_PEM` / `JWT_RSA_VERIFY_KEYS`）

compose 的 `env_file` **不支持跨行的值**：写在 `.env` 里的 PEM 必须是单行，
把换行写成字面的 `\n`（两个字符）。后端读取这两个变量时会自己把 `\n` 解码回
真换行（`packages/utils/src/jwt.rs` 的 `decode_pem_escapes`），所以单行写法
直接可用：

```bash
# .env（单行，反斜杠 n 是字面量）
JWT_RSA_PRIVATE_KEY_PEM=-----BEGIN PRIVATE KEY-----\nMIIEv...\n-----END PRIVATE KEY-----
```

`JWT_RSA_VERIFY_KEYS` 的每个条目同样适用；真正的多行 PEM 会原样通过。
不需要额外的入口脚本或镜像改造。

**历史坑**：在解码落地之前，单行写法会让后端拿到 `\n` 字面量而不是换行，
解析失败后**静默回退 HS256**（日志出现 `failed to parse RSA private key PEM
... falling back to HS256`，JWKS 退化成 `{"keys":[]}`）。这种状态不会让任何
请求失败，所以很难被注意到。现在启动期会校验 RSA 私钥与 verify keys，非法
PEM 直接启动失败（fail-fast），不会再进入静默降级状态。

**验证方法**：`curl -s localhost:$HOST_PORT/.well-known/jwks.json` 至少要
看到 `genshin-cloud-rsa-v1` 一把钥匙；`{"keys":[]}` 说明私钥没被解析。

## 三、nginx 反代（可选，域名访问）

```nginx
server {
    listen 443 ssl;
    server_name map.example.com;
    # ... ssl 配置 ...

    # /metrics 在应用侧已只放行部署网络来源（公网得到裸 404），这里再加一道
    # 反代层 deny，避免公网请求进入应用（round-9 P3 纵深防御）。
    location = /metrics {
        allow 127.0.0.1;
        allow 10.0.0.0/8;
        allow 172.16.0.0/12;
        allow 192.168.0.0/16;
        deny all;
        proxy_pass http://127.0.0.1:8101;
    }

    location / {
        proxy_pass http://127.0.0.1:8101;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto $scheme;
        # WebSocket 升级（公告/点位实时推送）
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_read_timeout 60s;
    }
}
```

> 使用 nginx 反代时：`.env` 里 `HOST_PORT=127.0.0.1:8101`，并开启 `TRUST_PROXY_HEADERS=true`（否则 `access_policy` 的 IP 判定会拿到反代地址）。

## 四、健康检查

- 容器 healthcheck：`GET /.well-known/jwks.json` 返回 200 即健康；`deploy.sh`
  用 `docker inspect` 的 `.State.Health.Status` 精确判定 `healthy`（早前用
  `docker ps` 文本里 grep `healthy`，`unhealthy` 也会被匹配到）。
- `GET /metrics`（Prometheus 文本）只接受**部署网络来源**：回环、RFC 1918 私网、
  `100.64/10` 与链路本地。公网请求得到裸 404（与 nginx 拦截同形）；开了
  `TRUST_PROXY_HEADERS=true` 时以代理头里的真实客户端地址判定，因此公网抓取需要
  在反代里放行内网爬虫或直接在内网抓。
- 手动验证：

  ```bash
  curl -s http://127.0.0.1:8101/.well-known/jwks.json
  # /oauth/token 要求 OAuth 客户端凭据（Basic 头），否则一律 401
  curl -s -X POST http://127.0.0.1:8101/oauth/token \
    -u '<your-client-id>:<your-client-secret>' \
    -F grant_type=password -F username=<user> -F password=<pass>
  ```

### 容器加固与 `LOG_DIR`

compose 给两个容器都设了 `read_only: true`、`cap_drop: [ALL]` 与
`no-new-privileges:true`：服务只需要监听端口并访问外部 PG / MinIO，
不需要写根文件系统。副作用是**应用内的文件日志默认写不出来**——未设 `LOG_DIR`
时应用只写 stderr（`docker logs` 可读），这已是默认行为；若要启用 `LOG_DIR`，
先在 compose 里把该目录挂成可写卷（`docker-compose.yml` 里有注释示例），
否则应用会告警并退化为只写 stderr，不会启动失败。

## 五、OAuth 客户端行（全新库必做）

`/oauth/token` 的每一类 grant（登录、刷新、`client_credentials`）都先校验
**OAuth 客户端**凭据，对照 `oauth_client_details` 表（对齐 Java
`clients.withClientDetails(...)`）。与 Java 共用的线上库里这张表已存在、行由
Java 侧维护——此时什么都不用做。表缺失或没有可用客户端行时，**所有登录一律
401**：这是有意的 fail-closed，不是故障。

1. **建表**（仅全新库）：迁移 `m20261129_000001_oauth_client_details` 按 Java
   的 DDL 建 `oauth_client_details`（表已存在时为 no-op）。镜像内自带 `_migration`，
   不需要源码与工具链：

   ```bash
   docker compose run --rm --entrypoint /usr/local/bin/_migration gcs-backend status  # 只读
   docker compose run --rm --entrypoint /usr/local/bin/_migration gcs-backend up      # 应用
   ```

   有源码的机器也可以：

   ```bash
   cargo run -p _migration -- up        # 应用全部待执行迁移
   cargo run --bin init_db -- --check   # 应用迁移 + 列/约束/索引漂移检测（不播种）
   ```

1. **写入客户端行**：`client_id` / `client_secret` 必须与前端构建时的
   `VITE_API_AUTH_USERNAME` / `VITE_API_AUTH_PASSWORD` 一致。密钥按 Spring
   委托式 `PasswordEncoder` 编码，生产建议 `{bcrypt}`：

   ```bash
   # 生成 bcrypt 哈希（$2a$ / $2b$ / $2y$ 均可）
   htpasswd -bnBC 10 "" '<your-client-secret>' | tr -d ':\n'
   ```

   ```sql
   -- 占位值均为示例；请替换成自己的 client_id 与上一步得到的哈希
   INSERT INTO genshin_map.oauth_client_details
     (version, create_time, update_time, del_flag,
      client_id, client_secret, scope, authorized_grant_types, auto_approve)
   VALUES
     (1, now(), now(), false,
      '<your-client-id>', '{bcrypt}<bcrypt-hash-of-your-client-secret>',
      'all', 'client_credentials,password,refresh_token', 'true');
   ```

   `authorized_grant_types` 须包含实际使用的 grant；不在列表里的 grant 返回 400
   `unauthorized_client`。`{noop}<明文>` 也受支持，仅限一次性环境。

1. **上线前自查**（与 Java 共用库时同样建议做）：本后端只认 `{noop}` 与
   `{bcrypt}` 两种前缀，其它前缀（如 `{sha256}`）或无前缀的行会被判为无效
   客户端。下面的查询只看前缀，不输出密钥：

   ```sql
   SELECT client_id,
          CASE WHEN client_secret LIKE '{%}%' THEN split_part(client_secret, '}', 1) || '}'
               ELSE '(no prefix)' END AS scheme,
          authorized_grant_types, del_flag
   FROM genshin_map.oauth_client_details;
   ```

   本地 / CI 环境可以用 `scripts/seed_oauth_client.py` 播种假客户端（`{noop}`
   编码，拒绝写非 loopback 的库）。

## 六、从 Java 后端切换过来时的一次性清理

评分统计（`score_stat`）的日界口径两端不同：Java 取 JVM 默认时区（容器未设
`TZ` 即 UTC），本后端固定按 +08:00。与 Java 共用过同一个库时，库里会残留 Java
写的 `score_stat` 行——本后端再生成时清不掉它们，宽区间查询会重复计数。切换后
做一次清理：

```sql
-- 只读盘点：Java 写的行（本后端写的行 span_start_time 恒为 UTC 16:00:00）
-- 非默认 DB_SCHEMA 时，把下面的 score_stat 换成你的 schema 名
SELECT * FROM score_stat
WHERE scope = 'PUNCTUATE' AND span = 'DAY' AND del_flag = false
  AND extract(hour FROM span_start_time) <> 16;
```

对盘点出的每一行，取它 `span_start_time` 的日期 `K`（Java 的 DAY 桶是
`K 00:00:00Z .. K 23:59:59Z`），按前端的两天窗口 `[K, K+1]` 调一次
`POST /api/score/generate`。该请求的清除窗口是
`[(K-1) 16:00Z, (K+1) 15:59:59Z]`，正好罩住这一行；该日期之后被软删，同一批
数据按 +08:00 重新写桶。不要用「盘点出的日期再加一天」去调——`[K+1, K+2]`
的窗口起点在 Java 行之后，清不掉它。详见文档站的 Java 同步路线图
（2026-12-09 第二波）。

**行数很多时不要逐日调用**：一次切换实测有 12175 行、跨 983 个日期，逐日
调用等于 983 次生成请求。等价且快得多的做法是一次性软删这些行——`generate`
对旧数据的处理就是「打上 `del_flag` 再按 +08:00 重写桶」，所以：

```sql
BEGIN;
UPDATE score_stat SET del_flag = true, update_time = now()
WHERE scope = 'PUNCTUATE' AND span = 'DAY' AND del_flag = false
  AND extract(hour FROM span_start_time) <> 16;
COMMIT;
```

重写按需发生：下一次对该区间的 `generate`（或前端触发的重算）会重建 +08:00
的桶。软删不会动其它 `scope` / `span` 的行。

**别用「离谱的窗口」去试**：`startTime` / `endTime` 超出可表示范围时确实会
饱和（`0001-01-02` / `9999-01-01`）并且不写任何行，但那个窗口会罩住**全库
历史**，服务端要把它扫完——实测在真实数据量上会撞上 60 秒请求超时并回 408。
饱和是「不回落成今天」的保护，不是一次可以随便发的大范围清理。

## 七、自动化部署触发（与 genshin-cloud-env 配合）

发布 GitHub Release（打 `v*` tag）后可以自动部署到目标机器，目标机器只做 `docker pull` + `compose up`，
不编译。部署编排在 [kongying-tavern/genshin-cloud-env](https://github.com/kongying-tavern/genshin-cloud-env)
（`services/api-rust`，与 Java 栈共用 PostgreSQL 与 RustFS；Rust 后端不需要 Redis）：

```text
打 tag / 发布 GitHub Release
   └─ .github/workflows/docker.yml  Build image → GHCR（latest + sha-xxxx / X.Y.Z）
         └─ deploy.yml（workflow_call；仓库变量 DEPLOY_AUTO=true 时串联）
               └─ SSH → 目标机器：cd genshin-cloud-env && git pull --ff-only
                     && tools/deploy-rust/deploy-rust.sh deploy <tag>   # pull → 比对 digest → up -d → 等健康
```

- 手动部署 / 回滚：`gh workflow run deploy.yml -f image_tag=sha-xxxxx`（任意已发布 tag）；
  外部系统可用 `repository_dispatch`（type `image-published`，`client_payload.image_tag`）。
- 所需 secrets（放在 GitHub Environment `production`；资源到位后填入，缺任一项工作流
  直接报错退出，不会半途部署）：

| Secret | 用途 |
| --- | --- |
| `DEPLOY_HOST` / `DEPLOY_USER` / `DEPLOY_PORT` | SSH 目标（端口缺省 22） |
| `DEPLOY_SSH_KEY` | 私钥（目标机器 `authorized_keys` 已含公钥） |
| `DEPLOY_SSH_KNOWN_HOSTS` | 可选；缺省首次连接 accept-new（TOFU），正式环境请配置 |
| `DEPLOY_ENV_DIR` | genshin-cloud-env 在目标机器上的路径 |

- 仓库变量：`DEPLOY_AUTO=true` 开启 tag 推送（Release）自动串联；master 推送只发镜像不上线；`DEPLOY_ALLOW_FORK=true` 允许 fork
  执行部署（默认只允许官方仓库，fork 上 build 本就跳过）。
- 目标机器前提：Linux + Docker + Compose v2、能访问 `ghcr.io`（防火墙后需给守护进程
  配代理；镜像是公开包，无需登录）、`.env` 已按 genshin-cloud-env 的 `.env.example` 填好。
- 迁移**不**随发版自动跑：schema 变更走部署仓库的 `cargo make app-rust-migrate`（先
  `pg_dump`）。镜像内带 `_migration` 二进制，`status` 子命令只读，也可在本编排里直接用：

```bash
docker compose run --rm --entrypoint /usr/local/bin/_migration gcs-backend status
```

## 八、当前线上归属

> 发布/生产状态属于维护者义务：每次正式部署或环境交接后在此登记；「未定」即状态未定，由维护者填写。

| 环境 | 域名 / 镜像 tag | 维护者 | 状态 |
| --- | --- | --- | --- |
| 线上生产 | 未定（由维护者填写） | 未定（由维护者填写） | 未定 |
| 预发布 / 测试 | 未定（由维护者填写） | 未定（由维护者填写） | 未定 |
