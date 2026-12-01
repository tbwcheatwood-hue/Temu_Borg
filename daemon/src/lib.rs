//! LM Studio native LAN AI swarm node daemon.
//!
//! Control plane: discovery, registration, trust, scheduling, VRAM brokering.
//! Data plane: OpenAI-compatible gateway, inference routing, streaming.
//!
//! The daemon runs independently of the frontend.

pub mod auth;
pub mod config;
pub mod control;
pub mod data;
pub mod discovery;
pub mod hardware;
pub mod identity;
pub mod link;
pub mod lms;
pub mod registry;
pub mod store;

pub use config::Config;
pub use identity::{GatewayAuth, NodeId, NodeIdentity, TrustState};
pub use registry::{ModelCapabilities, ModelEntry, ModelRegistry, Quantization};
pub use hardware::traits::{GpuInfo, GpuVendor, HardwareAdapter, HardwareSnapshot, LinkClass, LinkSample, TelemetrySample};

use crate::control::{SchedulingEngine, SwarmControl, VramBroker};
use crate::control::swarm_broker::NodeClient;
use crate::data::routing::Router as DataRouter;
use crate::data::streaming::ProxyClient;
use crate::data::{app, GatewayState};
use crate::discovery::{build_own_beacon, BeaconFactory, UdpDiscovery};
use crate::hardware::CommonHardwareAdapter;
use crate::registry::LoadState;
use crate::lms::LmsAdapterImpl;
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
    let registry: Arc<std::sync::RwLock<ModelRegistry>> = Arc::new(std::sync::RwLock::new(ModelRegistry::new()));
    // Beacon model list (std lock, refreshed by the model loop for the sync beacon factory).
    let beacon_models: Arc<std::sync::RwLock<Vec<String>>> = Arc::new(std::sync::RwLock::new(Vec::new()));
    let scheduler: Arc<SchedulingEngine> = Arc::new(SchedulingEngine::new());
    scheduler.set_profile(config.scheduling.profile.clone());
    scheduler.set_concurrency_limit(config.scheduling.concurrency_limit_per_node);
    if !config.scheduling.excluded_nodes.is_empty() {
        scheduler.set_excluded(
            config.scheduling.excluded_nodes.iter().filter_map(|s| NodeId::try_from(s.as_str()).ok()).collect(),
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

    // Data-plane smart router (delegates to control-plane scheduling engine).
    let data_router: Arc<DataRouter> = Arc::new(DataRouter::new(Arc::clone(&swarm), Arc::clone(&scheduler)));
    let proxy: Arc<ProxyClient> = Arc::new(ProxyClient::new(Duration::from_secs(config.gateway.request_timeout_secs)));

    // --- LM Studio adapter ---
    let lms: Arc<dyn lms::LmsAdapter> = Arc::new(LmsAdapterImpl::new());
    if lms.is_installed().await {
        info!("LM Studio CLI detected");
    } else {
        // Every lifecycle and inventory call will fail with LmsNotInstalled;
        // the node still serves as a gateway for its peers.
        warn!("LM Studio CLI (lms) not found on PATH; this node cannot host models");
    }

    // --- Hardware adapter ---
    let hardware: Arc<dyn HardwareAdapter> = Arc::new(CommonHardwareAdapter::new());

    // Gateway HTTP state.
    let node_client = Arc::new(NodeClient::new(
        signing_key.clone(),
        node_id,
        identity.public_key_hex(),
        Duration::from_secs(config.vram.load_timeout_secs),
    ));
    let state = GatewayState {
        swarm: Arc::clone(&swarm),
        router: Arc::clone(&data_router),
        proxy,
        node_client,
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
    };

    // --- Discovery (UDP beacon) ---
    let mut discovery_task: Option<tokio::task::JoinHandle<()>> = None;
    if config.discovery.enabled {
        let beacon_models_for_factory = Arc::clone(&beacon_models);
        let swarm_for_factory = Arc::clone(&swarm);
        let signing_key_for_beacon = signing_key.clone();
        let pub_key_hex = identity.public_key_hex();
        let node_id_for_beacon = node_id;
        let api_port = gateway_port;
        let name = config.node.name.clone();
        let build_beacon: BeaconFactory = Box::new(move || {
            let models: Vec<String> = beacon_models_for_factory.read().unwrap().clone();
            let (gpu_vendor, vram_total, vram_used) = swarm_for_factory
                .node_info(&node_id_for_beacon)
                .and_then(|n| n.hardware)
                .and_then(|hw| hw.gpus.into_iter().max_by_key(|g| g.vram_total_bytes.unwrap_or(0)))
                .map(|g| (Some(g.vendor.to_string()), g.vram_total_bytes, g.vram_used_bytes))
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
                &signing_key_for_beacon,
            ) {
                Ok(beacon) => Some(beacon),
                Err(e) => {
                    warn!(error = %e, "could not build discovery beacon");
                    None
                }
            }
        });

        // Peers listen on the broadcast port, so that is also where our beacons go.
        let bind_addr: SocketAddr = format!("0.0.0.0:{}", config.discovery.broadcast_port)
            .parse()
            .context("parsing discovery bind address")?;
        let broadcast_addr: SocketAddr = format!("255.255.255.255:{}", config.discovery.broadcast_port)
            .parse()
            .context("parsing broadcast address")?;
        let (discovery_tx, mut discovery_rx) = tokio::sync::mpsc::unbounded_channel::<crate::discovery::DiscoveryEvent>();
        let discovery = UdpDiscovery::new(
            node_id,
            bind_addr,
            broadcast_addr,
            Duration::from_secs(config.discovery.broadcast_interval_secs),
            Duration::from_secs(config.discovery.peer_timeout_secs),
            build_beacon,
        )
        .await
        .context("binding discovery socket")?;

        // Discovery events touch SQLite, so they run on the blocking pool.
        let swarm_evt = Arc::clone(&swarm);
        tokio::spawn(async move {
            while let Some(event) = discovery_rx.recv().await {
                let swarm = Arc::clone(&swarm_evt);
                let _ = tokio::task::spawn_blocking(move || swarm.handle_discovery_event(event)).await;
            }
        });
        discovery_task = Some(tokio::spawn(async move {
            discovery.run(discovery_tx).await;
        }));
    } else {
        info!("discovery disabled; only this node's models are routable");
    }

    // --- Telemetry loop: hardware sample for this node ---
    let hw = Arc::clone(&hardware);
    let swarm_tel = Arc::clone(&swarm);
    let interval_ms = config.hardware.telemetry_interval_ms;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
        loop {
            interval.tick().await;
            let snapshot = hw.snapshot().await;
            swarm_tel.update_hardware(node_id, snapshot);
        }
    });

    // --- Model registry refresh ---
    let lms_reg = Arc::clone(&state.lms);
    let reg = Arc::clone(&registry);
    let beacon_models_reg = Arc::clone(&beacon_models);
    let swarm_reg = Arc::clone(&swarm);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(MODEL_REFRESH_INTERVAL);
        loop {
            interval.tick().await;
            if let Err(e) = refresh_registry(lms_reg.as_ref(), &reg, &beacon_models_reg, swarm_reg.as_ref()).await {
                warn!(error = %e, "could not refresh model registry from LM Studio");
            }
        }
    });

    // --- Gateway HTTP server ---
    let gateway_app = app(state);
    let listener = tokio::net::TcpListener::bind(config.gateway.bind_addr)
        .await
        .with_context(|| format!("binding gateway to {}", config.gateway.bind_addr))?;
    info!(addr = %config.gateway.bind_addr, auth = config.auth.enabled, "OpenAI-compatible gateway listening");

    // --- Serve until SIGINT or SIGTERM, then drain in-flight requests ---
    let serve_task = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, gateway_app)
            .with_graceful_shutdown(shutdown_signal())
            .await
        {
            error!(error = %e, "gateway server failed");
        }
    });
    serve_task.await.ok();

    if let Some(task) = discovery_task {
        task.abort();
    }
    info!("daemon shut down gracefully");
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
    let models = lms.list_models().await.map_err(|e| anyhow::anyhow!("{e}"))?;
    // REST /v1/models reports `loaded: false` for everything; only the CLI knows.
    let loaded = lms.status().await.map(|s| s.models_loaded).unwrap_or_default();

    let entries: Vec<ModelEntry> = models
        .iter()
        .map(|m| {
            let mut entry = ModelEntry::new(m.identifier.clone(), m.display_name.clone().unwrap_or_default());
            entry.load_state = if loaded.iter().any(|l| l == &m.identifier) {
                LoadState::Loaded
            } else {
                LoadState::Unloaded
            };
            entry.host_node = Some(node_id);
            entry.quantization = m.quantization.as_deref().map(parse_quant).unwrap_or(Quantization::Unknown);
            entry.context_window = m.context_length;
            entry.format = m.format.clone();
            entry.memory_requirement_bytes = m.size_bytes;
            entry.updated_at = chrono::Utc::now().timestamp();
            entry
        })
        .collect();
    let beacon_list: Vec<String> = entries.iter().map(|e| e.id.clone()).collect();
    registry.write().unwrap().replace_node_models(node_id, entries);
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
