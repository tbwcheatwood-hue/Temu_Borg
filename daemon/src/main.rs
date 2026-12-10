//! Daemon entry point.
//!
//! Usage:
//!   lm-swarm                          # run with default config
//!   lm-swarm --config path/to.toml    # run with config file
//!   lm-swarm --init-config path       # write default config and exit

use clap::Parser;
use lm_swarm_daemon::config::{Config, default_config_path};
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

    let config_path = match args.config {
        Some(path) => path,
        None => default_config_path()?,
    };

    // A missing file is an error. `--init-config` is what writes the loopback,
    // authenticated default. Do not start from an implicit config.
    anyhow::ensure!(
        config_path.exists(),
        "config not found at {} (run lm-swarm --init-config {})",
        config_path.display(),
        config_path.display()
    );
    let mut config = Config::load(&config_path)?;
    config.apply_env_overrides();
    config.validate()?;
    // Keep the path so a runtime coordinator/worker change can be persisted.
    config.config_path = Some(config_path.clone());
    if let Some(dir) = args.data_dir {
        config.node.data_dir = Some(dir.display().to_string());
    }

    tracing::info!(node = %config.node.name, "starting lm-swarm daemon");
    lm_swarm_daemon::run(config).await
}
