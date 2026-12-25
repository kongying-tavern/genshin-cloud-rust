# API Reference

This is an overview of the HTTP surface the router exposes, grouped by
purpose. Every domain below is a direct Rust port of the corresponding Java
controller in `genshin-map-cloud`; the request/response shapes match so
the existing front-end works against either backend. For exact route paths
and payload fields, read the relevant module under
`packages/router/src/routes/`.

All `/api/*` routes run behind the `ExtractAuthInfo` middleware, which parses
the `Authorization: Bearer <jwt>` header into an `AuthInfo` threaded through
every business function. The `/system/*` routes additionally require an
authenticated session (except the public invitation and QQ-registration
endpoints), with the administrative verbs gated one level further by
`ExtractAdmin`. The default body limit is 16 MiB. Server-pushed events
(announcements, cache purges) are broadcast over the `/ws/{userId}`
WebSocket endpoint.

## Map content — the map data the front-end renders

| Domain | Prefix | Purpose |
| --- | --- | --- |
| Area | `/api/area` | Region tree (continents → countries → sub-areas). CRUD plus parent/child traversal. |
| Icon | `/api/icon` | Marker icon assets and their metadata; uploaded images live in MinIO. |
| Icon type | `/api/icon_type` | Classification taxonomy for icons (groups, categories). |
| Item | `/api/item` | In-game items attachable to markers; includes copy and join operations. |
| Item type | `/api/item_type` | Classification taxonomy for items. |
| Item common | `/api/item_common` | Shared/cross-region item definitions reused across areas. |
| Marker | `/api/marker` | The core entity — a single point of interest on the map. |
| Marker link | `/api/marker_link` | Linkages between markers (e.g. "this cave entrance connects to that exit"). |
| Tag | `/api/tag` | Free-form labels applied to markers for grouping. |
| Tag type | `/api/tag_type` | Classification taxonomy for tags. |

## Compressed archive exports — BinaryMD5 bundles

The `*_doc` domains serve GZIP-compressed archives the client downloads to
bootstrap offline. The archives are GZIP-compressed JSON blobs keyed by the
MD5 of the compressed bytes, generated from PostgreSQL on a cache miss and
then held in a two-level in-process moka cache (pages + page sets, epoch-versioned
invalidation).

| Domain | Prefix | Purpose |
| --- | --- | --- |
| Icon doc | `/api/icon_doc` | Single-blob GZIP-compressed icon-archive download (`all_bin`). |
| Item doc | `/api/item_doc` | Paginated GZIP-compressed item-archive download (`list_page_bin`). |
| Marker doc | `/api/marker_doc` | Paginated GZIP-compressed marker-archive download, the protobuf diff snapshot, and the full `list_markers` export (protobuf+gzip). |
| Marker link doc | `/api/marker_link_doc` | Single-blob marker-link archives: flat list and adjacency graph (`all_list_bin` / `all_graph_bin`). |
| Tag doc | `/api/tag_doc` | Single-blob GZIP-compressed tag-archive download (`all_bin`). |

Archive page facts worth knowing when diffing the two backends: the BETA
(hidden-flag 2) group is exported as its own page for roles that may see it
(Java's `CacheSplitterEnum` name gap silently drops it); marker pages ascend
by marker id and each marker's `itemList` ascends by itemId; item pages carry
`typeIdList` ascending by typeId and a `count` that only sums the buckets the
group's flag can cover; the icon blob is the 11-field Java `IconVo` shape
(with `tag`, without the legacy `name`); the linkage graph names its relation
ids `c1`, `c2`, … deterministically and globally uniquely, so the same data
always exports the same MD5. Archive MD5s are stable within one implementation
only — never share them across backends as cache keys.

## Cache invalidation — admin refresh endpoints

The `cache` domain exposes admin-only `DELETE` endpoints (mirroring the Java
`CacheService.clean*` surface) that flush server-side caches so clients
refetch fresh data on their next poll. Each sub-route mirrors a content
domain; today the item / marker / marker-link handlers flush the BinaryMD5
caches (and broadcast a WebSocket purge event), while the remaining
sub-routes are no-ops pending their cache layers. `POST /app/trigger/update`
flushes every BinaryMD5 cache in one shot.

| Domain | Prefix | Purpose |
| --- | --- | --- |
| Cache | `/api/cache/{area,common_item,icon_tag,item,marker,marker_link,notice}` | Admin cache-refresh (DELETE) endpoints per content type. Every call cold-flushes all archive result keys and forces a full recompute, so the whole group (plus `/api/app/trigger/update`) is rate-limited per IP (default 30 requests/minute, `CACHE_CLEAR_RATE_LIMIT_PER_MINUTE`). |

## Community workflow — scoring

| Domain | Prefix | Purpose |
| --- | --- | --- |
| Score | `/api/score` | Per-user contribution scoring (score_stat aggregate). |
| Notice | `/api/notice` | In-app announcements and broadcast messages. |
| History | `/api/history` | Audit history of edits to content entities. |
| Resources | `/api/res` | Resource upload (MinIO, object key = client filePath) and the dedup-existence probe `get`; both require the punctuate role (MAP_PUNCTUATE) or above. |

## System — accounts, devices, invitations, OAuth

Mounted under `/system/*`, these are the administration and account surface.

| Domain | Prefix | Purpose |
| --- | --- | --- |
| User | `/system/user` | Registration (incl. QQ), info, update, password change, kick-out, list. |
| Role | `/system/role` | Role listing for RBAC checks. |
| Device | `/system/device` | Trusted-device management. |
| Invitation | `/system/invitation` | Invitation-code generation, consumption, listing. |
| Archive | `/system/archive` | Per-user save-slot archives (get/put/save/rename/restore/delete). |
| Action log | `/system/action_log` | Audit log of administrative actions. |
| OAuth | `/oauth/token` | OAuth2 token issuance (JWT + JWKS, RS256 or HS256; grants: password, QQ, refresh_token, client_credentials). Every grant first authenticates the OAuth **client** against `oauth_client_details` — see [Authentication](#authentication) below. |

## Authentication

Public endpoints (Java gateway `pass-filter`): `/oauth/token`,
`/.well-known/jwks.json`, `/system/invitation/info`,
`/system/invitation/consume`, `/system/user/register/qq`, `/health`, `/metrics`,
plus `/dsp/verify` while DSP is enabled (next section).

### DSP (Data Shield Protection)

DSP turns "scrape the CDN directly" into "obtain a short-lived ticket first". It is
ported byte-for-byte from Java `site.yuanshen.genshin.core.dsp`, so it coexists with
the Java verifier and the same edge. A non-blank `DSP_SIGNING_SECRET_KEY` enables it;
every `DSP_*` value is validated at startup and any invalid one refuses to start.
Blank = disabled (no cookies, `/dsp/verify` answers 404).

- **Issuance**: on a successful `POST /oauth/token` (password / refresh) whose
  `userRoles` intersect `DSP_ISSUE_ALLOWED_ROLES`, two independent `Set-Cookie`
  headers are appended: `<prefix>Payload=uid=<uid>&exp=<exp>` and
  `<prefix>Sign=<hex>`, where `Sign` is the lowercase-hex
  `HMAC-SHA256(DSP_SIGNING_SECRET_KEY, <Payload value>)`; `Max-Age` equals the ticket
  lifetime (`DSP_SIGNING_EXPIRY_SECONDS`). An issuance failure only logs a warning and
  the login still succeeds; a successful issuance writes a `DSP_ISSUE` action log
  (extraData: `sign` / `exp` / `traceTag`).
- **Verification**: `POST /dsp/verify`, unauthenticated (the second HMAC is the trust
  boundary). Body
  `{"payload":"uid=1&exp=…","timestamp":"1760000100","signature":"<64 lowercase hex>","kid":0}`;
  the signed message is `payload + "\n" + timestamp as written`, keyed by the
  `DSP_EDGE_TOKENS` entry at `kid mod slot count`. Checks run in order: fields present
  → `kid ∈ [0, 2^53-1]` → time window (`DSP_EDGE_CALLBACK_WINDOW_SECONDS`) → signature
  shape → second signature (constant-time compare) → payload shape (`uid ≤ 2^53-1`,
  `exp < 10^11`) → expiry tolerance (`DSP_EDGE_TICKET_TOLERANCE_SECONDS`) → business
  decision. 200 with an empty body accepts; any failure answers 403 +
  `{"message":"<reason>"}`; both carry `Cache-Control: no-store`. A non-`application/json`
  Content-Type or an unparsable body is also 403.

### How protected endpoints reject (Java gateway parity)

| Request | Status | Body | `WWW-Authenticate` |
| --- | --- | --- | --- |
| No `Authorization` header on `/api/**` | 401 | empty | `Bearer` |
| No `Authorization` header on any other protected path (`/system/**`, …) | 403 | empty | none |
| `Authorization` header present but the token is invalid / expired / revoked | 401 | empty | `Bearer error="invalid_token", error_description="Invalid or expired token", error_uri="https://tools.ietf.org/html/rfc6750#section-3.1"` |
| Valid token but the role is below the endpoint's threshold | 403 | empty | none |

All of these carry an **empty body and no `Content-Type`** (the Java
`response.setComplete()` shape), unlike the business-level
`DomainError::BadRequest` / `Forbidden` responses (400 / 403 + R envelope). The
first two rows come from two different Java components: the resource-server
entry point (`.authenticated()` on `/api/**`, which runs before the gateway
filters) and the gateway `TokenConvertFilter`. The invalid-token message is
fixed and never echoes internal decoding details.

> Deliberate deviation: the Java gateway lets a `Basic` header through on
> protected paths (`TokenConvertFilter`'s `token.contains("Basic")`); this
> backend requires a valid bearer on every protected path instead.

Role thresholds mirror the Java gateway `SecurityFilter` sort comparison
(smaller role ordinal = higher privilege) and the **live Nacos**
`authorities-filter` configuration:

- **MAP_USER and above (`ExtractMapUser`, role ≤ 4)**: `/system/role/list`,
  `/system/user/info/**`, `/system/user/update`,
  `/system/user/update_password`, `/system/archive/**`, `/api/history/get/**`.
  Both VISITOR (role 5) accounts and anonymous `client_credentials` tokens
  receive an empty-body 403. Because the frontend logs out on any 401/403, a
  signed-in role-5 user hitting these paths is logged out — identical to Java.
- **MAP_MANAGER and above (`ExtractManager`, role ≤ 1)**: base-data writes,
  notice `add` / `update` / `delete` (following the live Nacos config; the
  in-repo Java `bootstrap.yml` drifted and omits `/api/notice/**`), and
  `POST /system/user/info/userList` (deliberately tightened from Java's
  any-signed-in-user access).

### Client authentication on `/oauth/token`

Every request on `/oauth/token` — regardless of HTTP method — first
authenticates the OAuth **client** against the `oauth_client_details` table
(Java `clients.withClientDetails(...)`), and only checks the HTTP method
afterward. Unauthenticated requests using disallowed methods (e.g.
`DELETE /oauth/token`) therefore receive the same 401 Basic challenge as
`POST`, while authenticated requests with disallowed methods receive 405
(`Method Not Allowed`) with `Allow: GET, POST`. Credentials travel on
two channels, with Java's precedence:

1. request parameters `client_id` / `client_secret` (query,
   `application/x-www-form-urlencoded` or multipart form — Java
   `allowFormAuthenticationForClients()`); a request carrying `client_id`
   is authenticated on this channel only and never falls back to Basic;
1. `Authorization: Basic base64(client_id:client_secret)` (what the admin
   frontend sends for login and refresh).

A request whose `Authorization` scheme is `Bearer` is first checked by the
resource server: an invalid token answers the gateway-shaped 401 (empty body,
`WWW-Authenticate: Bearer error="invalid_token", …`). A valid Bearer token is
not a client credential — the client check still runs.

The secret is verified the way Spring's delegating `PasswordEncoder` does it:
`{noop}` and `{bcrypt}` (`$2a$` / `$2b$` / `$2y$`) are supported; no prefix or
any other prefix is an invalid client. When `authorized_grant_types` does
not list the requested grant — or is not configured at all — the endpoint
answers 400 `unauthorized_client`. A failing lookup (missing table,
connection error) never issues a token (fail closed).

| Case | Status | Body |
| --- | --- | --- |
| No client credentials | 401 | Spring Boot default error body `{"timestamp","status":401,"error":"Unauthorized","message":"","path":"/oauth/token"}` plus `WWW-Authenticate: Basic realm="oauth2/client"` |
| Basic header that does not decode | 401 | same as above (Spring drops the header, the entry point answers) |
| Basic channel: unknown client / wrong secret | 302 | empty body, `Location: http://<Host>/login`, keeps `WWW-Authenticate: Basic realm="oauth2/client"` (Spring form-login failure handler) |
| Request-parameter channel: unknown `client_id` | 401 | `{"error":"unauthorized","error_description":"客户端不存在"}` plus `WWW-Authenticate: Form realm="oauth2/client", error="unauthorized", error_description="客户端不存在"` |
| Request-parameter channel: wrong secret | 401 | `{"error":"invalid_client","error_description":"Bad client credentials"}` plus `WWW-Authenticate: Form realm="oauth2/client", error="invalid_client", error_description="Bad client credentials"` |
| Missing `grant_type` (including form fields sent inside a JSON body) | 400 | `{"error":"invalid_request","error_description":"Missing grant type"}` |
| Unsupported grant | 400 | `{"error":"unsupported_grant_type","error_description":"Unsupported grant type: <grant>"}` |
| Client scope does not cover the requested `scope` | 400 | `{"error":"invalid_scope","error_description":"Invalid scope: <unknown>","scope":"<registered>"}` |
| Client not authorized for that grant | 400 | `{"error":"unauthorized_client","error_description":"Unauthorized grant type: <grant>"}` |
| `password` grant without `username` (or an empty one) | 401 | `{"error":"unauthorized","error_description":"Source bean must be not null."}` plus the matching `Bearer error=…` challenge |
| `password` grant: unknown user or wrong password | 400 | `{"error":"invalid_grant","error_description":"Bad credentials"}` |
| `refresh_token` grant: missing / unparsable token | 401 | `{"error":"invalid_token","error_description":"Cannot convert access token to JSON"}` plus the matching challenge |

Parameter precedence follows the servlet container: query string first, then
the form body (`application/x-www-form-urlencoded` or multipart), first value
wins for repeated names. `/oauth/token` **POST** answers (token JSON and OAuth2
errors) are framed with `Content-Length`; GET answers and the Spring Boot
default error bodies stay chunked — the same split Java shows. Successful
token responses carry `Cache-Control: no-store`, `Pragma: no-cache` and
`Content-Type: application/json;charset=UTF-8`, and no `Expires`; every
OAuth2 error body also carries the no-store pair. A JSON body is **not** a
parameter source (same as Java's `request.getParameter`): the frontend's
refresh sends its parameters in the query string and is unaffected.

How to provision client rows is documented in `deploy/README.md`; local and CI
setups seed fake credentials with `scripts/seed_oauth_client.py`. `userRoles` in
login and refresh responses are the Java `RoleEnum` codes (`ADMIN` /
`MAP_MANAGER` / `MAP_BETA` / `MAP_PUNCTUATE` / `MAP_USER` / `VISITOR`), which
the frontend uses to look up permission masks.

## Observability

Root-mounted, unauthenticated endpoints for probes and Prometheus scrapers:

| Endpoint | Purpose |
| --- | --- |
| `GET /health` | Liveness/readiness probe: `SELECT 1` against Postgres and a ping against the session store (`SESSION_STORE`, reported as `"sessionStore":{"kind":...,"ok":...}`). Unreachable DB → 503 `{"status":"unavailable","db":false,...}`; a session store that is `required` (`pg` always) and unreachable → 503 `{"status":"unavailable",...}`; a non-required store that is unreachable → 200 `{"status":"degraded",...}`. There is no Redis. |
| `GET /metrics` | Prometheus text (`text/plain; version=0.0.4`): request counter `http_requests_total{method,status}` and latency histogram `http_request_duration_seconds{method}`. **Deployment-network sources only** (loopback / RFC 1918 / 100.64/10 / link-local, plus IPv6 loopback / fc00::/7 / fe80::/10); public sources get a bare 404, indistinguishable from nginx blocking the path. |

HTTP access logs are emitted at info level with method, path, status and duration (target `genshin_cloud::access`).

## HTTP framework conventions

The behaviour below is independent of any business domain: the route stack
applies it to every route (`packages/router/src/framework.rs` and
`packages/router/src/routes/mod.rs`), mirroring the wire behaviour the Java
side gets from its Spring Boot 2.3.12 + Spring Security 5.3.9 defaults.

### Response headers

Every response (any status, including 404 / 405 / timeouts) carries the
Spring Security default set:

| Header | Value |
| --- | --- |
| `X-Content-Type-Options` | `nosniff` |
| `X-Frame-Options` | `DENY` |
| `X-XSS-Protection` | gateway-generated responses `1 ; mode=block`; api-core responses `1; mode=block` (whether a space precedes the semicolon depends on the generating component — measured on both Java sides) |
| `Referrer-Policy` | `no-referrer` |
| `Cache-Control` | `no-cache, no-store, max-age=0, must-revalidate` |
| `Pragma` | `no-cache` |
| `Expires` | `0` |

"Gateway-generated" means security-filter 401/403 rejections, unrouted gateway
404s, the Socket.IO gateway 400 and preflight rejections; "api-core" means
responses produced through the router (business handlers, framework rejections,
api-core 404s, `/oauth/token`, automatic `OPTIONS`).

The three no-cache headers are decided as a group: once an endpoint declares
any of `Cache-Control` / `Pragma` / `Expires` itself, none of them is added.
`/oauth/token` therefore keeps its own `Cache-Control: no-store` +
`Pragma: no-cache` without an `Expires`, exactly like Java.

`Vary` mirrors Java's rules: a mere `Origin` request header does not add
`Vary` on mapped endpoints, auth rejections (401/403) or unrouted gateway
404s. CORS preflight responses (answered by the CORS layer with
`Access-Control-Allow-Methods` when `Origin` is present) and api-core 404
responses carry Java's three separate `Vary` header lines (`Origin`,
`Access-Control-Request-Method`, `Access-Control-Request-Headers`);
non-preflight cross-origin responses carry `Vary: origin` only when they
actually emit `Access-Control-Allow-Origin` (e.g. opt-in `CORS_ALLOW_ORIGIN`
or `/cdn`).

The `Date` header and HTTP/1 framing mirror the Java component split:
responses generated by the gateway layer (401/403 security-filter rejections,
unrouted gateway 404s and the Socket.IO gateway 400) carry **no** `Date` and
keep `Content-Length`, while router-produced responses (business handlers,
framework rejections, api-core 404s, `/oauth/token`, `/health`, `/metrics`,
`/cdn`) carry an IMF-fixdate `Date` (e.g. `Tue, 01 Dec 2026 10:55:00 GMT`);
1xx responses (the 101 upgrade of the raw WebSocket endpoint) carry none.
Non-empty JSON responses produced by the router (with any `application/json`
parameters such as `;charset=UTF-8`, excluding 1xx/204/304) omit
`Content-Length` and stream as `Transfer-Encoding: chunked` on HTTP/1, while
gateway-generated JSON and non-JSON bodies (`*_doc` binaries, images and bz2
served by `/cdn`, `/metrics`) keep `Content-Length`; JSON content fetched
through the generic `/cdn` proxy is framed like any other JSON.

`Allow` is emitted only on **405** responses (and on Spring's automatic 200
`OPTIONS` answer below); it is stripped at service level on other responses
such as 401/403, and formatted as uppercase method names
sorted alphabetically and joined by `", "` (e.g. `GET, HEAD` or `POST`).

### `OPTIONS` requests

`OPTIONS` follows Java's three-way behaviour instead of a blanket 200:

- A **bare `OPTIONS`** (missing either `Origin` or
  `Access-Control-Request-Method`) is never short-circuited by the CORS layer:
  it is authenticated and routed like any other method — 403 on a protected
  path without a token, 401 + bare `Bearer` under `/api`, the gateway 404 on
  unrouted paths, the gateway 400 on the `/ws` context.
- A bare `OPTIONS` on a **mapped route** whose methods do not include
  `OPTIONS` gets Spring MVC's automatic `OPTIONS` answer: **200**, empty body
  (`Content-Length: 0`, no `Content-Type`), `Allow: <declared
  methods>,OPTIONS` (declaration order, no spaces — e.g. `POST,OPTIONS` on a
  POST-only route, `GET,HEAD,OPTIONS` on a GET-only one), plus the usual
  `Date` and Spring Security headers. A bare `OPTIONS` that ends in an auth
  rejection (401/403) or a 404 carries no `Allow`.
- A **real CORS preflight** (`OPTIONS` + both `Origin` and
  `Access-Control-Request-Method`) is rejected before routing when no origins
  are configured (the default — Java never serves cross-origin callers):
  **401** with a bare `Bearer` challenge and no `Vary` under `/api`, **403**
  empty with the three separate `Vary` lines (`Origin`,
  `Access-Control-Request-Method`, `Access-Control-Request-Headers`)
  everywhere else (including unrouted paths, public endpoints and `/ws`);
  both carry no `Date`. With `CORS_ALLOW_ORIGIN` configured, preflights keep
  being answered by the CORS layer (the opt-in cross-origin feature).

### Unmatched routes

Unregistered paths follow the Java gateway route table and authentication
order:

- **Protected gateway paths** (`/api`, `/api/**`, `/system`, `/system/**`,
  including deliberately unprovided Java domains `/api/route/**`,
  `/api/punctuate/**`, `/api/punctuate_audit/**`, plus the **exact-path
  route** `/login` — it is not in the gateway's pass-filter, so `/login` and
  `/login/` answer 403 without a token): authenticated first with
  the same rules as mapped endpoints — missing/empty `Authorization` answers
  **401** (`WWW-Authenticate: Bearer`) under `/api` or **403** on the other
  paths, an invalid bearer answers **401** (`invalid_token`), all empty
  with no `Date`/`Vary`/`Allow`. Once authenticated, the fallback answers
  with the api-core **404** below.
- **Public routed paths** (`/v3`, `/swagger-ui` as prefixes, plus the
  **exact-path routes** `/oauth/token`, `/oauth/authorize`,
  `/oauth/check_token` — the gateway routes these as exact paths: only the
  path itself or the path plus one trailing slash is routed, while deeper
  sub-paths such as `/login/callback` or `/oauth/token/extra` are unrouted):
  answer directly with
  the api-core Spring Boot `BasicErrorController` **404** (with `Date`, chunked
  framing, and the three separate `Vary` lines `Origin` /
  `Access-Control-Request-Method` / `Access-Control-Request-Headers`):

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","status":404,"error":"Not Found","message":"","path":"/api/__parity_not_exists__"}
```

- **Unrouted paths** (everything else, segment-matched — e.g. `/`,
  `/does-not-exist`, `/oauth/does-not-exist`, `/api-does-not-exist`): answer
  with the Spring Cloud Gateway (WebFlux) **404** (`message` is JSON `null`,
  `Content-Length` preserved, Spring Security headers, no `Date`, no `Vary`):

```json
{"timestamp":"2026-11-13T09:14:37.903+00:00","path":"/does-not-exist","status":404,"error":"Not Found","message":null,"requestId":"5381f3bb-13"}
```

### Framework-level request rejections

When the framework rejects a request before a handler runs (JSON that does
not deserialize, broken JSON, a missing JSON content-type, a known path with
the wrong method), the body is the same Spring error body:

| Case | Status | `error` |
| --- | --- | --- |
| Valid JSON with a wrong field type / missing field | 400 | `Bad Request` |
| Broken JSON, unparsable path / query parameters | 400 | `Bad Request` |
| Missing `Content-Type: application/json` | 415 | `Unsupported Media Type` |
| Known path, wrong method | 405 (normalised `Allow` header) | `Method Not Allowed` |

`message` is always empty (Spring Boot has hidden exception messages by
default since 2.3); the original axum rejection text only goes to the server
log (WARN, target `genshin_cloud::framework`).

Business errors do not take this path: the `RouteError` R wrapper and the
OAuth error bodies are JSON already and are returned as is, and 401 / 403
authentication failures and 408 timeouts are left untouched. The `/cdn`
proxy is mounted outside the rewrite — its bodies belong to the upstream
and pass through unchanged.

## Request bodies and business validation

The area, marker, marker-link, device, invitation and score domains parse
their JSON bodies with the Java (Jackson 2.12) request semantics, so every
body the Java backend accepts is accepted here too:

- a missing field and an explicit `null` are equivalent; unknown fields are
  ignored;
- numeric strings are coerced (`"5"` → 5, empty string / `"null"` → null,
  floats are truncated);
- boolean fields also take `"true"` / `"false"` strings (case-insensitive,
  trimmed) the way Jackson's `BooleanDeserializer` does — e.g.
  `{"parentId":"-1","isTraverse":"true"}` is accepted;
- only shapes Jackson also rejects (non-numeric strings, booleans, objects or
  arrays for scalars, other strings for booleans, out-of-range integers, a
  span other than `DAY`) fail deserialization, and the request is rejected
  like Spring does.

Java's business validations run in the business layer and answer HTTP 200 +
`{error:true, errorStatus:500, message}` with the Java text:
`父节点不能为空`, `指定的父节点无效`, `地区名称不能为空`, `地区代码不能为空`,
`地区不存在` (area); `无效的关联节点ID` (missing, null or non-positive
endpoints), `不能将点位关联到自身`, `关联数据不可为空` (marker link);
`该点位已更新，请重新提交` (marker update without an id, or a stale
version); `用户ID不能为空` (device list); `邀请码不能为空`, `用户名不能为空`,
`错误的邀请码，请重试` (invitation); `无效的时间范围`, `无效的时间颗粒度`
(score).

Behaviour notes per endpoint:

- `POST /api/area/get/list`: `isTraverse=true` walks the descendants of
  `parentId` (default `-1`) with the caller's visibility filter applied at
  every level; `isTraverse=false` returns the direct children of `parentId`
  (default `-1`). Both are sorted by `sortIndex` descending, and carry a
  `users` map (creator + updater). A missing `isTraverse` keeps the legacy
  answer (all visible areas) instead of the Java 500.
- `POST /api/area/get/{id}` carries the same `users` map.
- `POST /api/area/update`: fields the body omits keep their stored value
  (Java `BeanUtils.copyNotNull`); `version` is optional — a request that
  carries it and no longer matches answers `data:false` without writing
  (Java `AreaService.updateArea`, `updateById == 1`), while an omitted
  `version` conditions on the stored one; a missing or unknown `id` answers
  the business error `地区不存在`.
- `PUT /api/area/add` copies the public items (`item_area_public`) into the
  new area (Java `createArea`).
- `DELETE /api/area/{id}` recursively soft-deletes the subtree areas, their
  items (by item id — Java's `deleteMarkerAndItemInArea` mistakenly passes
  `areaIdList` to `deleteBatchIds`), marker-item links, exclusive markers, and
  recalculates the parent's `isFinal` in a single transaction (Java
  `@Transactional`).
- `PUT /api/icon/add` validates the tag like Java `IconService.createIcon`:
  blanks (no trim) answer `图标标签不能为空`, duplicate detection includes
  soft-deleted rows and answers `图标标签 [x]已存在` (no space); a missing
  `urlVariants` stores `{}`.
- `POST /api/icon/update` is a partial update (Java `IconService.updateIcon`):
  omitted `url` / `description` / `typeIdList` keep their stored values,
  blanks answer `图标标签不能为空`, duplicate detection looks at other live
  icons only and answers `图标标签 [x] 已存在` (with a space); a stale client
  `version` answers `data:false` and touches neither the icon row nor its
  category links; a missing or unknown `id` answers the business error
  `Icon not found`.
- `POST /api/item/update/{editSame}` is a partial update returning the
  `List<Long>` of affected ids (`allItemIds`, consumed by the frontend as
  `listItemById({ data: ids })`). `editSame` is compared strictly to `1`
  (`editSame = 2` edits only the item itself); the id list is the item plus
  the not-deleted same-name items matching the request's new name, deduplicated;
  a `typeIdList` that is absent or `null` keeps the existing links (Java NPEs);
  ids that do not exist stay in the answer but are not written; `defaultCount`
  is updatable (Java's update statement skips it).
- `POST /api/item_type/update` / `POST /api/icon_type/update`: all business
  fields are optional and keep their stored values when omitted; a stale
  `version` answers the business error `数据已更新，请刷新后重试` (Java
  silently writes nothing yet answers `data:true`); an omitted `parentId`
  leaves the old parent and does not relink either parent's `isFinal`.
  `PUT /api/item_type/add` always creates a leaf (Java `withIsFinal(true)`)
  and `POST /api/item_type/move/-1` promotes a child type to root.
- `DELETE /api/item_common/delete/{itemId}` answers `data:true` only when a
  live link row was soft-deleted (`rows_affected == 1`, Java
  `ItemCommonService.deleteCommonItem`); a repeat delete or unknown item
  answers `data:false`.
- `PUT /api/marker/single` (create): `markerCreatorId` is always the caller
  (Java fix of 2026-08-13) and `position` is required — missing or `null`
  answers the business error `点位坐标不能为空`, anything but an `x,y` pair of
  numbers answers `点位坐标格式不正确`, both before any write (Java has no such
  check and answers 500 for a coordinate-less create).
  `POST /api/marker/single`: an omitted `markerTitle` /
  `position` / `hiddenFlag` / `picture` / `pictureCreatorId` keeps the
  stored value; an omitted or `null` `itemList` leaves the item links
  untouched, while an explicit list (including `[]`) replaces them. The
  history row, the marker row and the item links commit in one transaction.
- `PUT /api/item/add`: a `null` or missing `defaultContent` is stored as
  NULL, a `null` or missing `defaultCount` as 1 (the column default, Java
  `ItemService.createItem`), and a `null` or missing `typeIdList` creates no
  type link — the extractor used to answer 400 for all three shapes; an
  explicit non-empty list is still validated with `类型ID错误`.
- `PUT /api/tag/add` answers with the common envelope (`data` = the new tag
  id) instead of a bare `{"id": N}`. `POST /api/tag/update` and
  `POST /api/tag_type/update` are partial updates: absent or `null` fields
  keep the stored value; a `version` that differs from the stored one answers
  the business error `数据已更新，请刷新后重试`, an absent / `null` one skips the
  check. `POST /api/tag/get/list` fills `typeIdList` (from `tag_type_link`)
  and `url` (rewritten through `ICON_PROXY_BASE`) with real values.
  `POST /api/tag_type/get/list`: `typeIdList` wins and filters verbatim
  (`[-1]` = roots, `[id]` = direct children, `[-1, 5]` = both), `parentId` is
  the single-id fallback, both absent = roots, an empty array = an empty page.
  The tag domain does not exist on the Java side.
- `PUT /api/res/upload/image`: `filePath` is read from the multipart form
  field or the `?filePath=` query parameter (the form field wins when both
  are present); only the file part named `file` is uploaded. Failure copy and
  validation order follow Java (HTTP 200 + `errorStatus: 500`):
  `请上传有效图片文件` → `服务器参数错误，无法上传图片` → `文件路径不能为空` →
  `存储空间不存在，无法上传文件` → `当前文件已存在，请更换文件路径` →
  `文件上传失败`. Rust hardening (absent in Java): content-type allowlist plus
  magic-byte check, object-key sanitising, 16 MiB per file. `GET /api/res/get`
  answers the empty VO on a miss; a missing bucket / unconfigured MinIO answers
  `存储空间不存在，无法读取文件`.
- `POST /api/marker/get/id`, `/get/list_byinfo`, `/get/list_byid` and
  `DELETE /api/marker_link/delete`: id lists accept numeric strings and skip
  null elements.
- `POST /api/marker/get/page`: like `list_byid`, the page only contains
  markers that own at least one link to a live, visible `item` in a live,
  visible `area` (the `valid_id_list` filter of Java
  `selectPageFilterByHiddenFlag`). Java itself answers HTTP 500 on this
  endpoint (its mapper concatenates the wrapper segment and
  `marker.hidden_flag` without an `and`), so there is no working Java baseline
  to diff against; this repository keeps the endpoint working with that
  filter.
- `POST /api/icon/get/single/{iconId}`: a missing icon answers the success
  envelope with `data:null` (Java `IconService.getIcon` returns null); it is
  not a business error.
- `DELETE /api/icon/delete/{iconId}`: refuses to delete an icon that a live
  item / item type / area still references (HTTP 200 +
  `该图标已被引用，无法删除（物品 3、物品分类 1、地区 2）`, non-zero kinds in
  that order) and writes nothing; once every reference is soft-deleted, the
  icon and its category links are soft-deleted; a missing icon answers
  `data:false`. Deliberate deviation from Java, which performs no reference
  check and leaves a dangling `iconId` behind.
- `POST /system/device/list`: `userId` is required; `deviceId` / `ipv4` are
  fuzzy (`LIKE`) filters. Every record carries `ipRegion` (the six keys of
  Java's `ClientUtils.Region`): it is resolved from the ip2region v2 xdb file
  named by `IP2REGION_XDB_PATH`; when unset, unreadable or on a miss it is
  Java's unknown-region object (`isUnknown: true`, `country: "未知"`).
  `POST /system/device/update`: a missing or unknown `id` answers
  `data:false`; `status` is optional.
- `POST /system/invitation/info`: `code` and `username` are both required; a
  code outside the Java signed format `sign1-sign2-uuid` answers
  `错误的邀请码，请重试` (Java `validateInviteCode`, before any lookup), and a
  well-formed code that does not match the `(code, username)` pair — another
  username, consumed, never issued — answers `data:null`.
  `POST /system/invitation/consume` applies the same format check.
  `POST /system/invitation/update` ignores `code` when it creates an
  invitation and issues a signed one (the format Java issues); `code` is
  kept only when it already belongs to the `(code, username)` row being
  edited. It defaults `roleId` to VISITOR, `remark` to `""` and
  `accessPolicy` to `[]`; `DELETE /system/invitation/{id}` is idempotent
  (`data:true`).
- `PUT /api/notice/add` / `POST /api/notice/update` reject an absent, null or
  empty `channel` with the Java text `公告频道不能为空`
  (`NoticeService.createNotice` / `updateNotice` — a business error, not a
  400); `add` stores an empty string when `title` is omitted (Java inserts
  NULL and later NPEs on title sort). `POST /api/notice/update` is a partial
  update: omitted or `null` `title` / `content` / `sortIndex` keep their
  stored values, while `validTimeStart` / `validTimeEnd` are always written
  explicitly (omitted or `null` clears them, matching Java's `.set`; an
  unparseable non-null value falls back to `now`), and `updaterId` is stamped
  with the caller (Java `Notice.updaterId`, `fill = INSERT_UPDATE`).
  Updating or deleting a missing notice answers `data:false` instead of an
  error (Java `1 == mapper result`). The list's `transformer` is a free
  string — unknown values are ignored like Java's `HtmlTransformerEnum.find`
  miss (`Unity` conversion itself is not implemented; content passes through
  unchanged), and the list's `createTime` is always `null` (Java's
  `NoticeDto` has no such field). A submitted `version` that differs from
  the stored one answers `data:false` without writing (Java's
  `OptimisticLockerInnerInterceptor`); an omitted version is not compared.
- `POST /api/history/get/list` parses `createTimeStart` / `createTimeEnd` as
  `java.sql.Timestamp` values: integers are epoch milliseconds (all-digit
  strings accepted), other strings ISO-8601; a JSON float, a string with a
  fraction or an exponent and a number beyond int64 are rejected with 400,
  like Jackson. Values beyond the representable range
  fail as an internal error like Java's SQL datetime overflow (500
  `请求失败`).
- Archive slots (`/system/archive/*`) answer Java
  `SysUserArchiveService`'s texts: `last/{slot}` and `history/{slot}` on a
  missing slot both answer `存档不存在`; `PUT /system/archive/{slot}/{name}`
  on an occupied slot answers `槽位下标冲突，请重新选择下标`
  (`createSlotAndSaveArchive` — no overwrite); `rename` / `delete` keep
  `槽位不存在`; `POST /system/archive/save/{slot}` creates a missing slot
  (Java NPEs) and `restore` on a missing slot answers
  `存档为空，无历史存档` (Java NPEs). A single archive entry is capped at
  **1 MiB** (decoded bytes); larger payloads get the business error
  `存档内容超过大小上限（1 MiB），请精简后再试`. `GET /system/archive/all_history`
  returns the version history of every slot the caller owns.
- `POST /system/action_log/list` echoes `extraData` as an arbitrary JSON
  object (Java `SysActionLog.extraData` is a `Map<String, Object>`), so
  gateway-written `DSP_ISSUE` rows (`{"sign","exp","traceTag"}`) in a shared
  database no longer break the page.
- `GET /system/user/info/{id}`: reading another user with a role below
  MAP_MANAGER answers the business error `权限不足，无法查看其他用户信息`
  (HTTP 200 + `errorStatus: 500`, no logout — Java
  `SysUserController.getUserInfo`); a missing user answers `用户不存在`;
  authorized callers receive the full 12-field `SysUserVo`.
- `POST /system/user/update` on another user's profile answers the business
  error `权限不足，无法更新其他用户信息`; `POST
  /system/user/update_password` for another user answers
  `无法更改其他用户的密码！` with no admin bypass (admins use
  `update_password_by_admin`). A missing target user answers `用户不存在`
  on `update`, `update_password` and `update_password_by_admin`; a wrong old
  password answers `密码错误` as a business error (Java
  `SysUserDao.getUserNotNull` / `SysUserService.updatePassword`).
- `POST /system/user/info/userList` is map-manager-only (the Java gateway
  opens it to any signed-in user); its sort keys now include
  `updateTime+` / `updateTime-` (Java `SysUserDao.searchPage`).
- `POST /api/score/data` and `POST /api/score/generate`: the requested range
  is aligned to +08:00 calendar days (start of the first day through
  23:59:59 of the last one, Java `calculateSpan`). Both endpoints act only
  when `scope == "PUNCTUATE"` — any other scope makes generate answer `ok`
  without writing and data answer an empty array (Java
  `ScoreGenerateService` / `ScoreDataService`). Every `data` row carries the
  six-field `user` object (`username` / `nickname` / `qq` / `phone` / `logo`
  / `remark`, all nullable), looked up including soft-deleted users (Java
  `selectUserWithDelete`); a missing user yields all six fields `null`. The
  `generate` diff follows Java `ScoreGeneratePunctuateHelper`: null equals
  0 / the empty string before comparing, the synthesized finalize snapshot
  carries all audit keys, `chars` always holds `markerTitle` / `content`
  (written at distance 0 too), and Levenshtein counts UTF-16 code units. A
  `startTime` / `endTime` outside the representable range saturates to the
  database range and answers `ok` without touching a row. The +08:00 day
  boundary is a deliberate Rust choice (Java uses the JVM default zone); the
  cutover cleanup is described in section 6 of `deploy/README.md` and in the
  2026-12-09 second wave of the sync roadmap.

## Response envelope

Every endpoint except OAuth, the `*_doc` binary exports and the observability

probes answers with the Java `R<T>` envelope (`CommonResponse`,

`packages/utils/src/models/wrapper.rs`):

```json
{"error": false, "errorStatus": 200, "errorData": null, "message": "成功", "data": null, "users": {}, "time": "2026-11-13T09:14:37"}
```

- **Success**: `message` is always 「成功」 and `errorStatus` is 200.

- **Failure**: HTTP 200 with `error: true` (business exception

`errorStatus` 500, validation 501) and the business text in `message`;

authentication failures use the real 401 / 403 status codes.

- **`time`**: local date-time truncated to at most microsecond precision
  (no fractional digits when zero, 3 digits on whole milliseconds, 6 digits
  otherwise — matching Java `LocalDateTime` / `DateTimeFormatter` grouping).

- **`users`**: `{"<user id>": SysUserSmallVo}`. The value is always the six

string fields `username` / `nickname` / `qq` / `phone` / `logo` / `remark`

(nullable, no `id`). Only the endpoints listed below fill it, with the

**creator ∪ last editor of the returned records**, **including soft-deleted

users** (Java `selectUserWithDelete`).

- **List endpoints** answer with the Java `PageListVo`:

`{"record": [], "total": 0, "size": 10}`. A body-less request is page 1 of

10 rows. `current` / `size` parse like Java `Long` (numeric strings coerce,

floats truncate, every other shape is 400). `size < 0` is a full fetch (Java

emits no LIMIT and reports `total` 0; Rust returns at most 10,000 rows with

the real `total` — registered deviation), `size = 0` is an empty page, and

`current <= 1` gives offset 0; `size` echoes the request. The notice list is

the exception — its `size` is the number of records on the current page.

`sort` parses like Java `List<String>`: numbers and booleans coerce to text,

unknown keys and keys without a `+` / `-` suffix are ignored (no more 400),

and every valid key applies in order. A non-null `typeIdList` of the category

lists (`icon_type`, `item_type`, `tag_type`) filters verbatim: `[-1, 5]`

returns the roots together with the children of 5, an empty array is an

empty page.

| Endpoints that fill `users` | Records used |
| --- | --- |
| `POST /api/area/get/list`, `POST /api/area/get/{areaId}` | returned areas / the single area |
| `POST /api/history/get/list` | history records on the current page |
| `POST /api/icon/get/list`, `POST /api/icon/get/single/{iconId}` | icons on the current page / the single icon |
| `POST /api/icon_type/get/list` | icon types on the current page |
| `POST /api/item/get/list`, `POST /api/item/get/list_byid` | items on the current page / the matched items |
| `POST /api/item_type/get/list/{self}`, `POST /api/item_type/get/list_all` | item types on the current page / all visible item types |
| `POST /api/notice/get/list` | notices on the current page — only their **updater** (`NoticeVo.creatorId` is null in Java: the notice DTO has no such field) |
| `POST /system/action_log/list` | action logs on the current page |
| `POST /system/invitation/list` | invitations on the current page |
| `POST /api/marker/get/list_byinfo`, `/list_byid`, `/page` | the returned markers |

Every endpoint outside the table leaves `users` as `{}` (Java does not fill it
for `item_common`, the user list, or the device list either); remaining parity
notes are tracked in the [Java Sync Roadmap](./sync-with-java-roadmap.md).

## The `typeIdList` list filter

`POST /api/item/get/list` and `POST /api/icon/get/list` give `typeIdList` the

Java semantics (`ItemMapper.selectPageItem` / `IconMapper.selectPageIcon`):

| Request | Item list | Icon list |
| --- | --- | --- |
| field absent | no filter | no filter |
| `[]` | still joins `item_type_link` and requires a live link: only items owning **at least one live type link** | no filter |
| `[t, …]` | records matching at least one of the types; zero matches → empty page | same |

## Notes on parity

This router is the Rust port of the Java controllers, not a clean-room
redesign. When a route exists on the Java side but not yet here, it is
tracked in the [Java Sync Roadmap](./sync-with-java-roadmap.md). New routes
must follow the five-layer pattern documented in the
[Domain Sync Template](./domain-sync-template.md) so the entity, DTO, business
logic, route, and smoke-test layers all land together.
