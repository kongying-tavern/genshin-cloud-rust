# 覆盖面：Socket.IO 兼容通道——挂在 Java 的上下文路径 `/ws`（`WS_SOCKETIO_PATH`
# 的默认值；socketioxide）：上下文端点探测（非升级请求与轮询握手均返回 Java
# 网关 400）、与裸 WS 端点的共存、握手鉴权矩阵、`message` 事件信封
# （MarkerAdded / MarkerBinaryPurged）、`rttcheck` 回环。
# 握手鉴权矩阵按 round-8 P1-01 的新契约断言：未认证的 engine.io 升级在 `/ws`
# 上下文层就被拒绝（无 token → 401、userId 冒用 → 403），**不产生 101**——旧形态
# 是先升级再由命名空间回调断开，每个未认证连接都占一个文件描述符。
# 依赖 `python-socketio` + `aiohttp`（AsyncClient 的 websocket 传输走 aiohttp）与
# `websockets`（裸握手负向探测）；未安装时自跳过。
"""Socket.IO compatibility regression (context endpoint, handshake auth, message envelope, rttcheck)."""
import pathlib
import sys
import asyncio
import json
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
from common import auth_ready

if not auth_ready():
    print("skipped: set REGRESSION_PASSWORD")
    sys.exit(0)

try:
    import socketio  # noqa: F401
    import aiohttp  # noqa: F401
    import websockets  # noqa: F401
except ImportError as e:
    print(f"skipped: python 包 {e.name} 未安装（pip install \"python-socketio>=5\" aiohttp \"websockets>=14\"）")
    sys.exit(0)

from common import BASE, UA, login, call, check, open_local, section, summary

admin, resp_admin = login("regress_admin")
punctuate, resp_punc = login("regress_punctuate")
PUNC_ID = resp_punc["userId"]
ADMIN_ID = resp_admin["userId"]

import socketio as _sio

# Java 的 Socket.IO 上下文路径（`socketio.context: /ws`），也是 Rust 侧
# `WS_SOCKETIO_PATH` 的默认值；管理端 `VITE_WS_BASE` 以 `/ws` 结尾。
SOCKETIO_PATH = "/ws"
WS = BASE.replace("http", "ws")


def _handshake_status(e):
    """从 websockets 的握手失败异常里取 HTTP 状态码（v14+ 为
    InvalidStatus.response.status_code，旧版为 InvalidStatus.status_code）。"""
    r = getattr(e, "response", None)
    return getattr(r, "status_code", None) or getattr(e, "status_code", None)


async def ws_connect(token, uid, transports=("websocket",)):
    """以 socket.io-client 兼容方式连接：握手 URL 带 query（userId + token）。"""
    sio = _sio.AsyncClient(ssl_verify=False)
    events = []

    @sio.on("message")
    async def on_message(message):
        events.append(json.loads(message))

    await sio.connect(
        f"{BASE}?userId={uid}&token={token}",
        socketio_path=SOCKETIO_PATH,
        transports=list(transports),
        headers={"User-Agent": UA},
    )
    return sio, events


async def rttcheck_roundtrip(sio):
    """rttcheck 回环：回包带 id / receiveTimestamp / sendTimestamp。"""
    got = {}

    @sio.on("rttcheck")
    async def on_rttcheck(data):
        got.update(data or {})

    # 首包可能早于服务端按连接注册处理器（connect ack 先行），重发至回包。
    deadline = time.time() + 5
    while time.time() < deadline and "sendTimestamp" not in got:
        await sio.emit("rttcheck", {"id": "regress_rtt"})
        loop_deadline = time.time() + 0.5
        while time.time() < loop_deadline and "sendTimestamp" not in got:
            await asyncio.sleep(0.1)
    return got


async def ws_reject_case(query):
    """返回 (status, upgraded, detail)：对 engine.io 升级 URL 发起真实 WebSocket
    握手，记录服务端以哪个 HTTP 状态码拒绝、升级是否已经发生。"""
    uri = f"{WS}{SOCKETIO_PATH}/?EIO=4&transport=websocket&{query}"
    try:
        async with websockets.connect(uri, open_timeout=10,
                                      additional_headers={"User-Agent": UA}) as ws:
            # 升级成功 = 升级门没拦住（旧形态：先 101，再由命名空间回调断开）。
            try:
                await asyncio.wait_for(ws.recv(), timeout=1.0)
            except Exception:
                pass
            return None, True, "transport upgraded (101)"
    except Exception as e:
        status = _handshake_status(e)
        return status, False, f"err={e!r}"[:160]


async def ws_reject_cases():
    """无 token → 401；userId 冒用 → 403；两者都**不产生 101**。

    round-8 P1-01 起鉴权在升级之前执行：未认证的 engine.io 升级请求由 `/ws`
    上下文层以裸状态码拒绝、从不升级。拒绝信号因此是「服务端以 401 / 403 应答
    WebSocket 握手」——与裸 WS 端点（test_ws_res.py）同一判据；服务没起来时
    握手拿不到 HTTP 状态码，同样不算通过。
    """
    results = []
    for label, query, expected in [
        ("no token", f"userId={ADMIN_ID}", 401),
        ("mismatched subject", f"userId=999999&token={punctuate}", 403),
    ]:
        status, upgraded, detail = await ws_reject_case(query)
        rejected = status == expected and not upgraded
        results.append((label, rejected, f"status={status} expected={expected} upgraded={upgraded} {detail}"))
    return results


def _probe_raw(path):
    """发送无升级头的 GET 请求，返回 (status, lower_headers, parsed_json_or_text)。

    经 ``common.open_local`` 发出，与套件其余请求同口径（主机白名单、禁重定向、
    绕过代理）；网关 400 以 ``HTTPError`` 返回，状态码与响应头照常读取。
    """
    import urllib.error

    try:
        with open_local("GET", path, headers={"User-Agent": UA}, timeout=10) as resp:
            status = resp.status
            headers = {k.lower(): v for k, v in resp.headers.items()}
            raw = resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        status = exc.code
        headers = {k.lower(): v for k, v in exc.headers.items()}
        raw = exc.read().decode("utf-8", errors="replace")
    try:
        body = json.loads(raw)
    except Exception:
        body = raw
    return status, headers, body


def _check_gateway_400(label, path, expected_path):
    st, hdrs, body = _probe_raw(path)
    body_ok = (
        isinstance(body, dict)
        and body.get("status") == 400
        and body.get("error") == "Bad Request"
        and body.get("path") == expected_path
        and body.get("message") == ""
        and isinstance(body.get("requestId"), str)
    )
    # 网关自产响应：网关字面量的 X-XSS-Protection、禁缓存三件套、Content-Length
    # 分帧，且不带 Date / Vary（Java 实测）。
    hdrs_ok = (
        hdrs.get("x-content-type-options") == "nosniff"
        and hdrs.get("x-frame-options") == "DENY"
        and hdrs.get("x-xss-protection") == "1 ; mode=block"
        and hdrs.get("referrer-policy") == "no-referrer"
        and hdrs.get("cache-control") == "no-cache, no-store, max-age=0, must-revalidate"
        and hdrs.get("pragma") == "no-cache"
        and hdrs.get("expires") == "0"
        and bool(hdrs.get("content-length"))
        and "date" not in hdrs
        and "vary" not in hdrs
    )
    check(
        f"{label} returns Java gateway 400 with Spring headers",
        st == 400 and body_ok and hdrs_ok,
        f"st={st} body={str(body)[:120]} xss={hdrs.get('x-xss-protection')!r}",
    )


def context_endpoint():
    """非升级请求（裸探测 `GET /ws/` 与轮询握手 `GET /ws/?EIO=4&transport=polling`）
    均不进入 socketioxide，返回 Java 网关（Spring Cloud Gateway `lb:ws://`）的
    400 + WebFlux JSON 错误体与 Spring 安全响应头。"""
    _check_gateway_400("GET /ws/ bare probe", "/ws/", "/ws/")
    _check_gateway_400(
        "GET /ws/?EIO=4&transport=polling",
        "/ws/?EIO=4&transport=polling",
        "/ws/",
    )

    # 共存：`GET /ws/{userId}`（无 engine.io 参数）仍落在路由的裸 WS 端点，
    # 不被 Socket.IO 吞成网关 400（不带 `requestId`）。非升级请求由 WS 提取器
    # 以 400 拒绝，框架层把这类纯文本 4xx 改写成 Spring 形状的 JSON 错误体
    # （带请求路径 `path`）。握手鉴权矩阵（401 / 403）见 test_ws_res.py。
    raw_path = f"/ws/{PUNC_ID}"
    st, pr = call("GET", raw_path)
    from_router = not isinstance(pr, dict) or (
        "requestId" not in pr and pr.get("path") == raw_path
    )
    check("raw endpoint /ws/{userId} is not swallowed by Socket.IO",
          st == 400 and from_router, f"st={st} {str(pr)[:120]}")


async def main_flow():
    sio, events = await ws_connect(punctuate, PUNC_ID)
    if not sio.connected:
        check("socket.io connect (valid token)", False, "not connected")
        return
    check("socket.io connect (valid token)", True)

    # rttcheck 回环
    got = await rttcheck_roundtrip(sio)
    check("rttcheck echo carries timestamps",
          "sendTimestamp" in got and "receiveTimestamp" in got, str(got)[:120])

    # setup: area + item + marker → MarkerAdded 信封（message 事件，JSON 字符串）
    st, pr = call("PUT", "/api/area/add", token=admin, body={
        "name": "regress_sio_area", "code": "SIO", "parentId": -1, "isFinal": True,
        "iconId": 0, "hiddenFlag": 0})
    area = pr["data"]
    st, pr = call("PUT", "/api/item/add", token=admin, body={
        "areaId": area, "name": "regress_sio_item", "typeIdList": [], "iconId": 0,
        "iconStyleType": 0, "hiddenFlag": 0})
    item = pr["data"]
    st, pr = call("PUT", "/api/marker/single", token=punctuate, body={
        "content": "sio", "extra": None, "hiddenFlag": 0,
        "itemList": [{"itemId": item, "count": 1}], "markerCreatorId": PUNC_ID,
        "markerTitle": "regress_sio_m", "picture": None, "pictureCreatorId": None,
        "position": "1.0,1.0", "refreshTime": 0, "videoPath": None})
    mid = pr["data"]["id"] if isinstance(pr.get("data"), dict) else pr["data"]

    # 缓存失效：DELETE /api/cache/marker → MarkerBinaryPurged。与 Java 一致经
    # 30s 尾沿去抖（DebounceExecutor.debounce，application-base.yml
    # server.cache.debounce-delay=30），事件在调用后约 30s 才送达。
    call("DELETE", "/api/cache/marker", token=admin)

    deadline = time.time() + 40
    while time.time() < deadline:
        await asyncio.sleep(0.1)
        names = [e.get("event") for e in events]
        if "MarkerBinaryPurged" in names:
            break

    names = [e.get("event") for e in events]
    check("socket.io message envelope MarkerAdded", "MarkerAdded" in names, str(names)[:200])
    added = next((e for e in events if e.get("event") == "MarkerAdded"), None)
    if added:
        check("message envelope carries W shape",
              all(k in added for k in ("event", "message", "data", "time")), str(added)[:150])
    check("socket.io message MarkerBinaryPurged", "MarkerBinaryPurged" in names, str(names)[:200])

    call("DELETE", f"/api/area/{area}", token=admin)
    await sio.disconnect()


section("Socket.IO context endpoint (/ws)")
context_endpoint()

section("Socket.IO handshake auth matrix")
for label, rejected, detail in asyncio.run(ws_reject_cases()):
    check(f"socket.io {label} rejected by the server", rejected, detail)

section("Socket.IO message flow")
asyncio.run(main_flow())

sys.exit(summary())
