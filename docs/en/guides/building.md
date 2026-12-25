# Building

How to get the backend compiling and running locally, plus the environment
variables, the local docker-compose stack, and how CI mirrors the same steps.

## Prerequisites

| Tool | Why | Notes |
| --- | --- | --- |
| Rust (stable) | Compiles the workspace. | Pinned by `rust-toolchain.toml` (stable + `rustfmt` + `clippy`). Edition 2024, MSRV 1.94 (`rust-version` in the root `Cargo.toml`; `sqlx` 0.9 needs 1.94). |
| [`just`](https://github.com/casey/just) | Task runner; the recommended entry point. | `justfile` optionally imports `./.just/celestia-devtools.just` (staged via `just fetch`). |
| Docker + `docker-compose` | Local Postgres, MinIO. | Use `dev.compose.yml` (or `tests/docker/docker-compose.e2e.yml` for DB tests). |
| `celestia-devtools` (Python) | Commit-msg hook + markdown formatting. | From [celestia-island/celestia-devtools](https://github.com/celestia-island/celestia-devtools). Install once with `pip install git+https://github.com/celestia-island/celestia-devtools.git` (or clone + `pip install -e .`). Shared recipes are staged into the gitignored `.just/celestia-devtools.just` (never committed); refresh with `just fetch` or `celestia-devtools init --force`. |

The TLS stack is `rustls` with the **ring** provider only — no `aws-lc-rs` /
`aws-lc-sys` C build is required, so the workspace compiles cleanly on MSVC
without a C toolchain.

## Common commands

```bash
just init          # initialize the dev environment (cargo fetch + devtools)
just hooks         # install the celestia-devtools commit-msg hook
just build         # build the workspace (release; add --dev for debug)
just build --clean # clean + release build
just run           # run the _router binary (reads process env vars)
just dev           # start dev stack (Rust backend + Vue3 frontend; loads .env)
just check         # cargo check --workspace --all-targets
just fmt           # cargo fmt + Markdown + Cargo.toml formatting
just fmt-check     # check Rust + Markdown formatting (runs in CI)
just clippy        # cargo clippy --workspace --all-targets -- -D warnings
just test          # cargo test --workspace --all-targets --no-fail-fast
just ci            # fmt-check + clippy + check + test (the local CI mirror)
```

The Markdown / `Cargo.toml` parts of `just fmt` and `just fmt-check` come from
the shared celestia-devtools recipes (`just fetch` stages them into the
gitignored `.just/`). On a fresh clone without that staging they do not exist
and `just fmt-check` fails with `justfile does not contain recipe
`fmt-markdown``. Use `cargo fmt --all -- --check` and `cargo fmt --all` instead:
those are what CI actually enforces, and CI's hygiene job runs
`celestia-devtools init` before checking the shared recipes.

`just` uses verb-first dispatch (`just <verb> [target]`), so `just build`,
`just test`, `just dev` all do what you would expect.

## The `.env` file

Create a `.env` in the repo root before running `just dev` or `docker compose`.
Note that `_database::connect_db_map()` and `_router` read **process
environment variables** directly (the workspace has no `dotenv` loader), while
`just dev` and `scripts/*.py` load `.env` automatically; when running `_router`
or `just run` directly, export the variables into your shell first. The values
below match the bundled `dev.compose.yml` stack.

```env
# PostgreSQL
DB_HOST=127.0.0.1
DB_PORT=5432
DB_USERNAME=genshin_map
DB_PASSWORD=genshin_map
DB_DATABASE=genshin_map

# MinIO (S3-compatible)
MINIO_BASE_URL=http://localhost:9000
MINIO_ACCESS_KEY=genshin_cloud
MINIO_SECRET_KEY=genshin_cloud

# Server
# PORT=80                  # optional; defaults to 80
```

`JWT_SECRET` is required — the process refuses to start without it
(generate with `openssl rand -base64 48`). `DB_HOST` falls back to the
loopback address `127.0.0.1` shown above rather than to
`localhost`: on Windows `localhost` resolves to `::1` first, and a Docker
Desktop port published on IPv4 only makes that connection hang until the
connect timeout instead of falling back. MinIO access/secret keys are
required when the object-storage path is exercised. See `.env.example` and
the root `README.md` for the complete variable reference.

## OAuth client row (prerequisite for logging in locally)

Every grant on `/oauth/token` requires **OAuth client** credentials (the Java
Spring OAuth2 contract) and verifies them against the `oauth_client_details`
table. The table is created by migration `m20261129_000001_oauth_client_details`
(`cargo run --bin init_db`), but the migration never seeds a client: on a fresh
database nobody can log in until a client row exists.

Put one client pair in `.env`, using the same values as the frontend's
`VITE_API_AUTH_USERNAME` / `VITE_API_AUTH_PASSWORD` (obviously fake values are
fine for local use):

```env
OAUTH_CLIENT_ID=<fake-client-id>
OAUTH_CLIENT_SECRET=<fake-client-secret>
```

With these set, `just dev` seeds the matching row right after the migrations
(`scripts/init_db.py`; idempotent, never done in `--check` mode). To do it by
hand:

```bash
OAUTH_CLIENT_ID=<fake-client-id> OAUTH_CLIENT_SECRET=<fake-client-secret> \
  python scripts/seed_oauth_client.py
```

The script only writes to loopback databases and stores the secret `{noop}`-
encoded — local and CI only. Production client rows are documented in
`deploy/README.md`.

## Local docker-compose stack

`dev.compose.yml` brings up the two stateful services the backend needs (token
sessions live in the Postgres schema, `SESSION_STORE=pg`; no Redis).
This is **not** a production configuration.

```bash
docker-compose -f dev.compose.yml up -d
```

| Service | Container | Port | Credentials |
| --- | --- | --- | --- |
| PostgreSQL | `test-postgres` | `5432` | `genshin_map` / `genshin_map` / `genshin_map` (user/pass/db) |
| MinIO | `test-minio` | `9000` (S3), `9001` (console) | `genshin_cloud` / `genshin_cloud` |

On startup the backend provisions the `images` and `bz2doc` MinIO buckets: a
missing bucket is created with a public `s3:GetObject` policy, and a bucket that
already exists gets that policy applied only when it has none at all. An
existing policy is never overwritten (a warning is logged when it does not
grant anonymous reads), and policy problems on an existing bucket never
disable uploads. Buckets that exist before the first start — e.g. restored with
`mc mirror` from another object store — therefore get the policy as well. Any
S3-compatible store (MinIO, RustFS, …) works; point `MINIO_BASE_URL` at it.

## Real-DB integration tests

DB-backed tests in `tests/rust/` skip when `GCS_TEST_DB` is unset and **fail
closed** (panic on Postgres connection failure) once `GCS_TEST_DB` is set.
Neither the backend nor the tests need Redis (token sessions and the archive
caches are in Postgres / in-process). `res_db` requires MinIO under
`GCS_TEST_DB` (run locally against `tests/docker/docker-compose.e2e.yml`;
excluded from CI). When running multiple local worktrees in parallel, give
each runner an **exclusive `DB_SCHEMA`** (the tests drop and recreate tables in
that schema). On Windows, keep `DB_HOST` on `127.0.0.1` rather than
`localhost`.

**Test-schema guard**: with `GCS_TEST_DB` set, `DB_SCHEMA` must start with
`gcs_test` or `migchain` (otherwise it may drop the real `genshin_map` /
`public` tables), and `DB_HOST` must be loopback unless
`GCS_TEST_ALLOW_REMOTE=true`. Locally set e.g. `DB_SCHEMA=gcs_test_local`.

The CI `DB integration` job runs twelve DB-backed binaries in one invocation,
alphabetically, against the same database (`api_db`, `login_policy_db`,
`marker_create_validation`, `migration_chain_test`, `oauth_client_db`,
`score_parity_test`, `session_store_db`, `system_contract_db`, `tag_domain`,
`user_db`, `write_integrity_db`, `write_validation`). Two rules keep a suite sound in
that order: if your suite seeds through an auto-increment id after a suite
that used explicit ids, align the sequence to `max(id) + 1` yourself
(`write_validation` and `marker_create_validation` do this for `sys_user` /
`marker`, the tables `api_db` seeds explicitly without advancing the
sequence), and never rely on a table another binary happens to
create — create it yourself. Re-running in the same schema needs a fresh
schema first: the suites leave rows and sequence state behind.

## CI

GitHub Actions mirrors the local `just ci` flow and adds repo hygiene under
`.github/workflows/` (11 workflows):

| Workflow | What it does |
| --- | --- |
| `rust.yml` | On push/PR to `master`: `Build & Check` (`cargo fmt --check`, `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo build --workspace --release`) plus `MSRV check` against the `rust-version` declared in the root `Cargo.toml`. Uses `dtolnay/rust-toolchain` + `sccache`. |
| `test.yml` | Multi-OS matrix (`Test (ubuntu-latest)`, `Test (windows-latest)`) running `--lib`, `--bins`, and `--tests`; `DB integration` with Postgres (`GCS_TEST_DB=1`, explicit `DB_HOST = 127.0.0.1` and `DB_SCHEMA=gcs_test_ci`, running twelve binaries: `user_db`, `api_db`, `write_integrity_db`, `write_validation`, `oauth_client_db`, `system_contract_db`, `tag_domain`, `score_parity_test`, `marker_create_validation`, `login_policy_db`, `migration_chain_test`, `session_store_db` — excluding `res_db`); `Python e2e` live-API regression; and `Secrets Scan` (`trufflehog`). |
| `commit-msg-lint.yml` | Manual `workflow_dispatch`-only (since the 2026-11-06 trigger policy); lints a PR's commits by PR number with `celestia-devtools`. |
| `pr-title-check.yml` | Manual `workflow_dispatch`-only (since the 2026-11-06 trigger policy); checks PR title gitmoji format on demand. |
| `deny.yml` | `cargo-deny` advisories/licenses/sources check on push/PR plus a weekly scheduled sweep for newly disclosed advisories. |
| `hygiene.yml` | `actionlint` (workflow syntax), `shellcheck` (shell scripts), and `justfile drift` (shared `celestia-devtools` recipe drift check). |
| `coverage.yml` | `cargo-llvm-cov` coverage report (job summary + lcov artifact); informational, no threshold gate. |
| `bench.yml` | Criterion benchmarks with a Postgres service (`GCS_TEST_DB=1`, `DB_SCHEMA=gcs_test_bench`, quick-mode flags); informational. |
| `ci-cache.yml` | `CI Cache Policy` check on `master` push and manual `workflow_dispatch`. |
| `docker.yml` | `Build image`: verifies the Docker build on PRs; publishes to GHCR on official-repo (`kongying-tavern`) `master` pushes and `v*` tags. |
| `docs.yml` | On changes under `docs/**` (or `docs.yml`): checks out the pinned `lagrange` v0.3.48 sources, builds its hikari shell renderer, builds the multilingual site through it, and deploys to GitHub Pages. |

Note: CI runs clippy with `-D warnings` across the whole workspace; the
hand-maintained revision-history file was retired in favor of merged PRs as
the change history (see `AGENTS.md`).
