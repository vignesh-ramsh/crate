use std::{net::SocketAddr, path::PathBuf};

use anyhow::Context;
use crate_vault::{build_router, gc, util, AppState, Config};
use tracing_subscriber::EnvFilter;

const USAGE: &str = "\
crate-vault: file storage server

USAGE:
    crate-vault [serve] [--config <file>]   run the server (or set CRATE_CONFIG)
    crate-vault gen-key                     create a new API key and its hash
    crate-vault hash-key <key>              print the SHA-256 hash of a key
    crate-vault healthcheck [host:port]     exit 0 if a local server answers /healthz (for Docker)

Environment overrides: CRATE_LISTEN, CRATE_STORAGE_ROOT, CRATE_PUBLIC_BASE_URL,
CRATE_REDIS_URL, CRATE_DELIVERY (x-accel|direct), CRATE_TRUSTED_PROXIES (CIDRs,
comma separated), CRATE_API_KEY_HASHES (comma separated), RUST_LOG.";

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("gen-key") => {
            let key = util::random_token();
            println!("api key (give to clients): {key}");
            println!("sha256 (put in config)   : {}", util::sha256_hex(&key));
            Ok(())
        }
        Some("hash-key") => {
            let key = args.get(1).context("usage: crate-vault hash-key <key>")?;
            println!("{}", util::sha256_hex(key));
            Ok(())
        }
        Some("healthcheck") => {
            // One-line failure and exit code 1; no backtrace noise in `docker inspect`.
            if let Err(e) = healthcheck(args.get(1).map(String::as_str)) {
                eprintln!("unhealthy: {e}");
                std::process::exit(1);
            }
            Ok(())
        }
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => {
            let rest = if args.first().map(String::as_str) == Some("serve") {
                &args[1..]
            } else {
                &args[..]
            };
            let config = match rest {
                [] => std::env::var_os("CRATE_CONFIG").map(PathBuf::from),
                [flag, path] if flag == "--config" || flag == "-c" => Some(PathBuf::from(path)),
                _ => anyhow::bail!("{USAGE}"),
            };
            serve(Config::load(config.as_deref())?)
        }
    }
}

fn serve(cfg: Config) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let listen = cfg.listen.clone();
            let state = AppState::new(cfg).await?;
            tracing::info!(
                root = %state.layout.root.display(),
                listen = %listen,
                delivery = ?state.cfg.delivery,
                one_time = state.cfg.link.one_time,
                one_time_mode = ?state.cfg.link.one_time_mode,
                "crate-vault starting"
            );
            gc::spawn(state.clone());
            let app = build_router(state);
            let listener = tokio::net::TcpListener::bind(&listen)
                .await
                .with_context(|| format!("binding {listen}"))?;
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_signal())
            .await?;
            tracing::info!("bye");
            Ok(())
        })
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
}

/// Minimal `GET /healthz` over plain TCP, so container images need no curl.
/// Defaults to `$CRATE_LISTEN` (0.0.0.0 is rewritten to loopback) or 127.0.0.1:8088.
fn healthcheck(addr: Option<&str>) -> anyhow::Result<()> {
    use std::io::{Read, Write};
    use std::time::Duration;

    let addr = addr
        .map(str::to_owned)
        .or_else(|| std::env::var("CRATE_LISTEN").ok())
        .unwrap_or_else(|| "127.0.0.1:8088".into())
        .replace("0.0.0.0", "127.0.0.1")
        .replace("[::]", "[::1]");
    let sock: SocketAddr = addr
        .parse()
        .with_context(|| format!("invalid address '{addr}'"))?;
    let mut s = std::net::TcpStream::connect_timeout(&sock, Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf)?;
    anyhow::ensure!(
        buf[..n].starts_with(b"HTTP/1.1 200") || buf[..n].starts_with(b"HTTP/1.0 200"),
        "unhealthy"
    );
    Ok(())
}
