#![cfg_attr(windows, windows_subsystem = "windows")]

use axiom_server::routes::build_app_router;
use axiom_server::state::AppState;
use axiom_server::tray::{
    attach_parent_console_if_cli_invoked, show_startup_error_dialog, spawn_tray, LogSink,
    LogTeeMakeWriter, TrayConfig,
};
use axiom_shared::app_version_tag;
use clap::Parser;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "axiom-server",
    about = "Axiom 100% Rust Self-Contained Email Intelligence Server"
)]
pub struct CliArgs {
    #[arg(
        long,
        env = "HOST",
        default_value_t = IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        help = "IP address to bind the HTTP server to (use 127.0.0.1 for local-only access)"
    )]
    pub host: IpAddr,

    #[arg(
        long,
        env = "PORT",
        default_value_t = 3000,
        help = "TCP port to listen on (0 selects an ephemeral OS port)"
    )]
    pub port: u16,

    #[arg(
        long,
        env = "DATA_DIR",
        default_value = "data",
        help = "Directory for SQLite database, master key, attachments, and logs"
    )]
    pub data_dir: PathBuf,

    #[arg(
        long,
        env = "LANGS_DIR",
        default_value = "langs",
        help = "Directory containing JSON UI translation packs"
    )]
    pub langs_dir: PathBuf,

    #[arg(
        long,
        default_value_t = false,
        help = "Automatically open the Axiom web UI in the default browser on startup"
    )]
    pub open: bool,

    #[arg(
        long,
        env = "AXIOM_NO_TRAY",
        default_value_t = false,
        help = "Disable the desktop system tray icon (headless / terminal-only mode)"
    )]
    pub no_tray: bool,

    #[arg(
        long,
        help = "Reset password for all admin users in DATA_DIR (>= 8 chars) and exit; prefer --reset-admin-password-stdin to avoid shell history exposure"
    )]
    pub reset_admin_password: Option<String>,

    #[arg(
        long,
        default_value_t = false,
        help = "Read the new admin password from stdin (or AXIOM_RESET_ADMIN_PASSWORD env var) and exit"
    )]
    pub reset_admin_password_stdin: bool,
}

fn resolve_portable_dir(configured: &Path) -> PathBuf {
    if configured.exists() || configured.is_absolute() {
        return configured.to_path_buf();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let sibling = exe_dir.join(configured);
            if sibling.exists() {
                return sibling;
            }
            if let Some(workspace_root) = exe_dir.parent().and_then(|p| p.parent()) {
                let ws_dir = workspace_root.join(configured);
                if ws_dir.exists() {
                    return ws_dir;
                }
            }
        }
    }
    configured.to_path_buf()
}

fn respawn_self_if_requested(restart_requested: &AtomicBool, startup_exe_path: Option<&Path>) {
    if !restart_requested.swap(false, Ordering::SeqCst) {
        return;
    }
    let exe = match startup_exe_path
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_exe().ok())
    {
        Some(p) => p,
        None => {
            tracing::error!(
                "Self-restart requested, but executable path could not be resolved"
            );
            return;
        }
    };
    let forwarded_args: Vec<std::ffi::OsString> = std::env::args_os()
        .skip(1)
        .filter(|a| a != "--open")
        .collect();
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(&forwarded_args).env("AXIOM_RESTARTING", "1");
    match cmd.spawn() {
        Ok(child) => {
            tracing::info!(
                pid = child.id(),
                exe = %exe.display(),
                "Spawned replacement Axiom process"
            );
        }
        Err(err) => {
            tracing::error!(%err, exe = %exe.display(), "Failed spawning replacement Axiom process");
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(not(windows))]
    #[allow(deprecated)]
    {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    let startup_exe_path = std::env::current_exe().ok();
    let is_restarting = std::env::var("AXIOM_RESTARTING").ok().as_deref() == Some("1");
    if is_restarting {
        // Give the exiting parent process time to release Windows file handles and TCP port
        tokio::time::sleep(Duration::from_millis(450)).await;
    }
    axiom_server::services::updater::cleanup_stale_old_executable_opt(startup_exe_path.as_deref());

    let attached_cli = attach_parent_console_if_cli_invoked();
    let args = CliArgs::parse();
    let data_dir = resolve_portable_dir(&args.data_dir);
    let langs_dir = resolve_portable_dir(&args.langs_dir);

    let write_to_stderr = if cfg!(windows) {
        attached_cli || args.no_tray
    } else {
        true
    };
    let log_sink = LogSink::new(&data_dir, write_to_stderr);
    let log_writer = LogTeeMakeWriter::new(log_sink.clone());

    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log_writer)
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("axiom_server=info,tower_http=info")),
        )
        .init();

    let reset_pw_opt: Option<String> = if args.reset_admin_password_stdin {
        if let Ok(env_pw) = std::env::var("AXIOM_RESET_ADMIN_PASSWORD") {
            Some(env_pw.trim_end_matches(&['\r', '\n'][..]).to_string())
        } else {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| anyhow::anyhow!("Failed reading admin password from stdin: {e}"))?;
            Some(buf.trim_end_matches(&['\r', '\n'][..]).to_string())
        }
    } else {
        args.reset_admin_password.clone()
    };

    if let Some(new_pw) = reset_pw_opt.as_deref() {
        axiom_server::services::backup::apply_pending_restore_if_present(&data_dir)?;
        if new_pw.chars().count() < 8 {
            anyhow::bail!("Admin password must be at least 8 characters");
        }
        let phc_hash = axiom_server::services::crypto::CryptoService::hash_password(new_pw)?;
        anyhow::ensure!(
            axiom_server::services::crypto::CryptoService::verify_password(new_pw, &phc_hash),
            "Self-verification of Argon2id password hash failed"
        );
        let db_path = data_dir.join("sqlite.db");
        let pool = axiom_server::db::DbPool::new(&db_path)?;
        let conn = pool.connect()?;
        let mut stmt = conn.prepare("SELECT id, username FROM users WHERE role = 'admin'")?;
        let admins: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        if admins.is_empty() {
            println!("No admin users found in {}", db_path.display());
            return Ok(());
        }
        let ts = axiom_server::db::now_iso();
        for (uid, uname) in &admins {
            conn.execute(
                "UPDATE users SET password_hash = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![phc_hash, ts, uid],
            )?;
            conn.execute(
                "DELETE FROM user_sessions WHERE user_id = ?1",
                rusqlite::params![uid],
            )?;
            println!(
                "Reset admin password for username '{}' in {}",
                uname,
                db_path.display()
            );
        }
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        return Ok(());
    }

    let state = match AppState::initialize(&data_dir, Some(&langs_dir)) {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(%err, "Failed to initialize Axiom server");
            if cfg!(windows) && !attached_cli && !args.no_tray {
                show_startup_error_dialog(&format!(
                    "Axiom failed to initialize:\n\n{err}\n\nLog file: {}",
                    log_sink.log_path().display()
                ));
            }
            return Err(err);
        }
    };
    state
        .pipeline
        .spawn_sync_supervisor(state.shutdown_token.clone());
    state
        .outbound
        .spawn_dispatcher(state.shutdown_token.clone());
    state
        .sla
        .spawn_supervisor(state.shutdown_token.clone());
    state
        .telegram
        .spawn_polling_loop(state.shutdown_token.clone());
    state
        .digest
        .spawn_scheduler(state.shutdown_token.clone());
    state
        .updater
        .spawn_startup_check(state.shutdown_token.clone());

    let db_for_post_serve = state.db.clone();
    let shutdown_token = state.shutdown_token.clone();
    let shutdown_requested = state.shutdown_requested.clone();
    let ai_queue_for_shutdown = state.ai_queue.clone();
    let owa_for_post_serve = state.owa_sessions.clone();
    let restart_for_post_serve = state.restart_requested.clone();
    let drain_deadline_trigger = CancellationToken::new();

    let app = build_app_router(state);
    let addr = SocketAddr::new(args.host, args.port);
    let listener = {
        let max_attempts = if is_restarting { 12 } else { 1 };
        let mut bound = None;
        let mut last_err = None;
        for attempt in 0..max_attempts {
            match tokio::net::TcpListener::bind(addr).await {
                Ok(l) => {
                    bound = Some(l);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < max_attempts {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                }
            }
        }
        match bound {
            Some(l) => l,
            None => {
                let err = last_err.expect("bind attempted at least once");
                tracing::error!(%addr, %err, "Failed to bind HTTP listener");
                if cfg!(windows) && !attached_cli && !args.no_tray {
                    show_startup_error_dialog(&format!(
                        "Axiom could not bind to {addr}:\n\n{err}\n\nAnother Axiom instance may already be running on port {}.\nLog file: {}",
                        args.port,
                        log_sink.log_path().display()
                    ));
                }
                return Err(err.into());
            }
        }
    };
    let bound_addr = listener.local_addr().unwrap_or(addr);
    let actual_port = bound_addr.port();
    tracing::info!(
        addr = %bound_addr,
        data_dir = %data_dir.display(),
        log_file = %log_sink.log_path().display(),
        "Axiom server listening"
    );

    let tray_handle = spawn_tray(
        !args.no_tray,
        TrayConfig {
            port: actual_port,
            data_dir: data_dir.clone(),
            log_path: log_sink.log_path().to_path_buf(),
            version: app_version_tag(),
        },
        log_sink.clone(),
        shutdown_token.clone(),
    )
    .await;

    if args.open {
        let url = format!("http://127.0.0.1:{actual_port}");
        std::thread::spawn(move || {
            let _ = open::that(&url);
        });
    }

    let drain_watcher = drain_deadline_trigger.clone();
    let serve_fut = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal(
        shutdown_token,
        shutdown_requested,
        drain_deadline_trigger,
        ai_queue_for_shutdown,
    ));

    tokio::select! {
        res = serve_fut => {
            res?;
        }
        _ = async move {
            drain_watcher.cancelled().await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        } => {
            tracing::info!("HTTP drain timeout reached; proceeding with unified shutdown cleanup");
        }
    }

    tray_handle.shutdown().await;
    owa_for_post_serve.shutdown_all().await;
    let _ = db_for_post_serve
        .call(|conn| {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            Ok(())
        })
        .await;
    tracing::info!("Axiom server shut down cleanly with SQLite WAL checkpoint");
    respawn_self_if_requested(&restart_for_post_serve, startup_exe_path.as_deref());

    Ok(())
}

async fn shutdown_signal(
    shutdown_token: CancellationToken,
    shutdown_requested: Arc<AtomicBool>,
    drain_trigger: CancellationToken,
    ai_queue: axiom_server::services::ai_queue::AiQueueService,
) {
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
        _ = ctrl_c => {
            tracing::info!("Received SIGINT (Ctrl+C), shutting down...");
        }
        _ = terminate => {
            tracing::info!("Received SIGTERM, shutting down...");
        }
        _ = shutdown_token.cancelled() => {
            tracing::info!("Received API/tray shutdown signal, shutting down...");
        }
    }

    shutdown_requested.store(true, Ordering::SeqCst);
    ai_queue.terminate_all("system", "Server shutting down");
    shutdown_token.cancel();
    drain_trigger.cancel();
}
