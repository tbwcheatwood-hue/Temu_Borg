//! Daemon entry point.
//!
//! Usage:
//!   lm-swarm                          # run with default config
//!   lm-swarm --config path/to.toml    # run with config file
//!   lm-swarm --init-config path       # write default config and exit

use clap::Parser;
use lm_swarm_daemon::config::{Config, default_config_path};
use lm_swarm_daemon::identity::NodeIdentity;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Parser, Debug)]
#[command(author, version, about = "LM Studio LAN AI Swarm Node Daemon", long_about = None)]
struct Args {
    #[arg(long, value_name = "FILE")]
    config: Option<std::path::PathBuf>,

    #[arg(long, value_name = "FILE")]
    init_config: Option<std::path::PathBuf>,

    #[arg(long, value_name = "DIR")]
    data_dir: Option<std::path::PathBuf>,

    #[arg(long, default_value = "info")]
    log_level: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&args.log_level)),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    if let Some(path) = &args.init_config {
        Config::write_default(path)?;
        tracing::info!(path = %path.display(), "default config written");
        return Ok(());
    }

    let config_path = args
        .config
        .clone()
        .unwrap_or_else(|| default_config_path().unwrap());

    let config = if config_path.exists() {
        Config::load(&config_path)?
    } else {
        tracing::warn!(path = %config_path.display(), "config not found, using defaults");
        Config::default()
    };

    tracing::info!(node = %config.node.name, "starting lm-swarm daemon");
    lm_swarm_daemon::run(config).await
}
