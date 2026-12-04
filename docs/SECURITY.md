# Security model

LAN environment. Discovery is signed but does not grant trust. Management of another node's LM Studio requires a signed request from a node this operator has approved.

## Controls that exist

- Gateway API key (`auth.enabled`, `auth.gateway_api_key`). A new config turns auth on and refuses to start without both the gateway key and the admin key. The gateway key is the only `/v1` and `/telemetry` credential. The default bind is `127.0.0.1`. `/telemetry` takes the gateway key in the first websocket message, not the URL.
- Admin key (`auth.admin_api_key`) for `/api/nodes`, `/api/roles`, `/api/scheduling`, `/api/tools`, `/api/network/diagnostics`, and `/api/fs/*`. It does not open `/v1`. Browser cross-origin requests to admin routes from public/non-local origins are rejected (`403 Forbidden`).
- IDE isolation: `/api/fs/*` and `/api/terminal` are restricted to loopback peers (`127.0.0.1` / `::1`) and loopback `Origin` headers by default, even when `gateway.bind_addr` is `0.0.0.0:8080`. Set `ide.allow_remote = true` or `LM_SWARM_IDE_ALLOW_REMOTE=true` only if remote IDE access over a trusted LAN/Tailscale network is intentionally desired.
- Sandbox confinement: tool commands and interactive IDE shells clear the daemon environment (`--clearenv` in bubblewrap, `env_clear()` on host fallback) and enforce canonical path resolution that rejects symlink and dangling-symlink escapes.
- Trust states `unknown`, `trusted`, `paired`, and `revoked`. Only `trusted` and `paired` are schedulable. New peers are `unknown`. `revoked` peers are dropped and later beacons are ignored.
- `paired` is set only when this node has already trusted the peer and that peer's signed `GET /api/node/trust` says it trusts us. If the peer stops trusting us, this node leaves `paired` and returns to `trusted`. `revoked` is never promoted. Discovery alone never produces `paired`.
- Request body limit: `gateway.max_request_body_bytes`.
- Rate limit: `gateway.rate_limit_rps`. `0` disables it. When set, `/v1` is limited per client IP before the upstream call. Excess requests get HTTP 429. Idle addresses are dropped after 10 minutes and the map stays at 4096 entries. `/health` is not limited. `/api/node/probe` is always limited to 2 requests per second and 1 MiB. `rpc-server`, when started, listens on `127.0.0.1`.
- TLS: `gateway.tls_cert` and `gateway.tls_key`. Both empty keeps plaintext. Both set serves HTTPS with rustls. One set, or a missing file, refuses to start. A non-loopback bind without TLS also refuses to start unless `gateway.allow_plaintext_lan` is true.
- Bind address: `gateway.bind_addr`.
- A trusted or paired peer's address is stored with the trust decision. After a restart the first beacon cannot move it. A beacon from a new address is kept as a pending move until `POST /api/nodes/{id}/trust` includes `"accept_move": true`. A repeated beacon signature is ignored for 120 seconds.
- No remote shell. No cloud telemetry.

## Trust states

- `unknown`: discovered, not schedulable.
- `trusted`: an operator approved this peer.
- `paired`: both sides have approved each other, confirmed by a signed check.
- `revoked`: ignored. Beacons from this id are dropped.
- A trusted or paired peer keeps the address it was first seen at. A later beacon from a different address does not move it. An untrusted peer can still update its address.
