use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::Parser;
use tracing_subscriber::EnvFilter;

use openoid_gateway::config::Config;
use openoid_gateway::metrics::metrics_app;
use openoid_gateway::registry::Registry;
use openoid_gateway::{AppState, app};

#[derive(Debug, Parser)]
#[command(name = "openoid-gateway", version)]
struct Cli {
    /// Path to gateway.toml
    #[arg(
        long,
        env = "OPENOID_GW_CONFIG",
        default_value = "/etc/openoid/gateway.toml"
    )]
    config: PathBuf,

    /// Validate the config, registry and servers files, then exit
    #[arg(long)]
    check: bool,

    /// GET /health on the configured bind and exit 0 (healthy) or 1
    #[arg(long)]
    healthcheck: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if cli.healthcheck {
        match healthcheck(&cli.config).await {
            Ok(true) => std::process::exit(0),
            Ok(false) => std::process::exit(1),
            Err(err) => {
                eprintln!("healthcheck failed: {err:#}");
                std::process::exit(1);
            }
        }
    }

    init_tracing();

    let config = Config::load(&cli.config)?;
    let registry = Registry::load(
        std::path::Path::new(&config.registry.path),
        std::path::Path::new(&config.registry.servers),
    )?;

    if cli.check {
        println!(
            "config ok: {} endpoints, {} providers, {} backends",
            registry.endpoints.len(),
            registry.providers.len(),
            registry.servers.len()
        );
        return Ok(());
    }

    let addr = config.bind_addr()?;
    let state = AppState::new(config, registry)?;
    let mut catalog_etag: Option<String> = None;
    if let Err(err) = state.refresh_catalog(&mut catalog_etag).await {
        tracing::warn!(
            error = %err.message,
            "initial catalog fetch failed; serving the hosted registry only"
        );
    }
    state.probe_backends().await;

    let refresh_state = state.clone();
    let refresh_interval = state.config.control.catalog_refresh;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(refresh_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        let mut etag = catalog_etag;
        loop {
            ticker.tick().await;
            if let Err(err) = refresh_state.refresh_catalog(&mut etag).await {
                tracing::debug!(
                    error = %err.message,
                    "catalog refresh failed; keeping the current registry"
                );
            }
        }
    });

    let probe_state = state.clone();
    let probe_interval = state.config.registry.probe_interval;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(probe_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            ticker.tick().await;
            probe_state.probe_backends().await;
        }
    });

    let crawler_state = state.clone();
    let crawler_refresh = state.config.instrumentation.crawler_ip_refresh;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(crawler_refresh);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if let Err(err) = crawler_state.refresh_crawler_ips().await {
                tracing::warn!(
                    error = %err,
                    "crawler ip list refresh failed; UA-only classification remains"
                );
            }
        }
    });

    if let Some(metrics_addr) = state.config.metrics_addr()? {
        let metrics_listener = tokio::net::TcpListener::bind(metrics_addr)
            .await
            .with_context(|| format!("binding metrics listener {metrics_addr}"))?;
        let metrics_state = state.clone();
        tracing::info!(%metrics_addr, "metrics listening");
        tokio::spawn(async move {
            if let Err(err) = axum::serve(metrics_listener, metrics_app(metrics_state)).await {
                tracing::error!(error = %err, "metrics server failed");
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    let endpoints = state.registry.load().endpoints.len();
    tracing::info!(
        %addr,
        endpoints,
        backends = state.upstream.backends.len(),
        "openoid-gateway listening"
    );

    axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;
    Ok(())
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

async fn healthcheck(config_path: &std::path::Path) -> anyhow::Result<bool> {
    let config = Config::load(config_path)?;
    let host = config.healthcheck_host()?;
    let url = format!("http://{host}/health");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()?;
    match client.get(&url).send().await {
        Ok(response) => Ok(response.status().is_success()),
        Err(err) => bail!("GET {url}: {err}"),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
