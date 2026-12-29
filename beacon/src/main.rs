mod admin;
mod config;
mod content;
mod library;
mod logging;
mod meta;
mod netutil;
mod sandbox;
mod server;
mod ssdp;
mod store;
mod thumbs;
mod upnp;

use std::sync::Arc;

use tokio::sync::watch;

use crate::config::Config;
use crate::logging::Logger;
use crate::server::Server;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    if let Err(e) = run() {
        eprintln!("beacon: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let (config_path, show_version, user_spec) = parse_args()?;
    if show_version {
        let arch = match std::env::consts::ARCH {
            "aarch64" => "arm64",
            "x86_64" => "amd64",
            other => other,
        };
        println!("beacon {VERSION} ({}/{arch})", std::env::consts::OS);
        return Ok(());
    }

    // Drop root privileges before loading/creating files or binding sockets.
    let run_user = user_spec.or_else(|| {
        std::env::var("BEACON_USER")
            .ok()
            .filter(|s| !s.trim().is_empty())
    });
    if let Some(ref u) = run_user {
        sandbox::drop_privileges(u)?;
    }

    let cfg = Config::load(&config_path)?;
    let (log, ring) = Logger::setup(&cfg.log.level, &cfg.log.format);
    log.info(
        "starting beacon",
        &[
            ("version", &VERSION),
            ("os", &std::env::consts::OS),
            ("arch", &std::env::consts::ARCH),
            ("config", &cfg.path().display()),
        ],
    );
    log.info(
        "server config",
        &[
            ("friendly_name", &cfg.server.friendly_name),
            ("uuid", &cfg.server.uuid),
            ("http_port", &cfg.server.http_port),
            ("data_dir", &cfg.server.data_dir),
        ],
    );
    log.info("library config", &[("folders", &cfg.library.folders.len())]);
    for f in &cfg.library.folders {
        log.info("watched folder", &[("name", &f.name), ("path", &f.path)]);
    }
    log.info(
        "index config",
        &[
            ("workers", &cfg.index.workers),
            ("reconcile_interval", &cfg.index.reconcile_interval),
            ("integrity_interval", &cfg.index.integrity_interval),
            ("write_settle_delay", &cfg.index.write_settle_delay),
        ],
    );
    if cfg.library.folders.is_empty() {
        log.warn(
            "no library folders configured yet — add some under [[library.folders]] in the config file",
            &[],
        );
    }

    // Explicit low-RAM Tokio runtime; 512 KiB stacks prevent musl 128 KiB default overflows.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_stack_size(512 * 1024)
        .enable_all()
        .build()
        .map_err(|e| format!("tokio runtime: {e}"))?;

    rt.block_on(async move {
        let srv = Server::build(cfg, log.clone(), ring, VERSION, true)?;
        let (stop_tx, stop_rx) = watch::channel(false);

        let srv_task = tokio::spawn({
            let s: Arc<Server> = srv;
            async move { s.run(stop_rx).await }
        });
        log.info("beacon is up; press Ctrl-C to stop", &[]);

        wait_shutdown_signal().await;
        let _ = stop_tx.send(true);
        let res = srv_task
            .await
            .map_err(|e| format!("server task panicked: {e}"))?;
        log.info("shutting down", &[]);
        res
    })
}

/// Hand-rolled CLI parser supporting both single-dash (`-config`) and double-dash (`--config`).
fn parse_args() -> Result<(String, bool, Option<String>), String> {
    let mut config_path = "beacon.toml".to_string();
    let mut show_version = false;
    let mut user_spec: Option<String> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if let Some(val) = arg
            .strip_prefix("--config=")
            .or_else(|| arg.strip_prefix("-config="))
        {
            config_path = val.to_string();
        } else if arg == "-config" || arg == "--config" {
            config_path = args
                .next()
                .ok_or_else(|| format!("{arg} requires a file path"))?;
        } else if arg == "-version" || arg == "--version" {
            show_version = true;
        } else if let Some(val) = arg
            .strip_prefix("--user=")
            .or_else(|| arg.strip_prefix("-user="))
        {
            user_spec = Some(val.to_string());
        } else if arg == "-user" || arg == "--user" {
            user_spec = Some(
                args.next()
                    .ok_or_else(|| format!("{arg} requires a user[:group]"))?,
            );
        } else if arg == "-h" || arg == "--help" {
            println!("usage: beacon [-config <path>] [-user <user[:group]>] [-version]");
            std::process::exit(0);
        } else {
            return Err(format!("unknown argument: {arg}"));
        }
    }
    Ok((config_path, show_version, user_spec))
}

async fn wait_shutdown_signal() {
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = async {
            if let Some(ref mut s) = sigterm {
                s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {}
    }
}
