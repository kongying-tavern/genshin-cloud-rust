# 覆盖面：oauth/token 客户端鉴权（无凭据 / 错误密钥 → 401；JSON 体 → invalid_request；
# 令牌响应头）、密码模式（正确/错误口令、不存在用户）、refresh_token 轮换与复用、
# client_credentials 访客态、jwks 端点、网关层 401/403 拒绝、五角色登录。
"""Route A: login & auth chain regression."""
import json
import os
import pathlib
import sys
import time
import urllib.error
import urllib.request

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from common import auth_ready

if not auth_ready():
    print("skipped: set REGRESSION_PASSWORD, OAUTH_CLIENT_ID and OAUTH_CLIENT_SECRET")
    sys.exit(0)

from common import (
    BASE, CLIENT_ID, PASSWORD, UA, basic_auth, call, check, check_eq, login, multipart, open_local, raw_call, section,
    summary,
)

INVALID_TOKEN_CHALLENGE = (
    'Bearer error="invalid_token", error_description="Invalid or expired token", '
    'error_uri="https://tools.ietf.org/html/rfc6750#section-3.1"'
)
BASIC_CLIENT_CHALLENGE = 'Basic realm="oauth2/client"'


def lower_headers(headers):
    """Header name → value, names lower-cased (axum 发小写名，Java/网关大小写不定)。"""
    return {k.lower(): v for k, v in dict(headers).items()}


def token_call(path="/oauth/token", data=None, content_type=None, headers=None, oauth_client=False):
    """POST /oauth/token → (status, headers, raw_body).

    ``oauth_client=True`` 附带 OAuth 客户端凭据的 Basic 头（与前端一致）。
    """
    hdrs = {"User-Agent": UA}
    if oauth_client:
        hdrs.update(basic_auth())
    if headers:
        hdrs.update(headers)
    if content_type:
        hdrs["Content-Type"] = content_type
    try:
        with open_local("POST", path, data=data, headers=hdrs, timeout=20) as r:
            return r.status, dict(r.headers), r.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def multipart_data(fields):
    body, content_type = multipart(fields)
    return body, content_type


def json_of(raw):
    try:
        return json.loads(raw.decode("utf-8"))
    except (json.JSONDecodeError, UnicodeDecodeError):
        return None


section("A-0 oauth/token client authentication (Java Spring OAuth2 parity)")
password_form = {"grant_type": "password", "username": "regress_admin", "password": PASSWORD}
body, ct = multipart_data(password_form)

# 1) 完全不带客户端凭据 → 401 + Basic challenge + Spring Boot 默认错误体，不发 token。
st, hdrs, raw = token_call(data=body, content_type=ct)
h = lower_headers(hdrs)
payload = json_of(raw)
check("no client credentials -> 401", st == 401, f"st={st} body={raw[:200]!r}")
check_eq("no client credentials -> Basic realm=oauth2/client challenge", h.get("www-authenticate"), BASIC_CLIENT_CHALLENGE)
check_eq(
    "no client credentials -> Spring Boot error body keys",
    sorted(payload) if isinstance(payload, dict) else payload,
    ["error", "message", "path", "status", "timestamp"],
)
check_eq("no client credentials -> error is Unauthorized", (payload or {}).get("error"), "Unauthorized")
check("no client credentials -> no access_token issued", not (isinstance(payload, dict) and payload.get("access_token")))

# 2) Basic 通道：未知客户端 / 错误密钥 → 302 跳 /login（Spring Security 表单登录
#    失败处理器；实测 Java 的 Basic 通道就是这样应答的），空体、保留 Basic
#    challenge、不签发 token。
for label, client_header in [
    ("unknown client", basic_auth("no_such_regress_client", "x")),
    ("wrong client secret", basic_auth(None, "wrong-client-secret")),
]:
    st, hdrs, raw = token_call(data=body, content_type=ct, headers=client_header)
    h = lower_headers(hdrs)
    payload = json_of(raw)
    check(f"{label} -> 302 to /login", st == 302, f"st={st} body={raw[:200]!r}")
    check_eq(f"{label} -> Basic challenge", h.get("www-authenticate"), BASIC_CLIENT_CHALLENGE)
    check(
        f"{label} -> Location ends with /login",
        str(h.get("location", "")).endswith("/login"),
        f"location={h.get('location')!r}",
    )
    check(f"{label} -> no access_token issued", not (isinstance(payload, dict) and payload.get("access_token")))

# 3) 请求参数通道密钥错误 → OAuth2 错误体 + no-store（Basic 头缺省时以 client_id /
#    client_secret 表单参数鉴权）。
form_body = f"grant_type=password&client_id={CLIENT_ID}&client_secret=wrong-client-secret".encode()
st, hdrs, raw = token_call(data=form_body, content_type="application/x-www-form-urlencoded")
h = lower_headers(hdrs)
payload = json_of(raw) or {}
check(
    "wrong secret via request parameters -> 401 invalid_client",
    st == 401 and payload.get("error") == "invalid_client" and payload.get("error_description") == "Bad client credentials",
    f"st={st} body={payload}",
)
check_eq("invalid_client response is no-store", h.get("cache-control"), "no-store")
check_eq("invalid_client response pragma", h.get("pragma"), "no-cache")

# 4) 表单字段放进 JSON 体（query 不带参数）→ 400 invalid_request：JSON 体不被当作参数源。
st, hdrs, raw = token_call(
    data=json.dumps({"grant_type": "password", "username": "regress_admin", "password": PASSWORD}).encode(),
    content_type="application/json", oauth_client=True,
)
h = lower_headers(hdrs)
payload = json_of(raw) or {}
check(
    "JSON body with form fields -> 400 invalid_request",
    st == 400 and payload.get("error") == "invalid_request",
    f"st={st} body={payload}",
)
check_eq("token endpoint errors are no-store", h.get("cache-control"), "no-store")

section("A-1 oauth/token password mode")
# 首次登录直接走 token_call 以便断言令牌响应头（Java TokenEndpoint.getResponse）。
st, hdrs, raw = token_call(data=body, content_type=ct, oauth_client=True)
resp_admin = json_of(raw) or {}
tok_admin = resp_admin.get("access_token", "")
uid_admin = resp_admin.get("userId")
check("password login returns access_token", bool(tok_admin))
check_eq("token_type", resp_admin.get("token_type"), "bearer")
# userId 为动态值（dev 库上种子账号是 200，本地库可能不同）：只断言形态，
# 各处用户路径一律从登录响应取 uid。
check("userId positive int", isinstance(uid_admin, int) and uid_admin > 0, repr(uid_admin))
check("userRoles contains ADMIN", "ADMIN" in (resp_admin.get("userRoles") or []), resp_admin.get("userRoles"))
check("expires_in positive int", isinstance(resp_admin.get("expires_in"), int) and resp_admin["expires_in"] > 0)
# env 字段镜像后端 environment_id()：APP_ENV 归一化，缺省 dev。
expected_env = os.environ.get("APP_ENV", "dev").strip().lower() or "dev"
check_eq("env field mirrors APP_ENV/dev", resp_admin.get("env"), expected_env)
check_eq("message field is empty string", resp_admin.get("message"), "")
h = lower_headers(hdrs)
check_eq("token response content-type carries UTF-8 charset", h.get("content-type"), "application/json;charset=UTF-8")
check_eq("token response is no-store", h.get("cache-control"), "no-store")
check_eq("token response pragma", h.get("pragma"), "no-cache")

# wrong password (rate limit: max 5 fails/min — single attempt here); the
# wrong value is derived from the regression password, never a literal one.
body, ct = multipart_data({"grant_type": "password", "username": "regress_admin", "password": f"wrong-{PASSWORD}"})
st, hdrs, raw = token_call(data=body, content_type=ct, oauth_client=True)
payload = json_of(raw)
h = lower_headers(hdrs)
check("wrong password rejected (4xx)", 400 <= st < 500, f"st={st} body={raw[:300]!r}")
check_eq("wrong password -> invalid_grant Bad credentials",
         (payload.get("error"), payload.get("error_description")) if isinstance(payload, dict) else payload,
         ("invalid_grant", "Bad credentials"))
check_eq("token endpoint 400 is no-store", h.get("cache-control"), "no-store")

# nonexistent user
time.sleep(61)  # reset the per-minute failure window before the next negative attempt
body, ct = multipart_data({"grant_type": "password", "username": "no_such_regress_user", "password": PASSWORD})
st, _, _ = token_call(data=body, content_type=ct, oauth_client=True)
check("nonexistent user rejected (4xx)", 400 <= st < 500, f"st={st}")

section("A-1 refresh_token")
refresh = resp_admin.get("refresh_token")
check("refresh_token present", bool(refresh))
st, pr = call("POST", f"/oauth/token?grant_type=refresh_token&refresh_token={refresh}", oauth_client=True)
check("refresh succeeds", st == 200 and isinstance(pr, dict) and pr.get("access_token"), f"st={st} resp={str(pr)[:200]}")

# old access token after refresh: Rust rotates sessions on refresh (S3). Old access
# should be revoked only if rotation deletes it; allow either but record.
new_tok = pr.get("access_token") if isinstance(pr, dict) else None
st2, who = call("GET", f"/system/user/info/{uid_admin}", token=new_tok)
check("new token usable", st2 == 200, f"st={st2}")
st3, who3 = call("GET", f"/system/user/info/{uid_admin}", token=tok_admin)
print(f"  info: old access token after refresh -> {st3} (rotation policy recorded)")

# refresh token must not work as access token
st4, _ = call("GET", f"/system/user/info/{uid_admin}", token=refresh)
check("refresh token rejected as access token", st4 == 401, f"st={st4}")

# reused refresh token (rotation should revoke it)
st5, pr5 = call("POST", f"/oauth/token?grant_type=refresh_token&refresh_token={refresh}", oauth_client=True)
print(f"  info: reused refresh token -> {st5} (rotation policy recorded)")

# ── 参数通道 parity（Java Spring OAuth2 全兼容）──
# 1) application/x-www-form-urlencoded body 的 refresh（标准 OAuth2 客户端形态）
r2 = pr.get("refresh_token") if isinstance(pr, dict) else None
check("refresh response carries refresh_token", bool(r2), str(pr)[:150])
if r2:
    form_body = f"grant_type=refresh_token&refresh_token={r2}".encode()
    try:
        with open_local("POST", "/oauth/token", data=form_body, timeout=20,
                        headers={"Content-Type": "application/x-www-form-urlencoded",
                                 "User-Agent": UA, **basic_auth()}) as r:
            code, payload = r.status, json.loads(r.read().decode())
    except urllib.error.HTTPError as e:
        code, payload = e.code, e.read().decode()[:200]
    check("urlencoded refresh accepted", code == 200 and isinstance(payload, dict) and payload.get("access_token"),
          f"code={code} body={str(payload)[:150]}")
    r3 = payload.get("refresh_token") if isinstance(payload, dict) else None
    # 2) GET /oauth/token（Java 同步开放 GET + POST）
    if r3:
        try:
            with open_local("GET", f"/oauth/token?grant_type=refresh_token&refresh_token={r3}", timeout=20,
                            headers={"User-Agent": UA, **basic_auth()}) as r:
                code, payload = r.status, json.loads(r.read().decode())
        except urllib.error.HTTPError as e:
            code, payload = e.code, e.read().decode()[:200]
        check("GET /oauth/token refresh parity", code == 200 and isinstance(payload, dict) and payload.get("access_token"),
              f"code={code} body={str(payload)[:150]}")

section("A-1 client_credentials -> VISITOR")
st, pr = call("POST", "/oauth/token?grant_type=client_credentials&scope=all", oauth_client=True)
check("client_credentials issues token", st == 200 and pr.get("access_token"), f"st={st}")
visitor_tok = pr.get("access_token")
st, pr = call("POST", "/api/area/get/list", token=visitor_tok, body={})
check("visitor token can read area list", st == 200, f"st={st}")

section("A-2 jwks")
st, hdrs, pr = raw_call("GET", "/.well-known/jwks.json")
check("jwks reachable without token", st == 200, f"st={st}")

section("A-3 gateway-level auth")
# Java 网关：无 Authorization 头访问 /system/** → TokenConvertFilter 以 403 拒绝（空体、无 challenge）。
st, hdrs, pr = raw_call("GET", f"/system/user/info/{uid_admin}")
check("no token -> 403 (Java TokenConvertFilter)", st == 403, f"st={st} body={pr!r}")
check("no token 403 has an empty body", pr is None, repr(pr)[:80])
check("no token 403 carries no challenge", "www-authenticate" not in lower_headers(hdrs), repr(hdrs)[:200])
# /api/** 由资源服务器保护：无 token → 401 + 裸 Bearer challenge（空体）。
st, hdrs, pr = raw_call("POST", "/api/area/get/list")
check("no token on /api/** -> 401", st == 401, f"st={st} body={pr!r}")
check_eq("no token on /api/** -> bare Bearer challenge", lower_headers(hdrs).get("www-authenticate"), "Bearer")
check("no token 401 on /api/** has an empty body", pr is None, repr(pr)[:80])
# 令牌存在但无效 → 401 + 固定 invalid_token challenge，空体（不回显内部解码细节）。
st, hdrs, pr = raw_call("GET", f"/system/user/info/{uid_admin}", token="garbage.token.here")
check("tampered token -> 401", st == 401, f"st={st}")
check_eq("tampered token challenge", lower_headers(hdrs).get("www-authenticate"), INVALID_TOKEN_CHALLENGE)
check("invalid token 401 has an empty body", pr is None, repr(pr)[:80])
st, pr = call("GET", f"/system/user/info/{uid_admin}", headers={"Authorization": "Bearer expired"})
check("bad bearer -> 401", st == 401, f"st={st}")

# expired token: forge one via shared knowledge is not possible without the secret;
# covered indirectly by refresh-as-access rejection above.

section("A login response for each role")
# userRoles 的 code 与 Java RoleEnum 逐字一致（前端按 code 查权限掩码）；
# MAP_BETA 曾被错签成历史名 MAP_NEIGUI。
for uname, role_code in [
    ("regress_manager", "MAP_MANAGER"),
    ("regress_beta", "MAP_BETA"),
    ("regress_punctuate", "MAP_PUNCTUATE"),
    ("regress_user", "MAP_USER"),
]:
    t, r = login(uname)
    check(f"{uname} can login", bool(t))
    check_eq(f"{uname} userRoles carries the Java RoleEnum code", (r.get("userRoles") or [None])[0], role_code)

sys.exit(summary())
