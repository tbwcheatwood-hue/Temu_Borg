# Security model

## Threat model
LAN environment; remote management must be protected even though there is no cloud component. Discovery is unauthenticated; management is not.

## Controls
- Optional gateway API key authentication (`auth.enabled`, `auth.gateway_api_key`).
- Admin key for destructive lifecycle operations (`auth.admin_api_key`).
- Node-to-node trust via pairing approval (`auth.require_pairing`).
- Trusted-node registration and revocation.
- Rate limiting + request size limits (configurable).
- Configurable network binding (`node.bind_interface`, `gateway.bind_addr`).
- Optional TLS (terminated at the gateway).
- No arbitrary shell command execution via remote management APIs.
- No cloud telemetry; no prompts leave the LAN.

## Trust states
- `unknown`: discovered, not yet approved (not schedulable when pairing required).
- `trusted`: approved; schedulable.
- `paired`: mutually authenticated.
- `revoked`: removed from scheduling; beacon ignored.
