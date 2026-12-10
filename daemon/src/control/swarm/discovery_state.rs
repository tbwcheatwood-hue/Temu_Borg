//! Discovery handling, multi-path endpoint tracking, route selection, and pin persistence.

use super::types::{ConnectionState, NodeInfo, PeerAvailability};
use super::SwarmControl;
use crate::discovery::{classify_remote_ip, enumerate_interfaces, DiscoveryEvent, NetworkType, PeerInfo};
use crate::hardware::traits::{GpuInfo, GpuVendor, HardwareSnapshot};
use crate::identity::{NodeId, TrustState};
use crate::link::{select_best_route, DiscoverySource, EndpointTrust, LinkMetrics, LinkProbeResult, LinkQualityTier, PeerEndpoint, RoutePreference};
use crate::telemetry::hardware_sample;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};
use tracing::{info, warn};

impl SwarmControl {
    /// Put saved trusted addresses and endpoints in memory before any beacon arrives.
    pub(super) fn restore_pins(&self) {
        let peers = match self.store.pinned_peers() {
            Ok(peers) => peers,
            Err(e) => {
                warn!(error = %e, "could not load pinned peer addresses");
                return;
            }
        };
        let local_ifaces = enumerate_interfaces();
        let mut nodes = self.nodes.write().unwrap();
        for peer in peers {
            let (iface, net_type) = classify_remote_ip(peer.address, &local_ifaces);
            let pinned_sa = SocketAddr::new(peer.address, peer.api_port);
            let mut endpoints = vec![PeerEndpoint::new(
                peer.address,
                peer.api_port,
                peer.inference_port,
                0,
                iface,
                net_type,
                DiscoverySource::Manual,
                EndpointTrust::Verified,
            )];
            if let Ok(saved) = self.store.peer_endpoints(&peer.node_id) {
                for s in saved {
                    let sa = SocketAddr::new(s.address, s.api_port);
                    if sa != pinned_sa {
                        let mut extra = PeerEndpoint::new(
                            s.address,
                            s.api_port,
                            s.inference_port,
                            s.rpc_port,
                            s.interface_name,
                            s.network_type,
                            DiscoverySource::Manual,
                            if s.verified {
                                EndpointTrust::Verified
                            } else {
                                EndpointTrust::Candidate
                            },
                        );
                        extra.host_label = s.host_label;
                        endpoints.push(extra);
                    }
                }
            }
            let persisted_roles = self.store.node_roles(&peer.node_id).unwrap_or_default();
            let persisted_settings = self.store.get_node_settings(&peer.node_id).unwrap_or_default();
            self.vram_broker
                .set_node_locked(peer.node_id, persisted_settings.lock_loaded_model);
            self.vram_broker
                .set_pinned_models(peer.node_id, persisted_settings.pinned_models.clone());
            let tailscale_ip = crate::discovery::is_tailscale_ip(peer.address)
                .then(|| peer.address.to_string())
                .or_else(|| {
                    endpoints
                        .iter()
                        .find(|ep| crate::discovery::is_tailscale_ip(ep.address))
                        .map(|ep| ep.address.to_string())
                });
            let draining = persisted_settings.draining;
            nodes.entry(peer.node_id).or_insert(NodeInfo {
                node_id: peer.node_id,
                name: peer.name,
                address: peer.address,
                api_port: peer.api_port,
                os: "unknown".into(),
                arch: "unknown".into(),
                trust: peer.trust,
                online: false,
                last_seen: Instant::now(),
                last_heartbeat: Instant::now(),
                hardware: None,
                link: None,
                rpc_port: 0,
                inference_port: peer.inference_port,
                roles: persisted_roles,
                health_score: 0.5,
                consecutive_failures: 0,
                quarantined_until: None,
                pending_address: None,
                connection_state: ConnectionState::Reconnecting,
                suspended: false,
                hostname: String::new(),
                cpu_cores: None,
                last_seen_unix: unix_now(),
                last_heartbeat_unix: 0,
                last_error: String::new(),
                endpoints,
                active_endpoint: Some(pinned_sa),
                pinned_endpoint: Some(pinned_sa),
                last_route_switch: None,
                availability: if draining {
                    PeerAvailability::NotAcceptingWorkloads
                } else {
                    PeerAvailability::Unknown
                },
                accepting_workloads: !draining,
                tailscale_ip,
                tailscale_path: None,
                tailscale_rtt_ms: None,
                pinned_models: persisted_settings.pinned_models,
                lock_loaded_model: persisted_settings.lock_loaded_model,
                draining,
                mcp_allowlist: persisted_settings.mcp_allowlist,
                mcp_denylist: persisted_settings.mcp_denylist,
                max_concurrency: persisted_settings.max_concurrency,
                last_model_swap: None,
                circuit_open: false,
                mcp_tools: Vec::new(),
                is_coordinator: false,
            });
        }
        let armed: Vec<NodeId> = nodes
            .iter()
            .filter(|(id, node)| {
                **id != self.identity && node.connection_state == ConnectionState::Reconnecting
            })
            .map(|(id, _)| *id)
            .collect();
        drop(nodes);
        for id in armed {
            self.arm_reconnect(id);
        }
    }

    /// Reload discovered peers that were never pinned so a reboot does not drop them.
    pub(super) fn restore_known_peers(&self) {
        let peers = match self.store.persisted_peers() {
            Ok(peers) => peers,
            Err(e) => {
                warn!(error = %e, "could not load persisted peers");
                return;
            }
        };
        let mut armed = Vec::new();
        {
            let mut nodes = self.nodes.write().unwrap();
            for peer in peers {
                if peer.node_id == self.identity || nodes.contains_key(&peer.node_id) {
                    continue;
                }
                let saved = self.store.peer_endpoints(&peer.node_id).unwrap_or_default();
                let mut endpoints = Vec::new();
                for item in saved {
                    let mut ep = PeerEndpoint::new(
                        item.address,
                        item.api_port,
                        item.inference_port,
                        item.rpc_port,
                        item.interface_name,
                        item.network_type,
                        DiscoverySource::Manual,
                        if item.verified {
                            EndpointTrust::Verified
                        } else {
                            EndpointTrust::Candidate
                        },
                    );
                    ep.host_label = item.host_label;
                    endpoints.push(ep);
                }
                if endpoints.is_empty()
                    && let (Some(address), Some(api_port)) = (peer.address, peer.api_port)
                {
                    endpoints.push(PeerEndpoint::new(
                        address,
                        api_port,
                        peer.inference_port,
                        0,
                        None,
                        NetworkType::Unknown,
                        DiscoverySource::Manual,
                        EndpointTrust::Candidate,
                    ));
                }
                if endpoints.is_empty() {
                    continue;
                }
                let primary = endpoints[0].socket_addr();
                let persisted_roles = self.store.node_roles(&peer.node_id).unwrap_or_default();
                let persisted_settings = self.store.get_node_settings(&peer.node_id).unwrap_or_default();
                let draining = persisted_settings.draining;
                let tailscale_ip = endpoints
                    .iter()
                    .find(|ep| crate::discovery::is_tailscale_ip(ep.address))
                    .map(|ep| ep.address.to_string());
                nodes.insert(
                    peer.node_id,
                    NodeInfo {
                        node_id: peer.node_id,
                        name: peer.name,
                        address: primary.ip(),
                        api_port: primary.port(),
                        os: "unknown".into(),
                        arch: "unknown".into(),
                        trust: peer.trust,
                        online: false,
                        last_seen: Instant::now(),
                        last_heartbeat: Instant::now(),
                        hardware: None,
                        link: None,
                        rpc_port: 0,
                        inference_port: if peer.inference_port == 0 {
                            endpoints[0].inference_port
                        } else {
                            peer.inference_port
                        },
                        roles: persisted_roles,
                        health_score: 0.5,
                        consecutive_failures: 0,
                        quarantined_until: None,
                        pending_address: None,
                        connection_state: ConnectionState::Reconnecting,
                        suspended: false,
                        hostname: String::new(),
                        cpu_cores: None,
                        last_seen_unix: peer.last_seen,
                        last_heartbeat_unix: 0,
                        last_error: String::new(),
                        endpoints,
                        active_endpoint: Some(primary),
                        pinned_endpoint: None,
                        last_route_switch: None,
                        availability: if draining {
                            PeerAvailability::NotAcceptingWorkloads
                        } else {
                            PeerAvailability::TemporarilyUnreachable
                        },
                        accepting_workloads: !draining,
                        tailscale_ip,
                        tailscale_path: None,
                        tailscale_rtt_ms: None,
                        pinned_models: persisted_settings.pinned_models,
                        lock_loaded_model: persisted_settings.lock_loaded_model,
                        draining,
                        mcp_allowlist: persisted_settings.mcp_allowlist,
                        mcp_denylist: persisted_settings.mcp_denylist,
                        max_concurrency: persisted_settings.max_concurrency,
                        last_model_swap: None,
                        circuit_open: false,
                        mcp_tools: Vec::new(),
                        is_coordinator: false,
                    },
                );
                armed.push(peer.node_id);
            }
        }
        for id in armed {
            self.arm_reconnect(id);
        }
    }

    fn persist_seen_peer(&self, peer: &PeerInfo, trust: TrustState) {
        if trust == TrustState::Revoked || peer.api_port == 0 || peer.address.is_unspecified() {
            return;
        }
        if let Err(e) = self.store.remember_peer(&peer.node_id, &peer.name, trust) {
            warn!(error = %e, "failed to persist discovered peer");
        }
        let verified = Self::is_routable_trust(trust);
        if let Err(e) = self.store.upsert_peer_endpoint(
            &peer.node_id,
            peer.address,
            peer.api_port,
            peer.inference_port,
            peer.rpc_port,
            peer.interface.as_deref(),
            peer.network_type,
            verified,
            None,
        ) {
            warn!(error = %e, "failed to persist peer endpoint");
        }
        if verified {
            self.persist_pin(peer.node_id, peer.address, peer.api_port, peer.inference_port);
        }
    }

    /// True when this exact signed beacon was already handled. A repeat is a replay.
    fn remember_beacon(&self, sig: &str) -> bool {
        if sig.is_empty() {
            return false;
        }
        let mut seen = self.seen_beacons.lock().unwrap();
        let now = Instant::now();
        seen.retain(|_, seen_at| now.saturating_duration_since(*seen_at) < Duration::from_secs(120));
        if seen.contains_key(sig) {
            return true;
        }
        if seen.len() >= 4096
            && let Some(oldest) = seen.iter().min_by_key(|(_, at)| *at).map(|(sig, _)| sig.clone())
        {
            seen.remove(&oldest);
        }
        seen.insert(sig.to_string(), now);
        false
    }


    pub fn handle_discovery_event(&self, event: DiscoveryEvent) -> Option<(NodeId, SocketAddr)> {
        match event {
            DiscoveryEvent::PeerDiscovered(peer) => self.peer_discovered(peer),
            DiscoveryEvent::EndpointLost(node_id, addr) => {
                self.endpoint_lost(node_id, addr);
                None
            }
            DiscoveryEvent::PeerLost(node_id) => {
                let (mark_offline, start_reconnect) = {
                    let mut nodes = self.nodes.write().unwrap();
                    if let Some(n) = nodes.get_mut(&node_id) {
                        let recent_hb = n.last_heartbeat_unix > 0
                            && n.last_heartbeat.elapsed()
                                < Duration::from_secs(self.config.discovery.peer_timeout_secs);
                        if recent_hb {
                            info!(
                                node = %node_id,
                                "discovery beacon timed out while TCP heartbeat remains healthy; keeping peer active"
                            );
                            (false, false)
                        } else {
                            n.online = false;
                            let reconnect = !n.suspended;
                            if reconnect {
                                n.connection_state = ConnectionState::Reconnecting;
                                n.availability = PeerAvailability::TemporarilyUnreachable;
                                n.last_error = "no discovery beacon before the peer timeout".into();
                            }
                            warn!(node = %node_id, "peer lost; reconnecting on saved addresses");
                            (true, reconnect)
                        }
                    } else {
                        (false, false)
                    }
                };
                if start_reconnect {
                    self.arm_reconnect(node_id);
                }
                if mark_offline && let Err(e) = self.store.set_node_offline(&node_id) {
                    warn!(error = %e, "failed to mark peer offline in store");
                }
                None
            }
        }
    }

    fn endpoint_lost(&self, node_id: NodeId, addr: SocketAddr) {
        let mut nodes = self.nodes.write().unwrap();
        let Some(n) = nodes.get_mut(&node_id) else {
            return;
        };
        let recent_hb = n.last_heartbeat_unix > 0
            && n.last_heartbeat.elapsed()
                < Duration::from_secs(self.config.discovery.peer_timeout_secs);
        if let Some(ep) = n.endpoints.iter_mut().find(|ep| ep.socket_addr() == addr) {
            if recent_hb && ep.metrics.consecutive_failures == 0 && ep.metrics.sample_count > 0 {
                return;
            }
            ep.tracker.record_sample(
                false,
                None,
                None,
                None,
                None,
                Some("discovery endpoint lost".into()),
            );
            ep.metrics = ep.tracker.metrics();
        }
        if n.active_endpoint == Some(addr) {
            self.recompute_route_locked(n, RoutePreference::LowLatency);
        }
        n.availability = Self::compute_availability(n);
    }

    /// Record a verified, freshly signed beacon. Trust is never granted here:
    /// it comes from what an operator previously decided (persisted), else
    /// stays `Unknown` until approved. Returns a probe target when the peer
    /// is new or its observed primary address changed.
    fn peer_discovered(&self, peer: PeerInfo) -> Option<(NodeId, SocketAddr)> {
        if !self.subnet_filter.allows_ip(peer.address) {
            return None;
        }
        let stored = self.store.node_trust(&peer.node_id).unwrap_or_else(|e| {
            warn!(error = %e, "failed to read stored trust for peer");
            None
        });
        if stored == Some(TrustState::Revoked) {
            info!(peer = %peer.node_id, "ignoring revoked peer");
            self.nodes.write().unwrap().remove(&peer.node_id);
            return None;
        }
        let trust = stored.unwrap_or(TrustState::Unknown);
        if self.remember_beacon(&peer.sig) {
            tracing::debug!(peer = %peer.node_id, "dropping a replayed beacon");
            return None;
        }

        let observed_sa = SocketAddr::new(peer.address, peer.api_port);
        let mut nodes = self.nodes.write().unwrap();
        let previous = nodes.get(&peer.node_id).cloned();
        let is_new = previous.is_none();
        let address_changed = previous
            .as_ref()
            .map(|n| n.address != peer.address || n.api_port != peer.api_port)
            .unwrap_or(true);

        // For already-trusted/paired peers, protect the pinned address from raw
        // unauthenticated UDP moves: if this endpoint is not yet Verified,
        // register it as Candidate and record `pending_address` without moving
        // `node.address` until verified by operator or signed TCP status check.
        if Self::is_routable_trust(trust)
            && let Some(prev) = previous.as_ref()
            && (prev.address != peer.address || prev.api_port != peer.api_port)
        {
            let already_verified = prev
                .endpoints
                .iter()
                .any(|ep| ep.socket_addr() == observed_sa && ep.trust == EndpointTrust::Verified);
            if let Some(current) = nodes.get_mut(&peer.node_id) {
                current.last_seen = Instant::now();
                current.last_seen_unix = unix_now();
                Self::upsert_endpoint_locked(
                    current,
                    &peer,
                    if already_verified {
                        EndpointTrust::Verified
                    } else {
                        EndpointTrust::Candidate
                    },
                    self.route_policy.max_endpoints_per_peer,
                );
                if !already_verified {
                    current.pending_address = Some((peer.address, peer.api_port, peer.inference_port));
                    warn!(
                        peer = %peer.node_id,
                        pinned = %prev.address,
                        observed = %peer.address,
                        "recorded candidate endpoint for trusted peer without moving pinned primary"
                    );
                } else {
                    self.recompute_route_locked(current, RoutePreference::LowLatency);
                    current.availability = Self::compute_availability(current);
                }
            }
            drop(nodes);
            self.persist_seen_peer(&peer, trust);
            return None;
        }

        let link = if address_changed {
            None
        } else {
            previous.as_ref().and_then(|n| n.link.clone())
        };
        let hardware = beacon_hardware(previous.as_ref().and_then(|n| n.hardware.clone()), &peer);
        let suspended = previous.as_ref().is_some_and(|n| n.suspended);
        let connection_state = if suspended {
            ConnectionState::Disconnected
        } else if address_changed || previous.is_none() {
            ConnectionState::Connecting
        } else {
            previous.as_ref().map(|n| n.connection_state).unwrap_or(ConnectionState::Connecting)
        };
        let now = unix_now();

        let mut endpoints = previous.as_ref().map(|n| n.endpoints.clone()).unwrap_or_default();
        let ep_trust = if Self::is_routable_trust(trust) && !address_changed {
            EndpointTrust::Verified
        } else {
            EndpointTrust::Candidate
        };
        let persisted_roles = self.store.node_roles(&peer.node_id).unwrap_or_default();
        let persisted_settings = self.store.get_node_settings(&peer.node_id).unwrap_or_default();
        self.vram_broker
            .set_node_locked(peer.node_id, persisted_settings.lock_loaded_model);
        self.vram_broker
            .set_pinned_models(peer.node_id, persisted_settings.pinned_models.clone());
        let tailscale_ip = previous
            .as_ref()
            .and_then(|n| n.tailscale_ip.clone())
            .or_else(|| crate::discovery::is_tailscale_ip(peer.address).then(|| peer.address.to_string()));
        let roles = previous
            .as_ref()
            .map(|n| n.roles.clone())
            .filter(|r| !r.is_empty())
            .unwrap_or(persisted_roles);
        let draining = previous.as_ref().map_or(persisted_settings.draining, |n| n.draining);
        let mut temp_node = NodeInfo {
            node_id: peer.node_id,
            name: peer.name.clone(),
            address: peer.address,
            api_port: peer.api_port,
            os: previous
                .as_ref()
                .map(|n| n.os.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            arch: previous
                .as_ref()
                .map(|n| n.arch.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            trust,
            online: !suspended && connection_state == ConnectionState::Connected,
            last_seen: Instant::now(),
            last_heartbeat: previous.as_ref().map(|n| n.last_heartbeat).unwrap_or_else(Instant::now),
            hardware: hardware.clone(),
            link,
            rpc_port: peer.rpc_port,
            inference_port: peer.inference_port,
            roles,
            health_score: previous.as_ref().map(|n| n.health_score).unwrap_or(0.5),
            consecutive_failures: previous.as_ref().map(|n| n.consecutive_failures).unwrap_or(0),
            quarantined_until: previous.as_ref().and_then(|n| n.quarantined_until),
            pending_address: None,
            connection_state,
            suspended,
            hostname: previous.as_ref().map(|n| n.hostname.clone()).unwrap_or_default(),
            cpu_cores: previous.as_ref().and_then(|n| n.cpu_cores),
            last_seen_unix: now,
            last_heartbeat_unix: previous.as_ref().map(|n| n.last_heartbeat_unix).unwrap_or(0),
            last_error: if suspended {
                previous.as_ref().map(|n| n.last_error.clone()).unwrap_or_default()
            } else if address_changed {
                String::new()
            } else {
                previous.as_ref().map(|n| n.last_error.clone()).unwrap_or_default()
            },
            endpoints: std::mem::take(&mut endpoints),
            active_endpoint: previous
                .as_ref()
                .and_then(|n| n.active_endpoint)
                .filter(|_| !address_changed)
                .or(Some(observed_sa)),
            pinned_endpoint: previous
                .as_ref()
                .and_then(|n| n.pinned_endpoint)
                .or_else(|| Self::is_routable_trust(trust).then_some(observed_sa)),
            last_route_switch: previous.as_ref().and_then(|n| n.last_route_switch),
            availability: previous
                .as_ref()
                .map(|n| n.availability)
                .unwrap_or(PeerAvailability::Unknown),
            accepting_workloads: !draining && previous.as_ref().is_none_or(|n| n.accepting_workloads),
            tailscale_ip,
            tailscale_path: previous.as_ref().and_then(|n| n.tailscale_path.clone()),
            tailscale_rtt_ms: previous.as_ref().and_then(|n| n.tailscale_rtt_ms),
            pinned_models: previous
                .as_ref()
                .map(|n| n.pinned_models.clone())
                .unwrap_or(persisted_settings.pinned_models),
            lock_loaded_model: previous
                .as_ref()
                .map_or(persisted_settings.lock_loaded_model, |n| n.lock_loaded_model),
            draining,
            mcp_allowlist: previous
                .as_ref()
                .map(|n| n.mcp_allowlist.clone())
                .unwrap_or(persisted_settings.mcp_allowlist),
            mcp_denylist: previous
                .as_ref()
                .map(|n| n.mcp_denylist.clone())
                .unwrap_or(persisted_settings.mcp_denylist),
            max_concurrency: previous
                .as_ref()
                .and_then(|n| n.max_concurrency)
                .or(persisted_settings.max_concurrency),
            last_model_swap: previous.as_ref().and_then(|n| n.last_model_swap),
            circuit_open: previous.as_ref().is_some_and(|n| n.circuit_open),
            mcp_tools: previous
                .as_ref()
                .map(|n| n.mcp_tools.clone())
                .unwrap_or_default(),
            is_coordinator: previous.as_ref().is_some_and(|n| n.is_coordinator),
        };
        Self::upsert_endpoint_locked(
            &mut temp_node,
            &peer,
            ep_trust,
            self.route_policy.max_endpoints_per_peer,
        );
        temp_node.availability = Self::compute_availability(&temp_node);
        nodes.insert(peer.node_id, temp_node);
        drop(nodes);

        if is_new {
            info!(peer = %peer.node_id, addr = %peer.address, trust = ?trust, "peer discovered");
        }
        if let Some(hw) = hardware {
            self.telemetry.publish(hardware_sample(peer.node_id, hw, None));
        }

        // Publish the peer's inventory so its models are routable once trusted.
        let entries: Vec<crate::registry::ModelEntry> = peer
            .models
            .iter()
            .map(|id| {
                let mut entry = crate::registry::ModelEntry::new(id.clone(), id.clone());
                entry.host_node = Some(peer.node_id);
                if let Some(existing) = self.registry.read().unwrap().get(id) {
                    entry.roles = existing.roles.clone();
                }
                entry
            })
            .collect();
        self.registry.write().unwrap().replace_node_models(peer.node_id, entries);

        self.persist_seen_peer(&peer, trust);
        address_changed.then_some((peer.node_id, observed_sa))
    }

    fn upsert_endpoint_locked(
        node: &mut NodeInfo,
        peer: &PeerInfo,
        min_trust: EndpointTrust,
        max_endpoints: usize,
    ) {
        let sa = SocketAddr::new(peer.address, peer.api_port);
        if let Some(existing) = node.endpoints.iter_mut().find(|ep| ep.socket_addr() == sa) {
            existing.last_seen = Instant::now();
            existing.last_seen_unix = unix_now();
            existing.inference_port = peer.inference_port;
            existing.rpc_port = peer.rpc_port;
            if peer.interface.is_some() {
                existing.interface = peer.interface.clone();
            }
            if peer.network_type != NetworkType::Unknown {
                existing.network_type = peer.network_type;
            }
            existing.source = peer.source;
            if min_trust == EndpointTrust::Verified {
                existing.trust = EndpointTrust::Verified;
            }
            return;
        }
        if node.endpoints.len() >= max_endpoints {
            // Prefer evicting an unverified/non-active/non-pinned oldest endpoint.
            let victim_idx = node
                .endpoints
                .iter()
                .enumerate()
                .filter(|(_, ep)| {
                    Some(ep.socket_addr()) != node.active_endpoint
                        && Some(ep.socket_addr()) != node.pinned_endpoint
                })
                .min_by_key(|(_, ep)| (ep.trust == EndpointTrust::Verified, ep.last_seen))
                .map(|(idx, _)| idx);
            if let Some(idx) = victim_idx {
                node.endpoints.remove(idx);
            }
        }
        node.endpoints.push(PeerEndpoint::new(
            peer.address,
            peer.api_port,
            peer.inference_port,
            peer.rpc_port,
            peer.interface.clone(),
            peer.network_type,
            peer.source,
            min_trust,
        ));
    }

    fn recompute_route_locked(&self, node: &mut NodeInfo, pref: RoutePreference) {
        let now = Instant::now();
        let Some(sel) = select_best_route(
            &node.endpoints,
            node.active_endpoint,
            node.last_route_switch,
            pref,
            &self.route_policy,
            now,
        ) else {
            return;
        };
        if sel.switched {
            let prev = node.active_endpoint;
            node.active_endpoint = Some(sel.primary);
            node.last_route_switch = Some(now);
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == sel.primary) {
                if prev.is_some() && prev != Some(sel.primary) {
                    ep.flap_count = ep.flap_count.saturating_add(1);
                    ep.last_state_change = Some(now);
                }
                node.address = ep.address;
                node.api_port = ep.api_port;
                node.inference_port = ep.inference_port;
                node.rpc_port = ep.rpc_port;
                if ep.metrics.sample_count > 0 {
                    node.link = Some(link_result_from_metrics(node.node_id, ep.socket_addr(), &ep.metrics));
                }
            }
            if prev.is_some() && prev != Some(sel.primary) {
                info!(
                    node = %node.node_id,
                    from = ?prev,
                    to = %sel.primary,
                    reason = %sel.reason,
                    "switched peer active route"
                );
            }
        } else if let Some(ep) = node.endpoints.iter().find(|e| e.socket_addr() == sel.primary) {
            node.address = ep.address;
            node.api_port = ep.api_port;
            node.inference_port = ep.inference_port;
            node.rpc_port = ep.rpc_port;
            if ep.metrics.sample_count > 0 {
                node.link = Some(link_result_from_metrics(node.node_id, ep.socket_addr(), &ep.metrics));
            }
        }
    }

    pub(super) fn compute_availability(n: &NodeInfo) -> PeerAvailability {
        if n.suspended {
            return PeerAvailability::Unavailable;
        }
        if (n.draining || !n.accepting_workloads) && n.connection_state == ConnectionState::Connected {
            return PeerAvailability::NotAcceptingWorkloads;
        }
        if n.circuit_open {
            return PeerAvailability::Degraded;
        }
        match n.connection_state {
            ConnectionState::Unknown | ConnectionState::Connecting => PeerAvailability::Unknown,
            ConnectionState::Unavailable => PeerAvailability::Unavailable,
            ConnectionState::Reconnecting | ConnectionState::Disconnected => {
                PeerAvailability::TemporarilyUnreachable
            }
            ConnectionState::Connected => {
                if n.consecutive_failures > 0 {
                    return PeerAvailability::TemporarilyUnreachable;
                }
                let active_ep = n
                    .active_endpoint
                    .and_then(|addr| n.endpoints.iter().find(|ep| ep.socket_addr() == addr));
                if let Some(ep) = active_ep
                    && ep.metrics.sample_count > 0
                {
                    match ep.metrics.quality_tier {
                        LinkQualityTier::Poor => return PeerAvailability::Degraded,
                        LinkQualityTier::Fair if ep.metrics.packet_loss_ratio > 0.05 => {
                            return PeerAvailability::Degraded;
                        }
                        LinkQualityTier::Unavailable => {
                            return PeerAvailability::TemporarilyUnreachable;
                        }
                        _ => {}
                    }
                }
                if let (Some(pin), Some(act)) = (n.pinned_endpoint, n.active_endpoint)
                    && pin != act
                {
                    return PeerAvailability::FailoverActive;
                }
                PeerAvailability::Healthy
            }
        }
    }

    pub(super) fn persist_pin(&self, node_id: NodeId, address: IpAddr, api_port: u16, inference_port: u16) {
        if address.is_unspecified() || api_port == 0 {
            return;
        }
        if let Err(e) = self.store.set_pinned_endpoint(&node_id, address, api_port, inference_port) {
            warn!(error = %e, "failed to persist pinned peer address");
        }
    }

    /// Apply the address recorded from a beacon that did not match the pin.
    pub fn accept_pending_address(&self, node_id: NodeId) -> bool {
        let accepted = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return false;
            };
            let Some((address, api_port, inference_port)) = node.pending_address.take() else {
                return false;
            };
            let sa = SocketAddr::new(address, api_port);
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == sa) {
                ep.trust = EndpointTrust::Verified;
                ep.inference_port = inference_port;
            } else {
                let local_ifaces = enumerate_interfaces();
                let (iface, net_type) = classify_remote_ip(address, &local_ifaces);
                node.endpoints.push(PeerEndpoint::new(
                    address,
                    api_port,
                    inference_port,
                    node.rpc_port,
                    iface,
                    net_type,
                    DiscoverySource::Manual,
                    EndpointTrust::Verified,
                ));
            }
            node.address = address;
            node.api_port = api_port;
            node.inference_port = inference_port;
            node.active_endpoint = Some(sa);
            node.pinned_endpoint = Some(sa);
            node.link = None;
            node.connection_state = ConnectionState::Connecting;
            node.availability = PeerAvailability::Unknown;
            node.online = false;
            (address, api_port, inference_port)
        };
        self.persist_pin(node_id, accepted.0, accepted.1, accepted.2);
        let _ = self.store.upsert_peer_endpoint(
            &node_id,
            accepted.0,
            accepted.1,
            accepted.2,
            0,
            None,
                NetworkType::Unknown,
                true,
                None,
            );
        true
    }

    /// Register or promote a cryptographically verified endpoint on an existing peer.
    #[allow(clippy::too_many_arguments)]
    pub fn register_verified_endpoint(
        &self,
        node_id: NodeId,
        address: IpAddr,
        api_port: u16,
        inference_port: u16,
        rpc_port: u16,
        interface: Option<String>,
        network_type: NetworkType,
        source: DiscoverySource,
    ) -> bool {
        if address.is_unspecified() || api_port == 0 || !self.subnet_filter.allows_ip(address) {
            return false;
        }
        let sa = SocketAddr::new(address, api_port);
        let (iface, net_type) = if interface.is_some() || network_type != NetworkType::Unknown {
            (interface, network_type)
        } else {
            let local_ifaces = enumerate_interfaces();
            classify_remote_ip(address, &local_ifaces)
        };

        let updated = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return false;
            };
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == sa) {
                ep.trust = EndpointTrust::Verified;
                ep.last_seen = Instant::now();
                ep.last_seen_unix = unix_now();
                if inference_port != 0 {
                    ep.inference_port = inference_port;
                }
                if rpc_port != 0 {
                    ep.rpc_port = rpc_port;
                }
                if iface.is_some() {
                    ep.interface = iface.clone();
                }
                if net_type != NetworkType::Unknown {
                    ep.network_type = net_type;
                }
                ep.source = source;
            } else {
                if node.endpoints.len() >= self.route_policy.max_endpoints_per_peer {
                    let victim = node
                        .endpoints
                        .iter()
                        .enumerate()
                        .filter(|(_, ep)| {
                            Some(ep.socket_addr()) != node.active_endpoint
                                && Some(ep.socket_addr()) != node.pinned_endpoint
                        })
                        .min_by_key(|(_, ep)| (ep.trust == EndpointTrust::Verified, ep.last_seen))
                        .map(|(i, _)| i);
                    if let Some(i) = victim {
                        node.endpoints.remove(i);
                    }
                }
                node.endpoints.push(PeerEndpoint::new(
                    address,
                    api_port,
                    if inference_port == 0 { 1234 } else { inference_port },
                    rpc_port,
                    iface.clone(),
                    net_type,
                    source,
                    EndpointTrust::Verified,
                ));
            }
            if node
                .pending_address
                .is_some_and(|(pa, pp, _)| pa == address && pp == api_port)
            {
                node.pending_address = None;
            }
            if node.pinned_endpoint.is_none() {
                node.pinned_endpoint = Some(sa);
            }
            self.recompute_route_locked(node, RoutePreference::LowLatency);
            node.availability = Self::compute_availability(node);
            true
        };
        if updated {
            let _ = self.store.upsert_peer_endpoint(
                &node_id,
                address,
                api_port,
                if inference_port == 0 { 1234 } else { inference_port },
                rpc_port,
                iface.as_deref(),
                net_type,
                true,
                None,
            );
        }
        updated
    }

    /// Record a heartbeat/connectivity/probe observation for a specific endpoint
    /// and re-evaluate multi-path route selection.
    #[allow(clippy::too_many_arguments)]
    pub fn record_endpoint_observation(
        &self,
        node_id: NodeId,
        endpoint: SocketAddr,
        ok: bool,
        rtt_ms: Option<f32>,
        connect_ms: Option<f32>,
        heartbeat_ms: Option<f32>,
        bandwidth_mbps: Option<f32>,
        error: Option<String>,
    ) {
        let publish = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return;
            };
            let now = Instant::now();
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == endpoint) {
                ep.tracker
                    .record_sample(ok, rtt_ms, connect_ms, heartbeat_ms, bandwidth_mbps, error);
                ep.metrics = ep.tracker.metrics();
                if ok {
                    ep.last_seen = now;
                    ep.last_seen_unix = unix_now();
                    ep.clear_backoff();
                } else {
                    ep.record_backoff(now);
                }
            }
            self.recompute_route_locked(node, RoutePreference::LowLatency);
            node.availability = Self::compute_availability(node);
            node.hardware.clone().map(|hw| (hw, node.link.clone()))
        };
        if let Some((hw, link)) = publish {
            self.telemetry.publish(hardware_sample(node_id, hw, link.as_ref()));
        }
    }

    /// Record a full or lightweight TCP `LinkProbeResult` on a specific endpoint.
    pub fn record_endpoint_probe(&self, node_id: NodeId, endpoint: SocketAddr, result: LinkProbeResult) {
        let publish = {
            let mut nodes = self.nodes.write().unwrap();
            let Some(node) = nodes.get_mut(&node_id) else {
                return;
            };
            let now = Instant::now();
            if let Some(ep) = node.endpoints.iter_mut().find(|e| e.socket_addr() == endpoint) {
                ep.tracker.record_probe_result(&result);
                ep.metrics = ep.tracker.metrics();
                if result.bandwidth_mbps > 0.0 {
                    ep.last_bandwidth_probe = Some(now);
                }
                if result.error.is_none() {
                    ep.clear_backoff();
                } else {
                    ep.record_backoff(now);
                }
            }
            if node.active_endpoint == Some(endpoint) || node.active_endpoint.is_none() {
                node.link = Some(result);
            }
            self.recompute_route_locked(node, RoutePreference::LowLatency);
            node.availability = Self::compute_availability(node);
            node.hardware.clone().map(|hw| (hw, node.link.clone()))
        };
        if let Some((hw, link)) = publish {
            self.telemetry.publish(hardware_sample(node_id, hw, link.as_ref()));
        }
    }

    /// Return ordered `[primary, backup1, ...]` endpoints for `node_id` given a workload preference.
    pub fn select_endpoints_for(&self, node_id: &NodeId, pref: RoutePreference) -> Vec<PeerEndpoint> {
        let nodes = self.nodes.read().unwrap();
        let Some(node) = nodes.get(node_id) else {
            return Vec::new();
        };
        let now = Instant::now();
        if let Some(sel) = select_best_route(
            &node.endpoints,
            node.active_endpoint,
            node.last_route_switch,
            pref,
            &self.route_policy,
            now,
        ) {
            let mut ordered = Vec::with_capacity(1 + sel.backups.len());
            if let Some(primary) = node.endpoints.iter().find(|e| e.socket_addr() == sel.primary) {
                ordered.push(primary.clone());
            }
            for backup in sel.backups {
                if let Some(ep) = node.endpoints.iter().find(|e| e.socket_addr() == backup) {
                    ordered.push(ep.clone());
                }
            }
            return ordered;
        }
        node.endpoints.clone()
    }

    /// Remove stale candidate or long-unreachable secondary endpoints without
    /// deleting the active or pinned endpoint.
    pub fn prune_stale_endpoints(&self) {
        let timeout = self.route_policy.stale_endpoint_timeout;
        let mut to_remove: Vec<(NodeId, IpAddr, u16)> = Vec::new();
        {
            let mut nodes = self.nodes.write().unwrap();
            for (id, node) in nodes.iter_mut() {
                if *id == self.identity {
                    continue;
                }
                let active = node.active_endpoint;
                let pinned = node.pinned_endpoint;
                node.endpoints.retain(|ep| {
                    let sa = ep.socket_addr();
                    if Some(sa) == active || Some(sa) == pinned {
                        return true;
                    }
                    let stale = ep.last_seen.elapsed() > timeout
                        && (ep.trust == EndpointTrust::Candidate
                            || ep.metrics.quality_tier == LinkQualityTier::Unavailable);
                    if stale {
                        to_remove.push((*id, ep.address, ep.api_port));
                    }
                    !stale
                });
            }
        }
        for (id, addr, port) in to_remove {
            let _ = self.store.remove_peer_endpoint(&id, addr, port);
        }
    }

}

fn link_result_from_metrics(
    node_id: NodeId,
    endpoint: SocketAddr,
    m: &LinkMetrics,
) -> LinkProbeResult {
    LinkProbeResult {
        peer_node_id: node_id,
        latency_ms: m.rtt_ms.unwrap_or(0.0),
        bandwidth_mbps: m.throughput_mbps.unwrap_or(0.0),
        class: m.link_class,
        error: m.last_error.clone(),
        measured_at: m.last_measured_unix,
        endpoint: Some(endpoint),
        jitter_ms: m.jitter_ms,
        packet_loss_ratio: Some(m.packet_loss_ratio),
        connect_time_ms: m.connect_time_ms,
        quality_score: Some(m.quality_score),
        quality_tier: Some(m.quality_tier),
    }
}

/// Copy only the VRAM and vendor fields a beacon actually carries.
/// Utilization and temperature stay unset.
fn beacon_hardware(previous: Option<HardwareSnapshot>, peer: &PeerInfo) -> Option<HardwareSnapshot> {
    if peer.gpu_vendor.is_none() && peer.vram_total_bytes.is_none() && peer.vram_used_bytes.is_none() {
        return previous;
    }
    let mut hw = previous.unwrap_or_default();
    if hw.gpus.is_empty() {
        hw.gpus.push(GpuInfo::default());
    }
    let gpu = &mut hw.gpus[0];
    if let Some(vendor) = peer.gpu_vendor.as_deref() {
        gpu.vendor = match vendor.to_lowercase().as_str() {
            "nvidia" => GpuVendor::Nvidia,
            "amd" => GpuVendor::Amd,
            "intel" => GpuVendor::Intel,
            "apple" => GpuVendor::Apple,
            _ => GpuVendor::Unknown,
        };
    }
    if let Some(total) = peer.vram_total_bytes {
        gpu.vram_total_bytes = Some(total);
    }
    if let Some(used) = peer.vram_used_bytes {
        gpu.vram_used_bytes = Some(used);
    }
    Some(hw)
}

pub(super) fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub(super) fn host_name() -> String {
    hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .unwrap_or_default()
}

