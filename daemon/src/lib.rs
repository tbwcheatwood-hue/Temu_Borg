//! LM Studio native LAN AI swarm node daemon.
//!
//! Control plane: discovery, registration, telemetry, roles, health, scheduling.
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
pub mod telemetry;

pub use config::Config;
pub use identity::{GatewayAuth, NodeId, NodeIdentity, TrustState};
pub use registry::{ModelCapabilities, ModelEntry, ModelRegistry, Quantization};
pub use hardware::traits::{GpuInfo, GpuVendor, HardwareAdapter, HardwareSnapshot, LinkClass, LinkSample, TelemetrySample};

use crate::control::{SchedulingEngine, SwarmControl, VramBroker};
use crate::data::{gateway, OpenAIGateway, streaming::ProxyClient};
use crate::data::routing::Router as DataRouter;
use crate::discovery::{build_own_beacon, BeaconFactory, UdpDiscovery};
use crate::hardware::CommonHardwareAdapter;
use crate::lms::{LmsAdapter, LmsAdapterImpl, MockLmsAdapter};
use crate::link::TcpLinkProber;
use crate::registry::LoadState;
use crate::store::Store;
use crate::telemetry::stream::TelemetryService;
use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::signal;
use tracing::{error, info, warn};

/// Build the full daemon from config and run until shutdown.
pub async fn run(config: Config) -> Result<()> {
    // --- Identity ---
    let ident_path = NodeIdentity::default_path()
        .context("locating identity path")?;
    let identity = if ident_path.exists() {
        NodeIdentity::load(&ident_path).context("loading node identity")?
    } else {
        let ident = NodeIdentity::generate(config.node.name.clone())?;
        ident.save(&ident_path).context("saving node identity")?;
        info!(node_id = %ident.id(), name = %config.node.name, "generated node identity");
        ident
    };
    let node_id = identity.id();

    // --- Persistence ---
    let data_dir = dirs_next::data_dir()
        .context("locating data directory")?
        .join("lm-swarm");
    std::fs::create_dir_all(&data_dir).context("creating data directory")?;
    let store = Arc::new(Store::open(&data_dir.join("swarm.db")).context("opening store")?);

    // --- Subsystems ---
    let registry: Arc<std::sync::RwLock<ModelRegistry>> =
        Arc::new(std::sync::RwLock::new(ModelRegistry::new()));
    // Beacon model list (std lock, refreshed by telemetry loop for the sync beacon factory).
    let beacon_models: Arc<std::sync::RwLock<Vec<String>>> =
        Arc::new(std::sync::RwLock::new(Vec::new()));
    let telemetry: Arc<TelemetryService> = Arc::new(TelemetryService::new());
    let scheduler: Arc<SchedulingEngine> = Arc::new(SchedulingEngine::new());
    scheduler.set_profile(config.scheduling.profile.clone());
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

    let gateway: Arc<OpenAIGateway> = Arc::new(OpenAIGateway::new());

    // Swarm control holds references to all control-plane engines.
    let swarm: Arc<SwarmControl> = Arc::new(SwarmControl::new(
        config.clone(),
        node_id,
        Arc::clone(&scheduler),
        Arc::clone(&vram_broker),
        Arc::clone(&store),
        Arc::clone(&registry),
        Arc::clone(&telemetry),
    ));
    gateway.set_control(Arc::clone(&swarm));

    // Data-plane smart router (delegates to control-plane scheduling engine).
    let data_router: Arc<DataRouter> = Arc::new(DataRouter::new(
        Arc::clone(&swarm),
        Arc::clone(&scheduler),
    ));
    let proxy: Arc<ProxyClient> = Arc::new(ProxyClient::new());

    // Register self.
    swarm.register_self(
        config.node.name.clone(),
        std::env::consts::OS.to_string(),
        std::env::consts::ARCH.to_string(),
        config.node.listen_addr,
    );

    // --- LM Studio adapter ---
    let lms: Arc<dyn LmsAdapter> = if LmsAdapterImpl::new().cli().is_installed() {
        info!("LM Studio CLI detected");
        Arc::new(LmsAdapterImpl::new())
    } else {
        warn!("LM Studio CLI (lms) not found on PATH; running in discovery-only mode");
        Arc::new(MockLmsAdapter::default())
    };

    // --- Hardware adapter ---
    let hardware: Arc<dyn HardwareAdapter> = Arc::new(CommonHardwareAdapter::new());

    // --- Discovery (UDP beacon) ---
    let beacon_models_for_factory = Arc::clone(&beacon_models);
    let lms_for_beacon = Arc::clone(&lms);
    let node_id_for_beacon = node_id;
    let listen_addr = config.node.listen_addr;
    let name = config.node.name.clone();
    let build_beacon: BeaconFactory = Box::new(move || {
        let models: Vec<String> = beacon_models_for_factory
            .read()
            .unwrap()
            .iter()
            .cloned()
            .collect();
        build_own_beacon(
            node_id_for_beacon,
            name.clone(),
            listen_addr,
            models,
            None,
            None,
            None,
        )
    });
    let broadcast_addr: SocketAddr = format!("255.255.255.255:{}", config.discovery.broadcast_port)
        .parse()
        .context("parsing broadcast address")?;
    let (discovery_tx, mut discovery_rx) = tokio::sync::mpsc::unbounded_channel::<
        crate::discovery::DiscoveryEvent,
    >();
    let mut discovery = UdpDiscovery::new(
        config.node.listen_addr,
        broadcast_addr,
        Duration::from_secs(config.discovery.broadcast_interval_secs),
        Duration::from_secs(config.discovery.peer_timeout_secs),
        build_beacon,
    )
    .context("binding discovery socket")?;

    // --- Link prober ---
    let link_prober = TcpLinkProber::new(Duration::from_millis(config.discovery.probe_timeout_ms));
    let _ = link_prober; // used in handshake phase (Phase 2+)

    // Spawn discovery event handler.
    let swarm_evt = Arc::clone(&swarm);
    tokio::spawn(async move {
        while let Some(event) = discovery_rx.recv().await {
            swarm_evt.handle_discovery_event(event);
        }
    });

    // Spawn telemetry + model-registry refresh loop.
    let hw = Arc::clone(&hardware);
    let tel = Arc::clone(&telemetry);
    let swarm_tel = Arc::clone(&swarm);
    let reg = Arc::clone(&registry);
    let beacon_models_tel = Arc::clone(&beacon_models);
    let lms_tel = Arc::clone(&lms);
    let node_id_tel = node_id;
    let interval_ms = config.hardware.telemetry_interval_ms;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(interval_ms));
        loop {
            interval.tick().await;
            let hw = hw.snapshot().await;
            let sample = crate::hardware::traits::TelemetrySample {
                node_id: node_id_tel.to_hex(),
                timestamp: chrono::Utc::now().timestamp(),
                hardware: hw.clone(),
                link: None,
                inference: None,
            };
            tel.publish(sample.clone());
            swarm_tel.update_hardware(node_id_tel, hw);
            // Refresh model registry from local LM Studio.
            if let Ok(models) = lms_tel.list_models().await {
                let mut r = reg.write().unwrap();
                let mut beacon_list: Vec<String> = Vec::new();
                for m in &models {
                    let mut entry = ModelEntry::new(
                        m.identifier.clone(),
                        m.display_name.clone().unwrap_or_default(),
                    );
                    entry.load_state = if m.loaded {
                        LoadState::Loaded
                    } else {
                        LoadState::Unloaded
                    };
                    entry.host_node = Some(node_id_tel);
                    entry.quantization = m
                        .quantization
                        .as_deref()
                        .and_then(|q| Some(parse_quant(q)))
                        .unwrap_or(Quantization::Unknown);
                    entry.context_window = m.context_length;
                    entry.format = m.format.clone();
                    entry.updated_at = chrono::Utc::now().timestamp();
                    r.upsert(entry.clone());
                    beacon_list.push(m.identifier.clone());
                }
                drop(r);
                *beacon_models_tel.write().unwrap() = beacon_list;
            }
        }
    });

    // Spawn discovery beacon loop.
    let disc_task = tokio::spawn(async move {
        discovery.run(discovery_tx).await;
    });

    // --- Gateway HTTP server ---
    let gateway_app = gateway::app(
        Arc::clone(&gateway),
        Arc::clone(&swarm),
        Arc::clone(&data_router),
        Arc::clone(&proxy),
    );
    let listener = tokio::net::TcpListener::bind(config.gateway.bind_addr)
        .await
        .with_context(|| format!("binding gateway to {}", config.gateway.bind_addr))?;
    info!(addr = %config.gateway.bind_addr, "OpenAI-compatible gateway listening");

    // --- Graceful shutdown ---
    let (gateway_shutdown_tx, gateway_shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let serve_task = tokio::spawn(async move {
        axum::serve(listener, gateway_app)
            .with_graceful_shutdown(async move {
                let _ = gateway_shutdown_rx.await;
            })
            .await
    });

    // Wait for Ctrl+C.
    signal::ctrl_c().await.context("waiting for shutdown signal")?;
    info!("shutdown signal received");

    let _ = gateway_shutdown_tx.send(());
    disc_task.abort();
    serve_task.abort();

    info!("daemon shut down gracefully");
    Ok(())
}

fn parse_quant(q: &str) -> Quantization {
    match q.to_lowercase().as_str() {
        "q4_0" => Quantization::Q4_0,
        "q4_km" | "q4_k_m" => Quantization::Q4_K_M,
        "q5_km" | "q5_k_m" => Quantization::Q5_K_M,
        "q6_k" => Quantization::Q6_K,
        "q8_0" => Quantization::Q8_0,
        "f16" => Quantization::F16,
        "f32" => Quantization::F32,
        other => Quantization::Other(other.to_string()),
    }
}
