//! Starts and stops everything.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::api::{router, App};
use crate::config::Config;
use crate::storage::Engine;
use crate::{net, pipeline};

pub struct Server {
    pub addr: SocketAddr,
    pub https: bool,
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
    let tls = match (&cfg.tls.cert, &cfg.tls.key) {
        (Some(c), Some(k)) => Some(net::server_config(c, k, cfg.tls.client_ca.as_deref())?),
        _ => None,
    };
    let https = tls.is_some();
    let paths = cfg.pipelines.clone();
    let engine = Arc::new(tokio::task::spawn_blocking(move || Engine::open(cfg)).await??);
    engine.register();
    let app = Arc::new(App::new(engine.clone()));
    for p in &paths {
        let r = pipeline::start(&engine, p, addr.port())?;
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
                a.run_lifecycle();
            }
        }
    })?;
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let done = async {
        let _ = rx.await;
    };
    let r = router(app.clone());
    let task = match tls {
        Some(t) => {
            let s = axum::serve(net::TlsListener::new(l, t)?, r).with_graceful_shutdown(done);
            tokio::spawn(async move { s.await })
        }
        None => {
            let s = axum::serve(l, r).with_graceful_shutdown(done);
            tokio::spawn(async move { s.await })
        }
    };
    Ok(Server { addr, app, https, stop, http: Some(tx), task, upkeep: Some(upkeep) })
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
