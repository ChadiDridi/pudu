//! Starts and stops everything.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::api::{router, App};
use crate::config::Config;
use crate::pipeline;
use crate::storage::Engine;

pub struct Server {
    pub addr: SocketAddr,
    app: Arc<App>,
    stop: Arc<AtomicBool>,
    http: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    upkeep: Option<std::thread::JoinHandle<()>>,
}

pub async fn start(cfg: Config) -> Result<Server> {
    cfg.check()?;
    let l = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("cannot listen on {}", cfg.listen))?;
    let addr = l.local_addr()?;
    if !addr.ip().is_loopback() && cfg.auth.users.is_empty() && !cfg.auth.allow_anonymous {
        bail!(
            "refusing to listen on {addr} without authentication: anyone could read and delete the data.\n\
             Add a user (see `pudu hash-password`), or set auth.allow_anonymous = true if the network is trusted."
        );
    }
    let paths = cfg.pipelines.clone();
    let engine = Arc::new(tokio::task::spawn_blocking(move || Engine::open(cfg)).await??);
    let app = Arc::new(App::new(engine.clone()));
    for p in &paths {
        let r = pipeline::start(&engine, p)?;
        app.pipelines.lock().push(r);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (s, a) = (stop.clone(), app.clone());
    let upkeep = std::thread::Builder::new().name("upkeep".into()).spawn(move || {
        let mut ticks = 0u64;
        while !s.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(250));
            ticks += 1;
            if ticks % 20 == 0 {
                a.engine.maintain();
                a.expire_cursors();
            }
            if ticks % 240 == 20 {
                match a.engine.apply_retention() {
                    Ok(gone) => gone.iter().for_each(|i| eprintln!("retention: deleted index {i}")),
                    Err(e) => eprintln!("error: retention: {e:#}"),
                }
            }
        }
    })?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let service = axum::serve(l, router(app.clone())).with_graceful_shutdown(async {
        let _ = rx.await;
    });
    let task = tokio::spawn(async move { service.await });
    Ok(Server { addr, app, stop, http: Some(tx), task, upkeep: Some(upkeep) })
}

impl Server {
    /// Stops taking requests, then commits everything.
    pub async fn stop(mut self) {
        if let Some(tx) = self.http.take() {
            let _ = tx.send(());
        }
        // Idle keep-alive connections would hold this up forever.
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut self.task).await;
        self.stop.store(true, Ordering::Relaxed);
        let (app, upkeep) = (self.app.clone(), self.upkeep.take());
        let _ = tokio::task::spawn_blocking(move || {
            app.pipelines.lock().iter_mut().for_each(pipeline::Running::stop);
            if let Some(u) = upkeep {
                let _ = u.join();
            }
            app.engine.shutdown();
        })
        .await;
    }
}
