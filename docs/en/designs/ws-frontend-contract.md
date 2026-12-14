# WebSocket Frontend Contract

Status: **decided on 2026-10-23: socket.io-compatible mode** · Last verified: 2026-11-29

This note records the contract of the Rust backend's push channel, what the
frontend repositories actually consume today, and the options for converging
the two. It existed so the decision could be made with the facts on the
table — the backend side was settled and hardened at the time of writing;
as of 2026-10-23 the confirmed decision at the end of this note applies.

## What the Rust backend provides

By default a Socket.IO-compatible channel is also served under the `/ws`
context (see "2026-11-29: context path aligned to `/ws`" at the end of this
note); it shares auth, limits, backpressure and the message shape with the raw
endpoint below.

`GET /ws/{userId}` — a plain (RFC 6455) WebSocket endpoint, aligned with the
Java `WebSocketEntrypoint` protocol:

- **Handshake authentication is on by default** (`WS_AUTH_REQUIRED=false` is

the escape hatch restoring the Java pass-filter semantics for trusted
networks). The token comes from the `Authorization: Bearer` header or the
`?token=` query parameter — browsers cannot set custom headers on
`new WebSocket(...)`, so the query parameter is the browser-side channel.
The path `userId` must equal the token subject; the registry key is derived
from the authenticated identity, never from the raw path.

- **Session limits and backpressure**: at most 8 connections per user and 2048

globally; each connection receives events through a bounded channel (128) —
a slow consumer whose queue fills up is disconnected instead of ballooning
memory.

- **Message shape** (Java `W<T>`): `{"event": "...", "message": "",

"data": <T>, "time": "YYYY-MM-DD HH:MM:SS"}`.

- **Heartbeat**: the client sends `{"action":"Ping"}`; the server answers with

a directed `Pong` event.

- **Events**: `NoticeAdded`, `MarkerAdded`, `MarkerLinkageDeleted`,

debounced `*BinaryPurged` cache-invalidation broadcasts (30 s window), and
directed account events such as `UserKickedOut`.

## What the frontends actually consume (verified 2026-09)

- **`map_register_v3`** (admin app) connects through **socket.io-client**

(`transports: ['websocket']`). socket.io speaks its own handshake protocol
(engine.io framing at `/socket.io/`), which is **not compatible** with a
plain RFC 6455 endpoint — it cannot talk to `/ws/{userId}` as implemented,
with or without a token.

- **`map_front_v3`** (production map frontend) has **no WebSocket usage**.

In other words: no current frontend consumes the Rust push endpoint. The
hardening waves (authentication, limits, backpressure) were applied to an
endpoint whose consumers are all in the future — which is exactly when such
hardening is cheapest.

## Options

1. **Frontend migrates to the plain WebSocket contract** (recommended).

`map_register_v3` isolates its socket logic in a worker
(`src/worker/webSocket/socket.worker.ts`); swapping socket.io-client for a
native `WebSocket` plus the documented token handling is a contained
change. The backend needs nothing.

1. **Backend adds a socket.io-compatible endpoint** (e.g. via a Rust socket.io

implementation). Keeps the frontend untouched but adds a second protocol
surface to maintain — and the existing Java-parity endpoint remains
without a consumer anyway.

1. **Park the channel** until a consumer exists. Zero cost; the endpoint is

already behind an env switch and fully tested, so this is a soft default
rather than a removal.

## Recommendation

Option 1 when `map_register_v3` moves to the Rust backend. The decision
belongs to the frontend maintainers; this document is the hand-off. The
`WS_AUTH_REQUIRED` escape hatch exists for a migration window if a legacy
consumer that cannot send tokens turns up.

## 2026-10-22 update

- The socket.io migration has landed on `origin/dev` (`map_register_v3`,

since 2026-09: `src/worker/webSocket/socket.worker.ts` consumes
socket.io options directly, and `src/stores/socket/hooks/useSocket.ts`
opens the connection with path/query). The socket.io-client finding above
is now a confirmed fact; the path-1/2 decision stays open.

- The pre-migration local tree has been patched per the token convention

(branch `fix/ws-token-query`: `getURL` appends `?token=`). That patch
does not apply to the migrated socket.io channel — it only serves the
transition window while a raw-WS frontend build is still in use.

## 2026-10-23 decision

- **Final decision: socket.io-compatible mode (path 2)** — confirmed by the

maintainer: the Rust backend adds a socket.io-compatible endpoint (including
handshake auth) and the frontend keeps socket.io-client; the raw-WS migration
(path 1) is dropped. This supersedes the "Recommendation" above (which
favored path 1) and the "stays open" wording in the 2026-10-22 update.

- The frontend migration prepared for path 1 (`map_register_v3` PR #168: raw

WS + `?token=` + Ping/Pong, with 15 unit tests) has been withdrawn and
closed; the code remains on the fork branch `feat/raw-ws-client` for
reference.

## 2026-10-23 implementation landed (#155)

- The Rust backend serves a Socket.IO-compatible channel via `socketioxide`

(protocol v5 / EIO=4, works with `socket.io-client` 4.x out of the box) at
`WS_SOCKETIO_PATH` (default `/socket.io`). Auth follows the raw-WS rules
(`WS_AUTH_REQUIRED` / dual token channels / subject consistency); events are
pushed as the `message` event with a **string** payload (the `W<T>` envelope
JSON); `rttcheck` echoes timestamps per the Java semantics; the raw WS
endpoint remains as a transition crutch.

- Frontend follow-up (one line): include `token` in the socket.io connection

query — until then deployments can run with `WS_AUTH_REQUIRED=false` (the
Java gateway pass-filter equivalent). Whether to retire the raw `/ws`
endpoint and the escape hatch will be revisited once the new channel is
stable.

## 2026-11-29: context path aligned to `/ws`

The blocker of the parity report (2026-11-13, F-09): the Java push channel
connects at `/ws`, while Rust mounted Socket.IO at `/socket.io`, the
socket.io-ecosystem default — the decided socket.io contract was unreachable at
the path the frontend actually uses (`ws.connected`: Java `true`, Rust `false`
in 12 scenarios; measured on master, both `GET /ws/` and
`GET /ws/?EIO=4&transport=polling` answer 501 Not Implemented). This section
supersedes the default path of the "2026-10-23 implementation landed" section
above.

- **Java facts**: `application-base.yml` → `socketio.context: /ws`; gateway

route `Path=/ws,/ws/**` → `lb:ws://api-ws`; `SocketIOConfiguration` disconnects
handshakes without a `userId` URL param and implements `rttcheck`.

- **Frontend connection shape**: `io(origin, { path: '/ws', query: { userId },

transports: ['websocket'] })` (socket.io-client 4.x), i.e. engine.io requests
to `/ws/?EIO=4&transport=websocket&userId=…`; `VITE_WS_BASE` ends with `/ws`.

- **New default**: the default of `WS_SOCKETIO_PATH` changes from `/socket.io`

to `/ws` (unset or blank means the default; the value is normalized to start
with `/` and not end with `/`; it needs at least one path segment and no
`?`, `#` or whitespace, otherwise startup fails; the effective path is printed
at startup as `Socket.IO context path: …`). **Keeping the old default**: set
`WS_SOCKETIO_PATH=/socket.io` — a deployment still on that path only has to
set it explicitly when upgrading; clients need no change.

- **Coexistence with the raw endpoint**: socketioxide dispatches on a path

prefix alone, so mounting it at `/ws` would swallow `GET /ws/{userId}` as
well. A context layer therefore sits outside the Socket.IO layer and routes
per request (`routes/socketio.rs`; the decision is the pure function
`target`):

  1. The context itself (`/ws`, `/ws/`) always goes to Socket.IO.

  1. A deeper path goes to Socket.IO only when it carries the engine.io
     protocol params (`EIO` + `transport`, e.g.
     `/ws/<sid>/?EIO=4&transport=websocket&sid=…` or polling requests).

  1. Everything else goes to the router — the raw endpoint
     `GET /ws/{userId}` (including the `?token=` channel) stays reachable
     with its auth, limits, heartbeat and events unchanged, and paths outside
     the context are not affected (matched on path segments: `/wsfoo` is not
     under `/ws`).

- **WebSocket upgrades only; non-upgrade requests get Java gateway 400**
  (updated 2026-12-01; report scenario `ws.endpoint.probe`): the Java gateway
  routes `Path=/ws,/ws/**` to an `lb:ws://` route, forwarding only WebSocket
  upgrades and answering every other HTTP request on `/ws/**` (bare `GET /ws/`,
  polling handshake `GET /ws/?EIO=4&transport=polling`, etc.) with a WebFlux
  **400 + JSON** (`{"timestamp","path","status":400,"error":"Bad Request","message":"","requestId"}`)
  and Spring Security headers. The frontend only ever uses
  `transports: ['websocket']`, so polling transport is not offered. Any
  request routed to `Target::SocketIo` without WebSocket upgrade headers
  (`Connection: upgrade` + `Upgrade: websocket`) is answered directly by the
  context layer with that gateway 400 instead of reaching socketioxide.

- **Handshake auth is not relaxed (deliberate deviation)**: the channel moved

to a new path, the auth rules are exactly those of the 2026-10-23 decision —
`WS_AUTH_REQUIRED` is on by default, the token comes from the `?token=` on
the handshake URL or the `Authorization: Bearer` header, it must match
`userId`, anonymous identities are rejected and a failure always disconnects.
The report scenario `ws.handshake.without-token` (Java connects anonymously
through the gateway pass-filter) therefore remains a **deliberate deviation**.
The frontend-shaped handshake (`userId` only) succeeds with
`WS_AUTH_REQUIRED=false` or when a valid token is supplied. Note that the
engine.io and socket.io CONNECT acks precede the application-level check (the
same way Java's connect listener disconnects after the fact); a rejected
identity never receives a push.

- **Layering (unchanged)**: the composition root (`main`) wraps `router()` in

the context layer through `routes::socketio_layer`, so engine.io 101 upgrade
responses do not pass through the router's 60 s timeout, CORS, security
headers or access log — the same behaviour the `/socket.io` deployment had.
Non-upgrade 400 responses synthesized by the context layer explicitly attach
the Spring Security 5.3 default security and no-cache headers (and no `Date`
or `Vary`).

- **Tests**: unit tests in `routes/socketio.rs` cover path resolution, the

dispatch matrix and WebSocket upgrade detection; `tests/rust/tests/http_layer_test.rs`
drives the full assembly oneshot (101 upgrade pass-through on `/ws/` and
`/ws/<sid>/`, gateway 400 + Spring headers for bare `/ws/` and polling
requests, the raw endpoint left untouched, the `WS_SOCKETIO_PATH` override);
`tests/python/test_ws_socketio.py` targets `/ws` and verifies the gateway 400
on bare/polling probes, coexistence, handshake auth, message envelopes and
`rttcheck` — it needs a live backend to run.
