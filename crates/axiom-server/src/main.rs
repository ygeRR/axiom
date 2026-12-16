use axiom_server::routes::build_app_router;
use axiom_server::state::AppState;
use clap::Parser;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "axiom-server",
    about = "Axiom 100% Rust Self-Contained Email Intelligence Server"
)]
pub struct CliArgs {
    #[arg(long, env = "PORT", default_value_t = 3000)]
    pub port: u16,

    #[arg(long, env = "DATA_DIR", default_value = "data")]
    pub data_dir: PathBuf,

    #[arg(long, env = "LANGS_DIR", default_value = "langs")]
    pub langs_dir: PathBuf,

    #[arg(long, default_value_t = false)]
    pub open: bool,

    #[arg(
        long,
        help = "Reset password for all admin users in DATA_DIR to the given password (>= 8 chars) and exit"
    )]
    pub reset_admin_password: Option<String>,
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[cfg(not(windows))]
    #[allow(deprecated)]
    {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("axiom_server=info,tower_http=info")),
        )
        .init();

    let args = CliArgs::parse();
    let data_dir = resolve_portable_dir(&args.data_dir);
    let langs_dir = resolve_portable_dir(&args.langs_dir);

    if let Some(new_pw) = args.reset_admin_password.as_deref() {
        if new_pw.len() < 8 {
            anyhow::bail!("--reset-admin-password must be at least 8 characters");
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

    let state = AppState::initialize(&data_dir, Some(&langs_dir))?;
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

    let db_for_exit = state.db.clone();
    let db_for_post_serve = state.db.clone();
    let shutdown_token = state.shutdown_token.clone();
    let ai_queue_for_shutdown = state.ai_queue.clone();
    let owa_for_exit = state.owa_sessions.clone();
    let owa_for_post_serve = state.owa_sessions.clone();

    let drain_guard = CancellationToken::new();
    let drain_listener = drain_guard.clone();
    tokio::spawn(async move {
        drain_listener.cancelled().await;
        owa_for_exit.shutdown_all().await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        tracing::info!("HTTP drain timeout reached; checkpointing SQLite WAL and exiting");
        let _ = db_for_exit
            .call(|conn| {
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                Ok(())
            })
            .await;
        std::process::exit(0);
    });

    let app = build_app_router(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], args.port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, data_dir = %data_dir.display(), "Axiom server listening");

    if args.open {
        let url = format!("http://127.0.0.1:{}", args.port);
        std::thread::spawn(move || {
            let _ = open::that(&url);
        });
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(
            shutdown_token,
            drain_guard,
            ai_queue_for_shutdown,
        ))
        .await?;

    owa_for_post_serve.shutdown_all().await;
    let _ = db_for_post_serve
        .call(|conn| {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            Ok(())
        })
        .await;
    tracing::info!("Axiom server shut down cleanly with SQLite WAL checkpoint");

    Ok(())
}

async fn shutdown_signal(
    shutdown_token: CancellationToken,
    drain_guard: CancellationToken,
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
            tracing::info!("Received API shutdown signal, shutting down...");
        }
    }

    ai_queue.terminate_all("system", "Server shutting down");
    shutdown_token.cancel();
    drain_guard.cancel();
}
