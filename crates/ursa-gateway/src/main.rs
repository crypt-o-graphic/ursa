//! `ursa-gateway`: serves Ursa share links to browsers (`docs/design.md`, "Links for people
//! without Ursa").
//!
//! It holds no account and no key that opens anything. It checks that whoever opens a link holds
//! it (a signature by the link's access key), keeps a DPoP-bound session per open, and fetches the
//! link's sealed chunks from nodes over iroh under grants that name this gateway's endpoint and
//! nothing else.

mod dpop;
mod fetch;
mod http;
mod sessions;
mod shares;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use iroh::endpoint::RelayMode;
use iroh::{Endpoint, RelayMap, RelayUrl, SecretKey};
use tracing::info;

#[derive(Parser, Debug)]
#[command(version, about = "Serves Ursa share links to browsers")]
struct Args {
    /// The gateway's iroh identity, 64 hex characters. Grants name it, so keep it: a new one
    /// orphans every link registered with the old.
    #[arg(long, env = "URSA_SECRET_KEY", hide_env_values = true)]
    secret_key: Option<String>,

    /// Where links are kept (and `gateway.key`, if no secret key is given).
    #[arg(long, env = "URSA_DATA_DIR", default_value = "gateway-data")]
    data_dir: PathBuf,

    /// The HTTP port (put TLS in front of it).
    #[arg(long, env = "URSA_HTTP_PORT", default_value_t = 8080)]
    http_port: u16,

    /// The origin browsers reach this gateway at, e.g. `https://share.example`. DPoP proofs are
    /// checked against it.
    #[arg(long, env = "URSA_PUBLIC_URL")]
    public_url: String,

    /// A directory with the web reader, served at `/`.
    #[arg(long, env = "URSA_WEB_DIR")]
    web_dir: Option<PathBuf>,

    /// Relays, comma-separated. Default: Ursa's own.
    #[arg(long, env = "URSA_RELAY_URLS", value_delimiter = ',')]
    relay: Vec<String>,

    /// The iroh UDP port; 0 picks one.
    #[arg(long, env = "URSA_PORT", default_value_t = 0)]
    port: u16,
}

#[tokio::main]
async fn main() -> Result<()> {
    ursa_telemetry::init_console(
        "info,iroh=warn,noq=warn",
        false,
        ursa_telemetry::Config::from_env("ursa-gateway", "gateway", env!("CARGO_PKG_VERSION")),
    );
    let args = Args::parse();
    let public_url = args.public_url.trim().trim_end_matches('/').to_string();
    if !public_url.starts_with("https://") && !public_url.starts_with("http://localhost") {
        return Err(anyhow!("URSA_PUBLIC_URL must be https:// (or http://localhost for testing)"));
    }

    let secret = load_secret(&args)?;
    let relays = if args.relay.is_empty() {
        ursa_proto::relays::DEFAULT_RELAYS.iter().map(|s| s.to_string()).collect()
    } else {
        args.relay.clone()
    };
    let urls = relays
        .iter()
        .map(|u| u.trim().parse::<RelayUrl>().map_err(|e| anyhow!("bad relay URL {u}: {e}")))
        .collect::<Result<Vec<_>>>()?;
    let mut map = RelayMap::from_iter(urls);
    let configured = std::env::var("URSA_RELAY_TOKEN").ok();
    if let Some(t) = ursa_proto::relays::relay_token(&relays, configured.as_deref()) {
        map = map.with_auth_token(t);
    }
    let mut builder =
        Endpoint::builder(iroh::endpoint::presets::N0).secret_key(secret).relay_mode(RelayMode::Custom(map));
    if args.port != 0 {
        builder = builder
            .bind_addr(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, args.port))
            .map_err(|e| anyhow!("bind UDP port {}: {e}", args.port))?;
    }
    let endpoint = builder.bind().await.context("bind the endpoint")?;
    info!("gateway endpoint id: {}", endpoint.id());
    info!("public at {public_url}");

    let app = Arc::new(http::App {
        registry: shares::Registry::open(args.data_dir.join("shares")).await?,
        sessions: sessions::Sessions::default(),
        fetcher: fetch::Fetcher::new(endpoint.clone()),
        public_url,
    });

    // Expired links, sessions, challenges and proofs go once a minute.
    let weak = Arc::downgrade(&app);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let Some(app) = weak.upgrade() else { break };
            let now = now_ms();
            app.registry.prune(now).await;
            app.sessions.prune(now).await;
        }
    });

    let listener = tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, args.http_port))
        .await
        .with_context(|| format!("bind HTTP port {}", args.http_port))?;
    info!("HTTP on :{}", args.http_port);
    axum::serve(listener, http::router(app, args.web_dir)).with_graceful_shutdown(shutdown()).await?;
    endpoint.close().await;
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn load_secret(args: &Args) -> Result<SecretKey> {
    let mut k = [0u8; 32];
    if let Some(hex_key) = &args.secret_key {
        hex::decode_to_slice(hex_key.trim(), &mut k).context("URSA_SECRET_KEY must be 64 hex characters")?;
        return Ok(SecretKey::from_bytes(&k));
    }
    let path = args.data_dir.join("gateway.key");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        hex::decode_to_slice(existing.trim(), &mut k).context("gateway.key is corrupt")?;
        return Ok(SecretKey::from_bytes(&k));
    }
    getrandom::fill(&mut k).expect("OS randomness");
    std::fs::create_dir_all(&args.data_dir)?;
    std::fs::write(&path, hex::encode(k))?;
    info!("created a gateway key at {}", path.display());
    Ok(SecretKey::from_bytes(&k))
}

async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    info!("shutting down");
}
