# Architecture

This guide describes how the four-package workspace fits together, how a
request flows from the network to PostgreSQL, the `SafeEntityTrait` pattern
that guards every write, and where the session store and MinIO plug in.

## Package layering

The workspace is a strict, four-layer dependency chain. Each crate is
re-exported under a `_`-prefixed alias so call sites stay readable.

```text
packages/
  utils/      ── shared utilities, DTO/VO types, SafeEntityTrait, jwt, bcrypt
  database/   ── sea-orm entities; depends on utils
  migration/  ── sea-orm database migrations (_migration); depends on database
  functions/  ── business logic; depends on database + utils
  router/     ── axum routes & middlewares, the _router binary; depends on all runtime layers
```

| Crate | Role | Key contents |
| --- | --- | --- |
| `utils` (`_utils`) | Foundation. No knowledge of HTTP or business rules. | `db_operations::SafeEntityTrait` + `impl_safe_operation!` macro, `jwt::AuthInfo`, `bcrypt`, DTO/VO types under `src/models/` and `src/types/`. |
| `database` (`_database`) | Persistence. Holds the single `DB_CONN` global. | sea-orm entities grouped by domain (`models/{area,icon,item,marker,common,system}/`), `init_db_conn()` builds the `DatabaseConnectionMap { pg_conn, minio_conn, token_store }`. |
| `migration` (`_migration`) | Schema migrations. Standalone CLI/lib depending on `database`. | `sea-orm-migration` baseline and incremental schema migrations (`cargo run -p _migration -- up`). |
| `functions` (`_functions`) | Business logic. Pure async functions, no HTTP types. | `functions/api/<domain>.rs` (one file per content domain), `functions/system/{oauth,user}.rs`. |
| `router` (`_router`) | HTTP edge. The only crate that imports `axum`. | `routes/api/<domain>/` (one module per verb), `routes/system/`, `middlewares/{admin,auth,ip,role,user_agent}_extrator.rs`, `main.rs`. |

Because the lower crates never import `axum`, the business logic stays fully
testable without spinning up an HTTP server — the per-domain smoke tests in
`tests/rust/tests/<domain>/` exercise entities and functions directly.

## Request flow

A request traverses the stack top-to-bottom, then the response bubbles back up.

```text
HTTP request
   │
   ▼
axum Router (packages/router/src/main.rs)
   │  .layer(DefaultBodyLimit 16 MiB)
   │  .layer(ExtractIP)            ← middleware: parse client IP
   │  .layer(ExtractUserAgent)     ← middleware: parse UA
   ▼
routes::router()  →  /oauth/token | /system/* | /api/*
   │
   ▼
api::router()  nests each domain under /<domain>
   │  .layer(from_extractor::<ExtractAuthInfo>())  ← JWT → AuthInfo
   ▼
routes/api/<domain>/<verb>.rs   (axum handler)
   │  parses Json<T>, Query<T>, Path<T>
   ▼
_functions::functions::api::<domain>::do_*(auth, payload)
   │  validation, optimistic-lock bookkeeping
   ▼
_database::models::<domain>::Entity  (sea-orm)
   │  find_safety / update_safety / delete_safety
   ▼
DatabaseConnectionMap.pg_conn  →  PostgreSQL (schema: genshin_map)
```

The same handler shape repeats across every domain: an `axum` handler in
`routes/api/<domain>/<verb>.rs` extracts the request, delegates to a
`do_*` function in `functions/api/<domain>.rs`, and maps the `Result` into a
status code. The auth middleware (`ExtractAuthInfo`) runs once per `/api/*`
request and converts the `Authorization: Bearer <jwt>` header into an
`AuthInfo` value threaded through every business function.

## The SafeEntityTrait pattern

Every content entity (area, icon, item, marker, ...) carries two invariant
columns:

- `version: i64` — optimistic-lock counter, incremented on every update.
- `del_flag: bool` — soft-delete flag. Hard deletes are **rejected at the

sea-orm layer**: `before_save`/`before_delete` in the `impl_safe_operation!`
macro raises `DbErr` on any hard delete, so "delete" always means
`del_flag = true`.

The macro (in `packages/utils/src/db_operations.rs`) generates a
`SafeEntityTrait` impl that exposes `find_safety()`, `find_safety_by_id(id)`,
`update_safety(model)`, `update_safety_strict(model, conn)`,
`delete_safety(model)`, `restore_safety(model)` and `delete_safety_by_id(id)`.
The "safety" variants:

1. `find_safety*` automatically appends `WHERE del_flag = false`.
1. `update_safety` re-reads the current `version`, increments it, and adds

`WHERE version = <old>` — the optimistic lock. It returns the update result,
so a caller that ignores it turns a lost update into a silent no-op;
`update_safety_strict` executes the same statement and turns a zero-row
result into a business `DomainError`, which is what update handlers use.
Deletes-by-id stay tolerant: zero rows just means "already gone".

1. `delete_safety` flips `del_flag` to `true` (an `UPDATE`, not a `DELETE`).

`update_safety` never writes `del_flag` (a full-row `ActiveModel` must not
resurrect records as a side effect), so soft delete always goes through
`delete_safety` and re-creating a removed association goes through
`restore_safety` — the inverse transition (`del_flag = false`, no version
filter, because it is a flag change rather than a business-field edit).

This is the Rust equivalent of the Java `SafeSqlOperator` / mybatis-plus
optimistic-lock interceptor; business code in `functions/` should **never**
call the raw `Entity::find()` / `Entity::update()` / `Entity::delete()`.

## Session store and MinIO integration points

Both are provisioned in `database::init_db_conn()` and live on the same
`DatabaseConnectionMap` as the Postgres connection:

- **Session store** (`token_store`, `SESSION_STORE`) — the server-side state of
  every access / refresh token (`jti`). Each authenticated request checks that
  the jti still exists; a missing entry means revoked (logout / kick-out /
  password change / refresh rotation), and a store that cannot answer is
  closed (reject) when the implementation is `required`. Two implementations
  behind one `TokenStore` port: `pg` (default; Kirino's PostgreSQL session and
  single-use-credential stores on the business pool — tables `rbac_sessions`,
  `kirino_subject_versions`, `oauth_refresh_tokens` created by the migrations;
  survives restarts, consistent across replicas, always fail-closed) and
  `memory` (single-process reference, tests only).

- **In-process caches** (no Redis) — the login / IP rate limiters are fixed-window
  counters in a bounded process-local map, and the BinaryMD5 pages are cached
  in `moka` with an epoch counter in every key (`invalidate_all` bumps the
  epoch; see [BinaryMD5 archive export](../designs/binarymd5-archive-export.md)).
  The admin `cache` domain (`routes/api/cache/`) exposes DELETE endpoints that
  flush these caches. Multi-replica deployments keep per-replica limits and
  caches.

- **MinIO** (`minio_conn`) — S3-compatible object storage (any compatible
  store works, e.g. RustFS). On startup the `images` and `bz2doc` buckets are
  created if missing with a public `s3:GetObject` policy; a bucket that already
  exists gets the policy only when it has none, and an existing policy is never
  overwritten (a warning is logged when it does not grant anonymous reads) — so
  buckets restored ahead of the first start are covered too. The `images`
  bucket serves uploaded icons and assets; `bz2doc` is provisioned for future
  BinaryMD5 archive storage (currently the `*_doc` endpoints generate
  GZIP-compressed blobs on-the-fly from PostgreSQL rather than reading from
  MinIO).

The default local endpoints are `127.0.0.1:5432` (Postgres, which also holds
the session tables) and `http://localhost:9000` (MinIO) — see `dev.compose.yml`
for the matching docker-compose stack.

## Configuration switches

Boolean environment switches are parsed by one truth table
(`packages/utils/src/env_flags.rs`). A switch that is off by default
(`SKIP_ACCESS_POLICY`, `JWT_ACCEPT_HS256`, `TRUST_PROXY_HEADERS`) turns on
only for `1` / `true` / `yes` / `on`, trimmed and case-insensitive; the switch
that is on by default (`WS_AUTH_REQUIRED`) turns off only for `0` / `false` /
`no` / `off`. Any other spelling keeps the default, so `TRUST_PROXY_HEADERS=False`
cannot silently trust spoofable headers and `WS_AUTH_REQUIRED=No` cannot
silently drop the handshake check.

With `TRUST_PROXY_HEADERS` on, the client address is read from `X-Real-IP`
and then `X-Forwarded-For`; a value that is not an IP address is ignored and
the next candidate is tried, falling back to the connection address.

Image URL rewriting (`ICON_PROXY_BASE`; trigger hosts come from
`ICON_PROXY_HOSTS`, defaulting to the legacy dev MinIO host) lives in
`functions/src/functions/api/mod.rs`. It is applied when a response is built
— icon list / single VOs, the `icon_doc` and `tag_doc` archives, the tag
single / list VOs and the uploaded `fileUrl` — never to stored values, and
it is idempotent: an address that already goes through `/cdn/img-proxy` is
unwrapped to its source first, so resubmitting a proxied address cannot
nest a second layer.
