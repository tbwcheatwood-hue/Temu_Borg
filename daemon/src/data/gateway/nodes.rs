//! Operator-facing `/api/nodes/*`, role, scheduling, diagnostics, and tool endpoints.

use super::{api_error, api_error_with_category, GatewayState};
use crate::control::SwarmControl;
use crate::discovery::{peer_from_verified_beacon, Beacon};
use crate::hardware::traits::LinkClass;
use crate::identity::{NodeId, TrustState};
use crate::registry::LoadState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

pub(super) async fn set_role(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let role = body.get("role").and_then(|r| r.as_str()).map(str::trim).unwrap_or("");
    let model = body.get("model").and_then(|m| m.as_str()).map(str::trim).unwrap_or("");
    if role.is_empty() || role.contains('/') || model.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "body must be {\"role\":\"coder\",\"model\":\"<model id>\"}");
    }
    let registry = state.swarm.registry();
    let mut reg = registry.write().unwrap();
    match reg.assign_role(role, model) {
        Ok(()) => {
            // Persist after the in-memory change so a failed write is visible
            // and does not leave the two sources disagreeing silently.
            if let Err(e) = state.swarm.store().set_model_role(role, Some(model)) {
                tracing::error!("role assignment was not saved: {e}");
            }
            axum::Json(serde_json::json!({ "role": role, "model": model })).into_response()
        }
        Err(message) => api_error(StatusCode::NOT_FOUND, message),
    }
}

pub(super) async fn delete_role(State(state): State<GatewayState>, Path(role): Path<String>) -> Response {
    state.swarm.registry().write().unwrap().clear_role(&role);
    if let Err(e) = state.swarm.store().set_model_role(&role, None) {
        tracing::error!("role removal was not saved: {e}");
    }
    axum::Json(serde_json::json!({ "cleared": role })).into_response()
}

/// Active scheduling profile and the hardware weights for every profile.
pub(super) async fn get_scheduling(State(state): State<GatewayState>) -> Response {
    let active = state.swarm.scheduler().profile();
    axum::Json(serde_json::json!({
        "active": active.as_str(),
        "profiles": crate::control::scheduler::SchedulingEngine::catalog(),
    }))
    .into_response()
}

pub(super) async fn set_scheduling(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let name = body.get("profile").and_then(|p| p.as_str()).unwrap_or("").trim();
    let Some(profile) = crate::config::SchedulingProfile::from_name(name) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "profile must be performance-first, lowest-latency, balanced, vram-conservation, model-affinity, or manual",
        );
    };
    if let Err(message) = state.swarm.set_scheduling_profile(profile) {
        tracing::error!("scheduling profile was not saved: {message}");
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "could not save the scheduling profile");
    }
    axum::Json(serde_json::json!({ "profile": profile.as_str() })).into_response()
}


pub(super) async fn list_nodes(State(state): State<GatewayState>) -> Response {
    let nodes: Vec<serde_json::Value> = state.swarm.all_nodes().iter().map(|n| node_json(&state.swarm, n)).collect();
    axum::Json(serde_json::json!({ "nodes": nodes })).into_response()
}

pub(super) async fn get_node(State(state): State<GatewayState>, Path(node_id): Path<String>) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    match state.swarm.node_info(&id) {
        Some(node) => axum::Json(node_json(&state.swarm, &node)).into_response(),
        None => api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}")),
    }
}

fn node_json(swarm: &SwarmControl, n: &crate::control::NodeInfo) -> serde_json::Value {
    let models: Vec<serde_json::Value> = swarm
        .registry()
        .read()
        .unwrap()
        .models_on_node(&n.node_id)
        .iter()
        .map(|model| {
            serde_json::json!({
                "id": model.id,
                "loaded": model.load_state == LoadState::Loaded,
                "memory_bytes": model.memory_requirement_bytes,
            })
        })
        .collect();
    let mut capabilities = vec!["gateway".to_string(), "node-api".to_string()];
    if n.inference_port != 0 {
        capabilities.push("inference".into());
    }
    if n.rpc_port != 0 {
        capabilities.push("llama-rpc".into());
    }
    if !models.is_empty() {
        capabilities.push("models".into());
    }
    let inference_port = if n.inference_port == 0 { 1234 } else { n.inference_port };
    let inference_url = if n.address.is_unspecified() {
        serde_json::Value::Null
    } else if n.node_id == swarm.identity() {
        serde_json::Value::String(format!("http://127.0.0.1:{inference_port}"))
    } else {
        serde_json::Value::String(crate::discovery::format_http_origin(n.address, inference_port))
    };
    let link_quality = n
        .active_link_metrics()
        .filter(|m| m.sample_count > 0)
        .map(|m| serde_json::json!({
            "rtt_ms": m.rtt_ms,
            "min_rtt_ms": m.min_rtt_ms,
            "max_rtt_ms": m.max_rtt_ms,
            "jitter_ms": m.jitter_ms,
            "packet_loss_ratio": m.packet_loss_ratio,
            "connect_time_ms": m.connect_time_ms,
            "heartbeat_rtt_ms": m.heartbeat_rtt_ms,
            "throughput_mbps": m.throughput_mbps,
            "stability_score": m.stability_score,
            "availability_ratio": m.availability_ratio,
            "quality_score": m.quality_score,
            "quality_tier": m.quality_tier,
            "sample_count": m.sample_count,
            "last_measured": m.last_measured_unix,
        }));
    let endpoints: Vec<serde_json::Value> = n
        .endpoints
        .iter()
        .map(|ep| serde_json::json!({
            "address": ep.address.to_string(),
            "api_port": ep.api_port,
            "inference_port": ep.inference_port,
            "rpc_port": ep.rpc_port,
            "interface": ep.interface,
            "network_type": ep.network_type,
            "source": ep.source,
            "trust": ep.trust,
            "active": n.active_endpoint == Some(ep.socket_addr()),
            "last_seen": ep.last_seen_unix,
            "metrics": (ep.metrics.sample_count > 0).then(|| serde_json::json!({
                "rtt_ms": ep.metrics.rtt_ms,
                "jitter_ms": ep.metrics.jitter_ms,
                "packet_loss_ratio": ep.metrics.packet_loss_ratio,
                "throughput_mbps": ep.metrics.throughput_mbps,
                "stability_score": ep.metrics.stability_score,
                "availability_ratio": ep.metrics.availability_ratio,
                "quality_score": ep.metrics.quality_score,
                "quality_tier": ep.metrics.quality_tier,
                "link_class": ep.metrics.link_class.to_string(),
                "consecutive_failures": ep.metrics.consecutive_failures,
            })),
        }))
        .collect();
    let is_self = n.node_id == swarm.identity();
    let (display_address, bind_addr_value, lan_ips, tailscale_ips) = if is_self {
        let bind_addr = swarm.config().gateway.bind_addr;
        let bind_str = bind_addr.to_string();
        if bind_addr.ip().is_unspecified() {
            let reachable = crate::discovery::local_reachable_addresses();
            let preferred = reachable
                .lan_ips
                .first()
                .or_else(|| reachable.tailscale_ips.first())
                .cloned()
                .unwrap_or_else(|| n.address.to_string());
            (preferred, serde_json::Value::String(bind_str), reachable.lan_ips, reachable.tailscale_ips)
        } else if bind_addr.ip().is_loopback() {
            (bind_addr.ip().to_string(), serde_json::Value::String(bind_str), Vec::new(), Vec::new())
        } else if crate::discovery::is_tailscale_ip(bind_addr.ip()) {
            let ip_str = bind_addr.ip().to_string();
            (ip_str.clone(), serde_json::Value::String(bind_str), Vec::new(), vec![ip_str])
        } else {
            let ip_str = bind_addr.ip().to_string();
            (ip_str.clone(), serde_json::Value::String(bind_str), vec![ip_str], Vec::new())
        }
    } else {
        (n.address.to_string(), serde_json::Value::Null, Vec::new(), Vec::new())
    };
    let hw = n.hardware.as_ref();
    serde_json::json!({
        "node_id": n.node_id.to_hex(),
        "name": n.name,
        "hostname": n.hostname,
        "self": is_self,
        "address": display_address,
        "bind_addr": bind_addr_value,
        "lan_ips": lan_ips,
        "tailscale_ips": tailscale_ips,
        "api_port": n.api_port,
        "os": n.os,
        "arch": n.arch,
        "trust": format!("{:?}", n.trust).to_lowercase(),
        "connection_state": format!("{:?}", n.connection_state).to_lowercase(),
        "availability": n.availability,
        "accepting_workloads": n.accepting_workloads,
        "active_endpoint": n.active_endpoint.map(|sa| sa.to_string()),
        "suspended": n.suspended,
        "online": n.online,
        "healthy": n.is_healthy(),
        "execution_ready": swarm.execution_ready(&n.node_id),
        "cpu_cores": n.cpu_cores,
        "cpu_utilization_percent": hw.and_then(|hw| hw.cpu_utilization_percent),
        "ram_total_bytes": hw.and_then(|hw| hw.ram_total_bytes),
        "ram_available_bytes": hw.and_then(|hw| hw.ram_available_bytes),
        "vram_total_bytes": hw.and_then(|hw| hw.gpus.iter().filter_map(|g| g.vram_total_bytes).max()),
        "vram_used_bytes": hw.and_then(|hw| {
            hw.gpus.iter().max_by_key(|g| g.vram_total_bytes.unwrap_or(0)).and_then(|g| g.vram_used_bytes)
        }),
        "gpus": hw.map(|hw| {
            hw.gpus.iter().map(|gpu| serde_json::json!({
                "index": gpu.index,
                "name": gpu.name,
                "uuid": gpu.uuid,
                "vendor": gpu.vendor.to_string(),
                "vram_total_bytes": gpu.vram_total_bytes,
                "vram_used_bytes": gpu.vram_used_bytes,
                "utilization_percent": gpu.utilization_percent,
                "temperature_c": gpu.temperature_c,
            })).collect::<Vec<_>>()
        }).unwrap_or_default(),
        "models": models,
        "capabilities": capabilities,
        "inference_url": inference_url,
        "link_class": n.link.as_ref().filter(|l| l.error.is_none()).map(|l| link_class_name(l.class)),
        "link_quality": link_quality,
        "endpoints": endpoints,
        "rpc_port": n.rpc_port,
        "last_seen": n.last_seen_unix,
        "last_heartbeat": n.last_heartbeat_unix,
        "last_error": n.last_error,
        "pending_address": n.pending_address.map(|(addr, _, _)| addr.to_string()),
        "pending_api_port": n.pending_address.map(|(_, port, _)| port),
    })
}

fn link_class_name(class: LinkClass) -> &'static str {
    match class {
        LinkClass::TenGbE => "10GbE",
        LinkClass::G2_5 => "2.5GbE",
        LinkClass::GigE => "1GbE",
        LinkClass::Wifi => "Wi-Fi",
        LinkClass::Other => "other",
    }
}

/// Approve (`trusted`) or revoke (`revoked`) a peer. Persisted; a revoked
/// peer's beacons are ignored and it can no longer sign node API requests.
pub(super) async fn set_node_trust(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot change the trust of this node itself");
    }
    if state.swarm.node_info(&id).is_none() {
        return api_error(
            StatusCode::NOT_FOUND,
            format!("unknown peer {id}; it has not been discovered yet"),
        );
    }
    if body.get("accept_move").and_then(|v| v.as_bool()).unwrap_or(false)
        && !state.swarm.accept_pending_address(id)
    {
        return api_error(StatusCode::CONFLICT, "no address change is waiting for this peer");
    }
    let trust = match body.get("trust").and_then(|t| t.as_str()) {
        Some("trusted") => TrustState::Trusted,
        Some("revoked") => TrustState::Revoked,
        Some(other) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("unknown trust state '{other}'; use \"trusted\" or \"revoked\""),
            )
        }
        None => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "body must be {\"trust\": \"trusted\"} or {\"trust\": \"revoked\"}",
            )
        }
    };
    state.swarm.set_trust(id, trust);
    axum::Json(serde_json::json!({
        "node_id": id.to_hex(),
        "trust": format!("{trust:?}").to_lowercase(),
    }))
    .into_response()
}

fn probe_error_rank(category: &str) -> u8 {
    match category {
        "auth_mismatch" => 4,
        "connection_refused" => 3,
        "connection_timed_out" => 2,
        "invalid_response" => 1,
        _ => 0,
    }
}

async fn probe_peer_candidates(
    state: &GatewayState,
    allowed: Vec<SocketAddr>,
    display_target: &str,
) -> Result<(SocketAddr, Beacon), crate::control::swarm_broker::PeerProbeError> {
    let mut best_err: Option<crate::control::swarm_broker::PeerProbeError> = None;
    for candidate in allowed {
        match state.node_client.fetch_identity_classified(candidate, display_target).await {
            Ok(beacon) => return Ok((candidate, beacon)),
            Err(err) => {
                let replace = best_err
                    .as_ref()
                    .is_none_or(|prev| probe_error_rank(err.category) > probe_error_rank(prev.category));
                if replace {
                    best_err = Some(err);
                }
            }
        }
    }
    Err(best_err.unwrap_or_else(|| crate::control::swarm_broker::PeerProbeError {
        category: "unreachable",
        status: 502,
        message: format!("Could not reach {display_target}."),
    }))
}

/// Manually add a peer by its gateway address (`host:port` or `ip:port`). The gateway calls
/// `GET /api/node/identity` on the target to obtain its signed beacon, then
/// registers it through the same discovery path used by UDP beacons. Trust is
/// not granted automatically: the peer appears with `unknown` trust until an
/// operator approves it via `/api/nodes/{id}/trust`.
pub(super) async fn add_node(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let address = match body.get("address").and_then(|a| a.as_str()) {
        Some(a) if !a.trim().is_empty() => a.trim(),
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "body must be {\"address\": \"host:port\"}",
            )
        }
    };
    let parsed = match crate::config::parse_manual_peer(address) {
        Ok(p) => p,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("invalid address '{address}': {e}"),
            )
        }
    };
    let resolved = match parsed.resolve().await {
        Ok(addrs) => addrs,
        Err(_) => {
            return api_error_with_category(
                StatusCode::BAD_GATEWAY,
                "dns_error",
                format!("Could not resolve hostname '{address}' — check DNS or MagicDNS spelling."),
            )
        }
    };
    let allowed: Vec<SocketAddr> = resolved
        .into_iter()
        .filter(|sa| state.swarm.subnet_filter().allows_ip(sa.ip()))
        .collect();
    if allowed.is_empty() {
        return api_error_with_category(
            StatusCode::FORBIDDEN,
            "subnet_denied",
            "Peer address is outside authorized local/Tailscale subnets.",
        );
    }

    let (addr, beacon) = match probe_peer_candidates(&state, allowed, address).await {
        Ok(res) => res,
        Err(err) => {
            let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);
            return api_error_with_category(status, err.category, err.message);
        }
    };
    let Some(mut peer) = peer_from_verified_beacon(&beacon, addr.ip()) else {
        return api_error_with_category(
            StatusCode::UNAUTHORIZED,
            "auth_mismatch",
            "Peer identity failed signature verification — verify pairing/trust.",
        );
    };
    // The port we connected to is the gateway, even if the beacon names another one.
    peer.api_port = addr.port();
    peer.source = crate::link::DiscoverySource::Manual;
    if peer.node_id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot add this node itself");
    }
    let probe_target = state
        .swarm
        .handle_discovery_event(crate::discovery::DiscoveryEvent::PeerDiscovered(peer.clone()));
    if let Some((id, probe_addr)) = probe_target {
        let swarm = Arc::clone(&state.swarm);
        let timeout = Duration::from_millis(state.swarm.config().discovery.probe_timeout_ms);
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || {
                crate::link::TcpLinkProber::new(timeout).probe_lightweight(id, probe_addr)
            })
            .await;
            if let Ok(result) = res {
                swarm.record_endpoint_probe(id, probe_addr, result);
            }
        });
    }
    match state.swarm.node_info(&peer.node_id) {
        Some(n) => axum::Json(node_json(&state.swarm, &n)).into_response(),
        None => api_error(StatusCode::FORBIDDEN, "peer was not registered; it may be revoked"),
    }
}

/// Register and verify an additional network endpoint for an existing peer.
pub(super) async fn add_node_endpoint(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot add endpoint to this node itself");
    }
    let address = match body.get("address").and_then(|a| a.as_str()) {
        Some(a) if !a.trim().is_empty() => a.trim(),
        _ => return api_error(StatusCode::BAD_REQUEST, "body must be {\"address\": \"host:port\"}"),
    };
    let parsed = match crate::config::parse_manual_peer(address) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, format!("invalid address '{address}': {e}")),
    };
    let resolved = match parsed.resolve().await {
        Ok(addrs) => addrs,
        Err(_) => {
            return api_error_with_category(
                StatusCode::BAD_GATEWAY,
                "dns_error",
                format!("Could not resolve hostname '{address}' — check DNS or MagicDNS spelling."),
            )
        }
    };
    let allowed: Vec<SocketAddr> = resolved
        .into_iter()
        .filter(|sa| state.swarm.subnet_filter().allows_ip(sa.ip()))
        .collect();
    if allowed.is_empty() {
        return api_error_with_category(
            StatusCode::FORBIDDEN,
            "subnet_denied",
            "Peer address is outside authorized local/Tailscale subnets.",
        );
    }
    let (addr, beacon) = match probe_peer_candidates(&state, allowed, address).await {
        Ok(res) => res,
        Err(err) => {
            let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::BAD_GATEWAY);
            return api_error_with_category(status, err.category, err.message);
        }
    };
    let Some(verified) = peer_from_verified_beacon(&beacon, addr.ip()) else {
        return api_error_with_category(
            StatusCode::UNAUTHORIZED,
            "auth_mismatch",
            "Peer identity failed signature verification — verify pairing/trust.",
        );
    };
    if verified.node_id != id {
        return api_error(
            StatusCode::CONFLICT,
            format!("endpoint belongs to {} rather than {id}", verified.node_id),
        );
    }
    let local_ifaces = crate::discovery::enumerate_interfaces();
    let (iface, net_type) = crate::discovery::classify_remote_ip(addr.ip(), &local_ifaces);
    state.swarm.register_verified_endpoint(
        id,
        addr.ip(),
        addr.port(),
        verified.inference_port,
        verified.rpc_port,
        iface,
        net_type,
        crate::link::DiscoverySource::Manual,
    );
    let timeout = Duration::from_millis(state.swarm.config().discovery.probe_timeout_ms);
    if let Ok(probe_res) = tokio::task::spawn_blocking(move || {
        crate::link::TcpLinkProber::new(timeout).probe_lightweight(id, addr)
    })
    .await
    {
        state.swarm.record_endpoint_probe(id, addr, probe_res);
    }
    node_response(&state, id)
}

/// Mark whether a connected node is accepting new workloads.
pub(super) async fn set_node_workloads(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    let Some(accepting) = body.get("accepting_workloads").and_then(|v| v.as_bool()) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "body must be {\"accepting_workloads\": true|false}",
        );
    };
    if !state.swarm.set_accepting_workloads(id, accepting) {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    node_response(&state, id)
}

/// Live network interface, discovery, ARP (when enabled), and multi-path diagnostics.
pub(super) async fn network_diagnostics(State(state): State<GatewayState>) -> Response {
    let interfaces = crate::discovery::enumerate_interfaces();
    let diagnostics = state
        .swarm
        .diagnostics()
        .read()
        .map(|d| d.clone())
        .unwrap_or_default();
    let arp_neighbors = if state.swarm.config().discovery.enable_arp_awareness {
        crate::discovery::read_arp_neighbors(state.swarm.subnet_filter())
    } else {
        Vec::new()
    };
    let peers: Vec<serde_json::Value> = state
        .swarm
        .all_nodes()
        .into_iter()
        .filter(|n| n.node_id != state.swarm.identity())
        .map(|n| serde_json::json!({
            "node_id": n.node_id.to_hex(),
            "name": n.name,
            "availability": n.availability,
            "connection_state": format!("{:?}", n.connection_state).to_lowercase(),
            "active_endpoint": n.active_endpoint.map(|sa| sa.to_string()),
            "endpoint_count": n.endpoints.len(),
            "link_quality": n.active_link_metrics().filter(|m| m.sample_count > 0),
        }))
        .collect();
    axum::Json(serde_json::json!({
        "interfaces": interfaces,
        "discovery": diagnostics,
        "arp_neighbors": arp_neighbors,
        "peers": peers,
    }))
    .into_response()
}

/// Approve a discovered peer and probe it. Trust is still an operator action.
pub(super) async fn connect_node(State(state): State<GatewayState>, Path(node_id): Path<String>) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "this node is already connected");
    }
    state.swarm.prepare_reconnect(id);
    if let Some(node) = state.swarm.node_info(&id)
        && !SwarmControl::is_routable_trust(node.trust)
    {
        state.swarm.set_trust(id, TrustState::Trusted);
    }
    probe_now(&state, id).await;
    node_response(&state, id)
}

/// Stop routing to a peer without deleting it or revoking trust.
pub(super) async fn disconnect_node(State(state): State<GatewayState>, Path(node_id): Path<String>) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot disconnect this node itself");
    }
    if !state.swarm.suspend(id) {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    node_response(&state, id)
}

/// Clear an operator disconnect, adopt a verified address change, and probe again.
pub(super) async fn reconnect_node(State(state): State<GatewayState>, Path(node_id): Path<String>) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot reconnect this node itself");
    }
    if !state.swarm.prepare_reconnect(id) {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    adopt_pending(&state, id).await;
    probe_now(&state, id).await;
    node_response(&state, id)
}

fn known_peer(state: &GatewayState, node_id: &str) -> Option<NodeId> {
    let id = NodeId::try_from(node_id).ok()?;
    state.swarm.node_info(&id).map(|_| id)
}

fn unknown_peer(node_id: &str) -> Response {
    match NodeId::try_from(node_id) {
        Ok(id) => api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}")),
        Err(_) => api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters"),
    }
}

fn node_response(state: &GatewayState, id: NodeId) -> Response {
    match state.swarm.node_info(&id) {
        Some(node) => axum::Json(node_json(&state.swarm, &node)).into_response(),
        None => api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}")),
    }
}

async fn probe_now(state: &GatewayState, id: NodeId) {
    if let Some(peer) = state.swarm.node_info(&id) {
        crate::control::heartbeat_monitor::probe_peer(state.swarm.as_ref(), state.node_client.as_ref(), &peer).await;
    }
}

async fn adopt_pending(state: &GatewayState, id: NodeId) {
    let Some(node) = state.swarm.node_info(&id) else {
        return;
    };
    let Some((address, port, _)) = node.pending_address else {
        return;
    };
    let target = SocketAddr::new(address, port);
    match state.node_client.identity_beacon(target).await {
        Ok(beacon) if beacon.verify() && beacon.node_id == id.to_hex() => {
            state.swarm.accept_pending_address(id);
        }
        Ok(_) => state.swarm.set_last_error(id, "pending address did not present this node's signed identity"),
        Err(error) => state.swarm.set_last_error(id, &format!("pending address is not reachable: {error}")),
    }
}

/// Remove a known peer from the node table. Its beacons may re-discover it,
/// but its trust state and address are dropped. Needs the admin key.
pub(super) async fn remove_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    if id == state.swarm.identity() {
        return api_error(StatusCode::BAD_REQUEST, "cannot remove this node itself");
    }
    if state.swarm.node_info(&id).is_none() {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    // Drop the node from memory and clear its persisted trust/address.
    let removed = state.swarm.remove_node(id);
    if !removed {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    axum::Json(serde_json::json!({ "node_id": id.to_hex(), "removed": true }))
        .into_response()
}


pub(super) async fn list_tools(State(state): State<GatewayState>) -> impl IntoResponse {
    axum::Json(serde_json::json!({"tools": state.tools.list()}))
}

pub(super) async fn register_tool(
    State(state): State<GatewayState>,
    axum::Json(tool): axum::Json<crate::tools::registry::Tool>,
) -> Response {
    match state.tools.register(tool) {
        Ok(()) => (StatusCode::CREATED, "registered").into_response(),
        Err(e) => api_error(StatusCode::CONFLICT, e),
    }
}


pub(super) async fn execute_tool(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
    axum::Json(args): axum::Json<serde_json::Value>,
) -> Response {
    if id == "qr" {
        let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let size = args.get("size").and_then(|v| v.as_u64()).unwrap_or(256) as u32;
        return match crate::tools::qr::generate_png(text, size, qrcode::EcLevel::M) {
            Ok(png) => {
                use base64::Engine;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                axum::Json(serde_json::json!({"ok": true, "png_base64": b64})).into_response()
            }
            Err(e) => api_error(StatusCode::BAD_REQUEST, e),
        };
    }
    match state.tools.execute_named(&id, args).await {
        Ok(result) => axum::Json(serde_json::json!({"ok": result.ok, "output": result.output})).into_response(),
        Err(error) => api_error(StatusCode::NOT_FOUND, error),
    }
}
