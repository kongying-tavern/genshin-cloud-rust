#!/usr/bin/env python3
"""Seed the OAuth client row that `/oauth/token` authenticates its callers with.

The token endpoint requires OAuth **client** credentials on every grant (Java
parity: Spring Security OAuth2 authenticates the client against the
``oauth_client_details`` table before any grant is processed). The table is
created by migration ``m20261129_000001_oauth_client_details``; this script
writes the row for local / CI databases — the live-API regression suite
(``tests/python``) and the e2e harness (``scripts/e2e``) authenticate with it.

Usage:
    OAUTH_CLIENT_ID=... OAUTH_CLIENT_SECRET=... python scripts/seed_oauth_client.py

Behaviour:
- Idempotent upsert on ``client_id``: an existing live row gets its secret and
  grant list refreshed, otherwise a row is inserted;
- The secret is stored ``{noop}``-encoded (Spring ``NoOpPasswordEncoder``) —
  fine for throwaway local / CI credentials only. Production rows should store
  ``{bcrypt}`` (see deploy/README.md);
- Refuses to run without both env vars, with blank values, or against a
  non-loopback database unless ``OAUTH_SEED_ALLOW_REMOTE=true`` (a plaintext
  secret must never be written to a shared / production table by accident);
- Never creates the table: if it is missing, the migrations have not been
  applied yet (``cargo run --bin init_db``).

DB connection comes from .env / environment (same DB_* vars as init_db).
Requires ``psycopg2`` (``pip install psycopg2-binary``).
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

import psycopg2

REPO_ROOT = Path(__file__).resolve().parent.parent

# All three grants the token endpoint supports; the regression suite exercises
# each of them with this client.
GRANT_TYPES = "client_credentials,password,refresh_token"
SCOPE = "all"

# A client id / secret never needs control characters or a lot of length
# (Java column: varchar(256)). Keeping both printable ASCII also makes the
# `Authorization: Basic` header well-formed.
_CREDENTIAL_RE = re.compile(r"^[\x20-\x7e]{1,256}$")


def load_dotenv() -> None:
    env_file = REPO_ROOT / ".env"
    if not env_file.exists():
        return
    for line in env_file.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        k, v = k.strip(), v.strip()
        if k and k not in os.environ:
            os.environ[k] = v


def is_loopback(host: str) -> bool:
    return host.strip().lower() in {"127.0.0.1", "localhost", "::1", "[::1]"}


def main() -> int:
    load_dotenv()
    client_id = os.environ.get("OAUTH_CLIENT_ID", "")
    client_secret = os.environ.get("OAUTH_CLIENT_SECRET", "")
    if not client_id.strip() or not client_secret.strip():
        print(
            "skipped: set OAUTH_CLIENT_ID and OAUTH_CLIENT_SECRET "
            "(/oauth/token requires OAuth client credentials)",
            file=sys.stderr,
        )
        return 1
    if not _CREDENTIAL_RE.fullmatch(client_id) or not _CREDENTIAL_RE.fullmatch(client_secret):
        print("OAUTH_CLIENT_ID / OAUTH_CLIENT_SECRET must be 1-256 printable ASCII characters", file=sys.stderr)
        return 1

    host = os.environ.get("DB_HOST", "127.0.0.1")
    port = int(os.environ.get("DB_PORT", "5432"))
    user = os.environ.get("DB_USERNAME", "genshin_map")
    password = os.environ.get("DB_PASSWORD", "")
    database = os.environ.get("DB_DATABASE", "genshin_map")
    schema = os.environ.get("DB_SCHEMA", "genshin_map")

    if not is_loopback(host) and os.environ.get("OAUTH_SEED_ALLOW_REMOTE", "").strip().lower() != "true":
        print(
            f"Refusing to write a {{noop}} client secret to non-loopback DB host {host!r}: "
            "this script is for local / CI databases (set OAUTH_SEED_ALLOW_REMOTE=true to override)",
            file=sys.stderr,
        )
        return 1

    # Every statement below is a string literal, so tables are addressed
    # unqualified and the schema comes from the connection's default
    # search_path ("$user", public). DB_SCHEMA is only cross-checked against it.
    if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", schema):
        print(f"Refusing invalid DB_SCHEMA identifier: {schema!r}", file=sys.stderr)
        return 1

    try:
        conn = psycopg2.connect(
            host=host, port=port, user=user, password=password, dbname=database
        )
    except Exception as e:  # noqa: BLE001 - report any driver/connection failure
        print(f"DB connect failed ({host}:{port}/{database}): {e}", file=sys.stderr)
        return 1
    conn.autocommit = True
    cur = conn.cursor()

    cur.execute("SELECT current_schema()")
    resolved_schema = cur.fetchone()[0]
    if resolved_schema != schema:
        print(
            f"Refusing to seed: the connection resolves to schema {resolved_schema!r} "
            f"but DB_SCHEMA asks for {schema!r} (this script only writes the schema "
            "named after the database user).",
            file=sys.stderr,
        )
        return 1

    stored = "{noop}" + client_secret
    try:
        cur.execute(
            "SELECT 1 FROM oauth_client_details WHERE client_id = %s AND del_flag = false",
            (client_id,),
        )
        exists = cur.fetchone() is not None
    except psycopg2.errors.UndefinedTable:
        print(
            "oauth_client_details does not exist: apply the migrations first "
            "(cargo run --bin init_db)",
            file=sys.stderr,
        )
        return 1

    if exists:
        cur.execute(
            "UPDATE oauth_client_details SET client_secret = %s, authorized_grant_types = %s, "
            "update_time = (now() AT TIME ZONE 'UTC') "
            "WHERE client_id = %s AND del_flag = false",
            (stored, GRANT_TYPES, client_id),
        )
        action = "updated"
    else:
        cur.execute(
            "INSERT INTO oauth_client_details "
            "(version, create_time, update_time, del_flag, client_id, client_secret, "
            "scope, authorized_grant_types, auto_approve) "
            "VALUES (1, (now() AT TIME ZONE 'UTC'), (now() AT TIME ZONE 'UTC'), false, "
            "%s, %s, %s, %s, 'true')",
            (client_id, stored, SCOPE, GRANT_TYPES),
        )
        action = "inserted"

    conn.close()
    # Never print the secret: the id is enough to confirm which client was seeded.
    print(f"OAuth client {action}: client_id={client_id} grants={GRANT_TYPES}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
