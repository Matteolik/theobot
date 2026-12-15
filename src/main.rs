use anyhow::{Context, Result};
use fs2::FileExt;
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    sync::Arc,
};
use theobot::{
    config::Config,
    db::Db,
    docker::{DockerEngine, Engine},
    telegram::Telegram,
    webhook::{self, WebhookState},
    worker::Worker,
};
use tracing::{info, warn};

async fn shutdown() {
    #[cfg(unix)]
    {
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {_ = tokio::signal::ctrl_c()=>{},_ = term.recv()=>{}}
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "theobot=info,warn".into()),
        )
        .init();
    if std::env::args().any(|a| a == "--version") {
        println!("TheoBot {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // SQLite, capability records and rollback overrides should not be world-readable.
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
    let cfg = Arc::new(Config::from_env()?);
    if std::env::args().any(|a| a == "--check-config") {
        println!("Configuration parsed; Docker and Telegram have not been tested.");
        return Ok(());
    }
    for name in [
        "theobot.lock",
        "theobot.sqlite3",
        "theobot.sqlite3-wal",
        "theobot.sqlite3-shm",
    ] {
        match fs::symlink_metadata(cfg.data_dir.join(name)) {
            Ok(meta) => anyhow::ensure!(
                meta.is_file() && !meta.file_type().is_symlink(),
                "Unsafe persistent data file"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(nix::fcntl::OFlag::O_NOFOLLOW.bits())
        .open(cfg.data_dir.join("theobot.lock"))?;
    FileExt::try_lock_exclusive(&lock)
        .context("Another TheoBot instance is using this data directory")?;
    let db = Arc::new(Db::open(&cfg.data_dir.join("theobot.sqlite3"))?);
    let engine: Arc<dyn Engine> = Arc::new(DockerEngine::new(cfg.clone()).await?);
    let ready = Arc::new(theobot::model::ControlGate::new(false));
    let telegram = Telegram::new(cfg.clone(), db.clone(), engine.clone(), ready.clone())?;
    let state = WebhookState {
        cfg: cfg.clone(),
        db: db.clone(),
        engine: engine.clone(),
    };
    let worker = Worker {
        cfg: cfg.clone(),
        db,
        engine,
        telegram_ready: ready,
    };
    let listener = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .context("Bind webhook")?;
    info!(version=env!("CARGO_PKG_VERSION"),mode=?cfg.mode,"TheoBot started");
    tokio::select! {
        result=async {axum::serve(listener,webhook::router(state.clone())).await} => result.context("Webhook server stopped")?,
        result=webhook::dispatch_loop(state.clone())=>result?,
        result=telegram.polling()=>result?,
        result=telegram.outbox()=>result?,
        result=worker.run()=>result?,
        _=shutdown()=>warn!("Shutdown requested; durable recovery will run on next live start"),
    }
    Ok(())
}
