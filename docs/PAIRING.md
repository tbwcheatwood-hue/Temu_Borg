# Node pairing and discovery

1. Install LM Studio on each machine and start its local server on `127.0.0.1:1234`, with `lms` on `PATH`.
2. Install and start `lm-swarm` on each machine (`services/install.sh`). Linux is the tested path.
3. Nodes broadcast signed UDP beacons on `discovery.broadcast_port` (default **9101**). The gateway listens on `gateway.bind_addr` (default **8080**). There is no listener on port 9100.
4. A new peer is `unknown` and is not schedulable. Approve it in the UI or with `POST /api/nodes/<id>/trust` and `{ "trust": "trusted" }`. `auth.trusted_nodes` lists ids that count as trusted without that call.
5. Once both operators have trusted each other, a signed check promotes the peer to `paired`. Revoke with `{ "trust": "revoked" }`.
6. Peers off the broadcast subnet, including Tailscale, go in `discovery.manual_peers` as `ip:port` of the peer's **gateway** port. The Nodes panel can add the same address. Both paths verify `/api/node/identity` and register one record per node id.

```toml
[discovery]
manual_peers = ["100.64.1.8:8080"]
```

The daemon connects, fetches `/api/node/identity`, and accepts the peer only when the beacon signature verifies. The address used is the one configured, not a self-reported address. A peer that cannot be reached logs a warning and does not stop the daemon. The entry does not trust the peer.

A trusted or paired peer is probed on its signed `/api/node/status`. The probe copies hostname, CPU, RAM, GPU, and loaded models into the node record. Three consecutive failures mark the peer `unavailable`, and it is not given work while it is `connecting`, `disconnected`, or `unavailable`. An operator disconnect stays down until reconnect. A beacon from a new address is kept as a pending move until reconnect or `accept_move` verifies the signature at that address.

7. `discovery.mdns = true` also advertises and browses `_lm-swarm._tcp`. A peer is accepted only when mDNS observed an address and the TXT beacon verifies. No address means the peer is skipped. mDNS does not grant trust.

Link probes run when a peer is first seen and when its observed address changes. A later beacon from the same address keeps the measured link.
