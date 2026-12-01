# Node pairing & discovery

1. Install LM Studio on each machine; enable the local REST API (`lms` CLI + server on `127.0.0.1:1234`).
2. Install and start `lm-swarm` on each machine (see `services/install.sh` or run interactively).
3. Nodes broadcast UDP beacons on the subnet and discover each other automatically (zero-config).
4. Newly discovered nodes appear with `trust = unknown` (when `require_pairing = true`). Approve via the UI (trust badge) or API before they are schedulable.
5. For VLANs / Tailscale / segmented networks, add `manual_peers = ["<ip>:9100"]` to `lm-swarm.toml`.
6. mDNS discovery identifies potential peers but grants no administrative privileges.

## Node identity

Each node generates an Ed25519 keypair on first start; the NodeId is SHA-256(public key). Identities persist in `node-identity.json` and survive restarts.
