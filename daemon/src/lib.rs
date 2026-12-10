//! LM Studio native LAN AI swarm node daemon.
//!
//! Control plane: discovery, registration, trust, scheduling, VRAM brokering.
//! Data plane: OpenAI-compatible gateway, inference routing, streaming.
//!
//! The daemon runs independently of the frontend.

pub mod agents;
pub mod auth;
pub mod capabilities;
pub mod config;
pub mod control;
pub mod data;
pub mod discovery;
pub mod hardware;
pub mod ide;
pub mod identity;
pub mod identity_whois;
pub mod link;
pub mod llama;
pub mod lms;
pub mod mcp;
pub mod orchestrator;
pub mod pipeline;
pub mod process;
pub mod registry;
pub mod repo_memory;
pub mod store;
pub mod telemetry;
pub mod trace;
pub mod tools;

#[cfg(test)]
mod node_pair_test;

pub use config::Config;
pub use hardware::traits::{
    GpuInfo, GpuVendor, HardwareAdapter, HardwareSnapshot, LinkClass, LinkSample, TelemetrySample,
};
pub use identity::{GatewayAuth, NodeId, NodeIdentity, TrustState};
pub use registry::{ModelCapabilities, ModelEntry, ModelRegistry, Quantization};

use crate::control::swarm_broker::NodeClient;
use crate::control::{SchedulingEngine, SwarmControl, VramBroker};
use crate::data::limit::RateLimiter;
use crate::data::routing::Router as DataRouter;
use crate::data::streaming::ProxyClient;
use crate::data::{GatewayState, app};
use crate::discovery::beacon::{UdpDiscoveryOptions, run_udp_supervisor};
use crate::discovery::mdns::run_mdns_supervisor;
use crate::discovery::tailscale::{TailscaleDiscoveryConfig, run_tailscale_supervisor};
use crate::discovery::{
    Beacon, SubnetFilter, build_own_beacon, format_http_origin, peer_from_verified_beacon,
};
use crate::hardware::CommonHardwareAdapter;
use crate::link::RoutePreference;
use crate::llama::{LlamaBins, locate};
use crate::lms::LmsAdapterImpl;
use crate::registry::LoadState;
use crate::store::Store;
use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};

/// How often the model registry is refreshed from LM Studio (`lms ls` is a
/// subprocess, so it is not run on every hardware tick).
const MODEL_REFRESH_INTERVAL: Duration = Duration::from_secs(5);

/// Build the full daemon from config and run until shutdown.
pub async fn run(config: Config) -> Result<()> {
    // --- Identity ---
    let ident_path = NodeIdentity::default_path().context("locating identity path")?;
    let identity = if ident_path.exists() {
        NodeIdentity::load(&ident_path).context("loading node identity")?
    } else {
        let ident = NodeIdentity::generate(config.node.name.clone())?;
        ident.save(&ident_path).context("saving node identity")?;
        info!(node_id = %ident.id(), name = %config.node.name, "generated node identity");
        ident
    };
    // Beacons and node-API requests are signed; a keyless identity is useless.
    let signing_key = identity.signing_key().with_context(|| {
        format!(
            "identity {} has no private key (written by an older version); delete it to regenerate",
            ident_path.display()
        )
    })?;
    let node_id = identity.id();

    // --- Persistence ---
    let data_dir: PathBuf = match &config.node.data_dir {
        Some(dir) => PathBuf::from(dir),
        None => dirs_next::data_dir()
            .context("locating data directory")?
            .join("lm-swarm"),
    };
    std::fs::create_dir_all(&data_dir).context("creating data directory")?;
    let store = Arc::new(Store::open(&data_dir.join("swarm.db")).context("opening store")?);

    // --- Subsystems ---
    let registry: Arc<std::sync::RwLock<ModelRegistry>> =
        Arc::new(std::sync::RwLock::new(ModelRegistry::new()));
    // Beacon model list (std lock, refreshed by the model loop for the sync beacon factory).
    let beacon_models: Arc<std::sync::RwLock<Vec<String>>> =
        Arc::new(std::sync::RwLock::new(Vec::new()));
    let scheduler: Arc<SchedulingEngine> = Arc::new(SchedulingEngine::new());
    scheduler.set_profile(
        store
            .get_scheduling_profile()
            .ok()
            .flatten()
            .unwrap_or(config.scheduling.profile),
    );
    scheduler.set_concurrency_limit(config.scheduling.concurrency_limit_per_node);
    if !config.scheduling.excluded_nodes.is_empty() {
        scheduler.set_excluded(
            config
                .scheduling
                .excluded_nodes
                .iter()
                .filter_map(|s| NodeId::try_from(s.as_str()).ok())
                .collect(),
        );
    }
    for p in &config.scheduling.manual_priorities {
        if let Ok(id) = NodeId::try_from(p.node_id.as_str()) {
            scheduler.set_manual_priority(id, p.priority);
        }
    }

    let vram_broker: Arc<VramBroker> = Arc::new(VramBroker::new(config.vram.clone()));

    // Swarm control holds references to all control-plane engines.
    let swarm: Arc<SwarmControl> = Arc::new(SwarmControl::new(
        config.clone(),
        node_id,
        Arc::clone(&scheduler),
        Arc::clone(&vram_broker),
        Arc::clone(&store),
        Arc::clone(&registry),
    ));
    let gateway_port = config.gateway.bind_addr.port();
    swarm.register_self(
        config.node.name.clone(),
        std::env::consts::OS.to_string(),
        std::env::consts::ARCH.to_string(),
        gateway_port,
    );
    if swarm
        .node_info(&node_id)
        .and_then(|n| n.tailscale_ip)
        .is_none()
    {
        let swarm_ts = Arc::clone(&swarm);
        tokio::spawn(async move {
            if let Some(ip) = discovery::tailscale::detect_local_tailscale_ip_async().await {
                swarm_ts.set_local_tailscale_ip(ip);
            }
        });
    }

    // Data-plane smart router (delegates to control-plane scheduling engine).
    let data_router: Arc<DataRouter> =
        Arc::new(DataRouter::new(Arc::clone(&swarm), Arc::clone(&scheduler)));
    let proxy: Arc<ProxyClient> = Arc::new(ProxyClient::new(Duration::from_secs(
        config.gateway.request_timeout_secs,
    )));

    // --- LM Studio / OpenAI-compatible local inference adapter ---
    let lms: Arc<dyn lms::LmsAdapter> = Arc::new(LmsAdapterImpl::with_base(Some(
        &config.node.effective_inference_base(),
    )));
    if lms.is_installed().await {
        info!(base = %config.node.effective_inference_base(), "local inference backend detected");
    } else {
        // Every lifecycle and inventory call will fail with LmsNotInstalled;
        // the node still serves as a gateway for its peers.
        warn!("local inference backend not detected; this node serves as a gateway/worker");
    }

    // --- Hardware adapter ---
    let hardware: Arc<dyn HardwareAdapter> = Arc::new(CommonHardwareAdapter::new());

    // --- IDE workspace ---
    let mut ide_workspace = match &config.ide.workspace_dir {
        Some(dir) => PathBuf::from(dir),
        None => data_dir.join("ide-workspace"),
    };
    if let Ok(Some(saved)) = store.current_workspace() {
        let saved_path = PathBuf::from(&saved);
        if saved_path.is_dir() {
            ide_workspace = saved_path;
        }
    }
    std::fs::create_dir_all(&ide_workspace)
        .with_context(|| format!("creating IDE workspace at {}", ide_workspace.display()))?;
    info!(path = %ide_workspace.display(), "IDE workspace ready");

    let (rpc_port, rpc_child) = advertise_rpc(&config);
    let beacon_models_for_factory = Arc::clone(&beacon_models);
    let swarm_for_factory = Arc::clone(&swarm);
    let signing_key_for_beacon = signing_key.clone();
    let pub_key_hex = identity.public_key_hex();
    let node_id_for_beacon = node_id;
    let api_port = gateway_port;
    let name = config.node.name.clone();
    let config_inference_port = config.node.inference_port;
    let beacon_factory: Arc<dyn Fn() -> Option<Beacon> + Send + Sync> = Arc::new(move || {
        let models: Vec<String> = beacon_models_for_factory.read().unwrap().clone();
        let (gpu_vendor, vram_total, vram_used) = swarm_for_factory
            .node_info(&node_id_for_beacon)
            .and_then(|n| n.hardware)
            .and_then(|hw| {
                hw.gpus
                    .into_iter()
                    .max_by_key(|g| g.vram_total_bytes.unwrap_or(0))
            })
            .map(|g| {
                (
                    Some(g.vendor.to_string()),
                    g.vram_total_bytes,
                    g.vram_used_bytes,
                )
            })
            .unwrap_or((None, None, None));
        match build_own_beacon(
            node_id_for_beacon,
            pub_key_hex.clone(),
            name.clone(),
            api_port,
            models,
            gpu_vendor,
            vram_total,
            vram_used,
            rpc_port,
            config_inference_port,
            &signing_key_for_beacon,
        ) {
            Ok(beacon) => Some(beacon),
            Err(e) => {
                warn!(error = %e, "could not build discovery beacon");
                None
            }
        }
    });

    let llama_bins = LlamaBins {
        server: locate(config.llama.server_bin.as_deref(), "llama-server"),
        rpc: locate(config.llama.rpc_bin.as_deref(), "rpc-server"),
    };
    if config.llama.enabled && llama_bins.server.is_none() {
        warn!(
            "llama.enabled is set but llama-server was not found; GGUF requests stay on LM Studio"
        );
    }
    let draft = config
        .llama
        .draft_model
        .as_ref()
        .map(std::path::PathBuf::from);

    // Gateway HTTP state.
    let node_client = Arc::new(NodeClient::new(
        signing_key.clone(),
        node_id,
        identity.public_key_hex(),
        Duration::from_secs(config.vram.load_timeout_secs),
    ));
    let tools = {
        let tools = Arc::new(crate::tools::ToolService::bootstrap(&config.tools, &data_dir).await);
        let registry_for_tools = Arc::clone(&registry);
        tools.set_registry_hook(Arc::new(move |model, native| {
            if let Some(entry) = registry_for_tools.write().unwrap().get_mut(model) {
                entry.capabilities.tool_calling = Some(native);
            }
        }));
        tools
    };
    let mcp_router = Arc::new(crate::mcp::distributed::SwarmToolRouter::new(
        Arc::clone(&swarm),
        Arc::clone(&tools),
        Arc::clone(&node_client),
    ));
    // One switch for every tool entry point: agent, REST, and pipeline.
    tools.attach_lockdown(mcp_router.lockdown_handle());
    // External MCP upstreams are independent network services: the daemon
    // probes them but never spawns or owns their processes.
    if !config.mcp.external_servers.is_empty() {
        let upstreams = crate::mcp::upstreams::manager::UpstreamManager::new(
            config.mcp.external_servers.clone(),
        );
        mcp_router.set_upstreams(Arc::clone(&upstreams));
        tokio::spawn(async move { upstreams.start().await });
    }
    let pipelines = Arc::new(crate::pipeline::PipelineExecutor::new(
        Arc::clone(&swarm),
        Arc::clone(&data_router),
        Arc::clone(&proxy),
        Arc::clone(&node_client),
        Arc::clone(&mcp_router),
    ));
    let ide_handle = crate::ide::fs::IdeWorkspace::new(ide_workspace);
    // Tailnet identity cache for `:8080` callers, and the bounded per-node
    // telemetry window that fault triage packs on demand.
    let whois_cache = Arc::new(crate::identity_whois::WhoisCache::from_defaults());
    let triage_registry = Arc::new(crate::control::triage::TriageRegistry::new());
    // Cross-session prefix cache + live TTFT/TPOT feedback (router boost),
    // the bounded W3C span store, the MCP catalog cache and the async task
    // registry, and the on-demand RPC assimilation cluster.
    let prefix_cache = Arc::new(crate::data::prefix_cache::PrefixCache::from_config(
        &config.prefix_cache,
    ));
    let latency = Arc::new(crate::data::prefix_cache::LatencyTracker::from_config(
        &config.prefix_cache,
    ));
    let trace_store = Arc::new(crate::trace::TraceStore::new(
        Arc::clone(&store),
        &config.traces,
    ));
    let catalog_cache = Arc::new(crate::mcp::catalog::CatalogCache::new(Duration::from_secs(
        config.tools.catalog_ttl_secs,
    )));
    let mcp_tasks = Arc::new(crate::mcp::tasks::TaskRegistry::new(
        config.tools.max_async_tasks,
        Duration::from_secs(config.tools.async_task_timeout_secs),
    ));
    let assimilate = crate::control::assimilate::AssimilateManager::new(
        Arc::clone(&swarm),
        llama_bins.clone(),
        config.assimilate.clone(),
        config.llama.clone(),
        mcp_router.tail_hub(),
    );
    let assimilate_handle = Arc::clone(&assimilate);
    // Repo memory: one sync engine and one file watcher per open workspace.
    // The engine shares the MCP lockdown switch, so engaging the lockdown stops
    // file writes immediately.
    let repo_memory = crate::repo_memory::hub::RepoMemoryHub::new(
        Arc::clone(&store),
        Arc::new(mcp_router.lockdown_handle()),
    );
    repo_memory.ensure_watcher(ide_handle.root().as_path());
    let state = GatewayState {
        swarm: Arc::clone(&swarm),
        router: Arc::clone(&data_router),
        proxy,
        node_client: Arc::clone(&node_client),
        lms: Arc::clone(&lms),
        hardware: Arc::clone(&hardware),
        auth: Arc::new(GatewayAuth {
            enabled: config.auth.enabled,
            api_key: config.auth.gateway_api_key.clone(),
            admin_key: config.auth.admin_api_key.clone(),
        }),
        max_body_bytes: config.gateway.max_request_body_bytes,
        request_timeout: Duration::from_secs(config.gateway.request_timeout_secs),
        nonces: Arc::new(Default::default()),
        telemetry: swarm.telemetry(),
        tools,
        mcp_router,
        pipelines,
        limiter: Arc::new(RateLimiter::new(config.gateway.rate_limit_rps)),
        probe_limiter: Arc::new(RateLimiter::new(crate::data::gateway::PROBE_RPS)),
        beacon: Arc::clone(&beacon_factory),
        llama: Arc::new(crate::data::gateway::LlamaRuntime::new(
            config.llama.enabled,
            llama_bins.clone(),
            config.llama.listen_port,
            draft,
            config
                .llama
                .model_dir
                .as_ref()
                .map(std::path::PathBuf::from),
        )),
        orchestrator: {
            let mut orch = config.orchestrator.clone();
            // One margin for admission and for load/unload. Per-card free bytes still come from the hardware snapshot.
            orch.vram_safety_margin_bytes = config.vram.safety_margin_bytes;
            crate::orchestrator::Orchestrator::new(orch, Some(Arc::clone(&store)))
        },
        ide_workspace: ide_handle.clone(),
        ide_snapshots: Arc::new(crate::ide::patch::IdeSnapshotStore::new()),
        ide_allow_remote: config.ide.allow_remote,
        terminals: Arc::new(crate::ide::terminal::TerminalSessionRegistry::new()),
        tool_approvals: Arc::new(crate::tools::approval::ToolApprovalGate::new()),
        compacting_conversations: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        whois: whois_cache,
        triage: Arc::clone(&triage_registry),
        prefix_cache,
        latency,
        traces: Arc::clone(&trace_store),
        catalog: catalog_cache,
        mcp_tasks: Arc::clone(&mcp_tasks),
        assimilate,
        repo_memory,
    };

    // The router and the MCP host read the shared prefix cache and the cached
    // tool catalogs. Both are attached after state assembly, so the same
    // instances serve every handler.
    state.router.set_prefix_cache(Arc::clone(&state.prefix_cache));
    state.mcp_router.set_catalog(Arc::clone(&state.catalog));
    // The `memory_sync` MCP tool syncs the active workspace and announces each
    // run on the swarm tail.
    {
        let ide = state.ide_workspace.clone();
        state.tools.attach_repo_memory(
            Arc::clone(&state.repo_memory),
            Arc::new(move || ide.root()),
            Some(Arc::new(crate::data::gateway::memory::SyncEventSink::new(
                state.mcp_router.tail_hub(),
                Arc::clone(&state.traces),
                state.swarm.config().node.name.clone(),
                state.swarm.identity().to_hex(),
            ))),
        );
    }

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    crate::ide::fs::spawn_watcher(ide_handle, shutdown_rx.clone());

    // --- Discovery (UDP broadcast + multicast + IPv6 supervisor) ---
    let mut background: Vec<tokio::task::JoinHandle<()>> = Vec::new();

    // Bounded telemetry housekeeping: prune old spans, expire async tasks and
    // release an idle assimilation cluster.
    {
        let trace_store = Arc::clone(&trace_store);
        let tasks = Arc::clone(&mcp_tasks);
        let cluster = Arc::clone(&assimilate_handle);
        let mut housekeeping_shutdown = shutdown_rx.clone();
        background.push(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    biased;
                    result = housekeeping_shutdown.changed() => {
                        if result.is_err() || *housekeeping_shutdown.borrow() {
                            break;
                        }
                    }
                    _ = interval.tick() => {
                        if let Err(e) = trace_store.prune().await {
                            warn!(error = %e, "could not prune trace spans");
                        }
                        for expired in tasks.sweep_timeouts() {
                            // A task past its deadline owns no live work.
                            crate::tools::sandbox::kill_task_groups(&expired.task_id);
                        }
                        cluster.tick().await;
                    }
                }
            }
        }));
        background.push(assimilate_handle.spawn_supervisor());
    }
    let probe_timeout = Duration::from_millis(config.discovery.probe_timeout_ms);
    let subnet_filter =
        SubnetFilter::from_config(&config.discovery).context("building discovery subnet filter")?;
    if config.discovery.enabled {
        let bind_addr: SocketAddr = format!("0.0.0.0:{}", config.discovery.broadcast_port)
            .parse()
            .context("parsing discovery bind address")?;
        let broadcast_addr: SocketAddr =
            format!("255.255.255.255:{}", config.discovery.broadcast_port)
                .parse()
                .context("parsing broadcast address")?;
        let multicast_v4_addr = config
            .discovery
            .multicast_v4_addr
            .trim()
            .parse()
            .unwrap_or_else(|_| std::net::Ipv4Addr::new(239, 255, 91, 1));
        let multicast_v6_addr = config
            .discovery
            .multicast_v6_addr
            .trim()
            .parse()
            .unwrap_or_else(|_| std::net::Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0x9101));
        let udp_options = UdpDiscoveryOptions {
            subnet_filter: subnet_filter.clone(),
            multi_interface: true,
            multicast: config.discovery.multicast,
            multicast_v4_addr,
            multicast_v6_addr,
            ipv6: config.discovery.ipv6,
            max_packets_per_sec_per_ip: config.discovery.max_packets_per_sec_per_ip,
            diagnostics: swarm.diagnostics(),
        };
        let (discovery_tx, mut discovery_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::discovery::DiscoveryEvent>();

        let swarm_evt = Arc::clone(&swarm);
        let mut discovery_shutdown = shutdown_rx.clone();
        background.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    result = discovery_shutdown.changed() => {
                        if result.is_err() || *discovery_shutdown.borrow() {
                            break;
                        }
                    }
                    event = discovery_rx.recv() => {
                        let Some(event) = event else { break };
                        let swarm = Arc::clone(&swarm_evt);
                        let probe = tokio::task::spawn_blocking(move || swarm.handle_discovery_event(event))
                            .await
                            .ok()
                            .flatten();
                        if let Some((id, addr)) = probe {
                            spawn_probe(Arc::clone(&swarm_evt), id, addr, probe_timeout);
                        }
                    }
                }
            }
        }));
        let udp_shutdown = shutdown_rx.clone();
        let factory_for_udp = Arc::clone(&beacon_factory);
        let b_interval = Duration::from_secs(config.discovery.broadcast_interval_secs);
        let p_timeout = Duration::from_secs(config.discovery.peer_timeout_secs);
        background.push(tokio::spawn(async move {
            run_udp_supervisor(
                node_id,
                bind_addr,
                broadcast_addr,
                b_interval,
                p_timeout,
                factory_for_udp,
                udp_options,
                discovery_tx,
                udp_shutdown,
            )
            .await;
        }));
    } else {
        info!("UDP discovery disabled");
    }

    if config.discovery.mdns {
        let factory = Arc::clone(&beacon_factory);
        let swarm_mdns = Arc::clone(&swarm);
        let mdns_shutdown = shutdown_rx.clone();
        let mdns_filter = subnet_filter.clone();
        let mdns_diag = swarm.diagnostics();
        background.push(tokio::spawn(async move {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let supervisor = run_mdns_supervisor(
                factory,
                node_id,
                mdns_filter,
                mdns_diag,
                tx,
                mdns_shutdown,
            );
            tokio::pin!(supervisor);
            loop {
                tokio::select! {
                    _ = &mut supervisor => {
                        break;
                    }
                    event = rx.recv() => {
                        let Some(event) = event else { break };
                        let swarm = Arc::clone(&swarm_mdns);
                        let probe = tokio::task::spawn_blocking(move || swarm.handle_discovery_event(event))
                            .await
                            .ok()
                            .flatten();
                        if let Some((id, addr)) = probe {
                            spawn_probe(Arc::clone(&swarm_mdns), id, addr, probe_timeout);
                        }
                    }
                }
            }
        }));
    }

    if config.discovery.tailscale_enabled {
        let ts_cfg = TailscaleDiscoveryConfig {
            poll_interval: Duration::from_secs(config.discovery.tailscale_poll_interval_secs),
            peer_port: config.effective_tailscale_peer_port(),
        };
        let swarm_ts = Arc::clone(&swarm);
        let ts_shutdown = shutdown_rx.clone();
        let ts_filter = subnet_filter.clone();
        let ts_diag = swarm.diagnostics();
        background.push(tokio::spawn(async move {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let supervisor = run_tailscale_supervisor(
                ts_cfg,
                node_id,
                Arc::clone(&swarm_ts),
                ts_filter,
                ts_diag,
                tx,
                ts_shutdown,
            );
            tokio::pin!(supervisor);
            loop {
                tokio::select! {
                    _ = &mut supervisor => {
                        break;
                    }
                    event = rx.recv() => {
                        let Some(event) = event else { break };
                        let swarm = Arc::clone(&swarm_ts);
                        let probe = tokio::task::spawn_blocking(move || swarm.handle_discovery_event(event))
                            .await
                            .ok()
                            .flatten();
                        if let Some((id, addr)) = probe {
                            spawn_probe(Arc::clone(&swarm_ts), id, addr, probe_timeout);
                        }
                    }
                }
            }
        }));
    }

    let mut manual_peer_strings = config.discovery.manual_peers.clone();
    if let Ok(saved_manual) = store.manual_peers() {
        for p in saved_manual {
            if !manual_peer_strings.contains(&p) {
                manual_peer_strings.push(p);
            }
        }
    }
    let manual_peers: Vec<crate::config::PeerAddress> = manual_peer_strings
        .iter()
        .filter_map(|peer| crate::config::parse_manual_peer(peer).ok())
        .collect();
    if !manual_peers.is_empty() {
        let swarm_manual = Arc::clone(&swarm);
        let refresh = Duration::from_secs(config.discovery.peer_timeout_secs.max(15));
        let mut manual_shutdown = shutdown_rx.clone();
        let manual_client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .tcp_keepalive(Duration::from_secs(15))
            .timeout(Duration::from_secs(5))
            .build()
            .ok();
        let manual_filter = subnet_filter.clone();
        background.push(tokio::spawn(async move {
            loop {
                if let Some(ref client) = manual_client {
                    refresh_manual_peers(
                        client,
                        &manual_peers,
                        Arc::clone(&swarm_manual),
                        &manual_filter,
                        probe_timeout,
                    )
                    .await;
                }
                tokio::select! {
                    biased;
                    result = manual_shutdown.changed() => {
                        if result.is_err() || *manual_shutdown.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(refresh) => {}
                }
            }
        }));
    }

    let swarm_pair = Arc::clone(&swarm);
    let pair_client = Arc::clone(&node_client);
    let mut pair_shutdown = shutdown_rx.clone();
    background.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            tokio::select! {
                biased;
                result = pair_shutdown.changed() => {
                    if result.is_err() || *pair_shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    refresh_pairing(Arc::clone(&swarm_pair), Arc::clone(&pair_client)).await;
                }
            }
        }
    }));

    // --- Heartbeat monitor: probe trusted peers over their signed node API ---
    let hb_swarm = Arc::clone(&swarm);
    let hb_client = Arc::clone(&node_client);
    let hb_interval = config.discovery.peer_timeout_secs / 2;
    let hb_timeout = config.discovery.probe_timeout_ms;
    let hb_config = crate::control::heartbeat_monitor::HeartbeatConfig {
        interval_secs: hb_interval.max(5),
        timeout_ms: hb_timeout,
        link_probe_interval_secs: config.discovery.link_probe_interval_secs,
        ..Default::default()
    };
    let hb_monitor = Arc::new(crate::control::heartbeat_monitor::HeartbeatMonitor::new(
        hb_swarm, hb_client, hb_config,
    ));
    let hb_monitor_clone = Arc::clone(&hb_monitor);
    let hb_shutdown = shutdown_rx.clone();
    background.push(tokio::spawn(async move {
        hb_monitor_clone.run(hb_shutdown).await;
    }));
    let reconnect_monitor = Arc::clone(&hb_monitor);
    let reconnect_shutdown = shutdown_rx.clone();
    background.push(tokio::spawn(async move {
        reconnect_monitor.run_reconnect(reconnect_shutdown).await;
    }));

    // --- Telemetry loop: hardware sample for this node ---
    let hw = Arc::clone(&hardware);
    let swarm_tel = Arc::clone(&swarm);
    let orchestrator_hw = Arc::clone(&state.orchestrator);
    let interval_ms = config.hardware.telemetry_interval_ms;
    let triage_loop = Arc::clone(&triage_registry);
    let fault_tail = state.mcp_router.tail_hub();
    let local_name = config.node.name.clone();
    let local_hex = node_id.to_hex();
    let ram_reserve = config.vram.ram_reserve_bytes;
    let lm_offload = std::sync::OnceLock::new();
    let mut fault_state: std::collections::HashMap<crate::identity::NodeId, (bool, String)> =
        std::collections::HashMap::new();
    let mut hardware_shutdown = shutdown_rx.clone();
    background.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
        loop {
            tokio::select! {
                biased;
                result = hardware_shutdown.changed() => {
                    if result.is_err() || *hardware_shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let snapshot = hw.snapshot().await;
                    let mut devices = crate::orchestrator::devices_from_hardware(&node_id.to_hex(), &snapshot.gpus);
                    for peer in swarm_tel.all_nodes() {
                        if peer.node_id == node_id {
                            continue;
                        }
                        let struck = peer.consecutive_failures >= 3
                            || matches!(
                                peer.connection_state,
                                crate::control::ConnectionState::Reconnecting
                                    | crate::control::ConnectionState::Unavailable
                            );
                        orchestrator_hw.observe_peer_network(
                            &peer.node_id.to_hex(),
                            struck,
                            &peer.last_error,
                        );
                        if peer.suspended
                            || !peer.accepting_workloads
                            || peer.connection_state != crate::control::ConnectionState::Connected
                        {
                            continue;
                        }
                        if let Some(remote) = peer.hardware.as_ref() {
                            devices.extend(crate::orchestrator::devices_from_hardware(
                                &peer.node_id.to_hex(),
                                &remote.gpus,
                            ));
                        }
                    }
                    orchestrator_hw.observe_gpus(devices);
                    let offload = if let Some(known) = lm_offload.get().copied() {
                        known
                    } else {
                        let probed = tokio::task::spawn_blocking(crate::lms::cli::gpu_offload_supported).await.unwrap_or(false);
                        let _ = lm_offload.set(probed);
                        probed
                    };
                    orchestrator_hw.observe_host(snapshot.ram_total_bytes, snapshot.ram_available_bytes, ram_reserve, offload);
                    swarm_tel.update_hardware(node_id, snapshot);
                    // Append one triage sample per known node after the hardware
                    // update, so a faulted node keeps a history even when its
                    // heartbeat stops answering.
                    let now_ms = chrono::Utc::now().timestamp_millis();
                    for node in swarm_tel.all_nodes() {
                        triage_loop.observe(node.node_id, triage_sample(&node, now_ms));
                        if node.node_id == node_id {
                            continue;
                        }
                        // Announce a breaker trip or a Direct -> Relay flip once
                        // per transition, so an operator (and the topology
                        // inspector) can request fault triage immediately.
                        let degraded_now = node.circuit_open || node.consecutive_failures >= 3;
                        let path_now = node
                            .tailscale_path
                            .clone()
                            .unwrap_or_else(|| "unknown".into());
                        let (was_degraded, was_path) = fault_state
                            .get(&node.node_id)
                            .cloned()
                            .unwrap_or((false, "unknown".to_string()));
                        if degraded_now && !was_degraded {
                            let _ = fault_tail.publish(crate::ide::tail::SwarmTailEvent {
                                kind: "node_degraded".into(),
                                source_node: node.name.clone(),
                                target_node: local_name.clone(),
                                target_node_id: Some(local_hex.clone()),
                                source_node_id: Some(node.node_id.to_hex()),
                                status: "degraded".into(),
                                message: Some(format!(
                                    "{} tripped after {} failures; triage available",
                                    node.name, node.consecutive_failures
                                )),
                                ..Default::default()
                            });
                        }
                        if was_path == "direct" && path_now == "relay" {
                            let _ = fault_tail.publish(crate::ide::tail::SwarmTailEvent {
                                kind: "node_relay_flip".into(),
                                source_node: node.name.clone(),
                                target_node: local_name.clone(),
                                target_node_id: Some(local_hex.clone()),
                                source_node_id: Some(node.node_id.to_hex()),
                                status: "relay".into(),
                                link_penalty: Some("direct->relay".into()),
                                message: Some(format!("{}, direct -> relay", node.name)),
                                ..Default::default()
                            });
                        }
                        fault_state.insert(node.node_id, (degraded_now, path_now));
                    }
                }
            }
        }
    }));

    // --- Model registry refresh ---
    let lms_reg = Arc::clone(&state.lms);
    let reg = Arc::clone(&registry);
    let beacon_models_reg = Arc::clone(&beacon_models);
    let swarm_reg = Arc::clone(&swarm);
    let mut registry_shutdown = shutdown_rx.clone();
    background.push(tokio::spawn(async move {
        let mut interval = tokio::time::interval(MODEL_REFRESH_INTERVAL);
        loop {
            tokio::select! {
                biased;
                result = registry_shutdown.changed() => {
                    if result.is_err() || *registry_shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    if let Err(e) = refresh_registry(lms_reg.as_ref(), &reg, &beacon_models_reg, swarm_reg.as_ref()).await {
                        warn!(error = %e, "could not refresh model registry from LM Studio");
                    }
                    // Read the saved map on each tick. A role deleted through the
                    // operator API is gone from the store, so a startup snapshot
                    // must not put it back.
                    let saved_roles = match swarm_reg.store().model_roles() {
                        Ok(roles) => roles,
                        Err(e) => {
                            warn!(error = %e, "could not load saved role assignments");
                            std::collections::HashMap::new()
                        }
                    };
                    for (role, model) in saved_roles {
                        let mut reg = reg.write().unwrap();
                        if reg.get(&model).is_some() && reg.candidates_for_role(&role).first().map(|m| m.id.as_str()) != Some(model.as_str()) {
                            let _ = reg.assign_role(&role, &model);
                        }
                    }
                }
            }
        }
    }));

    // --- Gateway HTTP server ---
    let gateway_app = app(state);
    let bind_addr = config.gateway.bind_addr;
    let tls_cert = config.gateway.tls_cert.clone();
    let tls_key = config.gateway.tls_key.clone();
    info!(addr = %bind_addr, auth = config.auth.enabled, "OpenAI-compatible gateway listening");

    let serve_result = serve_gateway(bind_addr, gateway_app, tls_cert, tls_key).await;
    if let Err(e) = serve_result {
        error!(error = %e, "gateway server failed");
    }
    assimilate_handle.shutdown().await;
    let _ = shutdown_tx.send(true);
    for mut task in background {
        tokio::select! {
            _ = &mut task => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {
                task.abort();
                let _ = task.await;
            }
        }
    }
    if let Some(mut child) = rpc_child {
        let _ = child.kill();
        let _ = child.wait();
    }
    info!("daemon shut down gracefully");
    Ok(())
}

fn advertise_rpc(config: &Config) -> (u16, Option<std::process::Child>) {
    if !config.llama.enabled || config.llama.rpc_port == 0 {
        return (0, None);
    }
    let Some(bin) = locate(config.llama.rpc_bin.as_deref(), "rpc-server") else {
        warn!("llama.rpc_port is set but rpc-server was not found; not advertising RPC");
        return (0, None);
    };
    match std::process::Command::new(bin)
        .args(crate::llama::rpc_listen_args(config.llama.rpc_port))
        .spawn()
    {
        Ok(child) => (config.llama.rpc_port, Some(child)),
        Err(e) => {
            warn!(error = %e, "failed to start rpc-server; not advertising RPC");
            (0, None)
        }
    }
}

/// One compact triage sample from a node's current telemetry. Missing readings
/// stay `None`; nothing is invented.
fn triage_sample(
    node: &crate::control::NodeInfo,
    now_ms: i64,
) -> crate::control::triage::TriageSample {
    let metrics = node.active_link_metrics();
    let jitter_ms = metrics
        .and_then(|m| m.jitter_ms)
        .or_else(|| node.link.as_ref().and_then(|l| l.jitter_ms));
    let (gpu_temperature_c, vram_used_percent, nic_saturation_percent) = node
        .hardware
        .as_ref()
        .map(|hw| {
            let gpu = hw
                .gpus
                .iter()
                .filter(|g| g.vram_total_bytes.is_some())
                .max_by_key(|g| g.vram_total_bytes.unwrap_or(0));
            let vram = gpu.and_then(|g| match (g.vram_used_bytes, g.vram_total_bytes) {
                (Some(used), Some(total)) if total > 0 => {
                    Some(((used as f64 / total as f64) * 100.0) as f32)
                }
                _ => None,
            });
            (
                gpu.and_then(|g| g.temperature_c),
                vram,
                hw.nic.and_then(|n| n.saturation_percent),
            )
        })
        .unwrap_or((None, None, None));
    crate::control::triage::TriageSample {
        timestamp_ms: now_ms,
        rtt_ms: node.effective_rtt_ms(),
        jitter_ms,
        path: node.tailscale_path.clone(),
        cpu_temperature_c: node.hardware.as_ref().and_then(|h| h.cpu_temperature_c),
        gpu_temperature_c,
        vram_used_percent,
        nic_saturation_percent,
        failures: node.consecutive_failures,
        availability: node.operational_state().to_string(),
    }
}

fn spawn_probe(
    swarm: Arc<SwarmControl>,
    node: crate::identity::NodeId,
    addr: SocketAddr,
    timeout: Duration,
) {
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || {
            crate::link::TcpLinkProber::new(timeout).probe_blocking(node, addr)
        })
        .await;
        match result {
            Ok(result) => swarm.record_endpoint_probe(node, addr, result),
            Err(e) => warn!(error = %e, "link probe task failed"),
        }
    });
}

async fn refresh_manual_peers(
    client: &reqwest::Client,
    peers: &[crate::config::PeerAddress],
    swarm: Arc<SwarmControl>,
    subnet_filter: &SubnetFilter,
    probe_timeout: Duration,
) {
    for peer_addr in peers {
        let resolved = match peer_addr.resolve().await {
            Ok(addrs) => addrs,
            Err(e) => {
                warn!(peer = %peer_addr, error = %e, "could not resolve manual peer");
                continue;
            }
        };
        for addr in resolved {
            if !subnet_filter.allows_ip(addr.ip()) {
                warn!(%addr, peer = %peer_addr, "skipping manual peer outside allowed subnets");
                continue;
            }
            let url = format!(
                "{}/api/node/identity",
                format_http_origin(addr.ip(), addr.port())
            );
            let response = match client.get(&url).send().await {
                Ok(response) => response,
                Err(e) => {
                    warn!(%addr, peer = %peer_addr, error = %e, "manual peer unreachable");
                    continue;
                }
            };
            if !response.status().is_success() {
                warn!(%addr, status = %response.status(), "manual peer identity request failed");
                continue;
            }
            let beacon = match response.json::<Beacon>().await {
                Ok(beacon) => beacon,
                Err(e) => {
                    warn!(%addr, error = %e, "manual peer identity was not a signed beacon");
                    continue;
                }
            };
            let Some(mut peer) = peer_from_verified_beacon(&beacon, addr.ip()) else {
                warn!(%addr, "manual peer beacon failed verification");
                continue;
            };
            peer.api_port = addr.port();
            peer.source = crate::link::DiscoverySource::Manual;
            let swarm_probe = Arc::clone(&swarm);
            let probe = tokio::task::spawn_blocking(move || {
                swarm_probe
                    .handle_discovery_event(crate::discovery::DiscoveryEvent::PeerDiscovered(peer))
            })
            .await
            .ok()
            .flatten();
            if let Some((id, probe_addr)) = probe {
                if let crate::config::PeerAddress::HostPort { host, .. } = peer_addr {
                    swarm.annotate_endpoint_host(id, probe_addr.ip(), probe_addr.port(), host);
                }
                spawn_probe(Arc::clone(&swarm), id, probe_addr, probe_timeout);
            }
            break;
        }
    }
}

async fn refresh_pairing(swarm: Arc<SwarmControl>, client: Arc<NodeClient>) {
    use crate::identity::TrustState;
    let peers: Vec<_> = swarm
        .all_nodes()
        .into_iter()
        .filter(|n| {
            n.node_id != swarm.identity()
                && n.api_port != 0
                && matches!(n.trust, TrustState::Trusted | TrustState::Paired)
        })
        .map(|n| n.node_id)
        .collect();
    for id in peers {
        let eps = swarm.select_endpoints_for(&id, RoutePreference::HighReliability);
        let addrs: Vec<SocketAddr> = if eps.is_empty() {
            swarm
                .node_info(&id)
                .map(|n| vec![SocketAddr::new(n.address, n.api_port)])
                .unwrap_or_default()
        } else {
            eps.into_iter().map(|e| e.socket_addr()).collect()
        };
        let mut last_err = None;
        let mut done = false;
        for addr in addrs {
            match client.trusts_us(addr).await {
                Ok(trusts) => {
                    swarm.note_reciprocal_trust(id, trusts);
                    done = true;
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        if !done && let Some(e) = last_err {
            warn!(node = %id, error = %e, "could not ask peer whether it trusts us");
        }
    }
}

async fn serve_gateway(
    bind_addr: SocketAddr,
    gateway_app: axum::Router,
    tls_cert: Option<String>,
    tls_key: Option<String>,
) -> Result<()> {
    let cert = tls_cert.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let key = tls_key.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let (Some(cert), Some(key)) = (cert, key) {
        let tls = axum_server::tls_rustls::RustlsConfig::from_pem_file(cert, key)
            .await
            .with_context(|| format!("loading TLS material {cert} / {key}"))?;
        let handle = axum_server::Handle::new();
        let shutdown = handle.clone();
        tokio::spawn(async move {
            shutdown_signal().await;
            shutdown.graceful_shutdown(Some(Duration::from_secs(30)));
        });
        axum_server::bind_rustls(bind_addr, tls)
            .handle(handle)
            .serve(gateway_app.into_make_service_with_connect_info::<SocketAddr>())
            .await
            .context("serving https gateway")?;
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("binding gateway to {bind_addr}"))?;
    axum::serve(
        listener,
        gateway_app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await
    .context("serving gateway")?;
    Ok(())
}

/// Resolve on Ctrl+C (interactive) or SIGTERM (service manager).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutdown signal received; draining in-flight requests");
}

/// Rebuild this node's inventory from `lms ls` and its loaded set from `lms status`.
async fn refresh_registry(
    lms: &dyn lms::LmsAdapter,
    registry: &std::sync::RwLock<ModelRegistry>,
    beacon_models: &std::sync::RwLock<Vec<String>>,
    swarm: &SwarmControl,
) -> Result<()> {
    let node_id = swarm.identity();
    let models = lms
        .list_models()
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    // REST /v1/models reports `loaded: false` for everything; only the CLI knows.
    let loaded = lms
        .status()
        .await
        .map(|s| s.models_loaded)
        .unwrap_or_default();
    let previous_roles: std::collections::HashMap<String, Vec<String>> = {
        let reg = registry.read().unwrap();
        models
            .iter()
            .filter_map(|m| {
                reg.get(&m.identifier)
                    .map(|e| (m.identifier.clone(), e.roles.clone()))
            })
            .collect()
    };
    let previous_tools: std::collections::HashMap<String, Option<bool>> = {
        let reg = registry.read().unwrap();
        models
            .iter()
            .filter_map(|m| {
                reg.get(&m.identifier)
                    .map(|e| (m.identifier.clone(), e.capabilities.tool_calling))
            })
            .collect()
    };

    let entries: Vec<ModelEntry> = models
        .iter()
        .map(|m| {
            let mut entry = ModelEntry::new(
                m.identifier.clone(),
                m.display_name.clone().unwrap_or_default(),
            );
            entry.host_node = Some(node_id);
            entry.quantization = m
                .quantization
                .as_deref()
                .map(parse_quant)
                .unwrap_or(Quantization::Unknown);
            entry.context_window = m.context_length;
            entry.format = m.format.clone();
            entry.memory_requirement_bytes = m.size_bytes;
            entry.roles = previous_roles
                .get(&m.identifier)
                .cloned()
                .unwrap_or_default();
            entry.capabilities.tool_calling = previous_tools.get(&m.identifier).copied().flatten();
            entry.updated_at = chrono::Utc::now().timestamp();
            entry
        })
        .collect();
    let beacon_list: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    {
        let mut reg = registry.write().unwrap();
        reg.replace_node_models(node_id, entries);
        // This node owns the instance, so its load state is the authority.
        for m in &models {
            let state = if loaded.iter().any(|l| l == &m.identifier) {
                LoadState::Loaded
            } else {
                LoadState::Unloaded
            };
            reg.set_load_state(&m.identifier, node_id, state);
        }
    }
    *beacon_models.write().unwrap() = beacon_list;
    Ok(())
}

fn parse_quant(q: &str) -> Quantization {
    match q.to_lowercase().as_str() {
        "q4_0" => Quantization::Q4_0,
        "q4_km" | "q4_k_m" | "q4_k" => Quantization::Q4_K_M,
        "q5_km" | "q5_k_m" | "q5_k" => Quantization::Q5_K_M,
        "q6_k" => Quantization::Q6_K,
        "q8_0" => Quantization::Q8_0,
        "f16" => Quantization::F16,
        "f32" => Quantization::F32,
        other => Quantization::Other(other.to_string()),
    }
}
