# Genshin Map Cloud (Rust) justfile
#
# Verb-first dispatch: every recipe is a VERB (build, dev, test, ...).
#
#   just build         # build the router (release)
#   just dev           # start Rust + Vue dev stack
#   just test          # run cargo tests
#   just test-e2e      # run the python live-API regression suite
#   just bench         # run criterion benchmarks
#   just ci            # fmt-check + clippy + check + test
#   just fmt           # format code + docs + Cargo.toml
#
# Shared celestia-devtools recipes are staged into .just/ (gitignored) with
# `just fetch`; SHELL DOCTRINE and overrides follow the staged template.

set shell := ["bash", "-c"]
# Windows: PowerShell (the 5.1 floor ships with every Windows; pwsh 7 is
# NOT assumed). Linewise recipes must stay PS-5.1-safe: no `&&` chains,
# `cd X; cmd` instead of `cd X && cmd`. Bash-only recipes use
# [script('bash')] and need Git Bash (or WSL) when actually run.
set windows-shell := ["powershell.exe", "-NoLogo", "-NoProfile", "-Command", "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; $PSDefaultParameterValues['*:Encoding']='utf8';"]
set unstable
set lists

# `allow-duplicate-recipes` / `allow-duplicate-variables` come from the shared
# template below; declaring them here as well makes just refuse to parse the
# file ("setting … is redefined") once `.just/` is staged.

# `python_cmd` / `_devtools` also come from the shared template: a local copy
# is a second definition, which just rejects outright ("variable … has
# multiple definitions"). The recipes below therefore spell the interpreter out
# per call site instead of depending on a shared variable, so they keep working
# on a fresh clone where `.just/` has not been staged yet.

# Shared celestia-devtools recipes — NOT in git. Stage with: just fetch.
# `import?` silently skips when absent, so this justfile parses pre-fetch.
import? "./.just/celestia-devtools.just"

# `fetch` comes from the shared template above: a local copy would shadow it and
# its fallback URL drifts (the `justfile drift` hygiene gate fails on one).

default:
    @just --list

# ── init ─────────────────────────────────────────────────────────────────────

# Initialize the development environment (devtools + cargo fetch + hooks).
# `just ensure` installs celestia-devtools when missing (pip), so a fresh
# clone needs nothing beyond python + cargo — and the command below is
# available once `ensure` has run, which is why no `python -m` fallback (or
# shared `_devtools` variable) is needed here.
init:
    just ensure
    celestia-devtools init
    cargo fetch
    celestia-devtools hook install --force

# Install the celestia-devtools commit-msg hook (gitmoji convention).
hooks:
    just ensure
    celestia-devtools hook install --force

# ── build ────────────────────────────────────────────────────────────────────

# Build the router. Release by default; --dev for debug, --clean to clean first.
# cache-guard runs first (free-disk floor → cargo clean; oversize → sweep).
build *FLAGS='':
    just _build "just cache-guard" "cargo build" "cargo build --release" {{FLAGS}}

# Type-check the workspace without producing binaries.
check:
    cargo check --workspace --all-targets

# Remove build artifacts.
clean:
    cargo clean

# ── format & lint ────────────────────────────────────────────────────────────

# Format Rust code + Markdown docs + Cargo.toml dependency order.
fmt:
    just fmt-toml
    just fmt-markdown .
    cargo fmt --all

# Check formatting without modifying files.
fmt-check:
    just fmt-markdown . --check
    cargo fmt --all -- --check

# Run clippy with strict warnings.
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# ── test ─────────────────────────────────────────────────────────────────────

# Run the workspace test suite.
test:
    cargo test --workspace --all-targets --no-fail-fast

# Run the live-API python regression suite (tests/python).
# Prerequisites: a running backend + seeded regress_* accounts; the suite
# self-skips unless REGRESSION_PASSWORD is exported. See tests/python/README.md.
test-e2e:
    {{ if os_family() == "windows" { "python" } else { "python3" } }} tests/python/run_all.py

# ── bench ────────────────────────────────────────────────────────────────────

# Run criterion benchmarks (currently: marker_doc diff snapshot pipeline).
#   just bench                                             # full run
#   just bench diff_snapshot                               # filter by name
#   just bench -- --sample-size 10 --measurement-time 2    # quick mode
# Pure CPU benches always run; the DB group self-skips like the *_db tests.
# To enable it, start the e2e Postgres (tests/docker) and run with
#   GCS_TEST_DB=1 DB_SCHEMA=gcs_test_local just bench
# (a test-looking DB_SCHEMA is required: the test-schema guard asserts on it).
bench *ARGS:
    cargo bench --workspace {{ARGS}}

# ── ci ───────────────────────────────────────────────────────────────────────

# Full CI gate: format check + clippy + compile check + test.
ci: fmt-check clippy check test

# ── dev ──────────────────────────────────────────────────────────────────────

# Scoped to `run` rather than global `set dotenv-load` so `just test` / `just ci`
# stay isolated from local `.env` overrides.

# Start the Rust backend only (loads root .env when present; shell env takes precedence).
run *ARGS:
    {{ if os_family() == "windows" { "python" } else { "python3" } }} -c "import os, pathlib, subprocess, sys; p = pathlib.Path('.env'); env = dict(os.environ); q = (chr(34), chr(39)); [env.setdefault(k, v[1:-1] if len(v) >= 2 and v[0] == v[-1] and v[0] in q else v) for raw in (p.read_text(encoding='utf-8').splitlines() if p.is_file() else []) if raw.strip() and not raw.lstrip().startswith('#') and '=' in raw for k, v in [(raw.split('=', 1)[0].strip().removeprefix('export ').strip(), raw.split('=', 1)[1].strip())] if k]; raise SystemExit(subprocess.call(['cargo', 'run', '--bin', '_router', '--', *sys.argv[1:]], env=env))" {{ARGS}}

# Dev mode: start Rust backend + Vue3 frontend together (loads root .env via scripts/e2e).
#   just dev              # start both, block in foreground (Ctrl-C to stop)
#   just dev daemon       # start both, return immediately (use `just dev stop`)
#   just dev mock         # start → Shirabe browser e2e tests → stop
#   just dev stop         # stop both
#   just dev status       # check status
#   just dev restart      # stop + start
dev *ARGS='':
    {{ if os_family() == "windows" { "python" } else { "python3" } }} scripts/e2e/dev.py {{ARGS}}
