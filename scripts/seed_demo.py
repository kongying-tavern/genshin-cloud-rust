#!/usr/bin/env python3
"""Seed the local database with a small set of demo map data.

The real map dataset lives in the production database; a fresh local DB is
empty, so the map renders pitch black. This script inserts a handful of
areas, items, icons and ~150 spread-out markers (Mondstadt-ish coordinates)
so the frontend has something to show.

Usage:
    python scripts/seed_demo.py

Idempotent: wipes the demo-scoped business tables first, then re-inserts.
DB connection comes from .env / environment (same DB_* vars as init_db).

SQL hygiene: every statement is a string literal at its call site and every
value travels as a bound ``%s`` parameter — no SQL text is ever built by
formatting or concatenation. Tables are therefore addressed unqualified and
the target schema comes from the connection's default ``search_path``
(``"$user", public``, i.e. the schema named after the database user). The
script checks that this is the schema ``DB_SCHEMA`` asks for and refuses to
seed anything else.
"""

from __future__ import annotations

import os
import sys
from pathlib import Path

import psycopg2

REPO_ROOT = Path(__file__).resolve().parent.parent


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
    """True when ``host`` resolves to loopback (mirrors seed_oauth_client.py)."""
    import ipaddress
    import socket

    host = host.strip().strip("[]")
    if host.lower() == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        pass
    try:
        infos = socket.getaddrinfo(host, None)
    except OSError:
        return False
    return bool(infos) and all(
        ipaddress.ip_address(info[4][0].split("%")[0]).is_loopback for info in infos
    )


def confirm_wipe(host: str, database: str, schema: str) -> bool:
    """Ask before deleting every row of the demo tables on a remote database."""
    if os.environ.get("SEED_DEMO_YES", "").strip().lower() == "true":
        return True
    if not sys.stdin.isatty():
        return False
    print(
        f"About to DELETE all rows of 16 business tables in {host}/{database} schema {schema!r}.",
        file=sys.stderr,
    )
    answer = input("Type 'yes' to continue: ").strip().lower()
    return answer == "yes"


def main() -> int:
    load_dotenv()
    host = os.environ.get("DB_HOST", "127.0.0.1")
    port = int(os.environ.get("DB_PORT", "5432"))
    user = os.environ.get("DB_USERNAME", "genshin_map")
    password = os.environ.get("DB_PASSWORD", "")
    database = os.environ.get("DB_DATABASE", "genshin_map")
    # The schema this seed is expected to write (same default as the backend).
    expected_schema = os.environ.get("DB_SCHEMA", "genshin_map")

    # 非回环库必须显式放行（round-9 P2）：这个脚本会 DELETE 16 张业务表全部行，
    # 而「schema 名 == DB_SCHEMA」的守卫对共享库/生产库形同虚设——它们本来就叫
    # genshin_map。与 seed_oauth_client.py 同一套 loopback 纪律。
    if not is_loopback(host) and os.environ.get("SEED_DEMO_ALLOW_REMOTE", "").strip().lower() != "true":
        print(
            f"Refusing to wipe demo tables on non-loopback DB host {host!r}: "
            "this script is for local / CI databases (set SEED_DEMO_ALLOW_REMOTE=true to override)",
            file=sys.stderr,
        )
        return 1

    try:
        conn = psycopg2.connect(
            host=host, port=port, user=user, password=password, dbname=database
        )
    except Exception as e:
        print(f"DB connect failed ({host}:{port}/{database}): {e}", file=sys.stderr)
        return 1
    # 先不开 autocommit：DELETE 与后续插入同事务，失败整体回滚（见下）。
    conn.autocommit = False
    cur = conn.cursor()

    # The statements below are fixed literals, so the schema has to come from
    # the connection's default search_path. Make sure that is the schema the
    # caller meant; otherwise stop instead of seeding the wrong one.
    cur.execute("SELECT current_schema()")
    resolved_schema = cur.fetchone()[0]
    if resolved_schema != expected_schema:
        print(
            f"Refusing to seed: the connection resolves to schema "
            f"{resolved_schema!r} but DB_SCHEMA asks for {expected_schema!r}. "
            "This script only writes the schema named after the database user "
            "(PostgreSQL default search_path).",
            file=sys.stderr,
        )
        return 1

    # 清库前确认（round-9 P2）：非 loopback 库即使给出了 SEED_DEMO_ALLOW_REMOTE=true，
    # 也要再确认一次（非交互环境可用 SEED_DEMO_YES=true 跳过）。
    if not is_loopback(host) and not confirm_wipe(host, database, resolved_schema):
        print(
            "Refusing to wipe a remote database without confirmation "
            "(set SEED_DEMO_YES=true for non-interactive runs).",
            file=sys.stderr,
        )
        return 1

    # Wipe the demo-scoped business tables (not sys_user etc.), children
    # before parents so the foreign keys hold (marker_linkage and
    # marker_item_link reference marker, icon_type_link references icon). One
    # simple-query call: PostgreSQL runs them in order. 整段 DELETE 与后续插入
    # （autocommit 已在连接后设为 False：DELETE 与后续插入同事务，失败整体回滚。）
    cur.execute(
        "DELETE FROM marker_punctuate; "
        "DELETE FROM marker_linkage; "
        "DELETE FROM marker_item_link; "
        "DELETE FROM marker; "
        "DELETE FROM history; "
        "DELETE FROM item_area_public; "
        "DELETE FROM item_type_link; "
        "DELETE FROM item; "
        "DELETE FROM item_type; "
        "DELETE FROM tag_type_link; "
        "DELETE FROM tag_type; "
        "DELETE FROM tag; "
        "DELETE FROM notice; "
        "DELETE FROM icon_type_link; "
        "DELETE FROM icon; "
        "DELETE FROM area"
    )

    # ── Areas (top-level areas hang off the Java root sentinel -1, so the
    #    frontend's fixed request {parentId: -1, isTraverse: true} lists the
    #    whole tree; children are is_final=true under their parent and parents
    #    is_final=false. The frontend left panel shows parents in the first
    #    column and children in the second, so both kinds must exist. Codes
    #    match AREA_ADDITIONAL_CONFIG_MAP keys.) ─────────────────────────────
    areas = [
        (1, "蒙德", -1, "A:MD:MENGDE", False),
        (11, "蒙德城", 1, "A:MD:1", True),
        (2, "璃月", -1, "A:LY:LIYUE", False),
        (12, "璃月港", 2, "A:LY:1", True),
        (3, "稻妻", -1, "A:DQ:1", False),
        (13, "稻妻城", 3, "A:DQ:2", True),
    ]
    for aid, name, parent, code, final in areas:
        cur.execute(
            "INSERT INTO area "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "name, code, content, icon_id, parent_id, is_final, hidden_flag, sort_index, special_flag) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, %s, %s, NULL, 0, %s, %s, 0, %s, 0)",
            (aid, name, code, parent, final, aid),
        )

    # ── Icons ────────────────────────────────────────────────────────────────
    # tiles.yuanshen.site serves the real icons (302 → oss.yuanshen.site,
    # which sends Access-Control-Allow-Origin: *). The tag sprite renderer
    # fetches these URLs cross-origin, so the v3 domain (no CORS) breaks it.
    icons = [
        (1, "锚点", "https://tiles.yuanshen.site/icon/Anchor.png"),
        (2, "神像", "https://tiles.yuanshen.site/icon/Statue.png"),
        (3, "秘境", "https://tiles.yuanshen.site/icon/Domain.png"),
        (4, "宝箱", "https://tiles.yuanshen.site/icon/Chest.png"),
        (5, "材料", "https://tiles.yuanshen.site/icon/Item.png"),
    ]
    for iid, name, url in icons:
        cur.execute(
            "INSERT INTO icon "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "tag, description, url, url_variants) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, %s, '', %s, NULL)",
            (iid, name, url),
        )

    # ── Item types (the frontend's left panel groups items by type) ─────────
    item_types = [
        (1, "传送锚点", 1),
        (2, "七天神像", 2),
        (3, "秘境", 3),
        (4, "宝箱", 4),
        (5, "材料", 5),
    ]
    for tid, name, sort in item_types:
        cur.execute(
            "INSERT INTO item_type "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "icon_id, name, content, parent_id, is_final, hidden_flag, sort_index) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, 0, %s, NULL, %s, true, 0, %s)",
            (tid, name, tid, sort),
        )

    # ── Items (area_id points at a child area, e.g. 蒙德城) ────────────────
    items = [
        (1, "传送锚点", 11, 0, 1),
        (2, "七天神像", 11, 0, 2),
        (3, "秘境", 11, 0, 3),
        (4, "珍贵宝箱", 12, 0, 4),
        (5, "普通宝箱", 12, 0, 4),
        (6, "松茸", 13, 0, 5),
        (7, "薄荷", 13, 0, 5),
    ]
    for iid, name, area_id, sort, type_id in items:
        cur.execute(
            "INSERT INTO item "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "name, area_id, default_refresh_time, default_content, default_count, "
            "icon_id, icon_style_type, hidden_flag, sort_index, special_flag) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, %s, %s, 0, NULL, 1, 0, 0, 0, %s, NULL)",
            (iid, name, area_id, sort),
        )
        cur.execute(
            "INSERT INTO item_type_link "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "type_id, item_id) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, %s, %s)",
            (iid, type_id, iid),
        )

    # ── Notices (公告面板) ───────────────────────────────────────────────────
    notices = [
        (1, "欢迎使用本地开发环境", "这是空荧酒馆地图的本地演示环境。底图与点位均为演示数据，登录账号 admin/admin123。"),
        (2, "功能提示", "在左侧选择地区（蒙德）→ 物品类型 → 勾选物品，对应点位会显示在地图上。"),
    ]
    for nid, title, content in notices:
        cur.execute(
            "INSERT INTO notice "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "channel, title, content, valid_time_start, valid_time_end, sort_index) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, 1, NULL, false, %s, %s, %s, "
            "now() AT TIME ZONE 'UTC', NULL, %s)",
            (nid, '["COMMON"]', title, content, nid),
        )

    # ── Tags (icon-tag sprite; tag_type_link keyed by tag name) ──────────────
    tag_types = [
        (1, "锚点"),
        (2, "神像"),
        (3, "秘境"),
        (4, "宝箱"),
        (5, "材料"),
    ]
    for tid, name in tag_types:
        cur.execute(
            "INSERT INTO tag_type "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "name, parent_id, is_final) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, %s, %s, true)",
            (tid, name, tid),
        )

    tags = [
        (1, "anchor", 1, 1),
        (2, "statue", 1, 2),
        (3, "domain", 1, 3),
        (4, "chest", 1, 4),
        (5, "material", 1, 5),
    ]
    for tid, tag_name, icon_id, type_id in tags:
        cur.execute(
            "INSERT INTO tag "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, tag, icon_id) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, %s, %s)",
            (tid, tag_name, icon_id),
        )
        cur.execute(
            "INSERT INTO tag_type_link "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "type_id, tag_name) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, %s, %s)",
            (tid, type_id, tag_name),
        )

    # ── Markers: 150 points spread over the Mondstadt region ─────────────────
    # Game coordinates: Mondstadt spans roughly x 500..3500, y -4700..-2300
    # (Mondstadt city ≈ [1600, -4050]); the frontend renders markers in this
    # space on top of the 提瓦特 tile map. The spread is a fixed arithmetic
    # pattern (no randomness): the demo set is identical on every machine.
    title_by_item = (
        (1, "传送锚点"),
        (2, "七天神像"),
        (3, "秘境"),
        (4, "珍贵宝箱"),
        (5, "普通宝箱"),
        (6, "松茸"),
        (7, "薄荷"),
    )
    for marker_id in range(1, 151):
        item_id, title = title_by_item[marker_id % len(title_by_item)]
        x = 500 + (marker_id * 1973) % 3001
        y = -(2300 + (marker_id * 1237) % 2401)
        position = f"{x}.{marker_id % 10},{y}.{(marker_id * 7) % 10}"
        cur.execute(
            "INSERT INTO marker "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "marker_stamp, marker_title, position, content, picture, marker_creator_id, "
            "picture_creator_id, video_path, refresh_time, hidden_flag, extra) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, NULL, %s, %s, '', NULL, 1, NULL, NULL, 0, 0, NULL)",
            (marker_id, title, position),
        )
        cur.execute(
            "INSERT INTO marker_item_link "
            "(version, id, create_time, update_time, creator_id, updater_id, del_flag, "
            "item_id, marker_id, count) "
            "VALUES (0, %s, now() AT TIME ZONE 'UTC', NULL, NULL, NULL, false, %s, %s, 1)",
            (marker_id, item_id, marker_id),
        )

    # ── 显式 id 插入后推进各表序列 ──────────────────────────────────────
    # 演示数据用固定 id（1..N）以便前端稳定引用；若不 setval，后续 API
    # 自增插入会从 1 重新开始，撞 area_p_key 等唯一约束。
    cur.execute(
        "SELECT setval(pg_get_serial_sequence('area', 'id'), COALESCE((SELECT MAX(id) FROM area), 1)); "
        "SELECT setval(pg_get_serial_sequence('icon', 'id'), COALESCE((SELECT MAX(id) FROM icon), 1)); "
        "SELECT setval(pg_get_serial_sequence('item_type', 'id'), COALESCE((SELECT MAX(id) FROM item_type), 1)); "
        "SELECT setval(pg_get_serial_sequence('item', 'id'), COALESCE((SELECT MAX(id) FROM item), 1)); "
        "SELECT setval(pg_get_serial_sequence('item_type_link', 'id'), COALESCE((SELECT MAX(id) FROM item_type_link), 1)); "
        "SELECT setval(pg_get_serial_sequence('notice', 'id'), COALESCE((SELECT MAX(id) FROM notice), 1)); "
        "SELECT setval(pg_get_serial_sequence('tag_type', 'id'), COALESCE((SELECT MAX(id) FROM tag_type), 1)); "
        "SELECT setval(pg_get_serial_sequence('tag', 'id'), COALESCE((SELECT MAX(id) FROM tag), 1)); "
        "SELECT setval(pg_get_serial_sequence('tag_type_link', 'id'), COALESCE((SELECT MAX(id) FROM tag_type_link), 1)); "
        "SELECT setval(pg_get_serial_sequence('marker', 'id'), COALESCE((SELECT MAX(id) FROM marker), 1)); "
        "SELECT setval(pg_get_serial_sequence('marker_item_link', 'id'), COALESCE((SELECT MAX(id) FROM marker_item_link), 1))"
    )

    cur.execute(
        "SELECT (SELECT count(*) FROM area), (SELECT count(*) FROM item_type), "
        "(SELECT count(*) FROM item), (SELECT count(*) FROM marker)"
    )
    area_count, type_count, item_count, marker_count = cur.fetchone()

    # 整个脚本在一个事务里：成功才提交，任何异常回滚（conn.close 前必须 commit）。
    conn.commit()
    conn.close()
    print(
        f"Demo data seeded: {area_count} areas, {type_count} item types, "
        f"{item_count} items, {marker_count} markers"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
