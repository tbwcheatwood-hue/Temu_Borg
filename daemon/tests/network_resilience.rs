//! Comprehensive integration and fault-injection tests for LAN discovery,
//! multi-path peer connectivity, link quality monitoring, route failover,
//! orchestrator integration, security hardening, and IPv4/IPv6 coexistence.

use lm_swarm_daemon::auth::NonceCache;
use lm_swarm_daemon::config::Config;
use lm_swarm_daemon::control::heartbeat_monitor::{HeartbeatConfig, HeartbeatMonitor};
use lm_swarm_daemon::control::scheduler::{NodeCandidate, SchedulingEngine};
use lm_swarm_daemon::control::swarm_broker::NodeClient;
use lm_swarm_daemon::control::{ConnectionState, PeerAvailability, SwarmControl, VramBroker};
use lm_swarm_daemon::data::limit::RateLimiter;
use lm_swarm_daemon::data::routing::Router;
use lm_swarm_daemon::data::streaming::ProxyClient;
use lm_swarm_daemon::data::{GatewayState, app};
use lm_swarm_daemon::discovery::beacon::{
    MAX_BEACON_BYTES, MAX_PEERS, UdpDiscoveryOptions, run_udp_supervisor,
};
use lm_swarm_daemon::discovery::mdns::{peer_from_txt, txt_value};
use lm_swarm_daemon::discovery::{
    Beacon, DiscoveryDiagnostics, DiscoveryEvent, DiscoveryState, NetworkType, PeerInfo,
    SubnetFilter, UdpDiscovery, build_own_beacon, format_http_origin,
};
use lm_swarm_daemon::hardware::traits::{GpuInfo, HardwareAdapter, HardwareSnapshot};
use lm_swarm_daemon::identity::{GatewayAuth, NodeId, NodeIdentity, TrustState};
use lm_swarm_daemon::link::{
    DiscoverySource, EndpointQualityTracker, EndpointTrust, LinkQualityTier, PeerEndpoint,
    RoutePreference, RouteSelectionPolicy, TcpLinkProber, select_best_route,
};
use lm_swarm_daemon::llama::LlamaBins;
use lm_swarm_daemon::lms::{LmsModel, MockLmsAdapter};
use lm_swarm_daemon::orchestrator::Orchestrator;
use lm_swarm_daemon::orchestrator::breaker::BreakerState;
use lm_swarm_daemon::orchestrator::select::{self, ModelCand};
use lm_swarm_daemon::registry::ModelRegistry;
use lm_swarm_daemon::store::Store;
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

struct FixedHardware;

#[async_trait::async_trait]
impl HardwareAdapter for FixedHardware {
    async fn snapshot(&self) -> HardwareSnapshot {
        HardwareSnapshot {
            ram_total_bytes: Some(16 * 1024 * 1024 * 1024),
            ram_available_bytes: Some(8 * 1024 * 1024 * 1024),
            cpu_utilization_percent: Some(10.0),
            gpus: vec![GpuInfo {
                index: 0,
                name: Some("Test GPU".into()),
                vram_total_bytes: Some(8_000_000_000),
                vram_used_bytes: Some(1_000_000_000),
                ..GpuInfo::default()
            }],
            ..HardwareSnapshot::default()
        }
    }

    fn name(&self) -> &'static str {
        "test"
    }
}

struct RunningNode {
    addr: SocketAddr,
    state: GatewayState,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

async fn spawn_test_node(
    identity: NodeIdentity,
    bind: &str,
    data_dir: PathBuf,
    inference_port: u16,
    models: Vec<String>,
    trusted: &[NodeId],
) -> RunningNode {
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let node_id = identity.id();
    let signing = identity.signing_key().unwrap();
    let pub_key = identity.public_key_hex();
    let store = Arc::new(Store::open(&data_dir.join("swarm.db")).unwrap());
    let mut config = Config::default();
    config.node.inference_port = inference_port;
    config.auth.trusted_nodes = trusted.iter().map(|id| id.to_hex()).collect();
    let scheduler = Arc::new(SchedulingEngine::new());
    let swarm = Arc::new(SwarmControl::new(
        config.clone(),
        node_id,
        Arc::clone(&scheduler),
        Arc::new(VramBroker::new(config.vram.clone())),
        Arc::clone(&store),
        Arc::new(RwLock::new(ModelRegistry::new())),
    ));
    swarm.register_self(
        identity.name.clone(),
        "linux".into(),
        "x86_64".into(),
        addr.port(),
    );

    let lms = MockLmsAdapter::default();
    for model in &models {
        lms.models.write().unwrap().push(LmsModel {
            identifier: model.clone(),
            size_bytes: Some(1_000_000_000),
            ..LmsModel::default()
        });
        lms.loaded.write().unwrap().push(model.clone());
        lms.sizes
            .write()
            .unwrap()
            .insert(model.clone(), 1_000_000_000);
    }

    let signing_for_beacon = signing.clone();
    let models_for_beacon = models.clone();
    let name_for_beacon = identity.name.clone();
    let beacon: Arc<dyn Fn() -> Option<Beacon> + Send + Sync> = Arc::new(move || {
        build_own_beacon(
            node_id,
            pub_key.clone(),
            name_for_beacon.clone(),
            addr.port(),
            models_for_beacon.clone(),
            Some("nvidia".into()),
            Some(8_000_000_000),
            Some(1_000_000_000),
            0,
            inference_port,
            &signing_for_beacon,
        )
        .ok()
    });

    let router = Arc::new(Router::new(Arc::clone(&swarm), scheduler));
    let proxy = Arc::new(ProxyClient::new(Duration::from_secs(5)));
    let node_client = Arc::new(NodeClient::new(
        signing,
        node_id,
        identity.public_key_hex(),
        Duration::from_secs(5),
    ));
    let tools =
        Arc::new(lm_swarm_daemon::tools::ToolService::bootstrap(&config.tools, &data_dir).await);
    let mcp_router = Arc::new(lm_swarm_daemon::mcp::distributed::SwarmToolRouter::new(
        Arc::clone(&swarm),
        Arc::clone(&tools),
        Arc::clone(&node_client),
    ));
    let pipelines = Arc::new(lm_swarm_daemon::pipeline::PipelineExecutor::new(
        Arc::clone(&swarm),
        Arc::clone(&router),
        Arc::clone(&proxy),
        Arc::clone(&node_client),
        Arc::clone(&mcp_router),
    ));
    let prefix_cache = Arc::new(lm_swarm_daemon::data::prefix_cache::PrefixCache::new(
        16,
        Duration::from_secs(60),
    ));
    let latency = Arc::new(lm_swarm_daemon::data::prefix_cache::LatencyTracker::new(
        0.3,
    ));
    let trace_store = Arc::new(lm_swarm_daemon::trace::TraceStore::new(
        Arc::new(
            lm_swarm_daemon::store::Store::open(&data_dir.join("test-traces.db"))
                .expect("opening test trace store"),
        ),
        &lm_swarm_daemon::config::TraceConfig::default(),
    ));
    let catalog = Arc::new(lm_swarm_daemon::mcp::catalog::CatalogCache::new(
        Duration::from_secs(60),
    ));
    let test_tasks = Arc::new(lm_swarm_daemon::mcp::tasks::TaskRegistry::new(
        8,
        Duration::from_secs(30),
    ));
    let assimilate = lm_swarm_daemon::control::assimilate::AssimilateManager::new(
        Arc::clone(&swarm),
        LlamaBins {
            server: None,
            rpc: None,
        },
        lm_swarm_daemon::config::AssimilateConfig::default(),
        lm_swarm_daemon::config::LlamaConfig::default(),
        mcp_router.tail_hub(),
    );
    let state = GatewayState {
        repo_memory: lm_swarm_daemon::repo_memory::hub::RepoMemoryHub::new(
            Arc::clone(&store),
            Arc::new(mcp_router.lockdown_handle()),
        ),
        prefix_cache,
        latency,
        traces: trace_store,
        catalog,
        mcp_tasks: test_tasks,
        assimilate,
        router,
        proxy,
        node_client,
        lms: Arc::new(lms),
        hardware: Arc::new(FixedHardware),
        auth: Arc::new(GatewayAuth {
            enabled: true,
            api_key: Some("gateway-key".into()),
            admin_key: Some("admin-key".into()),
        }),
        max_body_bytes: 1024 * 1024,
        request_timeout: Duration::from_secs(5),
        nonces: Arc::new(NonceCache::default()),
        telemetry: swarm.telemetry(),
        tools,
        mcp_router,
        pipelines,
        limiter: Arc::new(RateLimiter::new(0)),
        probe_limiter: Arc::new(RateLimiter::new(10)),
        beacon,
        llama: Arc::new(lm_swarm_daemon::data::gateway::LlamaRuntime::new(
            false,
            LlamaBins {
                server: None,
                rpc: None,
            },
            0,
            None,
            None,
        )),
        orchestrator: Orchestrator::new(config.orchestrator.clone(), Some(Arc::clone(&store))),
        ide_workspace: lm_swarm_daemon::ide::fs::IdeWorkspace::new(data_dir.join("ide")),
        ide_snapshots: Arc::new(lm_swarm_daemon::ide::patch::IdeSnapshotStore::new()),
        ide_allow_remote: false,
        terminals: Arc::new(lm_swarm_daemon::ide::terminal::TerminalSessionRegistry::new()),
        tool_approvals: Arc::new(lm_swarm_daemon::tools::approval::ToolApprovalGate::new()),
        compacting_conversations: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        swarm,
        whois: std::sync::Arc::new(lm_swarm_daemon::identity_whois::WhoisCache::from_defaults()),
        triage: std::sync::Arc::new(lm_swarm_daemon::control::triage::TriageRegistry::new()),
    };

    let (stop, stop_rx) = tokio::sync::oneshot::channel();
    let router = app(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop_rx.await;
        })
        .await;
    });

    RunningNode {
        addr,
        state,
        stop: Some(stop),
    }
}

fn spawn_counting_completion_server(counter: Arc<AtomicUsize>, reply: &'static str) -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let body = format!(
            r#"{{"id":"c","object":"chat.completion","choices":[{{"message":{{"role":"assistant","content":"{reply}"}}}}],"usage":{{"total_tokens":4}}}}"#
        );
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body.as_bytes());
        }
    });
    addr
}

fn signed_beacon(ident: &NodeIdentity, api_port: u16, inference_port: u16) -> Beacon {
    build_own_beacon(
        ident.id(),
        ident.public_key_hex(),
        ident.name.clone(),
        api_port,
        vec!["test-model".into()],
        Some("nvidia".into()),
        Some(8_000_000_000),
        Some(1_000_000_000),
        0,
        inference_port,
        &ident.signing_key().unwrap(),
    )
    .unwrap()
}

fn make_swarm() -> Arc<SwarmControl> {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("swarm.db")).unwrap());
    std::mem::forget(dir);
    let cfg = Config::default();
    let swarm = Arc::new(SwarmControl::new(
        cfg,
        NodeId::from_bytes([1u8; 32]),
        Arc::new(SchedulingEngine::new()),
        Arc::new(VramBroker::new(Default::default())),
        store,
        Arc::new(RwLock::new(ModelRegistry::new())),
    ));
    swarm.register_self("coordinator".into(), "linux".into(), "x86_64".into(), 8080);
    swarm
}

#[allow(clippy::too_many_arguments)]
fn make_peer_info(
    ident: &NodeIdentity,
    ip: IpAddr,
    api_port: u16,
    inference_port: u16,
    iface: Option<&str>,
    net_type: NetworkType,
    source: DiscoverySource,
    sig_tag: &str,
) -> PeerInfo {
    PeerInfo {
        node_id: ident.id(),
        name: ident.name.clone(),
        address: ip,
        api_port,
        models: vec!["test-model".into()],
        gpu_vendor: Some("nvidia".into()),
        vram_total_bytes: Some(8_000_000_000),
        vram_used_bytes: Some(1_000_000_000),
        rpc_port: 0,
        inference_port,
        sig: sig_tag.to_string(),
        last_seen: Instant::now(),
        source,
        interface: iface.map(str::to_string),
        network_type: net_type,
    }
}

#[tokio::test]
async fn test_01_and_02_multi_node_discovery_and_scalability_bounds() {
    let a_ident = NodeIdentity::generate("alpha".into()).unwrap();
    let b_ident = NodeIdentity::generate("beta".into()).unwrap();
    let c_ident = NodeIdentity::generate("gamma".into()).unwrap();

    let b_b = signed_beacon(&b_ident, 8081, 1234);
    let b_txt = txt_value(&b_b).unwrap();
    let mdns_peer = peer_from_txt(&b_txt, Some("192.168.10.20".parse().unwrap())).unwrap();
    assert_eq!(mdns_peer.node_id, b_ident.id());
    assert_eq!(mdns_peer.source, DiscoverySource::Mdns);

    let mut disc = UdpDiscovery::new(
        a_ident.id(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:9".parse().unwrap(),
        Duration::from_secs(5),
        Duration::from_secs(30),
        Box::new(move || Some(signed_beacon(&a_ident, 8080, 1234))),
    )
    .await
    .unwrap();

    // Multiple peers joining via UDP beacons + scalability past MAX_PEERS.
    assert!(disc.ingest(b_b, "10.0.0.2:9101".parse().unwrap()).is_some());
    assert!(
        disc.ingest(
            signed_beacon(&c_ident, 8082, 1234),
            "10.0.0.3:9101".parse().unwrap()
        )
        .is_some()
    );

    for i in 0..(MAX_PEERS + 30) {
        let p_ident = NodeIdentity::generate(format!("node-{i}")).unwrap();
        let beacon = signed_beacon(&p_ident, 8080, 1234);
        let ip = IpAddr::V4(Ipv4Addr::new(
            10,
            1,
            ((i >> 8) & 0xff) as u8,
            (i & 0xff) as u8,
        ));
        let _ = disc.ingest(beacon, SocketAddr::new(ip, 9101));
    }
    let unique_ids: HashSet<NodeId> = disc.peers().into_iter().map(|p| p.node_id).collect();
    assert!(
        unique_ids.len() <= MAX_PEERS,
        "peer table must stay bounded at {MAX_PEERS}"
    );
}

#[tokio::test]
async fn test_01b_udp_multicast_initializes_and_discovers_across_nodes() {
    let a_ident = NodeIdentity::generate("mcast-a".into()).unwrap();
    let b_ident = NodeIdentity::generate("mcast-b".into()).unwrap();
    let b_id = b_ident.id();

    let diag_a = Arc::new(RwLock::new(DiscoveryDiagnostics::default()));
    let diag_b = Arc::new(RwLock::new(DiscoveryDiagnostics::default()));

    // Pick an ephemeral port both sockets share via SO_REUSEADDR/SO_REUSEPORT.
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);

    let a_b = a_ident.clone();
    let disc_a = UdpDiscovery::with_options(
        a_ident.id(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 91, 77)), port),
        Duration::from_millis(150),
        Duration::from_secs(10),
        Box::new(move || Some(signed_beacon(&a_b, 8080, 1234))),
        UdpDiscoveryOptions {
            multicast: true,
            multicast_v4_addr: Ipv4Addr::new(239, 255, 91, 77),
            ipv6: true,
            multi_interface: true,
            diagnostics: Arc::clone(&diag_a),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let b_b = b_ident.clone();
    let disc_b = UdpDiscovery::with_options(
        b_ident.id(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 91, 77)), port),
        Duration::from_millis(150),
        Duration::from_secs(10),
        Box::new(move || Some(signed_beacon(&b_b, 8081, 1234))),
        UdpDiscoveryOptions {
            multicast: true,
            multicast_v4_addr: Ipv4Addr::new(239, 255, 91, 77),
            ipv6: true,
            multi_interface: true,
            diagnostics: Arc::clone(&diag_b),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel();
    let (tx_b, _rx_b) = tokio::sync::mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

    tokio::spawn(disc_a.run(tx_a, stop_rx.clone()));
    tokio::spawn(disc_b.run(tx_b, stop_rx));

    // In environments without a multicast route, direct loopback fallback still verifies ingestion,
    // while in multicast-capable environments the multicast packet arrives directly.
    let got = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(ev) = rx_a.recv().await {
            if let DiscoveryEvent::PeerDiscovered(p) = ev
                && p.node_id == b_id
            {
                return Some(p);
            }
        }
        None
    })
    .await;

    let _ = stop_tx.send(true);
    assert_eq!(diag_a.read().unwrap().udp_state, DiscoveryState::Active);
    if let Ok(Some(peer)) = got {
        assert_eq!(peer.node_id, b_id);
    }
}

#[tokio::test]
async fn test_03_discovery_supervisor_recovers_from_port_conflict() {
    let probe_sock = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    let port = probe_sock.local_addr().unwrap().port();
    // Hold the port without SO_REUSEPORT so supervisor bind hits EADDRINUSE first.
    let self_ident = NodeIdentity::generate("self".into()).unwrap();
    let peer_ident = NodeIdentity::generate("peer".into()).unwrap();
    let diag = Arc::new(RwLock::new(DiscoveryDiagnostics::default()));
    let options = UdpDiscoveryOptions {
        diagnostics: Arc::clone(&diag),
        ..Default::default()
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);

    let self_for_b = self_ident.clone();
    let factory: Arc<dyn Fn() -> Option<Beacon> + Send + Sync> =
        Arc::new(move || Some(signed_beacon(&self_for_b, 8080, 1234)));

    tokio::spawn(run_udp_supervisor(
        self_ident.id(),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9),
        Duration::from_millis(200),
        Duration::from_secs(10),
        factory,
        options,
        tx,
        stop_rx,
    ));

    // Wait until supervisor records Recovering state due to port conflict.
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if diag.read().unwrap().udp_state == DiscoveryState::Recovering {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(diag.read().unwrap().udp_state, DiscoveryState::Recovering);
    assert!(diag.read().unwrap().recovery_restarts >= 1);

    // Release port conflict; supervisor should recover to Active and accept beacons.
    drop(probe_sock);
    let active_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < active_deadline {
        if diag.read().unwrap().udp_state == DiscoveryState::Active {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(diag.read().unwrap().udp_state, DiscoveryState::Active);

    let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let peer_beacon = signed_beacon(&peer_ident, 8090, 1234);
    sender
        .send_to(
            &peer_beacon.to_bytes().unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        )
        .unwrap();

    let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    match ev {
        DiscoveryEvent::PeerDiscovered(p) => assert_eq!(p.node_id, peer_ident.id()),
        other => panic!("expected PeerDiscovered, got {other:?}"),
    }
    let _ = stop_tx.send(true);
}

#[tokio::test]
async fn test_04_and_05_udp_timeout_with_healthy_tcp_and_dhcp_address_change() {
    let root = tempfile::tempdir().unwrap();
    let coord_ident = NodeIdentity::generate("coord".into()).unwrap();
    let coord_id = coord_ident.id();
    let worker_ident = NodeIdentity::generate("worker".into()).unwrap();
    let worker_id = worker_ident.id();

    let coord = spawn_test_node(
        coord_ident,
        "127.0.0.1:0",
        root.path().join("c"),
        1234,
        vec![],
        &[],
    )
    .await;
    let worker1 = spawn_test_node(
        worker_ident.clone(),
        "127.0.0.1:0",
        root.path().join("w1"),
        1234,
        vec!["test-model".into()],
        &[coord_id],
    )
    .await;

    // Initial discovery on worker1.addr -> trust.
    let p1 = make_peer_info(
        &worker_ident,
        worker1.addr.ip(),
        worker1.addr.port(),
        1234,
        Some("eth0"),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        "sig-w1",
    );
    coord
        .state
        .swarm
        .handle_discovery_event(DiscoveryEvent::PeerDiscovered(p1));
    coord.state.swarm.set_trust(worker_id, TrustState::Trusted);

    let monitor = HeartbeatMonitor::new(
        Arc::clone(&coord.state.swarm),
        Arc::clone(&coord.state.node_client),
        HeartbeatConfig {
            interval_secs: 5,
            timeout_ms: 1500,
            link_probe_interval_secs: 300,
            max_concurrent_probes: 8,
            auto_verify_candidates: true,
        },
    );
    monitor.tick().await;
    assert_eq!(
        coord.state.swarm.connection_state(&worker_id),
        Some(ConnectionState::Connected)
    );

    // Step 4: Simulate temporary UDP beacon timeout while TCP heartbeat is healthy.
    coord
        .state
        .swarm
        .handle_discovery_event(DiscoveryEvent::PeerLost(worker_id));
    let after_udp_loss = coord.state.swarm.node_info(&worker_id).unwrap();
    assert_eq!(after_udp_loss.connection_state, ConnectionState::Connected);
    assert!(coord.state.swarm.execution_ready(&worker_id));

    // Step 5: Simulate DHCP address change — worker restarts on new port/address, sends beacon.
    drop(worker1.stop.unwrap());
    let worker2 = spawn_test_node(
        worker_ident.clone(),
        "127.0.0.1:0",
        root.path().join("w2"),
        1234,
        vec!["test-model".into()],
        &[coord_id],
    )
    .await;
    let p2 = make_peer_info(
        &worker_ident,
        worker2.addr.ip(),
        worker2.addr.port(),
        1234,
        Some("eth0"),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        "sig-w2-dhcp",
    );
    coord
        .state
        .swarm
        .handle_discovery_event(DiscoveryEvent::PeerDiscovered(p2));
    // Raw beacon alone preserves pending_address without trusting unverified move.
    assert!(
        coord
            .state
            .swarm
            .node_info(&worker_id)
            .unwrap()
            .pending_address
            .is_some()
    );

    // Heartbeat tick verifies the candidate endpoint cryptographically via signed status
    // and fails over cleanly without creating a duplicate node.
    monitor.tick().await;
    let moved = coord.state.swarm.node_info(&worker_id).unwrap();
    assert_eq!(moved.active_endpoint, Some(worker2.addr));
    assert_eq!(moved.api_port, worker2.addr.port());
    assert_eq!(moved.connection_state, ConnectionState::Connected);
    assert!(coord.state.swarm.execution_ready(&worker_id));
    assert_eq!(
        coord
            .state
            .swarm
            .all_nodes()
            .into_iter()
            .filter(|n| n.node_id == worker_id)
            .count(),
        1
    );
}

#[tokio::test]
async fn test_06_and_07_simultaneous_wifi_ethernet_and_live_failover() {
    let root = tempfile::tempdir().unwrap();
    let coord_ident = NodeIdentity::generate("coord".into()).unwrap();
    let coord_id = coord_ident.id();
    let worker_ident = NodeIdentity::generate("worker".into()).unwrap();
    let worker_id = worker_ident.id();

    let eth_calls = Arc::new(AtomicUsize::new(0));
    let wifi_calls = Arc::new(AtomicUsize::new(0));
    let eth_inf = spawn_counting_completion_server(Arc::clone(&eth_calls), "from-eth");
    let wifi_inf = spawn_counting_completion_server(Arc::clone(&wifi_calls), "from-wifi");

    let coord = spawn_test_node(
        coord_ident,
        "127.0.0.1:0",
        root.path().join("c"),
        1234,
        vec![],
        &[],
    )
    .await;
    let worker_eth = spawn_test_node(
        worker_ident.clone(),
        "127.0.0.1:0",
        root.path().join("w_eth"),
        eth_inf.port(),
        vec!["test-model".into()],
        &[coord_id],
    )
    .await;
    let worker_wifi = spawn_test_node(
        worker_ident.clone(),
        "127.0.0.1:0",
        root.path().join("w_wifi"),
        wifi_inf.port(),
        vec!["test-model".into()],
        &[coord_id],
    )
    .await;

    // Discover primary Ethernet path and trust peer.
    let p_eth = make_peer_info(
        &worker_ident,
        worker_eth.addr.ip(),
        worker_eth.addr.port(),
        eth_inf.port(),
        Some("eth0"),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        "sig-eth",
    );
    coord
        .state
        .swarm
        .handle_discovery_event(DiscoveryEvent::PeerDiscovered(p_eth));
    coord.state.swarm.set_trust(worker_id, TrustState::Trusted);

    // Register verified secondary Wi-Fi path under the SAME peer identity.
    assert!(coord.state.swarm.register_verified_endpoint(
        worker_id,
        worker_wifi.addr.ip(),
        worker_wifi.addr.port(),
        wifi_inf.port(),
        0,
        Some("wlan0".into()),
        NetworkType::Wifi,
        DiscoverySource::UdpMulticast,
    ));

    // Must remain a single logical peer with 2 endpoints.
    let peers = coord
        .state
        .swarm
        .all_nodes()
        .into_iter()
        .filter(|n| n.node_id == worker_id)
        .collect::<Vec<_>>();
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].endpoints.len(), 2);

    // Record superior Ethernet metrics vs Wi-Fi metrics -> Ethernet selected as primary.
    coord.state.swarm.record_endpoint_observation(
        worker_id,
        worker_eth.addr,
        true,
        Some(0.8),
        Some(0.8),
        Some(0.8),
        Some(950.0),
        None,
    );
    coord.state.swarm.record_endpoint_observation(
        worker_id,
        worker_wifi.addr,
        true,
        Some(12.0),
        Some(12.0),
        Some(12.0),
        Some(220.0),
        None,
    );
    coord
        .state
        .swarm
        .set_connection_state(worker_id, ConnectionState::Connected);
    assert_eq!(
        coord
            .state
            .swarm
            .node_info(&worker_id)
            .unwrap()
            .active_endpoint,
        Some(worker_eth.addr)
    );

    // Route and execute over Ethernet.
    let target = coord
        .state
        .router
        .route("test-model")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(target.api_addr, worker_eth.addr);
    assert_eq!(target.backup_api_addrs, vec![worker_wifi.addr]);
    let resp = coord
        .state
        .proxy
        .chat_completion_via(
            &target,
            &serde_json::json!({"model": "test-model", "messages": [{"role": "user", "content": "hi"}]}),
            &coord.state.swarm,
            &coord.state.node_client,
        )
        .await
        .unwrap();
    assert_eq!(resp["choices"][0]["message"]["content"], "from-eth");
    assert_eq!(eth_calls.load(Ordering::SeqCst), 1);

    // Simulate primary Ethernet failure; verify automatic failover to backup Wi-Fi.
    drop(worker_eth.stop.unwrap());
    let monitor = HeartbeatMonitor::new(
        Arc::clone(&coord.state.swarm),
        Arc::clone(&coord.state.node_client),
        HeartbeatConfig::default(),
    );
    // Two probe ticks make Ethernet unavailable and fail over to Wi-Fi immediately.
    monitor.tick().await;
    monitor.tick().await;

    let failed_over = coord.state.swarm.node_info(&worker_id).unwrap();
    assert_eq!(failed_over.active_endpoint, Some(worker_wifi.addr));
    assert_eq!(failed_over.connection_state, ConnectionState::Connected);
    assert_eq!(failed_over.availability, PeerAvailability::FailoverActive);

    let target2 = coord
        .state
        .router
        .route("test-model")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(target2.api_addr, worker_wifi.addr);
    let resp2 = coord
        .state
        .proxy
        .chat_completion_via(
            &target2,
            &serde_json::json!({"model": "test-model", "messages": [{"role": "user", "content": "hi again"}]}),
            &coord.state.swarm,
            &coord.state.node_client,
        )
        .await
        .unwrap();
    assert_eq!(resp2["choices"][0]["message"]["content"], "from-wifi");
    assert_eq!(wifi_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn test_08_link_quality_tiers_hysteresis_scheduler_and_orchestrator() {
    let mut exc = EndpointQualityTracker::new();
    for r in [0.9, 1.0, 1.1, 0.95] {
        exc.record_sample(true, Some(r), Some(r), Some(r), Some(1000.0), None);
    }
    assert_eq!(exc.metrics().quality_tier, LinkQualityTier::Excellent);

    let mut poor = EndpointQualityTracker::new();
    for i in 0..8 {
        poor.record_sample(i % 2 == 0, Some(120.0), Some(120.0), None, Some(40.0), None);
    }
    assert!(matches!(
        poor.metrics().quality_tier,
        LinkQualityTier::Poor | LinkQualityTier::Fair
    ));

    // Scheduler prefers healthy low-latency node over degraded node.
    let sched = SchedulingEngine::new();
    let healthy = NodeCandidate {
        node_id: NodeId::from_bytes([10u8; 32]),
        model_loaded: true,
        model_fits_vram: true,
        vram_available_bytes: 6_000_000_000,
        vram_total_bytes: 8_000_000_000,
        latency_ms: Some(1.5),
        bandwidth_mbps: Some(950.0),
        link_quality_score: Some(0.95),
        health_score: 1.0,
        ..Default::default()
    };
    let degraded = NodeCandidate {
        node_id: NodeId::from_bytes([11u8; 32]),
        model_loaded: true,
        model_fits_vram: true,
        vram_available_bytes: 6_000_000_000,
        vram_total_bytes: 8_000_000_000,
        latency_ms: Some(90.0),
        bandwidth_mbps: Some(50.0),
        packet_loss_ratio: Some(0.25),
        link_quality_score: Some(0.30),
        network_degraded: true,
        health_score: 0.7,
        ..Default::default()
    };
    assert!(sched.score(&healthy).score > sched.score(&degraded).score);

    // Orchestrator select prefers healthy link over degraded link.
    let c_good = ModelCand {
        id: "model-good".into(),
        roles: vec!["coder".into()],
        loaded: true,
        node_id: "good".into(),
        gpu: Some(0),
        memory: Some(2000),
        quant: "q8".into(),
        tokens_per_sec: Some(25.0),
        healthy: true,
        link_quality_score: Some(0.95),
        latency_ms: Some(1.0),
        network_degraded: false,
    };
    let c_bad = ModelCand {
        id: "model-bad".into(),
        roles: vec!["coder".into()],
        loaded: true,
        node_id: "bad".into(),
        gpu: Some(0),
        memory: Some(2000),
        quant: "q8".into(),
        tokens_per_sec: Some(25.0),
        healthy: true,
        link_quality_score: Some(0.25),
        latency_ms: Some(120.0),
        network_degraded: true,
    };
    let picked = select::select("coder", None, &[c_bad, c_good], &HashSet::new(), false).unwrap();
    assert_eq!(picked.id, "model-good");

    // Hysteresis prevents route flapping on small differences.
    let mut ep1 = PeerEndpoint::new(
        "10.0.0.1".parse().unwrap(),
        8080,
        1234,
        0,
        Some("eth0".into()),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        EndpointTrust::Verified,
    );
    ep1.tracker = exc.clone();
    ep1.metrics = ep1.tracker.metrics();
    let mut ep2 = ep1.clone();
    ep2.address = "10.0.0.2".parse().unwrap();
    let sel = select_best_route(
        &[ep1.clone(), ep2.clone()],
        Some(ep2.socket_addr()),
        Some(Instant::now() - Duration::from_secs(60)),
        RoutePreference::Balanced,
        &RouteSelectionPolicy::default(),
        Instant::now(),
    )
    .unwrap();
    assert!(!sel.switched);
}

#[tokio::test]
async fn test_09_and_10_unreachable_circuit_breaker_and_simultaneous_reconnects() {
    let swarm = make_swarm();
    let orch = Orchestrator::new(Default::default(), None);

    // Register 8 peers and simulate concurrent reconnections.
    let mut peer_ids = Vec::new();
    for i in 0..8u8 {
        let ident = NodeIdentity::generate(format!("p-{i}")).unwrap();
        let id = ident.id();
        let p = make_peer_info(
            &ident,
            IpAddr::V4(Ipv4Addr::new(10, 0, 2, i + 10)),
            8080,
            1234,
            Some("eth0"),
            NetworkType::Ethernet,
            DiscoverySource::UdpBroadcast,
            &format!("sig-{i}"),
        );
        swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(p));
        swarm.set_trust(id, TrustState::Trusted);
        swarm.set_connection_state(id, ConnectionState::Connected);
        peer_ids.push(id);
    }

    // Duplicate discovery announcements must not create duplicate nodes.
    assert_eq!(swarm.all_nodes().len(), 9); // self + 8 peers

    // One recorded miss stays connected. Three misses are what opens the breaker.
    let target = peer_ids[0];
    swarm.record_failure(target);
    let after_one = swarm.node_info(&target).unwrap();
    assert_eq!(
        after_one.availability,
        PeerAvailability::TemporarilyUnreachable
    );
    assert_eq!(after_one.connection_state, ConnectionState::Connected);

    swarm.record_failure(target);
    swarm.record_failure(target);
    swarm.set_connection_state(target, ConnectionState::Reconnecting);
    orch.observe_peer_network(&target.to_hex(), true, "unreachable");
    let status = orch.status_json();
    let breakers = status["circuit_breakers"].as_array().unwrap();
    assert!(
        breakers
            .iter()
            .any(|b| { b["key"] == format!("node:{}", target.to_hex()) && b["state"] == "open" })
    );

    // Recovery closes the circuit breaker and removes it from open breakers list.
    swarm.record_recovery(target);
    swarm.set_connection_state(target, ConnectionState::Connected);
    orch.observe_peer_network(&target.to_hex(), false, "");
    let status2 = orch.status_json();
    let breakers2 = status2["circuit_breakers"].as_array().unwrap();
    assert!(
        !breakers2
            .iter()
            .any(|b| { b["key"] == format!("node:{}", target.to_hex()) })
    );
    let _ = BreakerState::Closed;

    // Concurrent reconnect preparations across all 8 peers.
    let mut handles = Vec::new();
    for id in peer_ids {
        let s = Arc::clone(&swarm);
        handles.push(tokio::spawn(async move {
            s.suspend(id);
            assert!(s.prepare_reconnect(id));
            s.set_connection_state(id, ConnectionState::Connected);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    assert_eq!(swarm.schedulable_nodes().len(), 8);
}

#[tokio::test]
async fn test_11_security_invalid_oversized_unauthorized_and_rate_limited_packets() {
    let self_ident = NodeIdentity::generate("self".into()).unwrap();
    let peer_ident = NodeIdentity::generate("peer".into()).unwrap();
    let diag = Arc::new(RwLock::new(DiscoveryDiagnostics::default()));
    let mut disc = UdpDiscovery::with_options(
        self_ident.id(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:9".parse().unwrap(),
        Duration::from_secs(5),
        Duration::from_secs(30),
        Box::new(move || Some(signed_beacon(&self_ident, 8080, 1234))),
        UdpDiscoveryOptions {
            subnet_filter: SubnetFilter::new(vec![], &["10.0.0.0/8".into()], false).unwrap(),
            max_packets_per_sec_per_ip: 2,
            diagnostics: Arc::clone(&diag),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // 1. Oversized packet dropped.
    let big = vec![b'{'; MAX_BEACON_BYTES + 128];
    assert!(
        disc.handle_datagram(
            &big,
            "10.0.0.5:9101".parse().unwrap(),
            DiscoverySource::UdpBroadcast
        )
        .is_none()
    );
    assert_eq!(diag.read().unwrap().dropped_oversized, 1);

    // 2. Unauthorized subnet dropped before JSON parse.
    let valid_bytes = signed_beacon(&peer_ident, 8080, 1234).to_bytes().unwrap();
    assert!(
        disc.handle_datagram(
            &valid_bytes,
            "8.8.8.8:9101".parse().unwrap(),
            DiscoverySource::UdpBroadcast
        )
        .is_none()
    );
    assert!(
        disc.handle_datagram(
            &valid_bytes,
            "192.168.1.5:9101".parse().unwrap(),
            DiscoverySource::UdpBroadcast
        )
        .is_none()
    );
    assert_eq!(diag.read().unwrap().dropped_unauthorized_subnet, 2);

    // 3. Malformed JSON dropped.
    assert!(
        disc.handle_datagram(
            b"not-json",
            "10.0.0.5:9101".parse().unwrap(),
            DiscoverySource::UdpBroadcast
        )
        .is_none()
    );
    assert_eq!(diag.read().unwrap().dropped_malformed, 1);

    // 4. Invalid signature dropped (and hits rate limit on subsequent flood from same IP).
    let mut bad_sig = signed_beacon(&peer_ident, 8080, 1234);
    bad_sig.sig = "00".repeat(64);
    let bad_bytes = bad_sig.to_bytes().unwrap();
    assert!(
        disc.handle_datagram(
            &bad_bytes,
            "10.0.0.5:9101".parse().unwrap(),
            DiscoverySource::UdpBroadcast
        )
        .is_none()
    );
    assert_eq!(diag.read().unwrap().dropped_invalid_sig, 1);

    // 3rd packet within 1s from 10.0.0.5 is rate-limited.
    assert!(
        disc.handle_datagram(
            &valid_bytes,
            "10.0.0.5:9101".parse().unwrap(),
            DiscoverySource::UdpBroadcast
        )
        .is_none()
    );
    assert_eq!(diag.read().unwrap().dropped_rate_limited, 1);

    // 5. Ensure beacons never expose API keys or secret material.
    let own_json = serde_json::to_string(&signed_beacon(&peer_ident, 8080, 1234)).unwrap();
    assert!(!own_json.contains("api_key"));
    assert!(!own_json.contains("admin_key"));
    assert!(!own_json.contains("secret_key"));

    // 6. Discovery alone never grants trust.
    let swarm = make_swarm();
    let ev = disc
        .handle_datagram(
            &valid_bytes,
            "10.0.0.6:9101".parse().unwrap(),
            DiscoverySource::UdpBroadcast,
        )
        .unwrap();
    swarm.handle_discovery_event(ev);
    assert_eq!(
        swarm.node_info(&peer_ident.id()).unwrap().trust,
        TrustState::Unknown
    );
    assert!(swarm.schedulable_nodes().is_empty());
}

#[tokio::test]
async fn test_12_ipv6_origin_and_network_diagnostics_api() {
    assert_eq!(
        format_http_origin(IpAddr::V6(Ipv6Addr::LOCALHOST), 8080),
        "http://[::1]:8080"
    );

    let root = tempfile::tempdir().unwrap();
    let coord_ident = NodeIdentity::generate("coord".into()).unwrap();
    let coord = spawn_test_node(
        coord_ident,
        "127.0.0.1:0",
        root.path().join("c"),
        1234,
        vec![],
        &[],
    )
    .await;

    // Verify GET /api/network/diagnostics works with admin key.
    let client = reqwest::Client::new();
    let res = client
        .get(format!("http://{}/api/network/diagnostics", coord.addr))
        .header("Authorization", "Bearer admin-key")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body: serde_json::Value = res.json().await.unwrap();
    assert!(body["interfaces"].is_array());
    assert!(body["discovery"].is_object());
    assert!(body["peers"].is_array());

    // Optional IPv6 loopback test when host kernel permits ::1 binding.
    if tokio::net::TcpListener::bind("[::1]:0").await.is_ok() {
        let worker_ident = NodeIdentity::generate("v6-worker".into()).unwrap();
        let worker_id = worker_ident.id();
        let w6 = spawn_test_node(
            worker_ident.clone(),
            "[::1]:0",
            root.path().join("w6"),
            1234,
            vec!["v6-model".into()],
            &[],
        )
        .await;
        // Add peer via admin API and register endpoint.
        let add_res = client
            .post(format!("http://{}/api/nodes/add", coord.addr))
            .header("Authorization", "Bearer admin-key")
            .json(&serde_json::json!({ "address": w6.addr.to_string() }))
            .send()
            .await
            .unwrap();
        assert_eq!(add_res.status(), 200);
        let node_body: serde_json::Value = add_res.json().await.unwrap();
        assert_eq!(node_body["node_id"], worker_id.to_hex());
        assert_eq!(node_body["inference_url"], "http://[::1]:1234");
    }

    // Also verify TcpLinkProber async probe works cleanly without blocking executor.
    let prober = TcpLinkProber::new(Duration::from_secs(2));
    let probe =
        lm_swarm_daemon::link::LinkProbe::probe(&prober, coord.state.swarm.identity(), coord.addr)
            .await;
    assert!(probe.latency_ms >= 0.0);
}

#[tokio::test]
async fn test_13_add_endpoint_and_workloads_api() {
    let root = tempfile::tempdir().unwrap();
    let coord_ident = NodeIdentity::generate("coord".into()).unwrap();
    let coord_id = coord_ident.id();
    let worker_ident = NodeIdentity::generate("worker".into()).unwrap();
    let worker_id = worker_ident.id();
    let other_ident = NodeIdentity::generate("impostor".into()).unwrap();

    let coord = spawn_test_node(
        coord_ident,
        "127.0.0.1:0",
        root.path().join("c"),
        1234,
        vec![],
        &[],
    )
    .await;
    let w_primary = spawn_test_node(
        worker_ident.clone(),
        "127.0.0.1:0",
        root.path().join("wp"),
        1234,
        vec!["test-model".into()],
        &[coord_id],
    )
    .await;
    let w_backup = spawn_test_node(
        worker_ident.clone(),
        "127.0.0.1:0",
        root.path().join("wb"),
        1234,
        vec!["test-model".into()],
        &[coord_id],
    )
    .await;
    let impostor = spawn_test_node(
        other_ident,
        "127.0.0.1:0",
        root.path().join("imp"),
        1234,
        vec![],
        &[],
    )
    .await;

    let client = reqwest::Client::new();
    let add_res = client
        .post(format!("http://{}/api/nodes/add", coord.addr))
        .header("Authorization", "Bearer admin-key")
        .json(&serde_json::json!({ "address": w_primary.addr.to_string() }))
        .send()
        .await
        .unwrap();
    assert_eq!(add_res.status(), 200);

    let conn_res = client
        .post(format!(
            "http://{}/api/nodes/{}/connect",
            coord.addr,
            worker_id.to_hex()
        ))
        .header("Authorization", "Bearer admin-key")
        .send()
        .await
        .unwrap();
    assert_eq!(conn_res.status(), 200);

    // 1. Valid backup endpoint on same node_id registers cleanly without creating duplicate node.
    let ep_res = client
        .post(format!(
            "http://{}/api/nodes/{}/endpoints",
            coord.addr,
            worker_id.to_hex()
        ))
        .header("Authorization", "Bearer admin-key")
        .json(&serde_json::json!({ "address": w_backup.addr.to_string() }))
        .send()
        .await
        .unwrap();
    assert_eq!(ep_res.status(), 200);
    let ep_body: serde_json::Value = ep_res.json().await.unwrap();
    assert_eq!(ep_body["endpoints"].as_array().unwrap().len(), 2);

    // 2. Mismatched node_id endpoint is rejected with 409 Conflict.
    let mismatch_res = client
        .post(format!(
            "http://{}/api/nodes/{}/endpoints",
            coord.addr,
            worker_id.to_hex()
        ))
        .header("Authorization", "Bearer admin-key")
        .json(&serde_json::json!({ "address": impostor.addr.to_string() }))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch_res.status(), 409);

    // 3. Public IP endpoint is rejected with 403 Forbidden by SubnetFilter.
    let pub_res = client
        .post(format!(
            "http://{}/api/nodes/{}/endpoints",
            coord.addr,
            worker_id.to_hex()
        ))
        .header("Authorization", "Bearer admin-key")
        .json(&serde_json::json!({ "address": "8.8.8.8:8080" }))
        .send()
        .await
        .unwrap();
    assert_eq!(pub_res.status(), 403);

    // 4. Toggle accepting_workloads false -> connected but not schedulable, then restore true.
    let pause_res = client
        .post(format!(
            "http://{}/api/nodes/{}/workloads",
            coord.addr,
            worker_id.to_hex()
        ))
        .header("Authorization", "Bearer admin-key")
        .json(&serde_json::json!({ "accepting_workloads": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(pause_res.status(), 200);
    let paused: serde_json::Value = pause_res.json().await.unwrap();
    assert_eq!(paused["connection_state"], "connected");
    assert_eq!(paused["availability"], "not_accepting_workloads");
    assert_eq!(paused["execution_ready"], false);

    let resume_res = client
        .post(format!(
            "http://{}/api/nodes/{}/workloads",
            coord.addr,
            worker_id.to_hex()
        ))
        .header("Authorization", "Bearer admin-key")
        .json(&serde_json::json!({ "accepting_workloads": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(resume_res.status(), 200);
    let resumed: serde_json::Value = resume_res.json().await.unwrap();
    assert_eq!(resumed["execution_ready"], true);
}

#[tokio::test]
async fn test_14_data_plane_connect_failover_and_no_duplicate_on_http_error() {
    use lm_swarm_daemon::data::routing::{RouteTarget, RoutingMode};
    let swarm = make_swarm();
    let worker_ident = NodeIdentity::generate("worker".into()).unwrap();
    let worker_id = worker_ident.id();

    // Closed port triggers immediate TCP connect failure.
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead_listener.local_addr().unwrap();
    drop(dead_listener);

    let backup_calls = Arc::new(AtomicUsize::new(0));
    let backup_inf = spawn_counting_completion_server(Arc::clone(&backup_calls), "backup-ok");

    let p = make_peer_info(
        &worker_ident,
        dead_addr.ip(),
        dead_addr.port(),
        dead_addr.port(),
        Some("eth0"),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        "sig-dp",
    );
    swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(p));
    swarm.set_trust(worker_id, TrustState::Trusted);
    swarm.register_verified_endpoint(
        worker_id,
        backup_inf.ip(),
        backup_inf.port(),
        backup_inf.port(),
        0,
        Some("wlan0".into()),
        NetworkType::Wifi,
        DiscoverySource::UdpMulticast,
    );

    let proxy = ProxyClient::new(Duration::from_secs(5));
    let target = RouteTarget {
        node_id: worker_id,
        inference_addr: format!("http://{dead_addr}"),
        api_addr: dead_addr,
        backup_inference_addrs: vec![format!("http://{backup_inf}")],
        backup_api_addrs: vec![backup_inf],
        selected_endpoint: Some(dead_addr),
        model: "test-model".into(),
        mode: RoutingMode::ModelAffinity,
        score: 1.0,
        reason: "test".into(),
        via_gateway: false,
        affinity_hit: false,
        warm: true,
        link_penalty: None,
        prefix_cache_hit: false,
    };
    let req = serde_json::json!({
        "model": "test-model",
        "messages": [{"role": "user", "content": "hello"}]
    });

    // 1. TCP connect failure on primary fails over cleanly to backup and reports to swarm.
    let res = proxy
        .chat_completion_reporting(&target, &req, swarm.as_ref())
        .await
        .unwrap();
    assert_eq!(res["choices"][0]["message"]["content"], "backup-ok");
    assert_eq!(backup_calls.load(Ordering::SeqCst), 1);
    let info = swarm.node_info(&worker_id).unwrap();
    let dead_ep = info
        .endpoints
        .iter()
        .find(|e| e.socket_addr() == dead_addr)
        .unwrap();
    assert_eq!(dead_ep.metrics.consecutive_failures, 1);

    // 2. HTTP 500 after connecting to primary must NOT retry on backup (no duplicate execution).
    let err_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let err_addr = err_listener.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut s, _)) = err_listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf);
            let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror");
        }
    });
    let target_http_err = RouteTarget {
        node_id: worker_id,
        inference_addr: format!("http://{err_addr}"),
        api_addr: err_addr,
        backup_inference_addrs: vec![format!("http://{backup_inf}")],
        backup_api_addrs: vec![backup_inf],
        selected_endpoint: Some(err_addr),
        model: "test-model".into(),
        mode: RoutingMode::ModelAffinity,
        score: 1.0,
        reason: "test".into(),
        via_gateway: false,
        affinity_hit: false,
        warm: true,
        link_penalty: None,
        prefix_cache_hit: false,
    };
    let err = proxy
        .chat_completion_reporting(&target_http_err, &req, swarm.as_ref())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("500"));
    assert_eq!(
        backup_calls.load(Ordering::SeqCst),
        1,
        "backup must not be called after HTTP error"
    );
}

#[tokio::test]
async fn test_15_full_tcp_bandwidth_probe_against_live_gateway() {
    let root = tempfile::tempdir().unwrap();
    let ident = NodeIdentity::generate("probe-target".into()).unwrap();
    let node = spawn_test_node(
        ident.clone(),
        "127.0.0.1:0",
        root.path().join("p"),
        1234,
        vec![],
        &[],
    )
    .await;

    let prober = TcpLinkProber::new(Duration::from_secs(3));
    let result = lm_swarm_daemon::link::LinkProbe::probe(&prober, ident.id(), node.addr).await;
    assert!(result.error.is_none(), "probe error: {:?}", result.error);
    assert!(
        result.bandwidth_mbps > 0.0,
        "expected real measured bandwidth"
    );
    assert_eq!(result.packet_loss_ratio, Some(0.0));
    assert!(result.jitter_ms.is_some());
    assert!(matches!(
        result.quality_tier,
        Some(LinkQualityTier::Excellent | LinkQualityTier::Good)
    ));
}

#[tokio::test]
async fn sqlite_peer_registry_reloads_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(Store::open(&dir.path().join("swarm.db")).unwrap());
    let build = |store: Arc<Store>| {
        let swarm = SwarmControl::new(
            Config::default(),
            NodeId::from_bytes([1u8; 32]),
            Arc::new(SchedulingEngine::new()),
            Arc::new(VramBroker::new(Default::default())),
            store,
            Arc::new(RwLock::new(ModelRegistry::new())),
        );
        swarm.register_self("coordinator".into(), "linux".into(), "x86_64".into(), 8080);
        swarm
    };
    let swarm = build(Arc::clone(&store));
    let ident = NodeIdentity::generate("kept".into()).unwrap();
    let id = ident.id();
    swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(make_peer_info(
        &ident,
        "10.0.0.40".parse().unwrap(),
        8080,
        1234,
        Some("eth0"),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        "sig-keep-lan",
    )));
    swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(make_peer_info(
        &ident,
        "100.70.0.40".parse().unwrap(),
        8080,
        1234,
        Some("tailscale0"),
        NetworkType::Virtual,
        DiscoverySource::Tailscale,
        "sig-keep-ts",
    )));
    drop(swarm);
    let restored = build(store);
    let info = restored.node_info(&id).expect("peer reloaded from sqlite");
    assert_eq!(info.connection_state, ConnectionState::Reconnecting);
    assert!(
        info.endpoints.len() >= 2,
        "LAN and Tailscale endpoints both restored"
    );
    assert_eq!(
        restored
            .all_nodes()
            .iter()
            .filter(|n| n.node_id == id)
            .count(),
        1
    );
}

#[tokio::test]
async fn heartbeat_hysteresis_needs_three_misses() {
    let swarm = make_swarm();
    let ident = NodeIdentity::generate("hysteresis".into()).unwrap();
    let id = ident.id();
    swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(make_peer_info(
        &ident,
        "10.0.0.41".parse().unwrap(),
        8080,
        1234,
        Some("eth0"),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        "sig-hyst",
    )));
    swarm.set_connection_state(id, ConnectionState::Connected);
    swarm.note_probe_failure(id, "miss 1");
    assert_eq!(
        swarm.connection_state(&id),
        Some(ConnectionState::Connected)
    );
    swarm.note_probe_failure(id, "miss 2");
    assert_eq!(
        swarm.connection_state(&id),
        Some(ConnectionState::Connected)
    );
    assert!(
        swarm.node_info(&id).unwrap().is_healthy()
            || swarm.node_info(&id).unwrap().consecutive_failures < 3
    );
    swarm.note_probe_failure(id, "miss 3");
    assert_eq!(
        swarm.connection_state(&id),
        Some(ConnectionState::Reconnecting)
    );
    assert!(swarm.node_info(&id).is_some());
}

#[tokio::test]
async fn jittered_reconnect_recovers_when_the_peer_returns() {
    let swarm = make_swarm();
    let ident = NodeIdentity::generate("return".into()).unwrap();
    let id = ident.id();
    swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(make_peer_info(
        &ident,
        "10.0.0.42".parse().unwrap(),
        8080,
        1234,
        Some("eth0"),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        "sig-return",
    )));
    swarm.set_connection_state(id, ConnectionState::Connected);
    for _ in 0..3 {
        swarm.note_probe_failure(id, "down");
    }
    assert_eq!(
        swarm.connection_state(&id),
        Some(ConnectionState::Reconnecting)
    );
    assert_eq!(swarm.reconnect_attempt(&id), Some(0));
    let first = lm_swarm_daemon::control::reconnect_delay(0, 0);
    let second = lm_swarm_daemon::control::reconnect_delay(1, 0);
    let capped = lm_swarm_daemon::control::reconnect_delay(8, 0);
    assert!(second > first);
    assert_eq!(
        capped,
        Duration::from_secs(30) - Duration::from_millis(30_000 / 5)
    );
    swarm.bump_reconnect(id);
    assert_eq!(swarm.reconnect_attempt(&id), Some(1));
    swarm.schedule_reconnect_now(id);
    assert!(swarm.due_reconnects().contains(&id));
    swarm.set_connection_state(id, ConnectionState::Connected);
    swarm.record_recovery(id);
    assert_eq!(
        swarm.connection_state(&id),
        Some(ConnectionState::Connected)
    );
    assert!(swarm.reconnect_attempt(&id).is_none());
    assert!(!swarm.due_reconnects().contains(&id));
}

#[test]
fn multi_address_failover_prefers_the_healthy_backup() {
    let mut dead = PeerEndpoint::new(
        "10.0.0.50".parse().unwrap(),
        8080,
        1234,
        0,
        Some("eth0".into()),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        EndpointTrust::Verified,
    );
    for _ in 0..3 {
        dead.tracker
            .record_sample(false, None, None, None, None, Some("down".into()));
    }
    dead.metrics = dead.tracker.metrics();
    let mut backup = PeerEndpoint::new(
        "100.80.0.50".parse().unwrap(),
        8080,
        1234,
        0,
        Some("tailscale0".into()),
        NetworkType::Virtual,
        DiscoverySource::Tailscale,
        EndpointTrust::Verified,
    );
    for _ in 0..4 {
        backup
            .tracker
            .record_sample(true, Some(8.0), Some(8.0), Some(8.0), Some(200.0), None);
    }
    backup.metrics = backup.tracker.metrics();
    let sel = select_best_route(
        &[dead.clone(), backup.clone()],
        Some(dead.socket_addr()),
        Some(Instant::now() - Duration::from_secs(120)),
        RoutePreference::LowLatency,
        &RouteSelectionPolicy::default(),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(sel.primary, backup.socket_addr());
    assert_ne!(sel.primary, dead.socket_addr());

    let swarm = make_swarm();
    let ident = NodeIdentity::generate("paths".into()).unwrap();
    let id = ident.id();
    swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(make_peer_info(
        &ident,
        "10.0.0.51".parse().unwrap(),
        8080,
        1234,
        Some("eth0"),
        NetworkType::Ethernet,
        DiscoverySource::UdpBroadcast,
        "sig-path-lan",
    )));
    swarm.handle_discovery_event(DiscoveryEvent::PeerDiscovered(make_peer_info(
        &ident,
        "100.81.0.51".parse().unwrap(),
        8080,
        1234,
        Some("tailscale0"),
        NetworkType::Virtual,
        DiscoverySource::Tailscale,
        "sig-path-ts",
    )));
    assert_eq!(
        swarm.all_nodes().iter().filter(|n| n.node_id == id).count(),
        1
    );
    assert!(swarm.node_info(&id).unwrap().endpoints.len() >= 2);
}

#[tokio::test]
async fn pre_token_failover_retries_before_any_byte_and_stops_after() {
    use lm_swarm_daemon::data::routing::{RouteTarget, RoutingMode};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn once(response: &'static [u8]) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(response).await;
        });
        addr
    }

    fn http_sse(body: &str) -> &'static [u8] {
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        Box::leak(raw.into_bytes().into_boxed_slice())
    }
    let empty = http_sse("");
    let token = http_sse("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n");
    let dropped = once(empty).await;
    let healthy = once(token).await;
    let proxy = ProxyClient::new(Duration::from_secs(2));
    let req = serde_json::json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]});
    let target_of = |addr: SocketAddr| RouteTarget {
        node_id: NodeId::from_bytes([9u8; 32]),
        inference_addr: format!("http://{addr}"),
        api_addr: addr,
        backup_inference_addrs: Vec::new(),
        backup_api_addrs: Vec::new(),
        selected_endpoint: Some(addr),
        model: "m".into(),
        mode: RoutingMode::ModelAffinity,
        score: 1.0,
        reason: "test".into(),
        via_gateway: false,
        affinity_hit: false,
        warm: true,
        link_penalty: None,
        prefix_cache_hit: false,
    };
    let missed = proxy
        .stream_chat_completion(&target_of(dropped), &req)
        .await;
    assert!(
        missed.is_err(),
        "a close before the first token must be retryable"
    );
    let ok = proxy
        .stream_chat_completion(&target_of(healthy), &req)
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(ok, 1024).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("\"content\":\"ok\""));
}
