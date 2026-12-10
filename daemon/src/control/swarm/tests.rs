use super::*;
use crate::discovery::{DiscoveryEvent, PeerInfo};
use crate::identity::{NodeId, TrustState};
use crate::link::{DiscoverySource, LinkProbeResult};
use crate::registry::ModelRegistry;
use crate::store::Store;
use std::net::IpAddr;
use std::sync::{Arc, RwLock};
use std::time::Instant;

    fn test_control() -> SwarmControl {
        let config = Config::default();
        let identity = NodeId::from_bytes([1u8; 32]);
        let scheduler = Arc::new(SchedulingEngine::new());
        let vram_broker = Arc::new(VramBroker::new(config.vram.clone()));
        let registry = Arc::new(RwLock::new(ModelRegistry::new()));
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Store::open(&dir.path().join("t.db")).unwrap());
        std::mem::forget(dir);
        SwarmControl::new(config, identity, scheduler, vram_broker, store, registry)
    }

    fn peer(id: u8) -> PeerInfo {
        PeerInfo {
            node_id: NodeId::from_bytes([id; 32]),
            name: "peer".into(),
            address: "10.0.0.2".parse().unwrap(),
            api_port: 8080,
            models: vec!["llama-3.1-8b".into()],
            gpu_vendor: Some("nvidia".into()),
            vram_total_bytes: Some(8_000_000_000),
            vram_used_bytes: Some(1_000_000_000),
            rpc_port: 0,
            inference_port: 1234,
            sig: format!("sig-{id}"),
            last_seen: Instant::now(),
            source: DiscoverySource::UdpBroadcast,
            interface: None,
            network_type: NetworkType::Ethernet,
        }
    }

    #[test]
    fn coordinator_role_updates_self_and_lists_conflicting_peers() {
        let c = test_control();
        c.register_self("self".into(), "linux".into(), "x86_64".into(), 8080);
        assert!(c.is_coordinator());

        let p = peer(2);
        let id = p.node_id;
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(p));
        c.set_trust(id, TrustState::Trusted);
        c.set_connection_state(id, ConnectionState::Connected);

        c.set_role(crate::control::role::NodeMode::Worker);
        assert!(!c.is_coordinator());
        assert!(!c.node_info(&c.identity()).unwrap().is_coordinator);

        c.set_role(crate::control::role::NodeMode::Coordinator);
        let status = crate::control::swarm_broker::NodeStatus {
            node_id: id.to_hex(),
            is_coordinator: true,
            ..Default::default()
        };
        c.apply_remote_status(id, &status);
        let peers = c.active_coordinators();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].node_id, id.to_hex());
        assert!(c.node_info(&c.identity()).unwrap().is_coordinator);
    }

    #[test]
    fn discovered_peer_is_not_schedulable_until_approved() {
        let c = test_control();
        c.register_self("self".into(), "linux".into(), "x86_64".into(), 8080);
        let p = peer(2);
        let id = p.node_id;
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(p));
        assert!(c.schedulable_nodes().is_empty());
        assert!(c.registry().read().unwrap().get("llama-3.1-8b").is_some());

        c.set_trust(id, TrustState::Trusted);
        assert!(c.schedulable_nodes().is_empty(), "trust alone is not a successful probe");
        c.set_connection_state(id, ConnectionState::Connected);
        let schedulable = c.schedulable_nodes();
        assert_eq!(schedulable[0].name, "peer");
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c.schedulable_nodes().len(), 1);
    }

    #[test]
    fn trust_decision_survives_a_new_control_instance() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        let config = Config::default();
        let c2 = SwarmControl::new(
            config,
            NodeId::from_bytes([1u8; 32]),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            Arc::clone(&c.store()),
            Arc::new(RwLock::new(ModelRegistry::new())),
        );
        c2.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c2.node_info(&id).unwrap().trust, TrustState::Trusted);
        assert!(c2.schedulable_nodes().is_empty());
        c2.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c2.schedulable_nodes().len(), 1);
    }

    #[test]
    fn revoked_peer_is_dropped_and_stays_dropped() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.schedulable_nodes().len(), 1);
        c.set_trust(id, TrustState::Revoked);
        assert!(c.schedulable_nodes().is_empty());
        let mut again = peer(2);
        again.sig = "sig-2-revoked".into();
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(again));
        assert!(c.node_info(&id).is_none());
        assert!(c.schedulable_nodes().is_empty());
    }

    #[test]
    fn failure_quarantines_node() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        for _ in 0..3 {
            c.record_failure(id);
        }
        assert!(c.node_info(&id).unwrap().is_quarantined());
        c.record_recovery(id);
        assert!(!c.node_info(&id).unwrap().is_quarantined());
    }

    #[test]
    fn trusted_self_is_not_schedulable_remote() {
        let c = test_control();
        assert!(c.schedulable_nodes().is_empty());
    }

    #[test]
    fn configured_trusted_nodes_are_recognised() {
        let mut config = Config::default();
        config.auth.trusted_nodes = vec![NodeId::from_bytes([7u8; 32]).to_hex()];
        let c = SwarmControl::new(
            config,
            NodeId::from_bytes([1u8; 32]),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            Arc::new(Store::open(&tempfile::tempdir().unwrap().path().join("t.db")).unwrap()),
            Arc::new(RwLock::new(ModelRegistry::new())),
        );
        assert!(c.is_trusted_node(&NodeId::from_bytes([7u8; 32])));
        assert!(!c.is_trusted_node(&NodeId::from_bytes([8u8; 32])));
    }

    #[test]
    fn rediscovery_keeps_a_probed_link_and_beacon_vram() {
        let c = test_control();
        let p = peer(2);
        let id = p.node_id;
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(p));
        let hw = c.node_info(&id).unwrap().hardware.unwrap();
        assert_eq!(hw.gpus[0].vram_total_bytes, Some(8_000_000_000));
        assert_eq!(hw.gpus[0].utilization_percent, None);
        assert_eq!(hw.gpus[0].temperature_c, None);
        assert_eq!(hw.gpus[0].fan_speed_percent, None);
        c.update_link(
            id,
            LinkProbeResult {
                peer_node_id: id,
                latency_ms: 1.5,
                bandwidth_mbps: 900.0,
                class: crate::hardware::traits::LinkClass::GigE,
                error: None,
                measured_at: 1,
                endpoint: None,
                jitter_ms: None,
                packet_loss_ratio: None,
                connect_time_ms: None,
                quality_score: None,
                quality_tier: None,
            },
        );
        let mut again = peer(2);
        again.sig = "sig-2-again".into();
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(again));
        let stored = c.node_info(&id).unwrap().link.unwrap();
        assert!((stored.latency_ms - 1.5).abs() < f32::EPSILON);
        assert_eq!(stored.class, crate::hardware::traits::LinkClass::GigE);
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Unknown);
    }

    #[test]
    fn replayed_beacon_does_not_move_a_trusted_peer() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        let mut moved = peer(2);
        moved.sig = "sig-2-moved".into();
        moved.address = "10.9.9.9".parse().unwrap();
        moved.api_port = 9090;
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(moved));
        let info = c.node_info(&id).unwrap();
        assert_eq!(info.address, "10.0.0.2".parse::<IpAddr>().unwrap());
        assert_eq!(info.api_port, 8080);
        assert_eq!(info.trust, TrustState::Trusted);
        assert_eq!(info.pending_address.map(|p| p.0), Some("10.9.9.9".parse().unwrap()));
        assert!(c.accept_pending_address(id));
        assert_eq!(c.node_info(&id).unwrap().address, "10.9.9.9".parse::<IpAddr>().unwrap());
        assert!(c.node_info(&id).unwrap().pending_address.is_none());
    }

    #[test]
    fn a_restart_keeps_the_pinned_address() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        let c2 = SwarmControl::new(
            Config::default(),
            NodeId::from_bytes([1u8; 32]),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            Arc::clone(&c.store()),
            Arc::new(RwLock::new(ModelRegistry::new())),
        );
        let mut moved = peer(2);
        moved.sig = "sig-2-after-restart".into();
        moved.address = "10.9.9.9".parse().unwrap();
        c2.handle_discovery_event(DiscoveryEvent::PeerDiscovered(moved));
        let info = c2.node_info(&id).unwrap();
        assert_eq!(info.address, "10.0.0.2".parse::<IpAddr>().unwrap());
        assert_eq!(info.trust, TrustState::Trusted);
        assert_eq!(info.pending_address.map(|p| p.0), Some("10.9.9.9".parse().unwrap()));
    }

    #[test]
    fn an_untrusted_peer_is_reloaded_after_restart() {
        let c = test_control();
        let id = NodeId::from_bytes([4u8; 32]);
        let mut seen = peer(4);
        seen.address = "10.1.1.4".parse().unwrap();
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(seen));
        let mut tailscale = peer(4);
        tailscale.sig = "sig-4-ts".into();
        tailscale.address = "100.64.0.4".parse().unwrap();
        tailscale.network_type = NetworkType::Virtual;
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(tailscale));
        let c2 = SwarmControl::new(
            Config::default(),
            NodeId::from_bytes([1u8; 32]),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            Arc::clone(&c.store()),
            Arc::new(RwLock::new(ModelRegistry::new())),
        );
        let info = c2.node_info(&id).unwrap();
        assert_eq!(info.trust, TrustState::Unknown);
        assert_eq!(info.connection_state, ConnectionState::Reconnecting);
        assert!(info.endpoints.len() >= 2, "saved LAN and Tailscale addresses");
        assert!(c2.reconnect_attempt(&id).is_some());
    }

    #[test]
    fn probe_misses_stay_connected_until_the_third() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_connection_state(id, ConnectionState::Connected);
        c.note_probe_failure(id, "miss");
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Connected));
        c.note_probe_failure(id, "miss");
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Connected));
        assert!(c.node_info(&id).unwrap().consecutive_failures < 3);
        c.note_probe_failure(id, "miss");
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Reconnecting));
        assert!(c.node_info(&id).is_some());
        assert!(c.schedulable_nodes().iter().all(|n| n.node_id != id));
    }

    #[test]
    fn an_untrusted_peer_can_still_change_address() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        let mut moved = peer(2);
        moved.sig = "sig-2-new-address".into();
        moved.address = "10.9.9.9".parse().unwrap();
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(moved));
        assert_eq!(c.node_info(&id).unwrap().address, "10.9.9.9".parse::<IpAddr>().unwrap());
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Unknown);
    }

    #[test]
    fn reciprocal_trust_pairs_and_discovery_never_does() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Unknown);
        c.note_reciprocal_trust(id, true);
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Unknown);
        c.set_trust(id, TrustState::Trusted);
        c.note_reciprocal_trust(id, true);
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Paired);
        c.note_reciprocal_trust(id, false);
        assert_eq!(c.node_info(&id).unwrap().trust, TrustState::Trusted);
        c.set_trust(id, TrustState::Revoked);
        c.note_reciprocal_trust(id, true);
        assert!(c.node_info(&id).is_none() || c.node_info(&id).unwrap().trust == TrustState::Revoked);
    }

    #[test]
    fn discovery_timeout_marks_the_peer_unavailable() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.handle_discovery_event(DiscoveryEvent::PeerLost(id));
        let info = c.node_info(&id).unwrap();
        assert!(!info.online);
        assert_eq!(info.connection_state, ConnectionState::Reconnecting);
        assert!(!info.last_error.is_empty());
        assert!(c.schedulable_nodes().is_empty());
    }

    #[test]
    fn discovery_timeout_keeps_peer_online_when_tcp_heartbeat_is_recent() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.heartbeat(id);
        c.set_connection_state(id, ConnectionState::Connected);
        c.handle_discovery_event(DiscoveryEvent::PeerLost(id));
        let info = c.node_info(&id).unwrap();
        assert!(info.online);
        assert_eq!(info.connection_state, ConnectionState::Connected);
        assert_eq!(c.schedulable_nodes().len(), 1);
    }

    #[test]
    fn operator_disconnect_stays_down_until_reconnect() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.schedulable_nodes().len(), 1);
        assert!(c.suspend(id));
        c.set_connection_state(id, ConnectionState::Connected);
        assert!(c.schedulable_nodes().is_empty());
        assert!(c.prepare_reconnect(id));
        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.schedulable_nodes().len(), 1);
    }

    #[test]
    fn connection_state_defaults_and_updates() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Connecting));

        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Connected));

        c.set_connection_state(id, ConnectionState::Unavailable);
        assert_eq!(c.connection_state(&id), Some(ConnectionState::Unavailable));

        assert_eq!(c.connection_state(&NodeId::from_bytes([99u8; 32])), None);
    }

    #[test]
    fn remove_node_drops_memory_and_persistence() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.store().set_pinned_endpoint(&id, "10.0.0.2".parse().unwrap(), 8080, 1234).unwrap();

        assert!(c.node_info(&id).is_some());
        assert!(c.remove_node(id));
        assert!(c.node_info(&id).is_none());
        assert!(!c.remove_node(id), "second removal returns false");
    }

    #[test]
    fn cannot_remove_self() {
        let c = test_control();
        assert!(!c.remove_node(c.identity));
    }

    #[test]
    fn heartbeat_does_not_resurrect_suspended_peer() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.set_connection_state(id, ConnectionState::Connected);
        assert!(c.suspend(id));
        c.heartbeat(id);
        let info = c.node_info(&id).unwrap();
        assert!(info.suspended);
        assert!(!info.online);
        assert_eq!(info.connection_state, ConnectionState::Disconnected);
    }

    #[test]
    fn remote_status_false_draining_does_not_clear_coordinator_drain() {
        let c = test_control();
        let id = NodeId::from_bytes([2u8; 32]);
        c.handle_discovery_event(DiscoveryEvent::PeerDiscovered(peer(2)));
        c.set_trust(id, TrustState::Trusted);
        c.set_connection_state(id, ConnectionState::Connected);
        assert_eq!(c.set_draining(id, true), Some(true));

        let status = crate::control::swarm_broker::NodeStatus {
            node_id: id.to_hex(),
            draining: false,
            ..Default::default()
        };
        c.apply_remote_status(id, &status);

        let info = c.node_info(&id).unwrap();
        assert!(info.draining);
        assert!(!info.accepting_workloads);
        assert!(!c.execution_ready(&id));
    }
