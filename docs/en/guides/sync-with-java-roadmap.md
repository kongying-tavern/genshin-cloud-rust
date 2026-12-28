# Java Sync Roadmap

This roadmap tracks the port of features from the Java reference backend
([`genshin-map-cloud`](https://github.com/kongying-tavern/genshin-map-cloud))
into this Rust rewrite. The Rust and Java sides share the same PostgreSQL
schema (`genshin_map`), verified by the table-name parity tests in
`tests/rust/tests/`, so the two backends can run against the same database
during the migration.

## Java-side scope

The Java backend is roughly **~30 controllers** and **~20 entities** across
two domains, plus three pieces of non-trivial infrastructure:

- **Map content**: area, icon, `icon_type`, item, `item_type`, marker,

`marker_link`, tag, `tag_type`, route, notice, history, score.

- **Binary archive export** (`*_doc` endpoints): large datasets are serialized,

GZIP-compressed, and keyed by BinaryMD5 so the client can incrementally sync.
Java caches them in Caffeine; the Rust port uses a two-tier cache (in-process
`moka` plus a Redis second level).

- **Crowd-sourced punctuate workflow**: user marker submissions → staging

table → audit → promotion to live markers (three-state approval).

- **System**: user, role, device (login-anomaly detection), invitation,

`action_log`, archive.

- **Auth**: OAuth2 password-grant JWT with a JWKS endpoint, RSA keypair,

device/IP anomaly detection on token issuance.

## Porting priority

The order below front-loads the entities that unblock the most downstream
work. Each step lists the key entity/feature, an estimated complexity, and the
current status.

| # | Area | Key entity / feature | Complexity | Status |
| --- | --- | --- | --- | --- |
| 1 | **area + marker** (reference samples) | `Area`, `Marker`, `hiddenFlag`, `specialFlag`. Establishes the `SafeEntityTrait` pattern and the five-layer domain template every later port copies. | Medium | **Done** — used as the porting template |
| 2 | **icon / item / tag families** | `Icon`, `IconType`, `IconTypeLink`, `Item`, `ItemType`, `ItemTypeLink`, plus the `Tag` / `TagType` taxonomy. Includes the `selectPageItemByCondition` `specialFlag` filter and copy/join/move_type. | Low–Medium | **Done** (covered by the `api_db` integration tests) |
| 3 | **notice / history (route excluded)** | `Notice` (validity-sort rule), `History`. The Java `Route` domain is deliberately not ported: the `route` entity stays in `models/common/` for schema parity, but the `/api/route` endpoints are not provided. | Low–Medium | **Done** |
| 4 | **punctuate workflow + scoring** | `MarkerPunctuate` staging → `Marker` promotion (three-state audit, role-gated and transactional) and `ScoreStat` aggregation (field-weighted). | High | **Punctuate workflow deprecated** (the staging table stays for schema parity); **scoring done** |
| 5 | **system (user / role / device / invitation)** | `SysUser`, `SysUserArchive`, `SysUserDevice` (login-anomaly detection), `SysUserInvitation`, `SysActionLog`, role listing, archive rename/delete_slot. | Medium | **Done** — device registration + access-policy checks are wired |
| 6 | **BinaryMD5 archive export** | The GZIP-compressed, BinaryMD5-keyed producer for `item_doc` / `marker_doc` / `marker_link_doc` / `icon_doc` / `tag_doc`, with an in-process moka cache (3600s TTL) plus a Redis second level, and admin refresh endpoints. | High | **Done** |
| 7 | **OAuth2 / JWKS** | `/oauth/token` (password / QQ / refresh_token / client_credentials), `/.well-known/jwks.json`, access-policy checks, scope mapping. | High | **Done** — RS256 signing with RSA JWKS; **JWK rotation** via `JWT_RSA_VERIFY_KEYS` (historical public keys stay verifiable + published; see the rotation steps below). In HS256 mode the JWKS endpoint returns an empty key set (the HMAC secret is never disclosed) |

## Current state

- All seven batches are landed end-to-end (entity → DTO → business → route →
  test). Real-DB business assertions live across `api_db_test.rs`,
  `write_validation_test.rs`, `write_integrity_db_test.rs`,
  `redis_cache_db_test.rs`, `user_db_test.rs`, `oauth_client_db_test.rs`,
  `system_contract_db_test.rs`, `tag_domain_test.rs`, `score_parity_test.rs`,
  and `marker_create_validation_test.rs`
  (run in the CI `DB integration` job with `GCS_TEST_DB=1 GCS_TEST_REDIS=1`,
  failing closed on Postgres or Redis connection errors), plus `res_db_test.rs`
  (local compose stack with MinIO): area CRUD and transactional cascade delete,
  write-path partial updates / validation / optimistic locking, `item_doc` /
  `marker_doc` / `icon_doc` / `marker_link` graph / `score`, `item_common`
  delete, OAuth client / policy / device / QQ login, JWKS, and cache stability
  and refresh. (The punctuate audit is deprecated — its routes and models were
  removed; the `marker_punctuate` staging table remains part of the schema.)

- The `SafeEntityTrait` + `impl_safe_operation!` macros are stable; new

domains reuse the template.

## Known gaps (remaining differences vs Java)

- In HS256 mode JWKS serves an empty key set (the HMAC secret is never

published); JWK rotation is RS256-only (see batch 7, covered by
`tests/rust/tests/jwks_rotation_test.rs`).

- **Deliberately not ported** (the parity suite lists them as differences
  because the Java side answers): the `/api/route` endpoints (the entity stays
  for schema parity), `/api/punctuate` and `/api/punctuate_audit` (the
  workflow is deprecated; the staging table remains) and `/v3/api-docs`.

- **Java answers HTTP 500 on endpoints the suite exercises** (measured
  2026-12-02 against the running Java stack, Spring Boot default error body
  `{error,message,path,status,timestamp}`): `POST /api/area/get/list` with an
  empty body or null fields, `POST /api/marker/get/page` (mapper SQL missing an
  `and`), `POST /api/item/get/list_byid` with `[]`,
  `POST /system/invitation/list`, `POST /system/action_log/list`,
  `GET /api/res/get`, `GET /api/jwk/...` and `/api/marker/get/list_byid` with a
  negative id. These are Java defects; this repository answers the documented
  success / business-error shapes instead. The cases therefore stay listed as
  differences with a failing Java baseline, not as Rust regressions.

- Database schema drift against the production database still needs data

validation (`marker_linkage` nullable columns, `sys_user_archive`
structure binding, …).

- Docs are maintained in en / zh-Hans / zh-Hant only, kept in sync.

## 2026-10 parity wave (frozen Java + latest map_register_v3)

Endpoint-by-endpoint re-audit against Java `dev-single` (frozen 2026-09)
and `map_register_v3` `origin/dev` (2026-09-23, alova + static protobuf
decoders) closed these gaps:

- **`GET /api/marker_doc/list_markers`** — full-marker export (GZIP'd

`MarkerVoList` protobuf with a creator/updater users map that includes
soft-deleted users, per Java `selectUserWithDelete`). Consumed by the
4.19+ frontend via its static protobuf decoder.

- **`GET /api/res/get`** — real implementation of the dedup-upload probe

(`?filePath=` → MinIO stat → `{filePath, fileUrl}` or the empty-string VO).

- **`PUT /api/res/upload/image`** — the object key is now the client

`filePath` (Java contract: same path reused, duplicates rejected with
the Java error text), plus path-safety validation.

- **`DELETE /api/cache/icon`** — Java `CacheController` contract

(`List<Long>` body, empty list = purge all); the legacy `iconTag` /
`icon_tag` routes remain.

- **Icon VO realignment** — `name` → `tag` plus the full Java field set

(`creatorId/typeIdList/urlVariants/description/…`); search accepts
`tag` (with a `name` alias).

- **`POST /api/marker/get/list_byid`** accepts both body shapes (bare ID

array and the `{"markerIdList":[…]}` object).

- **Envelope fixes** — `users` maps now carry the full

`SysUserSmallVo` fields; item/icon lists attach `users`; every
paginated list emits `PageListVo.size`.

- **`POST|GET /oauth/token`** — GET method and

`application/x-www-form-urlencoded` bodies accepted (Java Spring
OAuth2 full compatibility); multipart login and query refresh unchanged.

- **`/system/invitation/info`** returns the `{code, username}` small VO

instead of leaking the raw entity.

- **`HistoryOperationType`** gains `IconTag = 5`; marker-create request

fields relaxed to serde defaults (Java null tolerance).

## 2026-10 second wave (leftover items landed)

- **History write path**: marker update/delete/tweak and item update/delete

now record history rows (pre-change camelCase DTO JSON with md5); the
Rust side previously never wrote history, leaving both the history list
and score generation without a data source.

- **Score generation aligned with the Java algorithm**: consecutive

history-pair diffs (fields per changed field, chars via Levenshtein
distance over `markerTitle`/content), synthesized boundary records
(created markers start from their first linked item; the final value is
the first post-span history or the marker's current state), credited to
the before-record's creator × Asia/Shanghai day bucket.

- **Image URL rewriting unified**: `ICON_PROXY_BASE` now also applies to

icon responses and res `fileUrl` (the dev MinIO image host sends no CORS
headers). See the 2026-12-09 second fix wave below for the scope and the
idempotence semantics, which supersede this entry.

- **`item_type` update request** hiddenFlag relaxed to a serde default.
- **WS contract update**: the latest frontend confirmed the socket.io

migration (see the 2026-10-22 update in ws-frontend-contract); the
pre-migration local tree's `?token=` patch lives on the frontend repo's
`fix/ws-token-query` branch.

- **WS migration decision landed**: the backend serves a Socket.IO-compatible
  channel via `socketioxide`; see the ws-frontend-contract
  2026-10-23 decision for the auth rules.

- **WS context path aligned**: the Socket.IO channel now defaults to Java's
  context path `/ws` (`WS_SOCKETIO_PATH`; `/socket.io` before 2026-11-29) and
  shares `/ws` with the raw endpoint `GET /ws/{userId}` through per-request
  dispatch. Auth is not relaxed — Java's anonymous connections remain a
  deliberate deviation. See the 2026-11-29 section of ws-frontend-contract.

## 2026-11 write-path validation wave (frontend parity report)

A front-end parity report (2026-11-13, 130 scenarios against the deployed
Rust build) showed the write/business paths rejecting or mis-answering
requests the Java backend accepts. The gaps were closed against the frozen
Java `dev-single` reference (Jackson 2.12 request semantics):

- **Request bodies follow Jackson semantics** in the area, marker,
  `marker_link`, device, invitation and score domains: a missing field and
  an explicit `null` are equivalent, unknown fields are ignored, numeric
  strings are coerced (`"5"` → 5, empty string / `"null"` → null, floats
  are truncated). Only shapes Jackson also rejects still fail
  deserialization. The helpers live in `_utils::models::marker::jackson`.

- **Java business validations ported with their exact messages**
  (`DomainError::Business`, i.e. HTTP 200 + envelope): area `父节点不能为空`
  / `指定的父节点无效` / `地区名称不能为空` / `地区代码不能为空` /
  `地区不存在`; marker link `无效的关联节点ID` (missing, null or `<= 0`
  endpoints) / `不能将点位关联到自身` / `关联数据不可为空`; device
  `用户ID不能为空`; invitation `邀请码不能为空` / `用户名不能为空` /
  `错误的邀请码，请重试`; score `无效的时间范围` / `无效的时间颗粒度`.

- **`POST /api/area/get/list`** follows Java `listArea`: `isTraverse=true`
  walks the descendants of `parentId` (default `-1`) level by level with the
  caller's visibility filter applied at every level, `isTraverse=false`
  returns the direct children of `parentId` (default `-1`); both are sorted
  by `sortIndex` descending (stable). Orphaned areas (ghost parent) and the
  subtree of an invisible area are therefore no longer listed. A missing
  `isTraverse` keeps the legacy behaviour (all visible areas) instead of the
  Java NPE 500.

- **`users` map** on `POST /api/area/get/{id}` and `POST /api/area/get/list`
  (creator + updater ids, Java `UserAppenderService`).

- **`POST /api/area/update`** keeps the stored value of every field the body
  omits (Java `BeanUtils.copyNotNull`) instead of resetting it to the
  default; `version` is optional. Moving an area to another parent now
  recalculates the old parent's `isFinal` from the child count *before* the
  move (Java `recalculateAreaIsFinal(parentId, true)`), so an old parent
  whose only child moved away becomes a leaf again — it used to stay
  non-final forever.

- **`PUT /api/area/add`** copies the public items (`item_area_public`) into
  the new area (Java `createArea`); the copies are new item rows without
  type links, as in Java.

- **`PUT /api/marker/single`** stores `markerCreatorId = current user` (Java
  fix of 2026-08-13) instead of the request value; **`POST
  /api/marker/single`** keeps the stored ``markerTitle`` / `position` /
  `hiddenFlag` / `picture` / `pictureCreatorId` when the body omits them,
  leaves the item links untouched for
  an omitted or `null` `itemList` (Java `saveMarkers`; an explicit list,
  including `[]`, still replaces them), and a missing `id` answers
  `该点位已更新，请重新提交` instead of a 422. The history row, the marker
  row and the item links commit in one transaction (Java `@Transactional`),
  so an update rejected by the stale-version check leaves no history behind;
  the same holds for the tweak endpoint.

- **ID lists** (`areaIdList` / `itemIdList` / `typeIdList` / `markerIdList`,
  bare `list_byid` arrays, `marker_link/delete` ids) accept numeric strings
  and skip null elements.

- **`POST /system/device/list`** requires `userId`, `deviceId` / `ipv4` are
  fuzzy (`LIKE`) filters like Java; **`POST /system/device/update`** answers
  `data:false` for a missing or unknown id and treats `status` as optional.

- **`POST /system/invitation/info`** validates `code` then `username`, answers
  `data:null` when the code exists for another username; `/update` defaults
  `roleId` to VISITOR, `remark` to `""`, `accessPolicy` to `[]`;
  `DELETE /system/invitation/{id}` is idempotent (`data:true`).

- **`POST /api/score/data` and `/generate`** align the requested range to
  +08:00 calendar days (Java `calculateSpan`), so the first and last partial
  days are no longer dropped. (Correction: the +08:00 alignment is a
  deliberate Rust choice; Java takes the day boundary from the JVM default
  zone — UTC in the container deployment. See the 2026-12-09 second fix wave
  below.)

Deliberately not replicated (Java defects or crashes): Java NPE/500 on a
missing `isTraverse`, a missing marker `id`, a missing marker `itemList`, a
nonexistent area on update/delete; too-long area names answer 200 +
`请求失败` instead of a 500.

Deliberate deviation since 2026-12-02: `DELETE /api/icon/delete/{iconId}`
refuses to delete an icon that is still referenced. When the `icon_id` of
any live item / item type / area points at it, the call answers HTTP 200 +
`该图标已被引用，无法删除（物品 3、物品分类 1、地区 2）` (non-zero kinds only,
in that fixed order) and writes nothing; the icon can be deleted once every
reference is soft-deleted. `icon_type_link` rows are the icon's own category
links and are soft-deleted with it; the legacy `tag` table is the icon's old
directory entry and does not count. Java's `deleteIcon` performs no
reference check (its cascade also deletes `icon_type_link` by the wrong
column), so items / item types / areas keep a dangling `iconId` and — the
icon document only containing live icons — the affected entries lose their
icon definition on the client. An earlier revision of this document listed
the guard as a deliberate deviation although it had never existed (verified
and corrected 2026-12-01, implemented after confirmation on 2026-12-02). It
is a deliberate difference on the parity scenario
`invariant.icon.dangling-ref` and the corresponding `cross-entity.test.ts`
case and needs a waiver on the frontend side.

~~Follow-up still open after this wave: area update ignores the client
`version`~~ — closed 2026-12-09: `POST /api/area/update` now enforces the
client `version` and answers `data:false` on a stale one (see the
2026-12-09 wave below).

### Further deliberate deviations confirmed by the 2026-12-02 full replay

A full replay of the parity suite the same day (151 cases producing 181
observation snapshots, 151/151 green on each backend) left the differences
below. They are **deliberate** Rust behaviour, not open defects, and need a
waiver on the frontend side (per the PLAN.md rule):

- **Access tokens live 30 minutes** (`EXPIRED_APPEND_DURATION`), aligned with
  Java's `JwtAccessToken` (`expires_in: 1800`) since 2026-12-24. The earlier
  15-day relaxation was withdrawn per the maintainers' decision: a DSP ticket
  must outlive the access token, and the design intent is that the ticket is
  refreshed together with the token, so the token has to keep the 30-minute
  cadence (a 15-day token would either strand users at the edge with a 403
  the frontend never refreshes on, or force the ticket lifetime to 15 days).
  The frontend keeps the Java-era 30-minute refresh logic unchanged.
- **Refresh rotates and revokes the old access token**: with Redis reachable a
  refresh claims the old refresh key atomically (`GETDEL`), so the old refresh
  is dead and its paired old access token is revoked. Java keeps the old access
  token valid (on the parity scenario `auth.protected.valid-token`, Java 200 /
  Rust 401). The frontend has to replace the stored access token after a
  refresh.
- **No gateway session cookie**: Java's public entry is a Spring Cloud Gateway,
  which appends `Set-Cookie: KSP-Sign=…` / `KSP-Payload=uid=…&exp=…` to token
  responses (gateway login tickets used for session stickiness); Rust is the
  backend exposed directly with stateless JWTs and writes no such cookies (the
  `set-cookie` differences on the login / refresh / frontend-login cases). The
  frontend does not use these cookies.
- **`/.well-known/jwks.json` is reachable**: Java's api-core implements its own
  `JwkController` (direct on 13081 it answers 200) but the gateway on 13080 routes
  no such path, so the public entry answers 404; Rust serves the key set on the
  public entry. This is required for auditing and for life after the gateway.
- **`list_byid` accepts a bare array and an empty array**:
  `/api/marker/get/list_byid` in Java only binds a `MarkerSearchVo` object (a bare
  `[]` fails deserialisation → 400) and `/api/item/get/list_byid` only binds a
  `List<Long>` (an empty array reaches MyBatis `IN ()` → 500); Rust accepts both
  shapes and answers 200 + an empty list for an empty array. Both backends agree
  on non-empty arrays, so the frontend need not depend on either error code.
- **Fixed `WWW-Authenticate` wording**: an invalid token always answers
  `Bearer error="invalid_token", error_description="Invalid or expired token", …`
  and never echoes Java's decoder detail (`Missing dot delimiter(s)` etc.).

The same replay also confirmed the differences that are **not** to be fixed
(Java defects/crashes, see "Deliberately not replicated" above): 26 Java-500
crash scenarios and the two unported domains `/api/route/**` and
`/api/punctuate/**` (404 on Rust). The rest is run-scoped random ids / runId
prefixes and comparison noise.

### 2026-12-08 Two baseline defects found while re-checking the binary archives

A byte-level review of the `marker_doc` and `item_doc` archive domains turned up
two Java behaviours that are themselves unstable or stale. Rust does not copy
either of them:

- **`itemList` order is undefined on the Java side of `list_markers`.**
  `MarkerDaoImpl` has two producers: `refreshMarkerBinaryList` goes through
  `getMarkerVoGroups`, which explicitly calls
  `.sorted(comparingLong(itemId))`; `list_markers` and `list_byid` go through
  `listMarkerById`, which never sorts at all -- `generateMarkerItemInfo`
  accumulates into a `ConcurrentHashMap` via `parallelStream().compute(...)`,
  so the order depends on thread scheduling. Measured on the same data, Java
  returns `[2509, 119]` for marker 120 while the table stores `[119, 2509]` by
  `marker_item_link.id`. Rust emits a fixed ascending-by-link-id order so its
  own bytes stay reproducible; chasing an undefined order is neither possible
  nor desirable. The frontend `ArchiveSelector` reads
  `itemList[0].itemId` to pick the archive thumbnail area, and that value is
  already unstable on the Java side -- a baseline defect.
- **Java's `item_doc` / `marker_doc` archives silently drop the BETA group.**
  Java splits each `hidden_flag` group into pages through
  `CacheSplitterEnum.findSplitter(hiddenFlag)`, which matches splitters by
  **enum name**: `HiddenFlagEnum` has `NORMAL/INVISIBLE/BETA/EASTER_EGG` while
  `CacheSplitterEnum` only declares `NORMAL/INVISIBLE/TEST/EASTER_EGG`
  (`ItemCacheSplitter.splitTest` / `MarkerCacheSplitter.splitTest` correspond
  to flag 2 by position, never by name). `refreshItemBinaryList` /
  `refreshMarkerBinaryList` skip a group when `findSplitter` returns null, so
  the BETA pages are never written into Caffeine and never appear in the md5
  list — measured on identical data, Java `item_doc` serves 3,845 items while
  the live table holds 4,115 and the 270-item BETA group is missing.
  Rust keys its pages by flag id and exports the BETA page (visibility is
  filtered by the caller's role: only ADMIN and MAP_BETA see it, matching the
  audience Java's `RoleEnum.userDataLevel` design intends), so **page counts
  and item counts legitimately differ**. This is a Java-side defect left
  unfixed; archive comparisons still have to align both sides to the same data
  snapshot first. (An earlier revision of this document misattributed the gap
  to "Java caches being a process-start snapshot" — wrong: a stale Caffeine
  cache would also shrink the count, but the missing group is the
  splitter-name gap, verified in Java source 2026-12-09.)
- **Archive page MD5 must not be reused across implementations.** Field order
  now follows fastjson2's alphabetical output, but the byte streams still
  differ in three known ways:

  - **Null handling is different.** Java serializes every archive through
    `JSON.toJSONString(..., JsonUtils.defaultWriteFeatures)` whose feature set
    has no `WriteNulls`, so a null field's key is **omitted from the JSON
    entirely**; Rust's `serialize_compress_md5` (serde) emits the key with an
    explicit `null`. For a JS consumer the only visible difference is in
    destructuring defaults: `undefined` (Java) takes the default, `null`
    (Rust) does not. Rust currently keeps the explicit-null shape; it is a
    known difference, not parity.
  - Java's `ItemVo.createTime` / `updateTime` are `String` (with the occasional
    numeric legacy row).
  - The GZIP implementation and compression level differ as well.

  A Rust MD5 is only stable within Rust; clients must not share an archive
  cache key across backends.

> The 2026-12-08 fix collapsed `marker_doc` visibility onto the same
> `valid_marker_ids_query` the JSON endpoints use (adding the
> `marker_item_link` / `item` / `area` soft-delete filters and
> `area.hidden_flag`). After the fix `list_markers` returns exactly the Java
> marker set: 101,920 = 101,920, and the decoded payload is byte-identical in
> length at 24,139,153.

## 2026-11 response-envelope wave (Java → Rust dual-environment diff)

Input: the 2026-11-13 Java → Rust dual-environment comparison report. The

response envelope, the `users` dictionary and the list `data` shapes were

re-checked endpoint by endpoint against the Java source and closed (the

envelope contract is described in the [API reference](./api-reference.md#response-envelope)):

- **Success `message`**: a successful `CommonResponse` now carries the fixed

Java `Codes.SUCCESS` text 「成功」 instead of an empty string; error

envelopes keep their own business text.

- **`users` collection rule**: aligned with Java `UserAppenderService` — the

**creator ∪ last editor of the returned records** (most endpoints only took

the creator before, and the notice list took the whole filtered set), and the

lookup no longer filters soft-deleted users (Java `selectUserWithDelete`).

`POST /api/icon/get/single/{iconId}` and `POST /api/icon_type/get/list` now

attach `users` as well.

- **Default paging**: a body-less request is page 1 of 10 everywhere (Java

`PageSearchDto`). `POST /api/icon/get/list` used to return every icon while

still reporting `size: 10`, and `POST /api/history/get/list` defaulted to 20.

- **Implicit ordering**: queries that Java issues without ORDER BY (history,

icon, `icon_type`, notice) no longer get a Rust-invented sort, so a body-less

request returns the same rows as Java; `POST /api/item/get/list` gained the

Java `ORDER BY …, id ASC` tiebreaker and `POST /api/item/get/list_byid` sorts

by `sortIndex` descending. The notice list implements Java's multi-key

comparator sort (it used to sort by `sortIndex` descending regardless of the

requested `sort`) and fixes the filter semantics of `channels: []`,

`getValid: false` and blank `title`.

- **`POST /api/marker/get/id` result order (second-evaluation P3, registered
  deviation)**: Java issues this query without ORDER BY, so its row order
  depends on the heap layout and can change between requests; Rust deliberately
  returns the row set sorted by id ascending. The known consumers of that id
  list do not depend on the order.

- **`typeIdList` filter**: `POST /api/item/get/list` answered an empty page

for `typeIdList: []` (the frontend's default request when no type is picked),

where Java still joins `item_type_link` and requires a live link. Now: absent →

no filter, `[]` → items owning at least one live type link, non-empty → the

type filter (zero matches stays an empty page); the icon list treats an empty

list as no filter, like Java. Contract in the

[API reference](./api-reference.md#the-typeidlist-list-filter).

- **Element field sets**: dropped the fields the Java VOs do not have —

`delFlag` (history, `icon_type`) and `iconTag` (item); `countSplit` is always

`{}` and the item list reports `count: 0` when nothing is linked; user list

and invitation list records carry the full Java `SysUserVo` /

`SysUserInvitationVo` field sets (`version` / `updaterId` / `updateTime`);
`POST /api/item_common/get/list` records are the Java

`ItemAreaPublicVo` (its `id` is the link-row id, not the item id).

- **Role list**: `GET /system/role/list` always emits `sort: null` (Java's

`CglibUtil.copy` skips `int → Integer` properties), and the beta tester's

`code` changed from `MAP_NEIGUI` to the Java `RoleEnum.MAP_BETA` (the

frontend's `RoleTypeEnum` looks its permission mask up by this string).

Not in this wave, tracked as follow-ups: the invitation list's `code` /
`username` are fuzzy matches in Java; the notice `transformer` (HTML → Unity
rich text) is not implemented. (`users` maps on `item_type` / `area` lists and
fuzzy `username` search on the user list have since been closed; ~~the 200-row
`size` cap of every paginated domain truncates the frontend's 500-row full sync
requests (Java has no cap)~~ — closed on 2026-12-09 by the second fix wave: the
cap is now a registered guard of 10,000 rows, see "Pagination and list
filters" below.)

## 2026-12-01 business-layer wire-parity wave

- **Invitation scalar coercion & consume order**: `InvitationInfoRequest`,
  `InvitationConsumeRequest`, `InvitationUpdateRequest`, and
  `InvitationListRequest` now coerce JSON numbers and booleans to strings via
  `jackson::optional_string` (matching Jackson 2.12). `POST /system/invitation/consume`
  validates `username` blank → `code` blank → `validateInviteCode` → `(code,
  username)` match in Java's exact order and wording.
- **Invitation code format**: codes are generated and validated the way Java
  `SysUserInvitationDaoImpl` does — `sign1-sign2-uuid`, with `sign1` = sha256
  of `"site." + uuid` and `sign2` = md5 of `uuid + ".yuanshen"`, each truncated
  — so an invitation issued by either backend passes the other's check against
  the shared table. `POST /system/invitation/update` ignores the request's
  `code` when it creates an invitation and issues a signed one, exactly as
  Java does with a fresh entity; the `code` only survives when it already
  belongs to the `(code, username)` row being edited (this repository used to
  store the caller's code verbatim, or a 12-hex code when it was blank).
  `POST /system/invitation/info` rejects a non-signed code with
  `错误的邀请码，请重试` (it used to accept any stored code) and answers
  `data:null` for a well-formed code with no `(code, username)` match instead
  of looking the code up separately. The user created by `consume` now
  inherits the invitation's `remark` and `accessPolicy` (`[]` when unset or
  JSON `null`), stores a blank `nickname` as `""` and falls back to VISITOR
  when the invitation has no role (Java `consumeInvitation`).
- **User registration (`/system/user/register/qq` & `/system/user/register`)**:
  missing/null `username` and `password` reach the handler and return Java's
  HTTP 200 business error messages. `register/qq` now runs the full Java chain:
  blank check → ASCII QQ format `[1-9]\d{4,10}` → duplicate check → GBK-decoded
  QQ portrait verification (`r.qzone.qq.com`) → insert with `username = qq`,
  fetched `nickname`, `q1.qlogo.cn` `logo`, and `MAP_USER` role (ignoring request
  `logo`/`remark`/`accessPolicy`). Note: Tencent's portrait endpoint currently
  returns a `need login` payload, so QQ registration fails at step 4 on both
  Java and Rust. Deliberate Rust-only hardening retained: per-IP rate limit
  (first check) and `ensure_password_policy` (≥ 8 chars, placed after Java's
  blank/format checks).
- **`POST /api/marker/get/list_byid`**: restricted via `valid_id_list` subquery
  to markers with at least one `marker_item_link` pointing to a live, visible
  `item` in a live, visible `area` (matching Java `MarkerMapper.xml`).
- **`POST /api/marker/get/page`**: applies the same `valid_id_list` filter
  (Java `selectPageFilterByHiddenFlag`), so the page no longer lists markers
  whose items are all invisible. Java itself answers HTTP 500 for this endpoint
  (measured in the 2026-11-13 report; its mapper concatenates
  `${ew.customSqlSegment}` and `marker.hidden_flag` without an `and`), so
  there is no working Java baseline to diff against — the filter follows the
  evident intent of that SQL and the endpoint keeps working.
- **`marker_linkage.link_action`**: free-form nullable `Option<String>` on the
  wire and in storage (matching Java); unknown values such as `"LINE"` round-trip
  without 400 or decode errors and are skipped by `build_linkage_graph`. Writes
  follow Java's `StrUtil.blankToDefault(linkAction, "")`: an omitted, null or
  whitespace-only action is stored as the empty string, never NULL (databases
  created by this repository's early `init_db` declare the column NOT NULL);
  reads still tolerate NULL rows.
- **`*BinaryPurged` debounce & cache events**: `ws_broadcast_debounced` is now a
  trailing-edge 30 s debounce (matching Java `DebounceExecutor`). Marker create
  no longer emits `MarkerLinkageBinaryPurged`; the `IconTagBinaryPurged` event
  (unknown to both Java and the frontend) is gone — `DELETE /api/cache/iconTag`
  (an alias of the `icon` cache) and this repository's legacy tag / `tag_type`
  write endpoints now emit `IconBinaryPurged` instead; the `/api/cache/*`
  purge broadcasts go through the same debounce (Java's `CacheController`
  reaches them through `CacheService` too).
- **OAuth token `message`**: both `password` and `refresh_token` grants now
  populate `message` with `"账户登录设备或IP存在波动，请注意账号安全"` when the
  device/IP access policy fails (and `""` otherwise), matching Java
  `AuthorizationServerConfiguration`.
- **`marker::do_delete` history atomicity**: the `Deleted` history row is now
  recorded inside the delete transaction.
- **Response VO field parity with Java**: removed the non-Java `iconTag` field
  from `AreaVO`, `ItemTypeVO`, and `MarkerItemLinkVo` (also dropping the
  extra `tag`-table scans); removed `delFlag` from `MarkerVO`; removed
  `creatorId` from `MarkerLinkVO` and added nullable `extra` (serialising
  `"extra": null` when absent). This also aligns `marker_doc` JSON archive
  pages, `marker_link_doc` list blobs, and `itemList` inside marker history
  snapshots with Java.
- **`POST /system/action_log/list`**: added `version`, `creatorId`, and
  `updaterId` to `SysActionLogVo` and attached the `users` map (matching Java
  `SysActionLogController`). `action` is now a free-form `String` (matching
  Java `SysActionLogSearchVo` / `SysActionLogVo`): the request filter keeps
  Jackson scalar coercion and ignores blank values, the response echoes the
  stored action name as-is (rows written by other systems into the shared
  database, such as `DSP_ISSUE`, no longer fail to decode), unknown action
  strings run an ordinary equality query and return a standard `PageListVo`
  instead of an ad-hoc `{note: ...}` object, and the login entry written by
  this repository is always `"LOGIN"`.
- **`POST /system/device/list`**: added `version`, `creatorId`, `updaterId`,
  and the 6-field `ipRegion` object (`ClientUtils.Region`) to
  `SysUserDeviceVo`; when `IP2REGION_XDB_PATH` is set, a pure-Rust ip2region v2
  reader resolves IPv4 addresses, falling back to Java's unknown region object
  (`{isUnknown: true, country: "未知", ...}`) otherwise.
- **`POST /system/user/info/userList` search filters**: `nickname` and
  `username` now use wildcard-escaped substring `LIKE '%...%'` (blank values
  ignored), and `roleIds: []` means no filter like `null` (matching Java
  `SysUserDao.searchPage`).
- **`GET /api/res/get` & `PUT /api/res/upload/image`**: both now return
  `ResourceUploadVo`; unresolved or missing paths return
  `{"filePath": "", "fileUrl": ""}` instead of `{}`.

## 2026-12-09 write-path, archive and scoring wave (fix wave one)

Contract fixes verified endpoint by endpoint against the Java source, plus the
deliberate deviations where Java's own behaviour is broken. Every entry states
the endpoint, what Java does (class + method), what Rust does, and why.

### Write paths (area / icon / icon_type / item_type / item / item_common)

- **Optimistic-lock policy** (`area/update`, `icon/update`, `item_type/update`,
  `icon_type/update`): when the request carries `version`, the update is
  conditional on that client version — a stale `area/update` / `icon/update`
  answers `data:false` and writes nothing (Java `AreaService.updateArea` /
  `IconService.updateIcon`, `updateById(...) == 1`). When `version` is
  **absent**, Rust conditions on the version currently stored in the database
  and increments it (Java's `OptimisticLockerInnerInterceptor` skips both the
  check and the increment while the entity's version is null — only
  `icon/update` can hit that fresh-entity case; the other endpoints read the
  row first and `copyNotNull` keeps the stored version, so they already
  condition on it). Reason: concurrent writes must not silently drop each
  other.
- **`item_type/update` / `icon_type/update` with a stale `version`**: Java
  `ItemTypeService.updateItemType` / `IconTypeService.updateIconType` ignore
  the `updateById` affected-row count — nothing is written yet the answer is
  `data:true`. Rust refuses the write and returns the business error
  「数据已更新，请刷新后重试」 (HTTP 200 + `errorStatus: 500`; not 403 — the
  frontend logs out on any 401/403).
- **`item_type/update` / `icon_type/update` without a submitted `parentId`**:
  Java's `!Objects.equals(entity.getParentId(), dto.getParentId())` treats
  "absent" as a change and wrongly marks the original parent a leaf
  (`recalculate*IsFinal(parentId, true)`); Rust only relinks the old and new
  parents' `isFinal` when an explicitly different `parentId` was submitted.
- **`item/update/{editSame}`** (Java `ItemService.updateItem`):
  - `typeIdList` absent or `null`: Java's `new HashSet<>(null)` throws NPE →
    500; Rust keeps the existing links untouched.
  - `editSame == 1` where the item itself already matches the same-name set:
    Java's `itemIds` is not deduplicated — the answer repeats `[id, id, …]`,
    history rows and `item_type_link` inserts are written twice; Rust dedups
    in first-appearance order.
  - an `id` that does not exist in the database: Java does not error
    (`selectList` misses → skip) but still includes the id in the answer; Rust
    behaves the same (the answer keeps the id) while only writing type links
    for items that really exist.
  - `defaultCount`: Java `updateItem`'s `.set(...)` list omits the field, so
    editing it never takes effect; Rust updates it when submitted.
  - Rust's `itemIds` is exactly `[own id] + not-deleted same-name items looked
    up by the request's new name`, and the route compares `editSame` strictly
    to `1` (Java is `editSame.equals(1)`, so `editSame = 2` edits only the
    item itself). The response is a `List<Long>` of `allItemIds` (same as Java
    and the frontend's `listItemById({ data: ids })`).
- **`icon/update` with a stale version**: Java rewrites `icon_type_link` first
  and only then discovers the version mismatch and returns `false` — and a
  `false` return does not roll the `@Transactional` back, so the category
  links stay rewritten; Rust compares the version first and, on a stale one,
  touches neither the icon row nor the links, answering `data:false`.
- **`area/update` / `icon/update` with a missing or unknown `id`**: Java's
  `selectOne` returns null and the code NPEs → 500; Rust returns the business
  errors 「地区不存在」 / `Icon not found`.
- **`DELETE /api/area/{id}` cascade**: Java's `deleteMarkerAndItemInArea`
  passes `areaIdList` to `deleteBatchIds` (deleting area ids as if they were
  item ids); Rust soft-deletes by item id, and the whole cascade (subtree
  areas, items, marker-item links, exclusive markers, parent `isFinal`
  recalculation) commits in a single transaction (Java `deleteArea` is
  `@Transactional`; Rust previously had no transaction).
- **`item_type/add`** always creates the node as a leaf (Java
  `addItemType.withIsFinal(true)`); **`item_type/move/-1`** promotes a child
  type to root (Java `moveItemType` does not require the target to exist).
- **Icon tag validation (alignment fix, not a deviation)**: `icon/add` does
  not trim the tag, blanks answer 「图标标签不能为空」, duplicate detection
  includes soft-deleted rows (Java `getIcon(tagName, true)`) and the message
  is 「图标标签 [x]已存在」 (no space); `icon/update` duplicate detection
  looks at other live icons only (`getIcon(tagName, false)`) and the message
  is 「图标标签 [x] 已存在」 (with a space); a missing `urlVariants` stores
  `{}` (Java `JsonUtils.merge(new HashMap<>(), …)`).
- **Partial-update semantics (Java parity, contract update)**: the business
  fields of `icon/update`, `icon_type/update`, `item_type/update` and
  `item/update` are all nullable — an omitted or `null` field keeps the
  stored value (Java `BeanUtils.copyNotNull` / MyBatis-Plus `NOT_NULL`
  strategy).
- **`item_common/delete/{itemId}`** answers whether a row was really deleted
  (`rows_affected == 1` on a live link row); a repeat delete or an unknown
  item answers `data:false` (same as Java
  `ItemCommonService.deleteCommonItem`'s `delete(...) == 1`).
- **`icon_type/add` without a `parentId`** (alignment fix): Java
  `IconTypeService.addIconType` refuses a null id and a null parent with
  「图标类型ID不允许与父ID相同，会造成自身父子」; Rust used to create a
  nameless root instead. An omitted and an explicit `null` `parentId` both
  answer that business error now.
- **`update_time` on business updates (bug fix)**: every `update_safety`
  write stamps `update_time` and only touches live rows (`del_flag = false`),
  matching MyBatis-Plus `updateFill` and its logic-delete filter.
  `Entity::update` never runs the `before_save` hook, so updates used to keep
  the creation time. A row soft-deleted between the caller's read and its
  write now surfaces as the optimistic-lock conflict
  「数据已更新，请刷新后重试」.

### Binary archives and scoring

- `item_doc` / `marker_doc` keep the BETA page: Java drops the group through the
  `CacheSplitterEnum` name gap (see the 2026-12-08 section above); Rust does
  not replicate the defect.
- **`marker_doc` pagination archives**: markers ascend by id; each marker's
  `itemList` ascends by itemId (Java `getMarkerVoGroups` sorts with
  `.sorted(comparingLong(itemId))`); markers without a live item link are not
  archived (Java filters `itemList`-empty markers out the same way);
  `list_markers` and the diff snapshot keep their existing order semantics.
- **`item_doc`**: `typeIdList` ascends by typeId; `count` only sums the buckets
  the group's flag can cover (Java `getItemVoGroups`).
- **`icon_doc`** emits the 11 fields of Java `IconVo` (`version`, `id`,
  `creatorId`, `createTime`, `updaterId`, `updateTime`, `tag`, `typeIdList`,
  `url`, `urlVariants`, `description`) and no longer emits the legacy `name`.
- **`marker_link` graphs** use deterministic, globally unique relation ids
  `c{seq}` (each group used to restart at `c0`, so relations of different
  actions in one group overwrote each other in `relRefs`); Java assigns a
  random UUID per relation (`AccumulatorCache.newId()` →
  `IdUtil.fastSimpleUUID()`), Rust switched to a deterministic counter so the
  same data always exports the same md5.
- **Deterministic archive order (bug fix)**: `icon_doc`, `tag_doc`,
  `marker_link_doc` (list and graph) and the linkage lookups behind
  `marker_doc` read their rows in primary-key order, and the `TRIGGER_ALL` /
  `TRIGGER_ANY` caches of `marker_link` merge in first-seen order. Without an
  explicit `ORDER BY` the row order is the physical layout, so the md5 of
  unchanged data could differ between two processes (Java has no `ORDER BY`
  either and inherits the same layout).
- **score audit columns (bug fix)**: `score_stat.creator_id` / `updater_id`
  hold the generating operator and `user_id` the contributor (Java
  `ScoreGeneratePunctuateHelper.getScoreData`). Rust wrote the contributor
  into all three, which violated `fk-score_stat-creator_id` whenever the
  contributor was not a user (id `0`).
- **score**: generated / queried only when `scope == "PUNCTUATE"`; any other
  scope makes generate answer `ok` without writing and data answer an empty
  array (same as Java `ScoreGenerateService` / `ScoreDataService`).
  `score/data` attaches a 6-field `SysUserSmallVo` per row
  (`username` / `nickname` / `qq` / `phone` / `logo` / `remark`), including
  soft-deleted users (Java `UserAppenderService` / `selectUserWithDelete`); a
  missing user yields all six fields `null`.
- **Archive md5 rules**: fields serialize in alphabetical key order and null
  keys are emitted explicitly (Java omits them — see the 2026-12-08 section
  above); an md5 is stable **only within one implementation** and must never
  be shared across implementations as a cache key.

### Running and testing

- **`DB_HOST` / `REDIS_HOST` now default to `127.0.0.1`** (previously
  `localhost`): on Windows `localhost` resolves to `::1` first and Docker
  Desktop published ports often listen on IPv4 only, so the connection hung
  until the timeout instead of falling back. MinIO's default address is
  unchanged (HTTP clients fall back between address families themselves).
- **Real-database test gating**:
  - with `GCS_TEST_DB` unset the DB tests skip; **once it is set, a Postgres
    connection failure fails the test** (no longer counted as passed);
  - the new `GCS_TEST_REDIS`: when set, a missing / unreachable / failed-PING
    Redis fails the test too; when unset the test degrades and prints a
    notice;
  - `res_db` needs MinIO; CI's `DB integration` job does not run it;
  - CI's `DB integration` job now sets `GCS_TEST_DB=1 GCS_TEST_REDIS=1` with
    explicit `DB_HOST` / `REDIS_HOST` and `DB_SCHEMA=gcs_test_ci`, and runs
    twelve binaries in one invocation, alphabetically (`user_db`, `api_db`,
    `redis_cache_db`, `write_integrity_db`, `write_validation`, `oauth_client_db`,
    `system_contract_db`, plus `tag_domain`, `score_parity_test` and
    `marker_create_validation` added by the second wave, `login_policy_db`
    added after it, and `migration_chain_test` added with the test-schema gate);
  - running several workspaces locally in parallel: every runner needs an
    exclusive `DB_SCHEMA` (the tests drop and recreate the tables of the
    configured schema) **and an exclusive Redis instance** — the backend
    caches archive results in Redis database 1 (the index is hard-coded in
    `packages/database/src/lib.rs`, there is no env override), keys shaped
    `binmd5:result:{epoch}:…`; two schemas sharing one Redis read each other's
    archive pages, producing false failures or false passes;
  - running the DB tests on Windows equally requires a reachable IPv4
    loopback (the default host is already `127.0.0.1`; if you set it
    explicitly use `127.0.0.1`, not `localhost`).
- **Bind widths (contributor rule)**: sqlx caches prepared statements per
  connection by SQL text and never re-checks the parameter types on a cache
  hit. Two call sites behind the same SQL text must therefore bind the same
  integer width — a bare literal `-1` is `int4` while an `i64` id is `int8`,
  and the width that runs first on a connection makes every later call with
  the other width fail on it ("incorrect binary data format in bind
  parameter N") until the pool recycles the connection. The `icon_type` /
  `item_type` / `tag_type` root lists and their updates were exactly such a
  pair (intermittent 500s). Rule: an integer compared with a column carries
  the column's Rust type (`-1i64`, `0i32`). The `source_guard` test parses
  the workspace and rejects bare or mismatched literals; `write_integrity_db`
  pins the failure on one physical connection.

## 2026-12-09 authz and system-domain wave

- **Notice rich-text `transformer: "Unity"` is not implemented**: Java's
  `H2UnityTransformer` (a jsoup whitelist-sanitize + tag-mapping pipeline,
  20 files under `helper/transformer/`) converts HTML into Unity rich text;
  Rust returns content unchanged when the transformer is unknown **and** when
  it is Unity — "an unknown transformer leaves the content alone" matches
  Java's `HtmlTransformerEnum.find` miss, but on the `Unity` path the two
  backends' outputs differ (Java returns converted text, Rust returns the raw
  HTML). Still tracked as an open follow-up (see the follow-up list in the
  2026-11 envelope wave above).
- **Notice `add` without `title`** stores an empty string; Java inserts NULL
  and then NPEs when the list sorts by title
  (`String.CASE_INSENSITIVE_ORDER`).
- **`POST /system/archive/save/{slot}`** creates the slot when it does not
  exist (Java `saveArchive` NPEs on the null entity → 500).
- **`restore` on a missing slot** answers 「存档为空，无历史存档」 (Java's
  `restoreArchive` NPEs on that path → 500).
- **`update_safety_strict` answers the business error
  「数据已更新，请刷新后重试」 on optimistic-lock conflicts** where Java
  answers `data:false` (area / icon update with a submitted stale version) or
  `data:true` while writing nothing (`item_type` / `icon_type`). The wave-one
  write-path entries above keep Java parity where Java itself returns
  `data:false` (area / icon with a client version); the business error covers
  the remaining conflict paths (no client version submitted, and all of
  `item_type` / `icon_type`).
- **Notice validity fields fall back to `now` when unparseable** (Jackson in
  Java answers 400); pre-existing behaviour, registered for the record.
- **Gateway config drift and notice write access**: the in-repo Java
  `bootstrap.yml` has no `/api/notice/**` → MAP_MANAGER entry, but the live
  Nacos config does; Rust follows the **live configuration** and lets map
  managers add / update / delete notices (`ExtractManager`). The live
  configuration is authoritative.
- **Visitor threshold (`ExtractMapUser`)**: `/system/role/list`,
  `/system/user/info/**`, `/system/user/update`,
  `/system/user/update_password`, `/system/archive/**`, `/api/history/get/**`
  now answer VISITOR (role 5) and anonymous client-credentials tokens with an
  empty-body 403 (matching the Java gateway `SecurityFilter` sort
  comparison); the function-level `require_non_anonymous` stays as defense in
  depth. **Frontend impact**: the frontend logs out on any 401/403, so a
  signed-in role-5 user hitting these paths is logged out — identical to
  Java.
- **`POST /system/user/info/userList` is tightened to MAP_MANAGER**: the Java
  gateway opens it to any signed-in user (returning every user's phone / QQ /
  remark); Rust restricts it — a safer deliberate tightening, registered
  here.
- **`GET /system/user/info/{id}`**: reading another user with a role below
  MAP_MANAGER answers the business error
  「权限不足，无法查看其他用户信息」 (HTTP 200 + `errorStatus: 500`, not 403,
  no logout; Java `SysUserController.getUserInfo`); a missing user answers
  「用户不存在」 (Java `SysUserDao.getUserNotNull` text); authorized callers
  get the full 12-field `SysUserVo` (including `version` / `updaterId` /
  `updateTime` / `qq` / `phone` / `accessPolicy`) — the route layer no longer
  masks fields.
- **`POST /system/user/update` on another user's profile** answers the
  business error 「权限不足，无法更新其他用户信息」 (no longer a real 403);
  **`POST /system/user/update_password` for another user** answers
  「无法更改其他用户的密码！」 with **no admin bypass** (Java has none either;
  admins change passwords through `update_password_by_admin`).
- **User write messages aligned with Java** (`SysUserDao.getUserNotNull`,
  `SysUserService.updatePassword`): updating, re-passwording or resetting a
  missing user answers 「用户不存在」 (previously "User not found"); a wrong
  old password answers 「密码错误」 as a business error (previously a real
  400); `update_password` applies the "other user" rule before the password
  policy, the order of `SysUserController.updatePassword`.
- **Notice write semantics** (aligned with `NoticeService`): `add` / `update`
  reject an absent / null / empty `channel` with 「公告频道不能为空」
  (business error, not 400); `update` is a partial update (omitted or `null`
  `title` / `content` / `sortIndex` keep their stored value, whereas
  `validTimeStart` / `validTimeEnd` are always written explicitly so omitted
  or `null` clears them — the only two columns Java `.set`s); `update` stamps
  `updaterId` with the caller (Java `Notice.updaterId` carries
  `fill = INSERT_UPDATE`); deleting or updating a missing notice answers
  `data:false` instead of an error (Java `1 == mapper result`); the list's
  `transformer` is a free string, unknown values are ignored; the list's
  `createTime` is always `null` (Java's `NoticeDto` has no such field).
  A submitted `version` is honoured like Java's
  `OptimisticLockerInnerInterceptor`: one that differs from the stored
  version answers `data:false` without writing (the frontend posts the whole
  `NoticeVo` back); an omitted version means no comparison.
- **`POST /api/history/get/list` time filters parse as milliseconds**:
  `createTimeStart` / `createTimeEnd` are `java.sql.Timestamp` fields in Java
  (`HistorySearchDto`), and Jackson's `_parseDate` accepts exactly three
  shapes: an integer (epoch milliseconds, within int64), an all-digit string
  (epoch milliseconds) and a date-time string (ISO-8601, date-only too). A
  JSON float, a string with a fraction or an exponent and a number beyond
  int64 fail at deserialization (400), as in Java. Rust previously parsed
  seconds (a millisecond range silently returned an empty page). A value
  inside int64 but beyond the representable range fails as an internal
  error (Java hits the SQL datetime overflow → 500 「请求失败」).
- **Archive slot messages aligned** (Java `SysUserArchiveService`):
  `last/{slot}` and `history/{slot}` on a missing slot both answer
  「存档不存在」 (previously `last` answered `data:null` and `history`
  answered 「槽位不存在」); `PUT /system/archive/{slot}/{name}` on an occupied
  slot answers 「槽位下标冲突，请重新选择下标」 (Java
  `createSlotAndSaveArchive`; Rust previously overwrote the history);
  `rename` / `delete` keep 「槽位不存在」.
- **`POST /system/action_log/list` echoes `extraData` as an arbitrary JSON
  object**: Java's `SysActionLog.extraData` is a `Map<String, Object>`;
  shared databases contain gateway-written `DSP_ISSUE` rows
  (`{"sign","exp","traceTag"}`), and Rust's strongly-typed decoding used to
  fail every page containing one.
- **`POST /system/user/info/userList` gains the `updateTime+` /
  `updateTime-` sort keys** (the SortConfig of Java
  `SysUserDao.searchPage` registers id / nickname / createTime / updateTime;
  Rust used to answer 400).

## 2026-12-09 second fix wave (config traps / tag domain / scoring / marker and item / resources / login access policy)

Fixes made after checking each finding of the second evaluation round
(2026-12-08) against the frozen Java sources, plus the registrations for cases
where Java itself is wrong or Rust keeps a hardening of its own. The tag domain
does not exist on the Java side; its consistency baseline is the neighbouring
domains (`icon` / `icon_type`).

### Configuration traps

- **Every boolean switch shares one truth table**
  (`packages/utils/src/env_flags.rs`): a switch that is off by default turns on
  only for `1` / `true` / `yes` / `on` (trimmed, case-insensitive) and every
  other spelling keeps it off — `REDIS_REQUIRED`, `SKIP_ACCESS_POLICY`,
  `JWT_ACCEPT_HS256`, `TRUST_PROXY_HEADERS`; the switch that is on by default
  (`WS_AUTH_REQUIRED`) turns off only for `0` / `false` / `no` / `off`. The
  first three used to compare with the exact string `true`
  (`REDIS_REQUIRED=TRUE` silently degraded instead of failing closed while
  Redis was unreachable), while `TRUST_PROXY_HEADERS` trusted the proxy headers
  as soon as the variable existed (even with the value `false` or empty), so a
  client could forge its address.
- **Proxy header parsing** (with `TRUST_PROXY_HEADERS` on): the client address
  is read from `X-Real-IP` and then `X-Forwarded-For`; a value that is not an
  IP address (such as `not-an-ip`) is ignored and the next candidate is tried,
  falling back to the connection address — a malformed value used to become an
  HTTP 500. Deliberate differences from Java `ClientUtils.getClientIpv4`: the
  header order is reversed (Java reads `X-Forwarded-For` first); Java also
  reads `Proxy-Client-IP` / `WL-Proxy-Client-IP` / `HTTP_CLIENT_IP` /
  `HTTP_X_FORWARDED_FOR`, four equally forgeable headers that Rust ignores;
  Java accepts IPv4 only, Rust also accepts IPv6.
- **Scope of `REDIS_REQUIRED`**: it governs `oauth_parse_token` /
  `oauth_refresh_token` only. Login failure counting and IP rate limiting do
  not read it — they always fall back to an in-process map when Redis is
  unavailable.
- **`RUST_LOG` is honoured**: logs are filtered by `env_logger` directives
  (such as `debug`, `info,_router=warn`), defaulting to `info`; the level used
  to be hard-coded, so `RUST_LOG=debug` had no effect. The `LOG_DIR` file
  output is unchanged.
- **Deploy script and templates**: `deploy/deploy.sh` strips the blanks around
  `HOST_PORT`, prints the loopback access URL for `::` / `[::]:` binds the way
  it already did for `0.0.0.0:`, and reads the health check through a process
  substitution instead of a pipe (under `pipefail` an early-exiting `grep -q`
  could make a healthy container look unhealthy); the `REDIS_HOST` /
  `REDIS_PORT` of `deploy/docker-compose.yml` can be overridden from
  `deploy/.env` to point at an external Redis; the comments of both
  `.env.example` templates were rewritten to match the actual runtime
  behaviour, with placeholder domains for every example address; `just run`
  loads the root `.env` (shell environment wins, a missing file is ignored, the
  `run` recipe only).
- **Every crate inherits the workspace package fields** (`authors` / `edition`
  / `publish` / `rust-version`), so the declared MSRV applies to each crate.
- **Documentation site build**: `docs.yml` no longer downloads the newest
  prebuilt lagrange binary; it checks out the pinned v0.3.48 sources and builds
  their `packages/webui` renderer (see the building guide).

### JSON scalar shapes and the small P3 registrations

The 2026-12-08 report grouped a handful of wire-shape differences as P3.
None of them changes behaviour; they are recorded here so the follow-up list
is honest about what stays different.

- **Scalar spellings**: `linkageId` is an empty string on Java and `null` on
  Rust; an `item` list's `typeIdList` is `null` on Java and `[]` on Rust;
  millisecond timestamps go out as `1700000000000.0` on Rust versus an integer
  on Java (both parse the same). The notice `createTime` item has since
  converged: both sides emit `null` (Java's `NoticeDto` has no such field;
  this list originally stated the direction backwards). The real frontends
  never branch on these distinctions.
- **Relation-row audit columns**: when a `*_link` row has a NULL
  `create_time`, Rust synthesises `updateTime = createTime` and emits an
  explicit `null`, where Java leaves both absent.
- **`accessPolicy` prefix**: rows written by Java carry the bare enum name
  (`same_last_ip`); Rust deserialises both spellings and always serialises the
  prefixed contract form (`ip:same_last_ip`). A Java client reading a Rust
  response therefore sees the prefixed value it already understands.
- **Anonymous token rejection shape**: on endpoints the Java gateway gates at
  MAP_USER (`/api/history/get/**`, archive, the role list, score generate —
  the routes carrying the visitor gate), Rust now also returns the empty 403,
  same as Java; the 200 + business-envelope shape survives only where the
  rejection still happens at the business layer (the `require_non_anonymous`
  defence in depth, e.g. the `icon_type` / `item_common` / cache lists). Both
  refuse the request.
- **Token claims**: Rust tokens carry `sub` / `jti` / `iss` / `aud` / `iat` /
  `exp` / `token_type` only. Java adds `user_name` / `authorities` / `userId` /
  `env`. Nothing in the Rust deployment reads them (the frontend uses the login
  response body and never decodes the JWT), but a Java gateway fed a Rust token
  would not find the claims it authorises from — that mixed deployment is not
  supported, and the `env` gate Java applies has no Rust equivalent.

### A second-evaluation finding that does not hold: archive Content-Type

The 2026-12-08 report listed every `*_doc` endpoint as returning
`application/json` on Java versus `application/octet-stream` on Rust. Checking
the frozen Java sources, no archive controller declares `produces`, and every
archive handler returns `byte[]` — Spring's default for that return type is
`application/octet-stream`, exactly what Rust sends. The endpoints that answer
`application/json` are the `*_bin_md5` / `*_graph_bin_md5` lists, which return
`R<List<BinaryMD5Vo>>` on Java and the same JSON envelope on Rust. Both sides
draw the line in the same place, so this entry is struck from the follow-up
list rather than "fixed".

### Deploy-time traps found on the 2026-12-10 rollout

- **A multi-line PEM in a compose `env_file` never parses.** The file format
  cannot carry a multi-line value, so `JWT_RSA_PRIVATE_KEY_PEM` sat there as one
  line with literal `\n` escapes — the backend received the two characters
  `\` + `n`, failed to parse the key, and silently fell back to HS256 (the log
  says `failed to parse RSA private key PEM ... falling back to HS256` and
  `/.well-known/jwks.json` answers `{"keys":[]}`). Nothing fails, so the
  deployment looks fine while it is actually issuing HMAC tokens. Both PEM
  variables now decode the escapes when they are read, so the single-line
  spelling works with no wrapper; verify a rollout by checking that the JWKS
  lists `genshin-cloud-rsa-v1`.
- **The saturation guard does not make an absurd window cheap.** A generate
  request whose bounds are out of range saturates to `0001-01-02` /
  `9999-01-01`, which is what keeps it from silently rewriting "today" — but
  that window now covers the whole history and the handler scans it, so on real
  data the request hits the 60-second request timeout and answers 408. Do not
  use it as a bulk cleanup; soft-delete the rows instead (see
  `deploy/README.md` section 6).

### Tag domain (tag / tag_type)

Java has neither domain; the following changes bring them onto the same
contract as icon / icon_type. On a method mismatch Rust answers 405 (with the
normalized `Allow` header) at the routing layer first, while the Java gateway
authorises before judging the method, so lower roles get 403 first. The
domain is Rust-only and this ordering difference has no security impact.

- **`PUT /api/tag/add`** answers with the common `R<Long>` envelope (`data` =
  the new tag id) instead of a bare `{"id": N}`. **Breaking wire change** — the
  admin frontend does not call this route.
- **`POST /api/tag/update` and `POST /api/tag_type/update`** are partial
  updates: absent or `null` fields keep the stored value; `version` is optional
  — a value that differs from the stored one answers the business error
  「数据已更新，请刷新后重试」, an absent / `null` one skips the check (the
  `OptimisticLockerInnerInterceptor` semantics for a null version).
  `tag_type/update` now stamps `updater_id`; renaming a tag rewrites
  `tag_type_link.tag_name` as well.
- **`POST /api/tag/get/list`** now fills `typeIdList` (resolved through
  `tag_type_link`) and `url` (the icon address, rewritten through
  `ICON_PROXY_BASE`) with real values — both used to be a constant empty array
  / empty string; a `typeIdList` filter whose hit set is empty still filters
  (an empty page); same-name tag rows on one page share one `typeIdList`. The
  `url` of **`POST /api/tag/get/single/{name}`** is rewritten the same way.
- **`POST /api/tag_type/get/list`** has one source of truth for the parent
  condition: `typeIdList` wins and filters verbatim (`[-1]` = roots, `[id]` =
  the direct children of that node, `[-1, 5]` = the roots together with the
  children of 5, `[0]` matches nothing), `parentId` is the single-value
  fallback, both absent = the root layer, an empty array = an empty page. The
  two conditions used to AND into an always-empty predicate. `isTraverse` is
  accepted and ignored (Java `listIconType` has no such field either).
- **`DELETE /api/cache/iconTag`** (and the `/icon_tag` alias) now really
  invalidates the in-process cache and the Redis result cache of the binary
  archive — it only broadcast the WS event, so clients kept the stale
  `tag_doc` md5 until the TTL expired. The `tags` argument can only invalidate
  as a whole (the blob is all-or-nothing).
- **`DELETE /api/tag/{tagName}`**: the soft-deleted `tag_type_link` rows now
  record `updater_id` / `update_time`.

### Score generation (`POST /api/score/generate`)

Corrections made by walking Java `ScoreGeneratePunctuateHelper` step by step.
The punctuate leaderboard loses its phantom counts; the systematic drop of
`totalCount` is the intended result of the correction, not lost data.

- **Nulls are normalised before comparing** (alignment fix): Java deserialises
  every history into a `MarkerDto` and normalises the inputs through the
  ActionsPre handlers of `getDiffConfig` — a null `hiddenFlag` / `refreshTime`
  becomes 0, a null text field becomes the empty string, numbers and booleans
  take their string form. Rust used to keep null, so with Java-era (missing
  keys) and Rust-era (explicit nulls) histories mixed, `null` versus `0` and
  `null` versus `""` were each counted as a modification. Audit fields are
  outside the handlers and stay as they were (`null` versus a value still
  counts).
- **The synthesized finalize snapshot carries all four audit keys**
  (alignment fix): Java `getFinalizeHistory` builds the closing record of a
  marker without a later history through `BeanUtils.copy(marker, MarkerDto)`,
  so `creatorId` / `createTime` / `updaterId` / `updateTime` all take part in
  the comparison. The Rust snapshot carried 11 keys, so every such marker
  gained four phantom modifications on its last pair.
- **`chars` always holds the `markerTitle` / `content` keys** (alignment fix):
  Java accumulates both keys for every adjacent pair of records
  unconditionally (the key lands at distance 0 too); Rust used to accumulate
  only when the distance was greater than 0, so `score/data` could expose an
  empty `chars`.
- **Levenshtein counts UTF-16 code units** (alignment fix): Java
  `DiffUtils.Levenshtein` iterates code units, so inserting or deleting one
  astral-plane character (emoji, Extension-B hanzi) costs 2. 😀 and 😂 are at
  distance 1 (they share the high surrogate). BMP-only texts keep their
  distances.
- **`startTime` / `endTime` outside the representable range** (defect fix): a
  failed parse used to fall back to "now", so an absurd generate request
  cleared and rewrote the `score_stat` buckets around "today". The window now
  saturates to the database range (`0001-01-02` / `9999-01-01`, a day of margin
  on each side for the +08:00 day alignment), answers `ok`, and neither clears
  nor writes a row.
- **Time-zone baseline (registered)**: Rust works on +08:00 day boundaries
  throughout (the same days the frontend date picker selects). Java takes the
  boundary from the JVM default zone (`TimeUtils.toFirstSecondOfDay` uses
  `Calendar.getInstance()`); with the Docker deployment shipped in the
  repository (no `TZ` on the api container) the JVM runs UTC, so the +08
  `[D 00:00, D+1 00:00)` picked in the frontend is effectively the +08 window
  `[D 08:00, D+2 08:00)`, and the literal times stored in `score_stat`
  differ. **The 2026-11 wave entry above ("aligned to +08:00 calendar days
  (Java `calculateSpan`)") presents Java as +08:00-aligned; this entry
  supersedes it.** (Whether the test server sets `TZ` was not verified.)
- **One-time cleanup at cutover (operations)**: Java-era `score_stat` rows
  left in the database are not cleared when Rust regenerates (the clear
  condition uses the +08:00 window), and wide-range queries double count
  them. At cutover, call `POST /api/score/generate` once per affected day `D`
  with the frontend's two-day window `[K, K+1]`, where `K` is the UTC date of
  that row's `span_start_time` (a Java DAY bucket is `K 00:00:00Z ..
  K 23:59:59Z`); that request clears the window
  `[(K-1) 16:00Z, (K+1) 15:59:59Z]`, so
  that call covers the row, the Java
  rows are soft-deleted, and Rust rewrites the +08:00 buckets from the same
  data. Do not shift the window a day forward — its start would fall after
  the Java row and leave it in place. Inventory of the Java rows:

  ```sql
  -- read-only inventory: rows written by Java
  -- (rows written by Rust always start at 16:00:00 UTC)
  SELECT * FROM score_stat
  WHERE scope = 'PUNCTUATE' AND span = 'DAY' AND del_flag = false
    AND extract(hour FROM span_start_time) <> 16;
  ```

  The steps are also in section 6 of `deploy/README.md`.
- Unchanged registrations: a history `content` that is not a JSON object makes
  Java fail the whole generation (NPE) while Rust continues with an empty
  object; `score/data` reads at most 100k rows; a null `user_id` is stored
  as 0.
- New DB-backed parity test `score_parity_test.rs`: a hand-computed minimal
  dataset compared key by key with the Java projection.

### Marker create, item create, token header

- **`PUT /api/marker/single` (create) requires a well-formed position**: a
  missing or `null` `position` answers the business error 「点位坐标不能为空」;
  anything but "x,y — two finite numbers" answers 「点位坐标格式不正确」. Both
  are refused before any SQL and write nothing. Java has no such check: a
  coordinate-less create ends in a 500 on Java (an empty body NPEs on
  `itemList.parallelStream()`; the `position` column is NOT NULL without a
  default), so no Java contract ever stores a marker without coordinates.
  **The `position` entry of "request fields relaxed to serde defaults" in the
  2026-10 wave above is void from this wave on**; the other fields
  (`markerTitle` / `itemList` / `markerCreatorId` / `hiddenFlag`) are
  unchanged.
- **Null semantics of `PUT /api/item/add`** (Jackson alignment): a `null` or
  missing `defaultContent` is stored as NULL (the extractor used to answer
  400); a `null` or missing `defaultCount` becomes 1 (Java stores the column
  default 1; Rust used to store 0); a `null` or missing `typeIdList` creates
  no type link (previously 400). An explicit non-empty list is still validated
  with 「类型ID错误」.
- **RS256 token headers carry `kid`** (RFC 7515 §4.1.4): the current signing
  key is `genshin-cloud-rsa-v1`, so an external verifier can pick the key from
  the JWKS; HS256 mode carries no `kid`. The Java JWS header is only
  `{"alg":"RS256"}`.
- **The `transformer` of the notice list is a free string**: unknown values are
  ignored and the content is returned as is (Java `HtmlTransformerEnum.find`
  returns null). Fixed in wave one; this wave adds a regression test that
  needs no database.
- Unchanged registrations: the `transformer=Unity` rich-text conversion is
  still unported (see the authz and system-domain wave above); adjacent
  Jackson scalar-coercion differences (the real frontends never send these
  shapes): a numeric-string `ItemAddRequest.areaId` is 200 on Java / 400 on
  Rust, a numeric `markerTitle` is coerced on Java / 400 on Rust, an unknown
  notice `channel` string is accepted on Java / 400 on Rust; a missing notice
  `title` becomes the empty string on Rust versus a 500 on Java.

### Resource upload and image proxy rewriting

- **`PUT /api/res/upload/image`** (aligned with Java
  `ResourceController.uploadImage` and `ResourceService.uploadImage`):
  - `filePath` is read from the multipart form field and from the `?filePath=`
    query parameter (Java `@ModelAttribute` binds both channels); when both
    carry a value the form field wins — a Rust decision, not Java behaviour.
  - Only the file part named `file` is uploaded (Java `@RequestParam("file")`);
    other file parts are ignored.
  - Failure copy and validation order follow Java (HTTP 200 + `errorStatus:
    500`): no file → 「请上传有效图片文件」; MinIO not configured →
    「服务器参数错误，无法上传图片」; blank `filePath` → 「文件路径不能为空」;
    bucket missing → 「存储空间不存在，无法上传文件」; path already exists →
    「当前文件已存在，请更换文件路径」; write failed → 「文件上传失败」. The
    MinIO error details only go to the server log.
- **`GET /api/res/get`**: a missing bucket / unconfigured MinIO answers
  「存储空间不存在，无法读取文件」; **the role gate tightened from any
  signed-in user to MAP_PUNCTUATE** — the MAP_PUNCTUATE group of the Java
  gateway `bootstrap.yml` contains `/api/res/**` regardless of method, the
  same as upload. The evaluation's permission matrix did not cover this
  endpoint, and whether the live Nacos gateway configuration matches the
  repository was not verified; the frontend logs out on any 401/403, so a live
  configuration that really admits lower roles would show a behaviour
  difference here.
- **`ICON_PROXY_BASE` image URL rewriting** (Rust-only, no Java counterpart;
  the 2026-10 second-wave entry above is superseded by this one):
  - Unset / blank / slashes-only = off. Output shape
    `{ICON_PROXY_BASE}/cdn/img-proxy?u=<source URL>`. The trigger is an
    address containing any host listed in `ICON_PROXY_HOSTS` (comma-separated;
    defaults to the dev MinIO image store, whose missing CORS headers block
    browser-side fetch; setting the variable replaces the default, so list both
    the new and the legacy host when moving to another object store such as
    RustFS); every trigger host is also on the `/cdn/img-proxy` allowlist
    (pinned by a router unit test).
  - **Idempotent**: an address already in proxy form is unwrapped to its
    source first and rewrapped with the current base, so it never gains a
    second layer. After the admin frontend resubmits an uploaded `fileUrl` as
    an icon address, reading it back still yields exactly one layer; addresses
    wrapped several times in the past heal on read (up to 4 layers collapse to
    one; deeper pathological nesting is returned unchanged).
  - Where it applies (read paths only; write paths do not rewrite, the
    database keeps the address exactly as the client submitted it): ① `url`
    and every string value of `urlVariants` in the icon list / single
    responses; ② the `icon_doc` binary archive; ③ `tag.url` in the `tag_doc`
    binary archive and the `url` of the tag single / list responses; ④ the
    uploaded `fileUrl`.
  - The archive rewrite happens while the blob is built and is cached with
    it, so after the base changes an old archive lingers for at most one TTL
    (1 hour).
- **Deliberate deviations (Rust hardening)**: the upload MIME allowlist
  (png / jpeg / gif / webp) plus a magic-byte check — Java limits the content
  type in no way, so any file lands in object storage and is served from its
  public domain (stored XSS); object-key sanitising (rejects `..` traversal,
  backslashes and control characters, normalises a leading `/` away); 16 MiB
  per file (Java: about 10 MiB); a non-404 storage error on `res/get` is
  reported explicitly as 「读取文件失败」 — Java `objectExists` swallows every
  exception and returns false.
- Registered difference: the image bucket is fixed to `images` in Rust (created
  at startup with an anonymous read policy); Java takes it from the
  `MINIO_BUCKET_IMAGE` configuration.

- **Start-up bucket race fixed**: `build_minio_conn` gave up on MinIO as soon as
  `create_bucket` failed. When two processes initialised the same bucket at
  once (two replicas starting together), the later one ran without MinIO and
  every upload answered 「服务器参数错误，无法上传图片」 until the next
  restart. A failed create is now followed by a second existence check, and
  an existing bucket counts as ready (the anonymous read policy that follows
  is an idempotent PUT).

- **Anonymous read policy on pre-existing buckets**: the policy used to be
  attached only right after `create_bucket`, so a bucket that already existed
  at the first start — e.g. restored with `mc mirror` when moving to another
  S3-compatible store — never got it and every public image URL answered 403.
  Every start now reads the bucket policy of an existing bucket: with no policy
  at all the anonymous-read policy is applied; a policy that already grants
  anonymous `s3:GetObject` on the whole bucket — or any other policy, e.g. an
  operator's IP allowlist or CDN-only rule — is **left untouched** (a warning is
  logged when it does not grant anonymous reads). Policy failures never disable
  MinIO for an existing bucket (uploads keep working), only a freshly created
  bucket still fails closed.

### Pagination and list filters

Every paginated endpoint now resolves its window through
`Pagination::resolve()` (`packages/utils/src/models/wrapper.rs`). Each endpoint
used to do its own arithmetic and clamp `size` to 200, which truncated the
frontend's 500-row full sync requests.

- **Field parsing** (Jackson `Long` alignment): `current` / `size` accept
  integers and numeric strings (`"50"`, `"-1"`), an empty string or the
  lowercase `"null"` counts as absent, floats truncate (`1.5` → 1); every
  other shape (boolean, `"NULL"` / `"Null"` — Jackson's textual-null check
  is case-sensitive — array, object, non-numeric text, out-of-range numbers)
  answers a real 400.
  The page fields share the parser of the other integer request fields
  (`jackson::optional_i64`).
- **Window rules** (MyBatis-Plus `Page` + `PaginationInnerInterceptor`
  alignment): the default is page 1 of 10 rows (`PageSearchDto`); `current <= 1`
  gives offset 0, otherwise `(current - 1) × limit`; `size = 0` is an empty page
  (`LIMIT 0`).
- **`size < 0`**: Java emits no LIMIT (a full fetch) and skips the count
  (`total` stays 0). **Deliberate deviation in Rust**: a full fetch returns at
  most `MAX_PAGE_SIZE = 10_000` rows (tables such as
  `/api/history/get/list` hold hundreds of thousands of rows, and an unguarded
  negative size would exhaust the process memory), and `total` is always the
  real count. A negative size means a full fetch, so `current` does not
  offset it either (Java does not paginate there at all; computing
  `(current-1)*10,000` would silently skip rows or return an empty page). The
  response `size` echoes the request (Java `PageListVo.size =
  Page.getSize()`); the notice list is the exception — its `size` is the number
  of records on the current page.
- **A positive size above `MAX_PAGE_SIZE`**: 10,000 rows are returned (Java has
  no cap — registered deviation).
- **`typeIdList` of the category lists** (`IconTypeService.listIconType` /
  `ItemTypeService.listItemType` alignment): a non-null list goes into
  `IN (...)` **verbatim** — by `parent_id` for `icon_type` and `tag_type`, by
  `id` for `item_type` (`self = 0`). `[-1, 5]` returns the roots together with
  the children of 5 (the non-positive ids used to be dropped first, leaving only
  the children of 5); `item_type` with `self = 0` and `[-1]` is an empty page
  (the filter used to be skipped and the whole table returned). An empty array
  answers an empty page without running a query (Java builds the invalid SQL
  `IN ()` → 500; the crash is not replicated). `item_type` with `self = 1`
  keeps the self-referencing-root extension (PR #104). An unknown `self`
  (anything but 0 / 1) matches neither Java branch and answers the
  `new Page<>()` empty page (`total` 0, `size` 10); the `self = 0` branch with
  a null / empty list answers the same `size` 10, not the requested size. The
  `tag_type` list follows the same rule.
- **Sort keys** (`PgsqlUtils.toSortConfigurations` alignment): `sort` is
  parsed like Java `List<String>` — numbers and booleans coerce to text, null
  elements are skipped; unregistered keys and keys without a `+` / `-` suffix
  are ignored (the `userList` / `actionLog` / `history` / `item` / `notice` /
  `device` lists used to answer 400 for an unknown key or a numeric element;
  the `invitation` list did too until it was routed through the same parser);
  every valid key applies in order (the `item` list used to apply only the
  first one). `createTime±` on the `actionLog` list is ignored — Java's
  SortConfig never registered it.
- Registered: the Java DTOs of the device / action-log / invitation lists have
  no field defaults, so a request without page parameters dies in
  `new Page<>(null, null)` on an unboxing NPE (HTTP 500); Rust does not
  replicate the crash and falls back to page 1 of 10.

### Login access policy

Corrections made by walking `SysUserDeviceService.checkDeviceAccess` and
`AccessPolicyTester` step by step. `sys_user_device` keeps its columns; only the
values written to them change.

- **The device row is keyed by `(user_id, ipv4, device_id)`**: every `(IP, UA)`
  pair gets its own row (Java behaviour). An existing row is not overwritten
  with the new IP; a new row starts as `status = 0` with a null
  `last_login_time`. `last_login_time` is the only field a login writes after
  the row exists. The admin device panel therefore shows more cards than
  before; pre-existing rows (keyed by user + UA, with the IP overwritten on
  every login) stay as ordinary history rows and need no migration.
- **`status` is the Java three-state value**: 0 unknown / 1 valid (only
  `pass_allow_*` counts these as a whitelist hit) / 2 blocked (the only rows
  `block_disallow_*` blocks). Rust used to treat every non-zero status as
  blocked and every `pass_allow_*` policy as a no-op.
- **Folding follows the Java single-variable order**: OR policies fold with
  `previous | passed`, AND policies with `previous & passed`, and an AND
  failure returns immediately. This is order-sensitive exactly as in Java (an
  OR failure after an AND pass still folds to true); it is not "reinterpreted".
  `accessPaths` records every evaluated policy `{policy, passed}` and truncates
  at the failing AND policy.
- **An empty policy list admits the login** (Java `CollUtil.isEmpty` returns
  early).
- **`lastLoginDevice`** is the row with the newest non-null `last_login_time`;
  ties go to the smaller id (Java's id-ordered list plus a stable sort).
- **Login audit**: `is_error` means "the device policy did not pass", not
  "wrong password"; `extraData.accessPaths` carries the per-policy results.
  Failed logins (wrong password / rate limit / unknown user) still write an
  `is_error = true` LOGIN row — a Rust hardening Java does not have.
- **Password changes** (`checkPasswordParamEmpty`): a null, empty or missing
  `password` / `oldPassword` answers the business error 「密码不允许为空」,
  checked after the permission check and before the weak-password policy. The
  admin reset path checks the same way, before the user lookup. Registration
  (`/system/user/register/qq`) ignores the request's `accessPolicy` / `logo` /
  `remark`, stores a null `remark`, and records the operator as
  `creatorId` / `updaterId`, matching Java `registerQQ`.
- **Registered differences**: the three region policies (`ip:same_last_region`
  / `ip:pass_allow_region` / `ip:block_disallow_region`) are not implemented
  and keep admitting the login (they need the ip2region database plus the MD5
  region hash); the user agent is not truncated to 500 characters; an IPv6
  source address is stored as-is (Java validates four dotted segments and
  otherwise stores `N/A`); a device-row registration failure does not abort the
  login (it logs a warning); an unknown user's audit row uses `creator_id = 0`.
- **Refresh**: Rust only evaluates the policy (it decides the response
  `message`) and does not register a device row or write a LOGIN audit row.
  Whether Java's refresh also goes through the token enhancer could not be
  settled offline (the local tree has no spring-security-oauth2 jar).
  `refresh_only_judges_without_registering` pins the current behaviour; if the
  live service shows Java writes too, that test changes with the
  implementation.
- The new `login_policy_db` suite (real database, twelve cases) covers the
  policy chain, the three-state status, the `(IP, UA)` keying, the audit
  `accessPaths`, the refresh-only path and the empty-password messages.

### Running and testing

- **The CI `DB integration` job now runs twelve binaries** (one invocation,
  alphabetical, same database): `api_db`, `login_policy_db`,
  `marker_create_validation`, `migration_chain_test`, `oauth_client_db`,
  `redis_cache_db`, `score_parity_test`, `system_contract_db`, `tag_domain`,
  `user_db`, `write_integrity_db`, `write_validation`.
- **Two rules for running in that shared order**: ① before seeding through an
  auto-increment id, align the sequence to `max(id) + 1` — `api_db` seeds
  `sys_user` / `marker` with explicit ids and never advances the sequence, so
  the next auto-increment insert hits the primary key (`write_validation` and
  `marker_create_validation` both do this); ② never rely on a table another
  suite created (`redis_cache_db` uses the `area` table that `api_db`
  creates).
- Local reproduction: always recreate the exclusive schema and `FLUSHALL` the
  exclusive Redis first — the suites leave rows, sequence state and
  epoch-keyed result caches behind, and a second round in the same database can
  fail spuriously (CI starts from a fresh database and is not affected).
- The purpose of every test target is in its `[[test]]` comment in
  `tests/rust/Cargo.toml`; the new `config_traps_test`, `icon_proxy_test` and
  `pagination_test` need no database, and `login_policy_db` is a DB suite
  (the twelfth `--test` target is `res_db`, kept out of CI for MinIO).

## 2026-12-11 third fix wave (by-category audit findings)

The 2026-12-08 report's 45 items were closed, but re-opening the code under
"where else does this defect class live?" found six defects that no item in
that report covered. Each is fixed here and covered by a regression test.

- **`itemList` tweaks** — the frontend offers 删除条目 / 保留条目 and Java
  registers `(itemList, removeItem)` / `(itemList, preserveItem)`, but the Rust
  enum had no such variants, so the whole request failed to deserialize (400)
  before reaching the handler. Both variants now exist and route onto the same
  code paths as the text-side `RemoveLeft` / `TrimLeft`.
- **`area` writes never invalidated the binary-doc caches** — `item_doc` /
  `marker_doc` group by the *area-overridden* flag, and the override maps come
  from the area's `is_final` / `hidden_flag`, yet `area.rs` called no
  invalidation. All three write paths (`do_add` / `do_update` / `do_delete`)
  now invalidate after commit, matching item / icon / marker.
- **`delete_safety` / `restore_safety` never refreshed `update_time`** — a soft
  delete is a modification, but only the explicit `update_safety` stamped the
  column, so deletions were invisible to time-ordered auditing. Both now stamp
  it, like `update_safety`.
- **Weak passwords answered a real 400** — Java has no strength policy at all,
  and alova throws on `statusText` before parsing the body, so the client only
  ever saw "Bad Request" instead of the reason. The policy stays (it is a Rust
  hardening) but now answers the business envelope.
- **`icon_type` / `tag_type` recomputed the parent's `is_final` after
  `commit`** — a failure there left a permanent "children gone, parent still
  non-terminal" row with nothing to roll back. The recompute moved inside the
  transaction and no longer swallows its error.
- **`item_type` delete read its BFS snapshot outside the transaction** — a
  child created between the read and the delete survived as an orphan. The
  snapshot now loads on the transaction itself.

Hardening found along the way and deliberately kept (now registered, not
silently divergent): invitations cannot grant the Admin role
(`invitation.rs`), and a non-admin editing their own profile has `role_id` /
`accessPolicy` ignored (`user.rs`) — Java lets both self-promote.

## 2026-12-14 fourth fix wave (remaining P3 items)

Everything left over from the third-round audit, fixed or registered:

- **Relation tables keep their audit trail.** `icon_type_link` rewrites now
  soft-delete the previous rows instead of hard-deleting them, and `tag/delete`
  by id clears `tag_type_link` like the by-name path does. Both relation tables
  now leave the same trail as every other link table, and the two tag delete
  entry points end in the same state.
- **`device/update` is strict.** A concurrent soft delete now surfaces as an
  optimistic-lock conflict instead of a silent `data:true`.
- **Parent/child cycle guards.** `area`, `icon_type/update` and
  `item_type/move` reject moving a node under its own descendant. Java only
  blocks self-parenting, which leaves A→B→A constructible; the guard walks the
  ancestor chain with a visited set so a pre-existing dirty cycle cannot hang it.
- **`tag/add` validates.** Blank and duplicate names, and a non-existent
  `icon_id`, are rejected (the domain has no Java counterpart, and previously
  accepted all three).
- **Notice channels are free strings.** Java's `channel` is a `List<String>`;
  Rust used a closed enum, so an unknown channel was dropped on read and
  answered 400 on write. It is now a string newtype: unknown values round-trip.
- **Registered, not changed:**
  - **VO key order.** Ten core VOs match Java field-for-field; only the
    serialization order differs (Lombok declaration order vs Rust's). JSON
    objects are unordered, so this only matters for byte-level diffing.
  - **`marker.extra` null semantics.** An absent or explicit `null` `extra` both
    clear the stored object, unlike the other fields where absent keeps the
    value. This mirrors Java's `JsonUtils.merge` (which writes every field of
    the incoming object, including nulls), but is intentionally asymmetric.
  - **`item_type` list self-reference.** For root-type queries the filter is
    `parent_id IN (…) OR parent_id = id`, i.e. self-referencing top-level rows
    are included. That is the tree contract the frontend relies on
    (`typeManager` asks with `[-1]`).

## 2026-12-25 seventh fix wave (round-thirteen blind review)

The round-thirteen blind review (over the 2026-12-24 Redis-free / PG TokenStore /
DSP architecture) found zero P1s. Both P2s were monotonic-growth slow burns and
are closed here:

- **Expired session sweeps** (P2). `rbac_sessions` / `oauth_refresh_tokens` only
  grew: no read path deletes expired rows, and anonymous `client_credentials`
  left two never-claimable rows per grant (the response has no `refresh_token`
  and the refresh endpoint rejects sub=0). The composition root now runs a
  periodic task (first pass 1 minute after start, then hourly, exiting on the
  shutdown signal) calling `TokenStore::sweep_expired()` (PG uses Kirino's
  `cleanup_expired` / `sweep(now)`; the in-process store drops expired entries);
  `client_credentials` now writes the access session only.
- **Result-cache single-flight locks no longer keyed by epoch** (P2).
  `COMPUTE_LOCKS` was keyed by the epoch-prefixed cache key, and the epoch
  advances on every content write — so the first read after each write created
  a fresh set of never-removed lock entries (a memory leak proportional to
  writes). The lock key is back to the unprefixed logical key (bounded
  cardinality; the epoch re-checks still hold).
- **Two new per-IP rate limits**: the `/cdn` proxy
  (`CDN_RATE_LIMIT_PER_MINUTE`, default 300) and `POST /dsp/verify`
  (`DSP_VERIFY_RATE_LIMIT_PER_MINUTE`, default 300) — both unauthenticated and
  outside the `api/mod.rs` rate-limit layer (`nest_service` / DSP route).
- **Image-proxy port restriction**: the allow-list still matches by host, but
  explicit ports are limited to the scheme defaults (http:80 / https:443).
- **Per-account login throttle** (anti-password-spraying): 10 credential
  failures for one username within 15 minutes are rejected with the same
  "Bad password" text regardless of source IP; a success clears the counter
  and internal failures do not count.
- **Small fixes**: `Host`-derived 302 `Location` is validated as host[:port]
  before use; `init_db` requires an explicit `INIT_ADMIN_PASSWORD` (the built-in
  `admin123` default is gone); the migration CLI takes a session advisory lock
  before mutating subcommands; concurrent 23505 on archive/invitation/link
  writes map to the business message; the archive page cache is byte-weighted
  (256 MiB); three `marker_doc` encode tails moved to `spawn_blocking`; two
  DSP deny strings now match the Java branch.

## Follow-ups

- Remaining gap items live in the iteration backlog (root `PLAN.md`) and

land through the master-based PR flow.

Left open by the 2026-12-09 second fix wave: confirm the role group the live
Java gateway (Nacos) applies to `/api/res/**`; confirm the `TZ` of the Java
container on the test server; the `transformer=Unity` rich-text conversion;
making the image bucket configurable; whether Java's refresh also registers
a device row and writes a LOGIN log (offline undecidable); the three
region-based policies (`ip:same_last_region` / `ip:pass_allow_region` /
`ip:block_disallow_region`), which currently stay open.
