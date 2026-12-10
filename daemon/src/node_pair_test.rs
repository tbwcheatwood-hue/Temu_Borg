//! Two real gateway processes on loopback, plus a UDP beacon exchange.
//! The inference listener is a small HTTP server. LM Studio is not required.

use crate::auth::NonceCache;
use crate::control::heartbeat_monitor::probe_peer;
use crate::control::swarm_broker::NodeClient;
use crate::control::{SchedulingEngine, SwarmControl, VramBroker};
use crate::data::app;
use crate::data::limit::RateLimiter;
use crate::data::streaming::ProxyClient;
use crate::discovery::{Beacon, UdpDiscovery, build_own_beacon};
use crate::hardware::traits::{GpuInfo, HardwareAdapter, HardwareSnapshot};
use crate::identity::{GatewayAuth, NodeIdentity};
use crate::llama::LlamaBins;
use crate::lms::{LmsModel, MockLmsAdapter};
use crate::registry::ModelRegistry;
use crate::store::Store;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

struct FixedHardware;

#[async_trait::async_trait]
impl HardwareAdapter for FixedHardware {
    async fn snapshot(&self) -> HardwareSnapshot {
        let mut hw = HardwareSnapshot {
            ram_total_bytes: Some(16 * 1024 * 1024 * 1024),
            ram_available_bytes: Some(8 * 1024 * 1024 * 1024),
            cpu_utilization_percent: Some(12.0),
            ..HardwareSnapshot::default()
        };
        hw.gpus.push(GpuInfo {
            index: 0,
            name: Some("Test GPU".into()),
            vram_total_bytes: Some(8_000_000_000),
            vram_used_bytes: Some(1_000_000_000),
            ..GpuInfo::default()
        });
        hw
    }

    fn name(&self) -> &'static str {
        "test"
    }
}

struct Running {
    addr: SocketAddr,
    state: crate::data::GatewayState,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

async fn serve_node(
    identity: NodeIdentity,
    store: Arc<Store>,
    data_dir: PathBuf,
    inference_port: u16,
    models: Vec<String>,
    loaded: bool,
) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let node_id = identity.id();
    let signing = identity.signing_key().unwrap();
    let pub_key = identity.public_key_hex();
    let name = "peer".to_string();
    let mut config = crate::config::Config::default();
    config.node.inference_port = inference_port;
    let scheduler = Arc::new(SchedulingEngine::new());
    let swarm = Arc::new(SwarmControl::new(
        config.clone(),
        node_id,
        Arc::clone(&scheduler),
        Arc::new(VramBroker::new(config.vram.clone())),
        Arc::clone(&store),
        Arc::new(RwLock::new(ModelRegistry::new())),
    ));
    swarm.register_self(name.clone(), "linux".into(), "x86_64".into(), addr.port());
    let lms = MockLmsAdapter::default();
    if loaded {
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
    }
    let signing_for_beacon = signing.clone();
    let models_for_beacon = models.clone();
    let beacon: Arc<dyn Fn() -> Option<Beacon> + Send + Sync> = Arc::new(move || {
        build_own_beacon(
            node_id,
            pub_key.clone(),
            name.clone(),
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
    let router = Arc::new(crate::data::routing::Router::new(
        Arc::clone(&swarm),
        scheduler,
    ));
    let proxy = Arc::new(ProxyClient::new(Duration::from_secs(5)));
    let node_client = Arc::new(NodeClient::new(
        signing,
        node_id,
        identity.public_key_hex(),
        Duration::from_secs(5),
    ));
    let tools = Arc::new(crate::tools::ToolService::bootstrap(&config.tools, &data_dir).await);
    let mcp_router = Arc::new(crate::mcp::distributed::SwarmToolRouter::new(
        Arc::clone(&swarm),
        Arc::clone(&tools),
        Arc::clone(&node_client),
    ));
    let pipelines = Arc::new(crate::pipeline::PipelineExecutor::new(
        Arc::clone(&swarm),
        Arc::clone(&router),
        Arc::clone(&proxy),
        Arc::clone(&node_client),
        Arc::clone(&mcp_router),
    ));
    let prefix_cache = Arc::new(crate::data::prefix_cache::PrefixCache::new(
        16,
        Duration::from_secs(60),
    ));
    let latency = Arc::new(crate::data::prefix_cache::LatencyTracker::new(0.3));
    let trace_store = Arc::new(crate::trace::TraceStore::new(
        Arc::new(
            crate::store::Store::open(&data_dir.join("test-traces.db"))
                .expect("opening test trace store"),
        ),
        &crate::config::TraceConfig::default(),
    ));
    let catalog = Arc::new(crate::mcp::catalog::CatalogCache::new(Duration::from_secs(
        60,
    )));
    let test_tasks = Arc::new(crate::mcp::tasks::TaskRegistry::new(
        8,
        Duration::from_secs(30),
    ));
    let assimilate = crate::control::assimilate::AssimilateManager::new(
        Arc::clone(&swarm),
        LlamaBins {
            server: None,
            rpc: None,
        },
        crate::config::AssimilateConfig::default(),
        crate::config::LlamaConfig::default(),
        mcp_router.tail_hub(),
    );
    let state = crate::data::GatewayState {
        repo_memory: crate::repo_memory::hub::RepoMemoryHub::new(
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
        llama: Arc::new(crate::data::gateway::LlamaRuntime::new(
            false,
            LlamaBins {
                server: None,
                rpc: None,
            },
            0,
            None,
            None,
        )),
        orchestrator: crate::orchestrator::Orchestrator::new(
            config.orchestrator.clone(),
            Some(Arc::clone(&store)),
        ),
        ide_workspace: crate::ide::fs::IdeWorkspace::new(data_dir.join("ide")),
        ide_snapshots: Arc::new(crate::ide::patch::IdeSnapshotStore::new()),
        ide_allow_remote: false,
        terminals: Arc::new(crate::ide::terminal::TerminalSessionRegistry::new()),
        tool_approvals: Arc::new(crate::tools::approval::ToolApprovalGate::new()),
        compacting_conversations: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        whois: Arc::new(crate::identity_whois::WhoisCache::from_defaults()),
        triage: Arc::new(crate::control::triage::TriageRegistry::new()),
        swarm,
    };
    let (stop, stop_rx) = tokio::sync::oneshot::channel();
    let app = app(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stop_rx.await;
        })
        .await;
    });
    Running {
        addr,
        state,
        stop: Some(stop),
    }
}

fn spawn_completion() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let body = br#"{"id":"c","object":"chat.completion","choices":[{"message":{"role":"assistant","content":"pong-from-peer"}}],"usage":{"total_tokens":3}}"#;
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(stream) => stream,
                Err(_) => continue,
            };
            let mut buf = [0u8; 8192];
            let _ = stream.read(&mut buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    addr
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

async fn authed(
    method: reqwest::Method,
    url: &str,
    admin: bool,
    body: Option<serde_json::Value>,
) -> reqwest::Response {
    let key = if admin { "admin-key" } else { "gateway-key" };
    let request = client()
        .request(method, url)
        .header("Authorization", format!("Bearer {key}"));
    let request = if let Some(body) = body {
        request.json(&body)
    } else {
        request
    };
    request.send().await.unwrap()
}

fn peer_count(body: &serde_json::Value, id: &str) -> usize {
    body["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|node| node["node_id"] == id)
        .count()
}

#[tokio::test]
async fn two_nodes_discover_sync_route_and_reconnect_without_duplicates() {
    let completion = spawn_completion();
    let root = tempfile::tempdir().unwrap();
    let a_dir = root.path().join("a");
    let b_dir = root.path().join("b");
    std::fs::create_dir_all(&a_dir).unwrap();
    std::fs::create_dir_all(&b_dir).unwrap();
    let a_store = Arc::new(Store::open(&a_dir.join("swarm.db")).unwrap());
    let b_store = Arc::new(Store::open(&b_dir.join("swarm.db")).unwrap());
    let a_ident = NodeIdentity::generate("alpha".into()).unwrap();
    let b_ident = NodeIdentity::generate("beta".into()).unwrap();
    let b_id = b_ident.id().to_hex();
    let a = serve_node(a_ident, a_store, a_dir, 1234, Vec::new(), false).await;
    let b = serve_node(
        b_ident.clone(),
        Arc::clone(&b_store),
        b_dir.clone(),
        completion.port(),
        vec!["peer-model".into()],
        true,
    )
    .await;

    let health = client()
        .get(format!("http://{}/health", a.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);

    let added = authed(
        reqwest::Method::POST,
        &format!("http://{}/api/nodes/add", a.addr),
        true,
        Some(serde_json::json!({ "address": b.addr.to_string() })),
    )
    .await;
    assert_eq!(added.status(), 200, "{}", added.text().await.unwrap());
    let added_back = authed(
        reqwest::Method::POST,
        &format!("http://{}/api/nodes/add", b.addr),
        true,
        Some(serde_json::json!({ "address": a.addr.to_string() })),
    )
    .await;
    assert_eq!(
        added_back.status(),
        200,
        "{}",
        added_back.text().await.unwrap()
    );

    let nodes = authed(
        reqwest::Method::GET,
        &format!("http://{}/api/nodes", a.addr),
        true,
        None,
    )
    .await;
    let nodes: serde_json::Value = nodes.json().await.unwrap();
    assert_eq!(peer_count(&nodes, &b_id), 1);
    let peer = nodes["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["node_id"] == b_id)
        .unwrap();
    assert_eq!(peer["trust"], "unknown");
    assert_eq!(peer["connection_state"], "connecting");
    assert_eq!(peer["models"][0]["id"], "peer-model");
    assert_eq!(peer["execution_ready"], false);

    let unauth = client()
        .post(format!("http://{}/v1/chat/completions", a.addr))
        .json(&serde_json::json!({ "model": "peer-model", "messages": [{"role": "user", "content": "ping"}] }))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);

    let connect_a = authed(
        reqwest::Method::POST,
        &format!("http://{}/api/nodes/{b_id}/connect", a.addr),
        true,
        None,
    )
    .await;
    assert_eq!(
        connect_a.status(),
        200,
        "{}",
        connect_a.text().await.unwrap()
    );
    let a_id = a.state.swarm.identity().to_hex();
    let connect_b = authed(
        reqwest::Method::POST,
        &format!("http://{}/api/nodes/{a_id}/connect", b.addr),
        true,
        None,
    )
    .await;
    assert_eq!(
        connect_b.status(),
        200,
        "{}",
        connect_b.text().await.unwrap()
    );
    let again = authed(
        reqwest::Method::POST,
        &format!("http://{}/api/nodes/{b_id}/reconnect", a.addr),
        true,
        None,
    )
    .await;
    assert_eq!(again.status(), 200, "{}", again.text().await.unwrap());

    let nodes = authed(
        reqwest::Method::GET,
        &format!("http://{}/api/nodes", a.addr),
        true,
        None,
    )
    .await;
    let nodes: serde_json::Value = nodes.json().await.unwrap();
    assert_eq!(peer_count(&nodes, &b_id), 1);
    let peer = nodes["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["node_id"] == b_id)
        .unwrap();
    assert_eq!(peer["connection_state"], "connected");
    assert_eq!(peer["execution_ready"], true);
    assert_eq!(peer["trust"], "paired");
    assert_eq!(peer["vram_total_bytes"], 8_000_000_000u64);
    assert_eq!(peer["ram_total_bytes"], 16 * 1024 * 1024 * 1024u64);
    assert!(!peer["hostname"].as_str().unwrap().is_empty());
    assert!(
        peer["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "peer-model" && model["loaded"] == true)
    );
    assert_eq!(
        peer["inference_url"],
        format!("http://127.0.0.1:{}", completion.port())
    );

    let models = authed(
        reqwest::Method::GET,
        &format!("http://{}/v1/models", a.addr),
        false,
        None,
    )
    .await;
    assert_eq!(models.status(), 200);
    let models: serde_json::Value = models.json().await.unwrap();
    assert!(
        models["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == "peer-model" && model["local"] == false)
    );

    let chat = authed(
        reqwest::Method::POST,
        &format!("http://{}/v1/chat/completions", a.addr),
        false,
        Some(serde_json::json!({ "model": "peer-model", "messages": [{"role": "user", "content": "ping"}] })),
    )
    .await;
    let status = chat.status();
    let chat: serde_json::Value = chat.json().await.unwrap();
    assert_eq!(status, 200, "{chat}");
    assert_eq!(chat["choices"][0]["message"]["content"], "pong-from-peer");

    drop(b.stop.unwrap());
    tokio::time::sleep(Duration::from_millis(200)).await;
    for _ in 0..3 {
        let peer = a.state.swarm.node_info(&b_ident.id()).unwrap();
        probe_peer(a.state.swarm.as_ref(), a.state.node_client.as_ref(), &peer).await;
    }
    let down = a.state.swarm.node_info(&b_ident.id()).unwrap();
    assert_eq!(
        down.connection_state,
        crate::control::ConnectionState::Reconnecting
    );
    assert!(!a.state.swarm.execution_ready(&b_ident.id()));

    let b2 = serve_node(
        b_ident.clone(),
        Arc::clone(&b_store),
        b_dir,
        completion.port(),
        vec!["peer-model".into()],
        true,
    )
    .await;
    let moved = authed(
        reqwest::Method::POST,
        &format!("http://{}/api/nodes/add", a.addr),
        true,
        Some(serde_json::json!({ "address": b2.addr.to_string() })),
    )
    .await;
    assert_eq!(moved.status(), 200, "{}", moved.text().await.unwrap());
    let nodes = authed(
        reqwest::Method::GET,
        &format!("http://{}/api/nodes", a.addr),
        true,
        None,
    )
    .await;
    let nodes: serde_json::Value = nodes.json().await.unwrap();
    assert_eq!(
        peer_count(&nodes, &b_id),
        1,
        "restart must not create a second registration"
    );
    let peer = nodes["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["node_id"] == b_id)
        .unwrap();
    assert_eq!(peer["pending_address"], b2.addr.ip().to_string());

    let back = authed(
        reqwest::Method::POST,
        &format!("http://{}/api/nodes/{b_id}/reconnect", a.addr),
        true,
        None,
    )
    .await;
    assert_eq!(back.status(), 200, "{}", back.text().await.unwrap());
    let restored = a.state.swarm.node_info(&b_ident.id()).unwrap();
    assert_eq!(restored.api_port, b2.addr.port());
    assert_eq!(
        restored.connection_state,
        crate::control::ConnectionState::Connected
    );
    assert!(a.state.swarm.execution_ready(&b_ident.id()));
    let nodes = authed(
        reqwest::Method::GET,
        &format!("http://{}/api/nodes", a.addr),
        true,
        None,
    )
    .await;
    let nodes: serde_json::Value = nodes.json().await.unwrap();
    assert_eq!(peer_count(&nodes, &b_id), 1);

    let chat = authed(
        reqwest::Method::POST,
        &format!("http://{}/v1/chat/completions", a.addr),
        false,
        Some(serde_json::json!({ "model": "peer-model", "messages": [{"role": "user", "content": "ping"}] })),
    )
    .await;
    let status = chat.status();
    let chat: serde_json::Value = chat.json().await.unwrap();
    assert_eq!(status, 200, "{chat}");
    assert_eq!(chat["choices"][0]["message"]["content"], "pong-from-peer");
}

#[tokio::test]
async fn udp_beacons_are_discovered_in_both_directions_and_expiry_marks_them_lost() {
    let alpha = NodeIdentity::generate("alpha".into()).unwrap();
    let beta = NodeIdentity::generate("beta".into()).unwrap();
    let (alpha_addr, mut alpha_rx, alpha_stop) = discovery_for(&alpha, 18080).await;
    let (beta_addr, mut beta_rx, beta_stop) = discovery_for(&beta, 18081).await;
    send_to(&signed_beacon(&beta, 18081), alpha_addr);
    send_to(&signed_beacon(&alpha, 18080), beta_addr);

    let found_beta = wait_discovered(&mut alpha_rx, &beta.id().to_hex()).await;
    let found_alpha = wait_discovered(&mut beta_rx, &alpha.id().to_hex()).await;
    assert_eq!(found_beta.address, alpha_addr.ip());
    assert_eq!(found_alpha.api_port, 18080);
    assert_eq!(found_beta.models, vec!["peer-model".to_string()]);

    let lost = wait_lost(&mut alpha_rx, &beta.id().to_hex()).await;
    assert_eq!(lost.to_hex(), beta.id().to_hex());
    let _ = alpha_stop.send(true);
    let _ = beta_stop.send(true);
}

#[tokio::test]
async fn add_node_accepts_hostname_with_scheme_and_trailing_slash() {
    let root = tempfile::tempdir().unwrap();
    let a_dir = root.path().join("a");
    let b_dir = root.path().join("b");
    std::fs::create_dir_all(&a_dir).unwrap();
    std::fs::create_dir_all(&b_dir).unwrap();
    let a_store = Arc::new(Store::open(&a_dir.join("swarm.db")).unwrap());
    let b_store = Arc::new(Store::open(&b_dir.join("swarm.db")).unwrap());
    let a_ident = NodeIdentity::generate("alpha".into()).unwrap();
    let b_ident = NodeIdentity::generate("beta".into()).unwrap();
    let b_id = b_ident.id().to_hex();
    let a = serve_node(a_ident, a_store, a_dir, 1234, Vec::new(), false).await;
    let b = serve_node(b_ident, b_store, b_dir, 1234, Vec::new(), false).await;

    let added = authed(
        reqwest::Method::POST,
        &format!("http://{}/api/nodes/add", a.addr),
        true,
        Some(serde_json::json!({ "address": format!("http://localhost:{}/", b.addr.port()) })),
    )
    .await;
    assert_eq!(added.status(), 200, "{}", added.text().await.unwrap());
    let body: serde_json::Value = added.json().await.unwrap();
    assert_eq!(body["node_id"], b_id);
}

#[tokio::test]
async fn ide_and_admin_endpoints_enforce_loopback_auth_and_origin() {
    let root = tempfile::tempdir().unwrap();
    let a_dir = root.path().join("a");
    std::fs::create_dir_all(a_dir.join("ide")).unwrap();
    let a_store = Arc::new(Store::open(&a_dir.join("swarm.db")).unwrap());
    let a_ident = NodeIdentity::generate("alpha".into()).unwrap();
    let a = serve_node(a_ident, a_store, a_dir, 1234, Vec::new(), false).await;

    // /api/fs/list is properly nested at /api/fs/list, enforces admin auth, and succeeds on loopback.
    let unauth_fs = client()
        .get(format!("http://{}/api/fs/list?path=.", a.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_fs.status(), 401);

    let ok_fs = authed(
        reqwest::Method::GET,
        &format!("http://{}/api/fs/list?path=.", a.addr),
        true,
        None,
    )
    .await;
    assert_eq!(ok_fs.status(), 200, "{}", ok_fs.text().await.unwrap());

    // Non-loopback Origin is rejected on both IDE and admin routes.
    let bad_ide_origin = client()
        .get(format!("http://{}/api/fs/list?path=.", a.addr))
        .header("Authorization", "Bearer admin-key")
        .header("Origin", "http://192.168.1.50:5173")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_ide_origin.status(), 403);

    let bad_admin_origin = client()
        .get(format!("http://{}/api/nodes", a.addr))
        .header("Authorization", "Bearer admin-key")
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_admin_origin.status(), 403);

    // Non-loopback peer IP is rejected by require_ide_loopback unless ide_allow_remote = true.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = listener.local_addr().unwrap();
    let mut remote_state = a.state.clone();
    remote_state.ide_allow_remote = false;
    let fake_remote_router = app(remote_state).layer(axum::Extension(axum::extract::ConnectInfo(
        "100.64.0.20:45000".parse::<SocketAddr>().unwrap(),
    )));
    tokio::spawn(async move {
        let _ = axum::serve(listener, fake_remote_router).await;
    });

    let blocked_fs = client()
        .get(format!("http://{proxy_addr}/api/fs/list?path=."))
        .header("Authorization", "Bearer admin-key")
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_fs.status(), 403);

    let blocked_term = client()
        .get(format!("http://{proxy_addr}/api/terminal"))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_term.status(), 403);

    // Opt-in ide_allow_remote = true allows non-loopback peers (still enforcing admin key).
    let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let optin_addr = listener2.local_addr().unwrap();
    let mut optin_state = a.state.clone();
    optin_state.ide_allow_remote = true;
    let optin_router = app(optin_state).layer(axum::Extension(axum::extract::ConnectInfo(
        "100.64.0.20:45000".parse::<SocketAddr>().unwrap(),
    )));
    tokio::spawn(async move {
        let _ = axum::serve(listener2, optin_router).await;
    });

    let optin_unauth = client()
        .get(format!("http://{optin_addr}/api/fs/list?path=."))
        .send()
        .await
        .unwrap();
    assert_eq!(optin_unauth.status(), 401);

    let optin_ok = client()
        .get(format!("http://{optin_addr}/api/fs/list?path=."))
        .header("Authorization", "Bearer admin-key")
        .send()
        .await
        .unwrap();
    assert_eq!(optin_ok.status(), 200);
}

fn signed_beacon(ident: &NodeIdentity, api_port: u16) -> Beacon {
    build_own_beacon(
        ident.id(),
        ident.public_key_hex(),
        "node".into(),
        api_port,
        vec!["peer-model".into()],
        Some("nvidia".into()),
        Some(8_000_000_000),
        Some(1_000_000_000),
        0,
        1234,
        &ident.signing_key().unwrap(),
    )
    .unwrap()
}

async fn discovery_for(
    ident: &NodeIdentity,
    api_port: u16,
) -> (
    SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<crate::discovery::DiscoveryEvent>,
    tokio::sync::watch::Sender<bool>,
) {
    let beacon = signed_beacon(ident, api_port);
    let factory: crate::discovery::BeaconFactory = Box::new(move || Some(beacon.clone()));
    let discovery = UdpDiscovery::new(
        ident.id(),
        "127.0.0.1:0".parse().unwrap(),
        "127.0.0.1:9".parse().unwrap(),
        Duration::from_millis(200),
        Duration::from_millis(400),
        factory,
    )
    .await
    .unwrap();
    let addr = discovery.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        discovery.run(tx, stop_rx).await;
    });
    (addr, rx, stop_tx)
}

fn send_to(beacon: &Beacon, addr: SocketAddr) {
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    socket.send_to(&beacon.to_bytes().unwrap(), addr).unwrap();
}

async fn wait_discovered(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::discovery::DiscoveryEvent>,
    id: &str,
) -> crate::discovery::PeerInfo {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(left, rx.recv())
            .await
            .expect("timed out waiting for a beacon")
        else {
            panic!("discovery channel closed");
        };
        if let crate::discovery::DiscoveryEvent::PeerDiscovered(peer) = event
            && peer.node_id.to_hex() == id
        {
            return peer;
        }
    }
}

async fn wait_lost(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::discovery::DiscoveryEvent>,
    id: &str,
) -> crate::identity::NodeId {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(event) = tokio::time::timeout(left, rx.recv())
            .await
            .expect("timed out waiting for peer loss")
        else {
            panic!("discovery channel closed");
        };
        if let crate::discovery::DiscoveryEvent::PeerLost(node_id) = event
            && node_id.to_hex() == id
        {
            return node_id;
        }
    }
}
