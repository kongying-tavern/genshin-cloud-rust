"""Shared harness for the live API regression suite (tests/python).

运行前置（详见同目录 README.md）：
- 本地起 Rust 后端（默认 ``http://127.0.0.1:8101``，可用 ``REGRESSION_BASE``
  覆盖）；
- 数据库可用 ``tests/docker/docker-compose.e2e.yml`` 起一套本地库，或指向
  dev 库（部分断言依赖 dev 量级的数据，详见 README）；
- 预先种子 ``regress_admin`` / ``regress_manager`` / ``regress_beta`` /
  ``regress_punctuate`` / ``regress_user`` / ``regress_newuser`` 六个账号
  （role 分别为 admin/manager/beta/punctuate/user/user），口令一致且等于
  ``REGRESSION_PASSWORD``；
- ``REGRESSION_PASSWORD`` 必须设置。敏感信息红线：该口令曾用于共享开发库，
  一律经环境变量注入，任何真实口令禁止硬编码入库；
- ``/oauth/token`` 要求 OAuth **客户端**凭据（Java Spring OAuth2 契约）：
  ``OAUTH_CLIENT_ID`` / ``OAUTH_CLIENT_SECRET`` 必须设置，且库中要有匹配的
  ``oauth_client_details`` 行（``scripts/seed_oauth_client.py`` 播种）。

套件创建的一切数据均以 ``regress`` 前缀命名，并在各套件结束时清理。
"""

import base64
import json
import os
import urllib.error
import urllib.parse
import urllib.request
import uuid

BASE = os.environ.get("REGRESSION_BASE", "http://127.0.0.1:8101")
# 无默认值：未设置时各套件经 auth_ready() 自跳过（敏感信息红线，口令不入库）。
PASSWORD = os.environ.get("REGRESSION_PASSWORD", "")
# OAuth 客户端凭据（``/oauth/token`` 的调用方鉴权）。同样只走环境变量、无默认值；
# 须与 ``oauth_client_details`` 里的一行匹配（``scripts/seed_oauth_client.py``）。
CLIENT_ID = os.environ.get("OAUTH_CLIENT_ID", "")
CLIENT_SECRET = os.environ.get("OAUTH_CLIENT_SECRET", "")
UA = "regression/1.0"

PASS, FAIL, SKIP = [], [], []

# ── 出站请求守卫 ──────────────────────────────────────────────────────────
# 套件只应访问本地后端：目标主机必须是回环地址，重定向一律拒绝，并绕过
# 系统代理——写错的 REGRESSION_BASE 不会把测试请求发到别处。套件内的所有
# HTTP 调用都经 ``open_local`` / ``local_url``，不要直接 ``urlopen``。
LOCAL_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    """拒绝重定向：后端返回 3xx 是错误，而不是下一跳。"""

    def redirect_request(self, req, fp, code, msg, headers, newurl):  # noqa: ANN001
        return None


_OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}), _NoRedirect())


def local_url(path):
    """校验 BASE 为回环源后，返回 ``BASE + path``；path 必须以 ``/`` 开头。"""
    if urllib.parse.urlsplit(BASE).hostname not in LOCAL_HOSTS:
        raise ValueError(f"refusing non-local backend base: {BASE!r}")
    if not path.startswith("/"):
        raise ValueError(f"request path must start with '/': {path!r}")
    return BASE + path


def open_local(method, path, data=None, headers=None, timeout=240):
    """向本地后端发起请求（主机白名单 + 禁重定向 + 绕过代理），返回响应上下文。"""
    request = urllib.request.Request(local_url(path), data=data, headers=headers or {}, method=method)
    return _OPENER.open(request, timeout=timeout)


def oauth_client_ready() -> bool:
    """OAUTH_CLIENT_ID / OAUTH_CLIENT_SECRET 均已设置且非空时返回 True。"""
    return bool(CLIENT_ID.strip()) and bool(CLIENT_SECRET.strip())


def auth_ready() -> bool:
    """PASSWORD 与 OAuth 客户端凭据齐备时返回 True；各套件开头据此自跳过。"""
    return bool(PASSWORD.strip()) and oauth_client_ready()


def basic_auth(client_id=None, client_secret=None) -> dict:
    """``Authorization: Basic base64(client_id:client_secret)``——与前端
    ``src/api/oauth/oauth.ts`` 发给 ``/oauth/token`` 的客户端凭据同形。
    调用方可传入另一组凭据做负向断言（错误密钥 / 未知客户端）。
    """
    if client_id is None:
        client_id = CLIENT_ID
    if client_secret is None:
        client_secret = CLIENT_SECRET
    pair = f"{client_id}:{client_secret}".encode("utf-8")
    return {"Authorization": "Basic " + base64.b64encode(pair).decode("ascii")}


def multipart(fields):
    boundary = uuid.uuid4().hex
    chunks = []
    for k, v in fields.items():
        chunks.append(f"--{boundary}")
        chunks.append(f'Content-Disposition: form-data; name="{k}"')
        chunks.append("")
        chunks.append(str(v))
    chunks.append(f"--{boundary}--")
    return b"\r\n".join(c.encode("utf-8") for c in chunks), f"multipart/form-data; boundary={boundary}"


def raw_call(method, path, token=None, body=None, form=None, headers=None, oauth_client=False, timeout=240):
    """Returns (status, headers, parsed_json_or_text).

    ``oauth_client=True`` 附带 OAuth 客户端凭据的 Basic 头——调用
    ``/oauth/token`` 的任何 grant 都必须带，否则 401。
    """
    hdrs = {"User-Agent": UA}
    if token:
        hdrs["Authorization"] = f"Bearer {token}"
    if oauth_client:
        hdrs.update(basic_auth())
    if headers:
        hdrs.update(headers)
    data = None
    if form is not None:
        data, ct = multipart(form)
        hdrs["Content-Type"] = ct
    elif body is not None:
        data = json.dumps(body).encode("utf-8")
        hdrs["Content-Type"] = "application/json"
    try:
        with open_local(method, path, data=data, headers=hdrs, timeout=timeout) as resp:
            raw = resp.read()
            status, rh = resp.status, dict(resp.headers)
    except urllib.error.HTTPError as e:
        raw = e.read()
        status, rh = e.code, dict(e.headers)
    try:
        parsed = json.loads(raw.decode("utf-8")) if raw else None
    except (json.JSONDecodeError, UnicodeDecodeError):
        parsed = raw
    return status, rh, parsed


def call(method, path, token=None, body=None, form=None, headers=None, oauth_client=False, timeout=240):
    status, _, parsed = raw_call(method, path, token, body, form, headers, oauth_client, timeout)
    return status, parsed


def login(username, password=None):
    """登录并返回 ``(access_token, 完整响应 dict)``；响应含 ``userId`` /
    ``userRoles`` / ``expires_in`` 等字段（Java SysToken 契约）。

    请求携带 OAuth 客户端凭据（Basic 头）：客户端鉴权不过关时 ``/oauth/token``
    以 401 拒绝，不会进入用户口令校验。
    """
    if password is None:
        password = PASSWORD
    body, ct = multipart({"grant_type": "password", "username": username, "password": password})
    try:
        with open_local(
            "POST",
            "/oauth/token",
            data=body,
            headers={"Content-Type": ct, "User-Agent": UA, **basic_auth()},
            timeout=20,
        ) as resp:
            data = json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as e:
        raise RuntimeError(
            f"login({username!r}) failed: HTTP {e.code} {e.read().decode('utf-8', 'replace')[:200]}"
            f" —— 检查 REGRESSION_BASE（当前 {BASE}）与账号种子"
            f"（regress_* 账号须已存在，口令须与 REGRESSION_PASSWORD 一致）"
            f"；HTTP 401 且体为 {{error, message, path, status, timestamp}} 时是"
            f"客户端鉴权失败：确认 OAUTH_CLIENT_ID / OAUTH_CLIENT_SECRET 与库中"
            f"oauth_client_details 行匹配（scripts/seed_oauth_client.py）"
        ) from e
    except urllib.error.URLError as e:
        raise RuntimeError(
            f"login({username!r}) cannot reach {BASE}: {e.reason}"
            f" —— 检查 REGRESSION_BASE 与本地后端是否已启动"
        ) from e
    return data["access_token"], data


def check(name, cond, detail=""):
    if cond:
        PASS.append(name)
        print(f"  ok   {name}")
    else:
        FAIL.append(name)
        print(f"  FAIL {name}  {detail}")


def check_eq(name, actual, expected):
    check(name, actual == expected, f"expected={expected!r} actual={actual!r}")


def section(title):
    print(f"\n== {title} ==")


def summary():
    print(f"\n==== SUMMARY: {len(PASS)} passed, {len(FAIL)} failed, {len(SKIP)} skipped ====")
    for f in FAIL:
        print(f"  FAILED: {f}")
    return len(FAIL)
