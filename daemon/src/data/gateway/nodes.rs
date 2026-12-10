//! Operator-facing `/api/nodes/*`, role, scheduling, diagnostics, and tool endpoints.

use super::{GatewayState, api_error, api_error_with_category};
use crate::control::SwarmControl;
use crate::control::role::{NodeMode, conflicting_coordinator, demotion_blocked};
use crate::discovery::{Beacon, peer_from_verified_beacon};
use crate::hardware::traits::LinkClass;
use crate::identity::{NodeId, TrustState};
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
    let role = body
        .get("role")
        .and_then(|r| r.as_str())
        .map(str::trim)
        .unwrap_or("");
    let model = body
        .get("model")
        .and_then(|m| m.as_str())
        .map(str::trim)
        .unwrap_or("");
    if role.is_empty() || role.contains('/') || model.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "body must be {\"role\":\"coder\",\"model\":\"<model id>\"}",
        );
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

pub(super) async fn delete_role(
    State(state): State<GatewayState>,
    Path(role): Path<String>,
) -> Response {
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
    let name = body
        .get("profile")
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .trim();
    let Some(profile) = crate::config::SchedulingProfile::from_name(name) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "profile must be performance-first, lowest-latency, balanced, vram-conservation, model-affinity, or manual",
        );
    };
    if let Err(message) = state.swarm.set_scheduling_profile(profile) {
        tracing::error!("scheduling profile was not saved: {message}");
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not save the scheduling profile",
        );
    }
    axum::Json(serde_json::json!({ "profile": profile.as_str() })).into_response()
}

pub(super) async fn list_nodes(State(state): State<GatewayState>) -> Response {
    let nodes: Vec<serde_json::Value> = state
        .swarm
        .all_nodes()
        .iter()
        .map(|n| {
            let mut value = node_json(&state.swarm, Some(&state.mcp_router), n);
            attach_latency(&state, n, &mut value);
            value
        })
        .collect();
    axum::Json(serde_json::json!({ "nodes": nodes })).into_response()
}

pub(super) async fn get_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    match state.swarm.node_info(&id) {
        Some(node) => {
            axum::Json(node_json_with_latency(&state, &node)).into_response()
        }
        None => api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}")),
    }
}

/// Worst-case live TTFT/TPOT across the node's models, when one was measured.
fn attach_latency(
    state: &GatewayState,
    node: &crate::control::NodeInfo,
    value: &mut serde_json::Value,
) {
    let models: Vec<String> = {
        let registry = state.swarm.registry();
        let registry = registry.read().unwrap();
        registry
            .models_on_node(&node.node_id)
            .iter()
            .map(|model| model.id.clone())
            .collect()
    };
    let mut ttft: Option<f64> = None;
    let mut tpot: Option<f64> = None;
    for model in &models {
        let snapshot = state.latency.snapshot(node.node_id, model);
        if let Some(value) = snapshot.ttft_ms {
            ttft = Some(ttft.map_or(value, |current: f64| current.max(value)));
        }
        if let Some(value) = snapshot.tpot_ms {
            tpot = Some(tpot.map_or(value, |current: f64| current.max(value)));
        }
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("ewma_ttft_ms".into(), serde_json::json!(ttft));
        object.insert("ewma_tpot_ms".into(), serde_json::json!(tpot));
    }
}

/// One node payload plus its live latency snapshot.
fn node_json_with_latency(
    state: &GatewayState,
    node: &crate::control::NodeInfo,
) -> serde_json::Value {
    let mut value = node_json(&state.swarm, Some(&state.mcp_router), node);
    attach_latency(state, node, &mut value);
    value
}

fn node_json(
    swarm: &SwarmControl,
    mcp_router: Option<&crate::mcp::distributed::SwarmToolRouter>,
    n: &crate::control::NodeInfo,
) -> serde_json::Value {
    let reg = swarm.registry();
    let reg_guard = reg.read().unwrap();
    let models: Vec<serde_json::Value> = reg_guard
        .models_on_node(&n.node_id)
        .iter()
        .map(|model| {
            serde_json::json!({
                "id": model.id,
                "loaded": reg_guard.is_loaded_on(&model.id, &n.node_id),
                "memory_bytes": model.memory_requirement_bytes,
            })
        })
        .collect();
    drop(reg_guard);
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
    let inference_port = if n.inference_port == 0 {
        1234
    } else {
        n.inference_port
    };
    let inference_url = if n.address.is_unspecified() {
        serde_json::Value::Null
    } else if n.node_id == swarm.identity() {
        serde_json::Value::String(format!("http://127.0.0.1:{inference_port}"))
    } else {
        serde_json::Value::String(crate::discovery::format_http_origin(
            n.address,
            inference_port,
        ))
    };
    let link_quality = n
        .active_link_metrics()
        .filter(|m| m.sample_count > 0)
        .map(|m| {
            serde_json::json!({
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
            })
        });
    let endpoints: Vec<serde_json::Value> = n
        .endpoints
        .iter()
        .map(|ep| {
            serde_json::json!({
                "address": ep.address.to_string(),
                "api_port": ep.api_port,
                "inference_port": ep.inference_port,
                "rpc_port": ep.rpc_port,
                "interface": ep.interface,
                "host": ep.host_label,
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
            })
        })
        .collect();
    let is_self = n.node_id == swarm.identity();
    let (display_address, bind_addr_value, lan_ips, tailscale_ips) = if is_self {
        let bind_addr = swarm.config().gateway.bind_addr;
        let bind_str = bind_addr.to_string();
        if bind_addr.ip().is_unspecified() {
            let reachable = crate::discovery::local_reachable_addresses();
            let preferred = reachable
                .tailscale_ips
                .first()
                .or_else(|| reachable.lan_ips.first())
                .cloned()
                .unwrap_or_else(|| n.address.to_string());
            (
                preferred,
                serde_json::Value::String(bind_str),
                reachable.lan_ips,
                reachable.tailscale_ips,
            )
        } else if bind_addr.ip().is_loopback() {
            (
                bind_addr.ip().to_string(),
                serde_json::Value::String(bind_str),
                Vec::new(),
                Vec::new(),
            )
        } else if crate::discovery::is_tailscale_ip(bind_addr.ip()) {
            let ip_str = bind_addr.ip().to_string();
            (
                ip_str.clone(),
                serde_json::Value::String(bind_str),
                Vec::new(),
                vec![ip_str],
            )
        } else {
            let ip_str = bind_addr.ip().to_string();
            (
                ip_str.clone(),
                serde_json::Value::String(bind_str),
                vec![ip_str],
                Vec::new(),
            )
        }
    } else {
        (
            n.address.to_string(),
            serde_json::Value::Null,
            Vec::new(),
            Vec::new(),
        )
    };
    let hw = n.hardware.as_ref();
    let (vram_total_mb, vram_used_mb, vram_free_mb) = n.vram_mb();
    let in_flight_requests = swarm.vram_broker().in_flight_count(n.node_id);
    let max_concurrency = n
        .max_concurrency
        .unwrap_or_else(|| swarm.scheduler().concurrency_limit());
    let mcp_tools = if n.node_id == swarm.identity() {
        mcp_router.map(|r| r.local_tools()).unwrap_or_default()
    } else {
        n.mcp_tools.clone()
    };
    let is_coordinator = if n.node_id == swarm.identity() {
        swarm.is_coordinator()
    } else {
        n.is_coordinator
    };
    let mode = if is_coordinator { "coordinator" } else { "worker" };
    let mut val = serde_json::json!({
        "node_id": n.node_id.to_hex(),
        "name": n.name,
        "hostname": n.hostname,
        "self": is_self,
        "address": display_address,
        "bind_addr": bind_addr_value,
        "lan_ips": lan_ips,
        "tailscale_ips": tailscale_ips,
        "tailscale_ip": n.tailscale_ip,
        "api_port": n.api_port,
        "os": n.os,
        "arch": n.arch,
        "trust": format!("{:?}", n.trust).to_lowercase(),
        "connection_state": format!("{:?}", n.connection_state).to_lowercase(),
        "state": n.operational_state(),
        "availability": n.availability,
        "accepting_workloads": n.accepting_workloads,
        "draining": n.draining,
        "is_coordinator": is_coordinator,
        "mode": mode,
        "lock_loaded_model": n.lock_loaded_model,
        "pinned_models": n.pinned_models,
        "roles": n.roles,
        "mcp_allowlist": n.mcp_allowlist,
        "mcp_denylist": n.mcp_denylist,
        "mcp_tools": mcp_tools,
        "in_flight_requests": in_flight_requests,
        "max_concurrency": max_concurrency,
        "circuit_open": n.circuit_open,
        "consecutive_failures": n.consecutive_failures,
        "active_endpoint": n.active_endpoint.map(|sa| sa.to_string()),
        "suspended": n.suspended,
        "online": n.online,
        "healthy": n.is_healthy(),
        "execution_ready": swarm.execution_ready(&n.node_id),
    });
    if let Some(obj) = val.as_object_mut() {
        obj.insert("cpu_cores".into(), serde_json::json!(n.cpu_cores));
        obj.insert(
            "cpu_utilization_percent".into(),
            serde_json::json!(hw.and_then(|hw| hw.cpu_utilization_percent)),
        );
        obj.insert(
            "ram_total_bytes".into(),
            serde_json::json!(hw.and_then(|hw| hw.ram_total_bytes)),
        );
        obj.insert(
            "ram_available_bytes".into(),
            serde_json::json!(hw.and_then(|hw| hw.ram_available_bytes)),
        );
        obj.insert(
            "vram_total_bytes".into(),
            serde_json::json!(
                hw.and_then(|hw| hw.gpus.iter().filter_map(|g| g.vram_total_bytes).max())
            ),
        );
        obj.insert(
            "vram_used_bytes".into(),
            serde_json::json!(hw.and_then(|hw| {
                hw.gpus
                    .iter()
                    .max_by_key(|g| g.vram_total_bytes.unwrap_or(0))
                    .and_then(|g| g.vram_used_bytes)
            })),
        );
        obj.insert("vram_total_mb".into(), serde_json::json!(vram_total_mb));
        obj.insert("vram_used_mb".into(), serde_json::json!(vram_used_mb));
        obj.insert("vram_free_mb".into(), serde_json::json!(vram_free_mb));
        obj.insert(
            "gpus".into(),
            serde_json::json!(
                hw.map(|hw| {
                    hw.gpus
                        .iter()
                        .map(|gpu| {
                            serde_json::json!({
                                "index": gpu.index,
                                "name": gpu.name,
                                "uuid": gpu.uuid,
                                "vendor": gpu.vendor.to_string(),
                                "vram_total_bytes": gpu.vram_total_bytes,
                                "vram_used_bytes": gpu.vram_used_bytes,
                                "utilization_percent": gpu.utilization_percent,
                                "temperature_c": gpu.temperature_c,
                            })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
            ),
        );
        obj.insert("models".into(), serde_json::json!(models));
        obj.insert("capabilities".into(), serde_json::json!(capabilities));
        obj.insert("inference_url".into(), inference_url);
        obj.insert(
            "link_class".into(),
            serde_json::json!(
                n.link
                    .as_ref()
                    .filter(|l| l.error.is_none())
                    .map(|l| link_class_name(l.class))
            ),
        );
        obj.insert("link_quality".into(), serde_json::json!(link_quality));
        obj.insert(
            "tailscale_path".into(),
            serde_json::json!(n.tailscale_path.as_deref().unwrap_or("unknown")),
        );
        obj.insert("nic".into(), serde_json::json!(hw.and_then(|h| h.nic)));
        obj.insert("rtt_ms".into(), serde_json::json!(n.effective_rtt_ms()));
        obj.insert("endpoints".into(), serde_json::json!(endpoints));
        obj.insert("rpc_port".into(), serde_json::json!(n.rpc_port));
        obj.insert("last_seen".into(), serde_json::json!(n.last_seen_unix));
        obj.insert(
            "last_heartbeat".into(),
            serde_json::json!(n.last_heartbeat_unix),
        );
        obj.insert("last_error".into(), serde_json::json!(n.last_error));
        obj.insert(
            "pending_address".into(),
            serde_json::json!(n.pending_address.map(|(addr, _, _)| addr.to_string())),
        );
        obj.insert(
            "pending_api_port".into(),
            serde_json::json!(n.pending_address.map(|(_, port, _)| port)),
        );
    }
    val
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
        return api_error(
            StatusCode::BAD_REQUEST,
            "cannot change the trust of this node itself",
        );
    }
    if state.swarm.node_info(&id).is_none() {
        return api_error(
            StatusCode::NOT_FOUND,
            format!("unknown peer {id}; it has not been discovered yet"),
        );
    }
    if body
        .get("accept_move")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && !state.swarm.accept_pending_address(id)
    {
        return api_error(
            StatusCode::CONFLICT,
            "no address change is waiting for this peer",
        );
    }
    let trust = match body.get("trust").and_then(|t| t.as_str()) {
        Some("trusted") => TrustState::Trusted,
        Some("revoked") => TrustState::Revoked,
        Some(other) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("unknown trust state '{other}'; use \"trusted\" or \"revoked\""),
            );
        }
        None => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "body must be {\"trust\": \"trusted\"} or {\"trust\": \"revoked\"}",
            );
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
        match state
            .node_client
            .fetch_identity_classified(candidate, display_target)
            .await
        {
            Ok(beacon) => return Ok((candidate, beacon)),
            Err(err) => {
                let replace = best_err.as_ref().is_none_or(|prev| {
                    probe_error_rank(err.category) > probe_error_rank(prev.category)
                });
                if replace {
                    best_err = Some(err);
                }
            }
        }
    }
    Err(
        best_err.unwrap_or_else(|| crate::control::swarm_broker::PeerProbeError {
            category: "unreachable",
            status: 502,
            message: format!("Could not reach {display_target}."),
        }),
    )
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
            );
        }
    };
    let parsed = match crate::config::parse_manual_peer(address) {
        Ok(p) => p,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("invalid address '{address}': {e}"),
            );
        }
    };
    let resolved = match parsed.resolve().await {
        Ok(addrs) => addrs,
        Err(_) => {
            return api_error_with_category(
                StatusCode::BAD_GATEWAY,
                "dns_error",
                format!("Could not resolve hostname '{address}' — check DNS or MagicDNS spelling."),
            );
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
    let probe_target =
        state
            .swarm
            .handle_discovery_event(crate::discovery::DiscoveryEvent::PeerDiscovered(
                peer.clone(),
            ));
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
    let _ = state.swarm.store().add_manual_peer(address);
    match state.swarm.node_info(&peer.node_id) {
        Some(n) => axum::Json(node_json_with_latency(&state, &n)).into_response(),
        None => api_error(
            StatusCode::FORBIDDEN,
            "peer was not registered; it may be revoked",
        ),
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
        return api_error(
            StatusCode::BAD_REQUEST,
            "cannot add endpoint to this node itself",
        );
    }
    let address = match body.get("address").and_then(|a| a.as_str()) {
        Some(a) if !a.trim().is_empty() => a.trim(),
        _ => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "body must be {\"address\": \"host:port\"}",
            );
        }
    };
    let parsed = match crate::config::parse_manual_peer(address) {
        Ok(p) => p,
        Err(e) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("invalid address '{address}': {e}"),
            );
        }
    };
    let resolved = match parsed.resolve().await {
        Ok(addrs) => addrs,
        Err(_) => {
            return api_error_with_category(
                StatusCode::BAD_GATEWAY,
                "dns_error",
                format!("Could not resolve hostname '{address}' — check DNS or MagicDNS spelling."),
            );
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
        .map(|n| {
            serde_json::json!({
                "node_id": n.node_id.to_hex(),
                "name": n.name,
                "availability": n.availability,
                "connection_state": format!("{:?}", n.connection_state).to_lowercase(),
                "active_endpoint": n.active_endpoint.map(|sa| sa.to_string()),
                "endpoint_count": n.endpoints.len(),
                "link_quality": n.active_link_metrics().filter(|m| m.sample_count > 0),
            })
        })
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
pub(super) async fn connect_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
) -> Response {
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
pub(super) async fn disconnect_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
) -> Response {
    let Some(id) = known_peer(&state, &node_id) else {
        return unknown_peer(&node_id);
    };
    if id == state.swarm.identity() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "cannot disconnect this node itself",
        );
    }
    if !state.swarm.suspend(id) {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    node_response(&state, id)
}

/// Clear an operator disconnect, adopt a verified address change, and probe again.
pub(super) async fn reconnect_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
) -> Response {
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
        Some(node) => {
            axum::Json(node_json_with_latency(state, &node)).into_response()
        }
        None => api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}")),
    }
}

async fn probe_now(state: &GatewayState, id: NodeId) {
    if let Some(peer) = state.swarm.node_info(&id) {
        crate::control::heartbeat_monitor::probe_peer(
            state.swarm.as_ref(),
            state.node_client.as_ref(),
            &peer,
        )
        .await;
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
        Ok(_) => state.swarm.set_last_error(
            id,
            "pending address did not present this node's signed identity",
        ),
        Err(error) => state
            .swarm
            .set_last_error(id, &format!("pending address is not reachable: {error}")),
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
    axum::Json(serde_json::json!({ "node_id": id.to_hex(), "removed": true })).into_response()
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
        Ok(result) => axum::Json(serde_json::json!({"ok": result.ok, "output": result.output}))
            .into_response(),
        Err(error) => api_error(StatusCode::NOT_FOUND, error),
    }
}

// ---------------------------------------------------------------------------
// Tailscale Discovery, Drain Mode, Node Settings & Live Verification Probes
// ---------------------------------------------------------------------------

pub(super) async fn discover_tailscale_peers(State(state): State<GatewayState>) -> Response {
    let port = state.swarm.config().effective_tailscale_peer_port();
    let result =
        crate::discovery::tailscale::discover_tailscale_peers_once(&state.swarm, port).await;
    axum::Json(result).into_response()
}

pub(super) async fn drain_self(
    State(state): State<GatewayState>,
    body: Option<axum::Json<serde_json::Value>>,
) -> Response {
    let me = state.swarm.identity();
    let current = state.swarm.node_info(&me).is_some_and(|n| n.draining);
    let desired = body
        .as_ref()
        .and_then(|b| b.get("draining").and_then(|v| v.as_bool()))
        .unwrap_or(!current);
    let Some(draining) = state.swarm.set_draining(me, desired) else {
        return api_error(StatusCode::NOT_FOUND, "local node not registered");
    };
    if draining {
        state.router.clear_affinity_for_node(&me);
    }
    let in_flight = state.swarm.vram_broker().in_flight_count(me);
    axum::Json(serde_json::json!({
        "node_id": me.to_hex(),
        "draining": draining,
        "state": state.swarm.node_info(&me).map(|n| n.operational_state()).unwrap_or("draining"),
        "in_flight_requests": in_flight,
    }))
    .into_response()
}

/// Live coordinator/worker state, shared by `GET` and every `POST` reply.
fn role_state_json(state: &GatewayState) -> serde_json::Value {
    let me = state.swarm.identity();
    serde_json::json!({
        "mode": state.swarm.role().mode().as_str(),
        "active_coordinators": state.swarm.active_coordinators(),
        "in_flight_requests": state.swarm.vram_broker().in_flight_count(me),
        "active_pipelines": state.pipelines.active_runs(),
        "persisted": state.swarm.role().persisted(),
    })
}

pub(super) async fn get_node_role(State(state): State<GatewayState>) -> Response {
    axum::Json(role_state_json(&state)).into_response()
}

/// Switch this node between coordinator and worker mode.
///
/// Promotion is refused while another online peer is already a coordinator;
/// demotion is refused while requests or pipeline runs are still finishing.
/// `force: true` accepts either risk.
pub(super) async fn post_node_role(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(mode) = body
        .get("mode")
        .and_then(|v| v.as_str())
        .and_then(NodeMode::parse)
    else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "field 'mode' must be 'coordinator' or 'worker'",
        );
    };
    let force = body.get("force").and_then(|v| v.as_bool()).unwrap_or(false);
    match apply_role_change(&state, mode, force) {
        Ok(value) => axum::Json(value).into_response(),
        Err(response) => *response,
    }
}

/// Shared role transition used by the local endpoint and the peer proxy.
fn apply_role_change(
    state: &GatewayState,
    mode: NodeMode,
    force: bool,
) -> Result<serde_json::Value, Box<Response>> {
    let current = state.swarm.role().mode();

    if mode == NodeMode::Coordinator && current != NodeMode::Coordinator {
        let peers = state.swarm.active_coordinators();
        if !force && let Some(peer) = conflicting_coordinator(&peers) {
            let label = if peer.hostname.is_empty() {
                peer.name.clone()
            } else {
                format!("{} ({})", peer.name, peer.hostname)
            };
            return Err(Box::new(
                (
                    StatusCode::CONFLICT,
                    axum::Json(serde_json::json!({
                        "error": {
                            "message": format!("{label} is already a coordinator; use force to promote anyway"),
                            "type": "conflict",
                            "code": 409,
                        },
                        "conflict": "split_brain",
                        "peer": peer,
                        "role": role_state_json(state),
                    })),
                )
                    .into_response(),
            ));
        }
    }

    if mode == NodeMode::Worker && current == NodeMode::Coordinator {
        let in_flight = state.swarm.vram_broker().in_flight_count(state.swarm.identity()) as usize;
        let active_pipelines = state.pipelines.active_runs();
        if !force && demotion_blocked(in_flight, active_pipelines) {
            return Err(Box::new(
                (
                    StatusCode::CONFLICT,
                    axum::Json(serde_json::json!({
                        "error": {
                            "message": format!(
                                "{in_flight} request(s) and {active_pipelines} pipeline(s) are still active; use force to switch to worker mode"
                            ),
                            "type": "conflict",
                            "code": 409,
                        },
                        "conflict": "in_flight",
                        "in_flight_requests": in_flight,
                        "active_pipelines": active_pipelines,
                        "role": role_state_json(state),
                    })),
                )
                    .into_response(),
            ));
        }
    }

    if mode != current {
        // Persist first: if the file cannot be written, the runtime mode stays
        // where it was, so a restart cannot silently disagree with the console.
        if let Err(err) = state.swarm.role().persist(mode) {
            return Err(Box::new(api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("node mode was not changed: {err}"),
            )));
        }
        state.swarm.set_role(mode);
        let me = state.swarm.identity();
        let name = state
            .swarm
            .node_info(&me)
            .map(|node| node.name)
            .unwrap_or_default();
        state
            .mcp_router
            .tail_hub()
            .publish(crate::ide::tail::SwarmTailEvent {
                seq: 0,
                timestamp_ms: 0,
                kind: "node_role_changed".into(),
                source_node: name.clone(),
                target_node: name,
                status: mode.as_str().into(),
                message: Some(format!("node mode changed to {}", mode.as_str())),
                tier: Some(mode.as_str().into()),
                ..Default::default()
            });
    }

    Ok(role_state_json(state))
}

/// `POST /api/nodes/{id}/role`: change a peer's role through a signed call.
pub(super) async fn set_node_role_proxy(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    if id == state.swarm.identity() {
        return post_node_role(State(state), axum::Json(body)).await;
    }
    let Some(node) = state.swarm.node_info(&id) else {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    };
    let Some(addr) = peer_endpoint(&node) else {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "peer has no reachable endpoint");
    };
    match state
        .node_client
        .post_signed_json(addr, "/api/node/role", &body, Duration::from_secs(10))
        .await
    {
        Ok((status, value)) => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            (code, axum::Json(value)).into_response()
        }
        Err(err) => api_error(StatusCode::BAD_GATEWAY, format!("peer role change failed: {err}")),
    }
}

fn peer_endpoint(node: &crate::control::swarm::NodeInfo) -> Option<SocketAddr> {
    if let Some(endpoint) = node.active_endpoint {
        return Some(endpoint);
    }
    if node.api_port == 0 {
        return None;
    }
    Some(SocketAddr::new(node.address, node.api_port))
}

/// `POST /api/nodes/{id}/handoff`: drain, demote, promote, then verify.
pub(super) async fn handoff_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    body: Option<axum::Json<serde_json::Value>>,
) -> Response {
    let force = body
        .as_ref()
        .and_then(|b| b.get("force").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    let Ok(target_id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    let me = state.swarm.identity();
    let mut steps: Vec<serde_json::Value> = Vec::new();
    let mut push = |step: &str, status: &str, detail: String| {
        steps.push(serde_json::json!({"step": step, "status": status, "detail": detail}));
    };
    let from = state.swarm.node_info(&me).map(|n| {
        serde_json::json!({"node_id": me.to_hex(), "name": n.name, "hostname": n.hostname, "tailscale_ip": n.tailscale_ip})
    });
    let target = match state.swarm.node_info(&target_id) {
        Some(node) if target_id != me && node.online => node,
        Some(_) => {
            return axum::Json(serde_json::json!({
                "ok": false, "from": from, "to": null,
                "steps": [{"step": "select target", "status": "failed", "detail": "target must be another online node"}],
                "observed": role_state_json(&state),
            }))
            .into_response();
        }
        None => return api_error(StatusCode::NOT_FOUND, format!("unknown peer {target_id}")),
    };
    let Some(addr) = peer_endpoint(&target) else {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "target has no reachable endpoint");
    };
    let to = serde_json::json!({"node_id": target_id.to_hex(), "name": target.name, "hostname": target.hostname, "tailscale_ip": target.tailscale_ip});

    if !state.swarm.is_coordinator() {
        push("check source", "failed", "this node is not the coordinator".into());
        return axum::Json(serde_json::json!({"ok": false, "from": from, "to": to, "steps": steps, "observed": role_state_json(&state)})).into_response();
    }
    push("check source", "ok", "this node is the coordinator".into());

    if !state.swarm.execution_ready(&target_id) {
        push(
            "check target",
            "failed",
            "target must be trusted, connected, healthy, accepting work and not draining".into(),
        );
        return axum::Json(serde_json::json!({"ok": false, "from": from, "to": to, "steps": steps, "observed": role_state_json(&state)})).into_response();
    }
    push("check target", "ok", format!("{} is trusted and ready to lead", target.name));

    state.swarm.set_draining(me, true);
    state.router.clear_affinity_for_node(&me);
    push("drain source", "ok", "new coordinator work is refused; running work may finish".into());

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let in_flight = state.swarm.vram_broker().in_flight_count(me);
        let pipelines = state.pipelines.active_runs();
        if in_flight == 0 && pipelines == 0 {
            push("wait for work", "ok", "no active requests or pipelines".into());
            break;
        }
        if std::time::Instant::now() >= deadline {
            push("wait for work", "failed", format!("{in_flight} request(s) and {pipelines} pipeline(s) still active after 20s"));
            state.swarm.set_draining(me, false);
            return axum::Json(serde_json::json!({"ok": false, "from": from, "to": to, "steps": steps, "observed": role_state_json(&state)})).into_response();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Promote first. The source stays coordinator until the target proves it
    // accepted the role, so a failed promotion can never strand the swarm.
    if let Err(detail) = change_remote_role(&state, addr, "coordinator", force).await {
        push("promote target", "failed", detail);
        state.swarm.set_draining(me, false);
        return axum::Json(serde_json::json!({"ok": false, "from": from, "to": to, "steps": steps, "observed": role_state_json(&state)})).into_response();
    }
    push("promote target", "ok", format!("{} accepted the coordinator role", target.name));

    let mut verified = false;
    let mut last_detail = String::from("target did not report the coordinator role");
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        match state.node_client.status(addr).await {
            Ok(status) if status.is_coordinator => {
                verified = true;
                break;
            }
            Ok(_) => last_detail = "target still reports worker".into(),
            Err(err) => last_detail = format!("could not read target status: {err}"),
        }
    }
    if !verified {
        push("verify role", "failed", last_detail);
        match change_remote_role(&state, addr, "worker", true).await {
            Ok(()) => push("rollback target", "ok", "target was returned to worker".into()),
            Err(err) => push("rollback target", "failed", format!("target may still be coordinator: {err}")),
        }
        state.swarm.set_draining(me, false);
        return axum::Json(serde_json::json!({"ok": false, "from": from, "to": to, "steps": steps, "observed": role_state_json(&state)})).into_response();
    }
    push("verify role", "ok", format!("{} advertises coordinator", target.name));

    if let Err(response) = apply_role_change(&state, NodeMode::Worker, false) {
        push("demote source", "failed", format!("role was not changed (HTTP {})", response.status()));
        match change_remote_role(&state, addr, "worker", true).await {
            Ok(()) => push("rollback target", "ok", "source kept the role; target was returned to worker".into()),
            Err(err) => push("rollback target", "failed", format!("both nodes may be coordinators; repair manually: {err}")),
        }
        state.swarm.set_draining(me, false);
        return axum::Json(serde_json::json!({"ok": false, "from": from, "to": to, "steps": steps, "observed": role_state_json(&state)})).into_response();
    }
    push("demote source", "ok", "this node is now a worker".into());

    state.swarm.set_draining(me, false);
    push("resume source", "ok", "this node accepts local worker work again".into());
    axum::Json(serde_json::json!({"ok": true, "from": from, "to": to, "steps": steps, "observed": role_state_json(&state)})).into_response()
}

async fn change_remote_role(
    state: &GatewayState,
    addr: SocketAddr,
    mode: &str,
    force: bool,
) -> Result<(), String> {
    let body = serde_json::json!({"mode": mode, "force": force});
    match state
        .node_client
        .post_signed_json(addr, "/api/node/role", &body, Duration::from_secs(15))
        .await
    {
        Ok((status, _)) if (200..300).contains(&status) => Ok(()),
        Ok((status, value)) => {
            let detail = value
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("target refused the role change");
            Err(format!("HTTP {status}: {detail}"))
        }
        Err(err) => Err(format!("could not reach target: {err}")),
    }
}

pub(super) async fn drain_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    body: Option<axum::Json<serde_json::Value>>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    let Some(existing) = state.swarm.node_info(&id) else {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    };
    let desired = body
        .as_ref()
        .and_then(|b| b.get("draining").and_then(|v| v.as_bool()))
        .unwrap_or(!existing.draining);
    if id != state.swarm.identity() && existing.api_port != 0 {
        let sa = existing
            .active_endpoint
            .unwrap_or_else(|| SocketAddr::new(existing.address, existing.api_port));
        let _ = state
            .node_client
            .post_signed_json(
                sa,
                "/api/node/drain",
                &serde_json::json!({ "draining": desired }),
                Duration::from_secs(3),
            )
            .await;
    }
    state.swarm.set_draining(id, desired);
    if desired {
        state.router.clear_affinity_for_node(&id);
    }
    node_response(&state, id)
}

pub(super) async fn update_node_settings(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    let Some(existing) = state.swarm.node_info(&id) else {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    };
    let roles: Option<Vec<String>> = body.get("roles").and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect()
    });
    let settings = crate::store::NodeSettings {
        pinned_models: body
            .get("pinned_models")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|i| i.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or(existing.pinned_models),
        lock_loaded_model: body
            .get("lock_loaded_model")
            .and_then(|v| v.as_bool())
            .unwrap_or(existing.lock_loaded_model),
        mcp_allowlist: body
            .get("mcp_allowlist")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|i| i.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or(existing.mcp_allowlist),
        mcp_denylist: body
            .get("mcp_denylist")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|i| i.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or(existing.mcp_denylist),
        draining: body
            .get("draining")
            .and_then(|v| v.as_bool())
            .unwrap_or(existing.draining),
        max_concurrency: body
            .get("max_concurrency")
            .and_then(|v| v.as_u64())
            .map(|v| v as usize)
            .or(existing.max_concurrency),
    };
    let draining_changed = settings.draining != existing.draining;
    let is_draining = settings.draining;
    if !state.swarm.update_node_settings(id, roles, settings) {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    }
    if draining_changed && id != state.swarm.identity() && existing.api_port != 0 {
        let sa = existing
            .active_endpoint
            .unwrap_or_else(|| SocketAddr::new(existing.address, existing.api_port));
        let _ = state
            .node_client
            .post_signed_json(
                sa,
                "/api/node/drain",
                &serde_json::json!({ "draining": is_draining }),
                Duration::from_secs(3),
            )
            .await;
    }
    if is_draining {
        state.router.clear_affinity_for_node(&id);
    }
    node_response(&state, id)
}

async fn run_single_node_probe(
    state: &GatewayState,
    node: &crate::control::NodeInfo,
    prompt: &str,
    requested_model: Option<&str>,
) -> serde_json::Value {
    let started = std::time::Instant::now();
    let is_local = node.node_id == state.swarm.identity();
    let model = requested_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            let reg = state.swarm.registry();
            let guard = reg.read().unwrap();
            guard
                .loaded_models_on(&node.node_id)
                .into_iter()
                .next()
                .or_else(|| {
                    guard
                        .models_on_node(&node.node_id)
                        .first()
                        .map(|m| m.id.clone())
                })
        });

    let Some(model) = model else {
        return serde_json::json!({
            "ok": false,
            "node_id": node.node_id.to_hex(),
            "node_name": node.name,
            "model": null,
            "latency_ms": started.elapsed().as_millis() as u64,
            "tokens_per_sec": null,
            "output": "",
            "error": "no model available on node",
        });
    };

    let via_gateway = !is_local && state.swarm.config().gateway.proxy_via_gateway;
    let inference_addr = if is_local {
        state.swarm.config().node.effective_inference_base()
    } else if via_gateway {
        let sa = node
            .active_endpoint
            .unwrap_or_else(|| SocketAddr::new(node.address, node.api_port));
        crate::discovery::format_http_origin(sa.ip(), sa.port())
    } else {
        let port = if node.inference_port == 0 {
            1234
        } else {
            node.inference_port
        };
        let ip = node
            .active_endpoint
            .map(|sa| sa.ip())
            .unwrap_or(node.address);
        crate::discovery::format_http_origin(ip, port)
    };
    let api_addr = node
        .active_endpoint
        .unwrap_or_else(|| SocketAddr::new(node.address, node.api_port));

    let target = crate::data::routing::RouteTarget {
        node_id: node.node_id,
        inference_addr,
        api_addr,
        backup_inference_addrs: Vec::new(),
        backup_api_addrs: Vec::new(),
        selected_endpoint: Some(api_addr),
        model: model.clone(),
        mode: crate::data::routing::RoutingMode::ModelAffinity,
        score: 1.0,
        reason: "live verification probe".into(),
        via_gateway,
        affinity_hit: false,
        warm: true,
        link_penalty: None,
        prefix_cache_hit: false,
    };

    let req = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": 64,
        "temperature": 0.2,
        "stream": false,
    });

    let _guard = state
        .swarm
        .vram_broker()
        .acquire_request_guard(node.node_id, model.clone());

    let probe_fut = async {
        if via_gateway {
            state
                .proxy
                .chat_completion_via(&target, &req, &state.swarm, &state.node_client)
                .await
        } else {
            state.proxy.chat_completion(&target, &req).await
        }
    };
    let res = match tokio::time::timeout(Duration::from_secs(15), probe_fut).await {
        Ok(r) => r,
        Err(_) => Err(crate::lms::LmsError::TimedOut),
    };
    let latency_ms = started.elapsed().as_millis() as u64;
    match res {
        Ok(val) => {
            let output = val["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let tps = val["usage"]["completion_tokens"]
                .as_f64()
                .or_else(|| val["eval_count"].as_f64())
                .filter(|&n| n > 0.0)
                .map(|tokens| {
                    let secs = (latency_ms as f64 / 1000.0).max(0.001);
                    (tokens / secs * 10.0).round() / 10.0
                });
            serde_json::json!({
                "ok": true,
                "node_id": node.node_id.to_hex(),
                "node_name": node.name,
                "model": target.model,
                "latency_ms": latency_ms,
                "tokens_per_sec": tps,
                "output": output,
                "error": null,
            })
        }
        Err(err) => serde_json::json!({
            "ok": false,
            "node_id": node.node_id.to_hex(),
            "node_name": node.name,
            "model": target.model,
            "latency_ms": latency_ms,
            "tokens_per_sec": null,
            "output": "",
            "error": err.to_string(),
        }),
    }
}

pub(super) async fn test_node_inference(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    body: Option<axum::Json<serde_json::Value>>,
) -> Response {
    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters");
    };
    let Some(node) = state.swarm.node_info(&id) else {
        return api_error(StatusCode::NOT_FOUND, format!("unknown peer {id}"));
    };
    let prompt = body
        .as_ref()
        .and_then(|b| b.get("prompt").and_then(|v| v.as_str()))
        .unwrap_or("Reply with 'OK' and your hostname.");
    let model = body
        .as_ref()
        .and_then(|b| b.get("model").and_then(|v| v.as_str()));
    let result = run_single_node_probe(&state, &node, prompt, model).await;
    axum::Json(result).into_response()
}

pub(super) async fn test_multi_node_fanout(
    State(state): State<GatewayState>,
    body: Option<axum::Json<serde_json::Value>>,
) -> Response {
    let prompt = body
        .as_ref()
        .and_then(|b| b.get("prompt").and_then(|v| v.as_str()))
        .unwrap_or("Reply briefly confirming inference readiness.");
    let model = body
        .as_ref()
        .and_then(|b| b.get("model").and_then(|v| v.as_str()));

    let active_nodes: Vec<crate::control::NodeInfo> = state
        .swarm
        .all_nodes()
        .into_iter()
        .filter(|n| state.swarm.execution_ready(&n.node_id))
        .collect();

    let futs = active_nodes
        .iter()
        .map(|node| run_single_node_probe(&state, node, prompt, model));
    let results = futures_util::future::join_all(futs).await;
    axum::Json(serde_json::json!({
        "prompt": prompt,
        "tested_nodes": results.len(),
        "results": results,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Distributed MCP Host & Coordinator Tool Router
// ---------------------------------------------------------------------------

pub(super) async fn list_local_mcp_tools(State(state): State<GatewayState>) -> Response {
    let tools = state.mcp_router.local_tools();
    axum::Json(serde_json::json!({
        "node_id": state.swarm.identity().to_hex(),
        "tools": tools,
    }))
    .into_response()
}

pub(super) async fn execute_local_mcp_tool(
    verified_peer: Option<axum::Extension<super::VerifiedPeerNode>>,
    caller: Option<axum::Extension<super::CallerWhois>>,
    State(state): State<GatewayState>,
    axum::Json(req): axum::Json<crate::mcp::distributed::McpExecuteRequest>,
) -> Response {
    let trusted_signed_peer = verified_peer.is_some();
    let res = state
        .mcp_router
        .execute_local(req, trusted_signed_peer)
        .await;
    audit_mcp_call(&state, &res, caller.as_ref().map(|c| c.0.0.label.clone()));
    let status = if res.ok {
        StatusCode::OK
    } else if res.status == "draining" {
        StatusCode::SERVICE_UNAVAILABLE
    } else if res.status == "lockdown" {
        StatusCode::LOCKED
    } else if res.status == "denied_by_policy" || res.status == "approval_required" {
        StatusCode::FORBIDDEN
    } else if res.status == "invalid_args" {
        StatusCode::BAD_REQUEST
    } else if res.status == "not_found" {
        StatusCode::NOT_FOUND
    } else if res.status == "unavailable"
        || res.status == "timeout"
        || res.status == "circuit_open"
    {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, axum::Json(res)).into_response()
}

/// Swarm-wide read-only kill switch state.
pub(super) async fn get_mcp_lockdown(State(state): State<GatewayState>) -> Response {
    let engaged = state.mcp_router.lockdown().is_engaged();
    axum::Json(serde_json::json!({
        "engaged": engaged,
        "read_only_allowed": true,
        "inference_allowed": true,
        "blocked_tiers": ["mutating", "restricted"],
    }))
    .into_response()
}

/// Engage or disarm the read-only kill switch. Mutating and restricted MCP
/// calls stop immediately; read-only tools and all inference keep running.
pub(super) async fn set_mcp_lockdown(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(engaged) = body.get("engaged").and_then(|v| v.as_bool()) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "body must be {\"engaged\": true|false}",
        );
    };
    let now = state.mcp_router.set_lockdown(engaged);
    state
        .mcp_router
        .tail_hub()
        .publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "mcp_lockdown".into(),
            source_node: "operator".into(),
            target_node: state.swarm.config().node.name.clone(),
            status: if now {
                "locked".into()
            } else {
                "unlocked".into()
            },
            message: Some(
                if now {
                    "read-only kill switch engaged: mutating and restricted MCP tools are blocked"
                } else {
                    "read-only kill switch disarmed: MCP tiers returned to normal"
                }
                .into(),
            ),
            ..Default::default()
        });
    tracing::warn!(engaged = now, "MCP read-only kill switch changed");
    axum::Json(serde_json::json!({
        "engaged": now,
        "read_only_allowed": true,
        "inference_allowed": true,
        "blocked_tiers": ["mutating", "restricted"],
    }))
    .into_response()
}

/// Pack a node's bounded telemetry window and ask a healthy warm peer for a
/// root-cause hypothesis plus one read-only diagnostic command.
pub(super) async fn triage_node(
    State(state): State<GatewayState>,
    Path(node_id): Path<String>,
    body: Option<axum::Json<serde_json::Value>>,
) -> Response {
    use crate::control::triage;

    let Ok(id) = NodeId::try_from(node_id.as_str()) else {
        return api_error(StatusCode::BAD_REQUEST, "invalid node id");
    };
    let Some(info) = state.swarm.node_info(&id) else {
        return api_error(StatusCode::NOT_FOUND, format!("unknown node {node_id}"));
    };
    let samples = state.triage.snapshot(&id).unwrap_or_default();
    if samples.is_empty() {
        return api_error(
            StatusCode::CONFLICT,
            "no telemetry samples recorded for this node yet",
        );
    }

    let candidates: Vec<triage::TriageCandidate> = state
        .swarm
        .all_nodes()
        .into_iter()
        .map(|n| {
            let warm_models = state
                .swarm
                .registry()
                .read()
                .unwrap()
                .loaded_models_on(&n.node_id)
                .len();
            triage::TriageCandidate {
                node_id: n.node_id,
                name: n.name.clone(),
                circuit_open: n.circuit_open,
                draining: n.draining,
                executing: state.swarm.execution_ready(&n.node_id),
                healthy: n.is_healthy(),
                warm_models,
                rtt_ms: n.effective_rtt_ms(),
                path: n.tailscale_path.clone(),
            }
        })
        .collect();

    let Some(advisor_id) = triage::select_healthy_node(&candidates, id) else {
        return api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no healthy warm node can serve as the triage advisor",
        );
    };
    let advisor = candidates
        .iter()
        .find(|c| c.node_id == advisor_id)
        .cloned()
        .expect("advisor comes from candidates");
    let Some(advisor_info) = state.swarm.node_info(&advisor_id) else {
        return api_error(StatusCode::SERVICE_UNAVAILABLE, "advisor node vanished");
    };

    let prompt = triage::build_prompt(&info.name, &info.os, &samples);
    let model = body
        .as_ref()
        .and_then(|b| b.0.get("model"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("auto")
        .to_string();
    let payload = serde_json::json!({
        "model": model,
        "stream": false,
        "temperature": 0.1,
        "max_tokens": 400,
        "messages": [
            {"role": "system", "content": prompt.system},
            {"role": "user", "content": prompt.user},
        ],
    });
    let addr = advisor_info
        .active_endpoint
        .unwrap_or_else(|| std::net::SocketAddr::new(advisor_info.address, advisor_info.api_port));
    let call = state
        .node_client
        .post_signed_json(
            addr,
            "/v1/chat/completions",
            &payload,
            Duration::from_secs(120),
        )
        .await;
    let (http_status, value) = match call {
        Ok(pair) => pair,
        Err(e) => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                format!("advisor {} could not be reached: {e}", advisor.name),
            );
        }
    };
    if !(200..300).contains(&http_status) {
        return api_error(
            StatusCode::BAD_GATEWAY,
            format!(
                "advisor {} returned HTTP {http_status}: {}",
                advisor.name,
                value
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("no detail")
            ),
        );
    }
    let reply = value
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("");
    let (hypothesis, raw_command) = match triage::parse_report(reply) {
        Ok(pair) => pair,
        Err(e) => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                format!(
                    "advisor {} reply was not a triage report: {e}",
                    advisor.name
                ),
            );
        }
    };
    let command = match triage::sanitize_command(&raw_command, &info.os) {
        Ok(command) => command,
        Err(e) => {
            return api_error(
                StatusCode::BAD_GATEWAY,
                format!("advisor command was rejected: {e}"),
            );
        }
    };

    let window_ms = samples
        .last()
        .zip(samples.first())
        .map(|(last, first)| last.timestamp_ms.saturating_sub(first.timestamp_ms))
        .unwrap_or(0);
    state
        .mcp_router
        .tail_hub()
        .publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "node_triage".into(),
            source_node: advisor.name.clone(),
            target_node: info.name.clone(),
            source_node_id: Some(advisor_id.to_hex()),
            target_node_id: Some(id.to_hex()),
            status: "ok".into(),
            message: Some(format!("triage: {command}")),
            model: Some(model),
            ..Default::default()
        });

    axum::Json(serde_json::json!({
        "node_id": id.to_hex(),
        "node_name": info.name,
        "advisor_node": advisor.name,
        "advisor_node_id": advisor_id.to_hex(),
        "hypothesis": hypothesis,
        "command": command,
        "sample_count": samples.len(),
        "window_ms": window_ms,
    }))
    .into_response()
}

pub(super) async fn mcp_registry(State(state): State<GatewayState>) -> Response {
    axum::Json(serde_json::json!({
        "tools": state.mcp_router.all_tools(),
        "pending_approvals": state.mcp_router.approvals.list_pending(),
    }))
    .into_response()
}

/// One audit record per MCP call on the swarm tail, carrying the caller's
/// resolved tailnet identity when one was available.
pub(super) fn audit_mcp_call(
    state: &GatewayState,
    res: &crate::mcp::distributed::McpExecuteResult,
    caller_identity: Option<String>,
) {
    state
        .mcp_router
        .tail_hub()
        .publish(crate::ide::tail::SwarmTailEvent {
            seq: 0,
            timestamp_ms: 0,
            kind: "mcp_audit".into(),
            source_node: caller_identity.clone().unwrap_or_else(|| "unknown".into()),
            target_node: res.node_id.chars().take(8).collect(),
            target_node_id: Some(res.node_id.clone()),
            traffic_type: Some("mcp_result".into()),
            tool_name: Some(res.tool.clone()),
            tool: Some(res.tool.clone()),
            status: res.status.clone(),
            exit_code: Some(res.exit_code),
            latency_ms: Some(res.latency_ms),
            caller_identity,
            tier: Some(res.permission_tier.as_str().to_string()),
            message: Some(format!(
                "mcp {} -> {} ({})",
                res.tool, res.status, res.permission_tier
            )),
            upstream: state.mcp_router.upstream_of_tool(&res.tool),
            ..Default::default()
        });
}

pub(super) async fn mcp_dispatch(
    headers: axum::http::HeaderMap,
    caller: Option<axum::Extension<super::CallerWhois>>,
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let span_started = std::time::Instant::now();
    let trace = crate::trace::TraceContext::from_header(
        headers
            .get("traceparent")
            .and_then(|value| value.to_str().ok()),
    );
    let tool = body
        .get("tool")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if tool.is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "field 'tool' is required");
    }
    let args = body
        .get("args")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));
    let os_hint = body.get("os").and_then(|v| v.as_str());
    let role_hint = body.get("role").and_then(|v| v.as_str());
    let approval_id = body
        .get("approval_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let timeout_ms = body.get("timeout_ms").and_then(|v| v.as_u64());
    let res = state
        .mcp_router
        .dispatch(&tool, args, os_hint, role_hint, approval_id, timeout_ms)
        .await;
    crate::trace::record_async(
        std::sync::Arc::clone(&state.traces),
        trace,
        crate::trace::SPAN_MCP_EXEC,
        span_started,
        res.ok,
        serde_json::json!({
            "tool": res.tool,
            "status": res.status,
            "exit_code": res.exit_code,
            "latency_ms": res.latency_ms,
        }),
        Some(res.node_id.clone()),
    );
    audit_mcp_call(&state, &res, caller.as_ref().map(|c| c.0.0.label.clone()));
    let status = if res.ok {
        StatusCode::OK
    } else if res.status == "lockdown" {
        StatusCode::LOCKED
    } else if res.status == "denied_by_policy" || res.status == "approval_required" {
        StatusCode::FORBIDDEN
    } else if res.status == "invalid_args" {
        StatusCode::BAD_REQUEST
    } else if res.status == "not_found" || res.status == "routing_failed" {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::BAD_GATEWAY
    };
    (status, axum::Json(res)).into_response()
}

pub(super) async fn resolve_mcp_approval(
    State(state): State<GatewayState>,
    Path(approval_id): Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let approved = body
        .get("approved")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if state.mcp_router.approvals.resolve(&approval_id, approved) {
        axum::Json(serde_json::json!({
            "approval_id": approval_id,
            "approved": approved,
        }))
        .into_response()
    } else {
        api_error(
            StatusCode::NOT_FOUND,
            "unknown or already resolved approval_id",
        )
    }
}

// ---------------------------------------------------------------------------
// Multi-Agent Pipeline Runner HTTP & SSE Endpoints
// ---------------------------------------------------------------------------

fn parse_pipeline_spec(
    body: &serde_json::Value,
) -> Result<crate::pipeline::PipelineSpec, Box<Response>> {
    if let Some(raw_yaml) = body.get("spec_text").and_then(|v| v.as_str()) {
        let parsed = crate::pipeline::parse_yaml_or_json(raw_yaml)
            .map_err(|e| Box::new(api_error(StatusCode::BAD_REQUEST, e.to_string())))?;
        return serde_json::from_value(parsed).map_err(|e| {
            Box::new(api_error(
                StatusCode::BAD_REQUEST,
                format!("invalid pipeline schema: {e}"),
            ))
        });
    }
    if let Some(spec_val) = body.get("spec") {
        return serde_json::from_value(spec_val.clone()).map_err(|e| {
            Box::new(api_error(
                StatusCode::BAD_REQUEST,
                format!("invalid pipeline spec: {e}"),
            ))
        });
    }
    Ok(crate::pipeline::architect_coder_critic_preset())
}

pub(super) async fn pipeline_presets() -> Response {
    let preset = crate::pipeline::architect_coder_critic_preset();
    axum::Json(serde_json::json!({
        "presets": [preset],
    }))
    .into_response()
}

pub(super) async fn pipeline_preflight(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let mut spec = match parse_pipeline_spec(&body) {
        Ok(s) => s,
        Err(resp) => return *resp,
    };
    // Approval is operator policy, not a request option.
    spec.require_approval_for_mutating = true;
    let report = crate::pipeline::run_preflight(&spec, &state.swarm, &state.mcp_router);
    axum::Json(report).into_response()
}

fn pipeline_sse_response(
    run_id: String,
    history: Vec<crate::pipeline::PipelineEvent>,
    mut rx: tokio::sync::broadcast::Receiver<crate::pipeline::PipelineEvent>,
) -> Response {
    let (tx, mpsc_rx) =
        tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(128);
    tokio::spawn(async move {
        let mut finished = false;
        for ev in history {
            let is_done = matches!(ev, crate::pipeline::PipelineEvent::PipelineFinished { .. });
            if let Ok(line) = serde_json::to_string(&ev) {
                let chunk = format!("data: {line}\n\n");
                if tx.send(Ok(axum::body::Bytes::from(chunk))).await.is_err() {
                    return;
                }
            }
            if is_done {
                finished = true;
                break;
            }
        }
        if !finished {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        let is_done =
                            matches!(ev, crate::pipeline::PipelineEvent::PipelineFinished { .. });
                        if let Ok(line) = serde_json::to_string(&ev) {
                            let chunk = format!("data: {line}\n\n");
                            if tx.send(Ok(axum::body::Bytes::from(chunk))).await.is_err() {
                                return;
                            }
                        }
                        if is_done {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
        let _ = tx
            .send(Ok(axum::body::Bytes::from("data: [DONE]\n\n")))
            .await;
    });

    let stream = futures_util::stream::unfold(mpsc_rx, |mut r| async move {
        r.recv().await.map(|item| (item, r))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
        .header(axum::http::header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .header("x-swarm-pipeline-id", run_id)
        .body(axum::body::Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(super) async fn pipeline_run(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let mut spec = match parse_pipeline_spec(&body) {
        Ok(s) => s,
        Err(resp) => return *resp,
    };
    // Approval is operator policy, not a request option.
    spec.require_approval_for_mutating = true;
    let goal = body
        .get("prompt")
        .or_else(|| body.get("goal"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if goal.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "field 'prompt' or 'goal' is required",
        );
    }
    let stream = body.get("stream").and_then(|v| v.as_bool()).unwrap_or(true);
    let (run_id, rx) = match state.pipelines.start_run(spec, goal) {
        Ok(run) => run,
        Err(message) => return api_error(StatusCode::CONFLICT, message),
    };
    if stream {
        pipeline_sse_response(run_id, Vec::new(), rx)
    } else {
        axum::Json(serde_json::json!({ "run_id": run_id, "status": "running" })).into_response()
    }
}

pub(super) async fn pipeline_get(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Response {
    match state.pipelines.get_run(&id) {
        Some(snap) => axum::Json(snap).into_response(),
        None => api_error(
            StatusCode::NOT_FOUND,
            format!("unknown pipeline run '{id}'"),
        ),
    }
}

pub(super) async fn pipeline_events(
    State(state): State<GatewayState>,
    Path(id): Path<String>,
) -> Response {
    match state.pipelines.subscribe(&id) {
        Some((history, rx)) => pipeline_sse_response(id, history, rx),
        None => api_error(
            StatusCode::NOT_FOUND,
            format!("unknown pipeline run '{id}'"),
        ),
    }
}

/// `POST /api/diagnose` — deterministic, read-only swarm diagnosis.
///
/// Accepts only a node id and an optional pipeline run id. It never accepts an
/// arbitrary network address, never executes a command and never changes state.
pub(super) async fn diagnose_node(
    State(state): State<GatewayState>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    use crate::control::diagnose::{
        AppFacts, DiagnoseInput, GpuFacts, JobFacts, NodeFacts, diagnose,
    };

    let requested_node = body
        .get("node_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let me = state.swarm.identity();
    let id = match requested_node {
        Some(raw) => match NodeId::try_from(raw) {
            Ok(id) => id,
            Err(_) => return api_error(StatusCode::BAD_REQUEST, "node id must be 64 hex characters"),
        },
        None => me,
    };

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let now_s = now_ms / 1000;
    let self_node = id == me;
    let info = state.swarm.node_info(&id);

    let mut facts = NodeFacts {
        node_id: id.to_hex(),
        name: info.as_ref().map(|n| n.name.clone()).unwrap_or_else(|| "Unknown node".into()),
        is_self: self_node,
        known: info.is_some(),
        trust: if self_node { "trusted".into() } else { "pending".into() },
        backend_status: "unknown".into(),
        ..Default::default()
    };

    if let Some(node) = info.as_ref() {
        facts.trust = match node.trust {
            TrustState::Trusted if self_node => "trusted".into(),
            TrustState::Trusted => "trusted".into(),
            TrustState::Revoked => "revoked".into(),
            TrustState::Paired | TrustState::Unknown => "pending".into(),
        };
        facts.online = node.online;
        facts.connection_state = format!("{:?}", node.connection_state).to_lowercase();
        facts.stale_heartbeat = now_s.saturating_sub(node.last_heartbeat_unix) > 90;
        facts.heartbeat_age_s = Some(now_s.saturating_sub(node.last_heartbeat_unix));
        facts.role = if self_node {
            state.swarm.role().mode().as_str().to_string()
        } else if node.is_coordinator {
            "coordinator".into()
        } else {
            "worker".into()
        };
        facts.draining = node.draining;
        facts.accepting_workloads = node.accepting_workloads;
        facts.circuit_open = node.circuit_open;
        facts.in_flight = state.swarm.vram_broker().in_flight_count(id) as usize;
        facts.max_concurrency = node.max_concurrency;
        facts.tailscale_path = node.tailscale_path.clone();
        facts.lan_address = Some(format!("{}:{}", node.address, node.api_port));
        facts.last_error = (!node.last_error.is_empty()).then(|| node.last_error.clone());
        let (total_mb, _used_mb, free_mb) = node.vram_mb();
        facts.vram_total_mb = (total_mb > 0).then_some(total_mb);
        facts.vram_free_mb = (total_mb > 0).then_some(free_mb);
        facts.gpus = node
            .hardware
            .as_ref()
            .map(|hw| {
                hw.gpus
                    .iter()
                    .map(|gpu| {
                        let total = gpu.vram_total_bytes.map(|b| b / 1024 / 1024);
                        let free = match (gpu.vram_total_bytes, gpu.vram_used_bytes) {
                            (Some(t), Some(u)) => Some(t.saturating_sub(u) / 1024 / 1024),
                            _ => None,
                        };
                        GpuFacts {
                            index: gpu.index,
                            name: gpu.name.clone(),
                            vram_total_mb: total,
                            vram_free_mb: free,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        facts.backend_url = self_node
            .then(|| state.swarm.config().node.effective_inference_base());
    } else {
        facts.connection_state = "unknown".into();
    }

    if facts.known && facts.trust == "trusted" && !self_node {
        let addr = std::net::SocketAddr::new(
            info.as_ref().map(|n| n.address).unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
            info.as_ref().map(|n| n.api_port).unwrap_or(0),
        );
        let started = std::time::Instant::now();
        match tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        {
            Ok(Ok(_)) => {
                facts.reachable = Some(true);
                facts.reachable_detail = Some(format!(
                    "TCP connection to {addr} opened in {} ms.",
                    started.elapsed().as_millis()
                ));
                // Ask the trusted peer's own signed status for real backend
                // health. A TCP-open gateway does not prove the model server.
                if let Ok(Ok(status)) = tokio::time::timeout(
                    std::time::Duration::from_millis(2000),
                    state.node_client.status(addr),
                )
                .await
                    && (status.backend_status == "online" || status.backend_status == "offline")
                {
                    facts.backend_status = status.backend_status;
                }
            }
            Ok(Err(err)) => {
                facts.reachable = Some(false);
                facts.reachable_detail = Some(format!("TCP connection to {addr} failed: {err}"));
            }
            Err(_) => {
                facts.reachable = Some(false);
                facts.reachable_detail = Some(format!(
                    "TCP connection to {addr} timed out after 1.5 s."
                ));
            }
        }
    } else if self_node {
        facts.reachable = Some(true);
        facts.reachable_detail = Some("This node answered the request.".into());
    }

    if self_node {
        facts.backend_status = if matches!(
            tokio::time::timeout(
                std::time::Duration::from_millis(800),
                state.lms.server_running(),
            )
            .await,
            Ok(Ok(true))
        ) {
            "online".into()
        } else {
            "offline".into()
        };
    }

    {
        let registry = state.swarm.registry();
        let registry = registry.read().unwrap_or_else(|e| e.into_inner());
        facts.loaded_models = registry.loaded_models_on(&id);
        facts.available_models = registry
            .models_on_node(&id)
            .iter()
            .map(|m| m.id.clone())
            .collect();
    }
    facts.requested_model = body
        .get("model")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| facts.loaded_models.first().cloned());
    facts.pipelines_active = state.pipelines.active_runs();

    let mut job = None;
    if let Some(run_id) = body
        .get("job_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        job = state.pipelines.get_run(run_id).map(|snap| JobFacts {
            id: snap.run_id.clone(),
            kind: "pipeline".into(),
            status: snap.status.clone(),
            stage: body
                .get("stage")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            stop_reason: (snap.status != "running").then(|| snap.name.clone()),
            selected_node: None,
            trace_id: body
                .get("trace_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            approval_pending: false,
            approval_id: None,
        });
    }

    let app = AppFacts {
        gateway_ok: true,
        telemetry_stream: "unknown".into(),
        memory_sync: body
            .get("memory_sync")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string(),
        workspace: body
            .get("workspace")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    };

    let input = DiagnoseInput { node: facts, job, app };
    let run_id = uuid::Uuid::new_v4().to_string();
    axum::Json(diagnose(run_id, now_ms, &input)).into_response()
}
