//! Starts and stops everything.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::api::{router, App};
use crate::cluster::Cluster;
use crate::config::Config;
use crate::shards::Shards;
use crate::storage::Engine;
use crate::{net, pipeline};

pub struct Server {
    pub addr: SocketAddr,
    pub https: bool,
    app: Arc<App>,
    cluster: Option<Arc<Cluster>>,
    stop: Arc<AtomicBool>,
    http: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

pub async fn start(cfg: Config) -> Result<Server> {
    cfg.check()?;
    let l = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("cannot listen on {}", cfg.listen))?;
    let addr = l.local_addr()?;
    if !addr.ip().is_loopback() && !cfg.auth.is_on() && !cfg.auth.allow_anonymous {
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
    let app = App::new(engine.clone())?;
    for r in app.users.strangers() {
        // It may still come, through the API.
        eprintln!("warning: there is no role [{r}] yet, which the configuration gives to somebody");
    }
    // What a snapshot left when the server stopped in the middle of it.
    let _ = std::fs::remove_dir_all(crate::snapshots::make::root(&engine));
    let mut threads = Vec::new();
    let mut cluster = None;
    if engine.cfg.cluster.is_some() {
        let a = app.clone();
        let (c, mut l) = tokio::task::spawn_blocking(move || Cluster::start(a)).await??;
        let (hub, e) = (c.clone(), engine.clone());
        let s = tokio::task::spawn_blocking(move || {
            let cfg = e.cfg.cluster.clone().context("no [cluster]")?;
            let s = Shards::new(&hub, e, cfg)?;
            hub.divide(s.clone());
            Ok::<_, anyhow::Error>(s)
        });
        let s = s.await??;
        l.push(std::thread::Builder::new().name("shards".into()).spawn(move || s.run())?);
        (cluster, threads) = (Some(c), l);
    }
    for p in &paths {
        let r = pipeline::start(&engine, p, addr.port())?;
        app.pipelines.lock().push(r);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let (s, a, c) = (stop.clone(), app.clone(), cluster.clone());
    let upkeep = std::thread::Builder::new().name("upkeep".into()).spawn(move || {
        let mut ticks = 0u64;
        while !s.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(250));
            ticks += 1;
            if let Some(c) = &c {
                c.tick();
                if ticks % 20 == 0 {
                    c.checkpoint();
                }
            }
            if ticks % 20 == 0 {
                a.engine.maintain();
                a.expire_cursors();
            }
            if ticks % 240 == 20 {
                a.run_lifecycle();
            }
        }
    })?;
    threads.push(upkeep);
    // Apart from each other: a mail server that does not answer must not delay the next check.
    let apart = [
        ("alerts", App::run_alerts as fn(&App)),
        ("messages", App::send_alerts),
        ("backups", App::run_policies),
        ("restores", App::tidy_restores),
    ];
    for (name, f) in apart {
        let (s, a) = (stop.clone(), app.clone());
        threads.push(std::thread::Builder::new().name(name.into()).spawn(move || {
            while !s.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(250));
                f(&a);
            }
        })?);
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let done = async {
        let _ = rx.await;
    };
    let r = router(app.clone()).into_make_service_with_connect_info::<net::Peer>();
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
    Ok(Server { addr, app, cluster, https, stop, http: Some(tx), task, threads })
}

impl Server {
    /// Returns when this node of a cluster cannot go on, and why.
    pub async fn broken(&self) -> String {
        loop {
            if let Some(b) = self.cluster.as_ref().and_then(|c| c.broken()) {
                return b;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Stops taking requests, then commits everything.
    pub async fn stop(mut self) {
        if let Some(tx) = self.http.take() {
            let _ = tx.send(());
        }
        // Idle keep-alive connections would hold this up forever.
        let _ = tokio::time::timeout(Duration::from_secs(3), &mut self.task).await;
        // Neither would searches that take very long.
        self.app.engine.server.stops.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
        let (app, threads) = (self.app.clone(), std::mem::take(&mut self.threads));
        let cluster = self.cluster.clone();
        let _ = tokio::task::spawn_blocking(move || {
            app.jobs.stop();
            // Pipelines hand over what they have, unless there is nobody to take it.
            let (done, wait) = std::sync::mpsc::channel::<()>();
            let c = &cluster;
            std::thread::scope(|s| {
                s.spawn(move || {
                    let _ = wait.recv_timeout(Duration::from_secs(5));
                    c.iter().for_each(|c| c.stop());
                });
                app.pipelines.lock().iter_mut().for_each(pipeline::Running::stop);
                drop(done);
            });
            // A message may still wait for an answer. It is sent again after the next start.
            let end = std::time::Instant::now() + Duration::from_secs(4);
            threads.into_iter().for_each(|t| drop(t.join()));
            for t in cluster.iter().flat_map(|c| c.senders()) {
                while !t.is_finished() && std::time::Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            app.engine.shutdown();
            cluster.iter().for_each(|c| c.checkpoint());
        })
        .await;
    }
}
