//! `nas-folder-syncd`: the background service that keeps sync pairs in sync.
//!
//! One worker task per enabled pair watches the local folder, polls the NAS and runs sync
//! passes on a blocking thread. State is exposed on the session bus for the COSMIC app.

mod desktop_notify;
mod ondemand_worker;
mod service;
mod worker;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use nas_sync_core::config::{Config, SyncMode};
use nas_sync_core::ipc::{self, PairStatus};
use nas_sync_core::state::StateDb;
use tokio::sync::Notify;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use crate::service::DaemonService;
use crate::worker::Worker;

/// State shared between the D-Bus service and the workers.
pub struct Shared {
    pub config: RwLock<Config>,
    pub statuses: Mutex<HashMap<Uuid, PairStatus>>,
    /// Signalled whenever something the app displays changed.
    pub changed: Notify,
    pub workers: tokio::sync::Mutex<HashMap<Uuid, Worker>>,
    pub notifier: desktop_notify::Notifier,
}

impl Shared {
    pub fn set_status(&self, pair: Uuid, f: impl FnOnce(&mut PairStatus)) {
        {
            let mut map = self.statuses.lock().unwrap();
            let st = map.entry(pair).or_insert_with(|| PairStatus {
                pair_id: pair.to_string(),
                ..Default::default()
            });
            f(st);
        }
        self.changed.notify_one();
    }

    /// Start, restart or stop workers so they match the current config.
    pub async fn apply_config(self: &Arc<Self>) -> Result<()> {
        let config = self.config.read().unwrap().clone();
        let mut workers = self.workers.lock().await;

        // Stop workers for pairs that were removed or whose settings changed.
        let stale: Vec<Uuid> = workers
            .iter()
            .filter(|(id, w)| !w.matches(&config, **id))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(w) = workers.remove(&id) {
                let old_location = w.location();
                w.stop().await;
                // If the pair now points somewhere else, its baseline describes the old
                // location and would make the engine see mass deletions. Start fresh: the
                // next pass merges both sides without deleting anything.
                let new_location = config
                    .pair(id)
                    .and_then(|p| config.share(p.share_id).map(|s| worker::location(p, s)));
                if new_location.is_some_and(|l| l != old_location) {
                    tracing::info!(%id, "sync pair location changed; resetting its sync state");
                    if let Ok(db) = StateDb::open_default() {
                        let _ = db.clear_pair(id);
                    }
                    // Downloaded copies belong to the old location.
                    if let Ok(dir) = ondemand_worker::cache_dir_of(id) {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                }
            }
        }

        // Downloaded copies of pairs that are gone or no longer on-demand.
        let on_demand: Vec<Uuid> = config
            .pairs
            .iter()
            .filter(|p| matches!(p.mode, SyncMode::OnDemand { .. }))
            .map(|p| p.id)
            .collect();
        ondemand_worker::remove_unused_caches(&on_demand);

        // Forget state of pairs that no longer exist.
        let known: Vec<Uuid> = config.pairs.iter().map(|p| p.id).collect();
        self.statuses
            .lock()
            .unwrap()
            .retain(|id, _| known.contains(id));
        if let Ok(db) = StateDb::open_default() {
            for c in db.conflicts(None).unwrap_or_default() {
                if !known.contains(&c.pair_id) {
                    let _ = db.clear_pair(c.pair_id);
                }
            }
        }

        for pair in &config.pairs {
            if workers.contains_key(&pair.id) {
                continue;
            }
            let Some(share) = config.share(pair.share_id) else {
                continue;
            };
            if !pair.enabled {
                self.set_status(pair.id, |s| {
                    s.state = ipc::STATE_DISABLED.into();
                    s.message = "Paused".into();
                });
                continue;
            }
            let worker = Worker::spawn(
                self.clone(),
                pair.clone(),
                share.clone(),
                config.general.clone(),
            );
            workers.insert(pair.id, worker);
        }
        self.changed.notify_one();
        Ok(())
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::load().context("loading configuration")?;
    tracing::info!(
        pairs = config.pairs.len(),
        "starting; config at {}",
        Config::path()?.display()
    );

    let shared = Arc::new(Shared {
        config: RwLock::new(config),
        statuses: Mutex::new(HashMap::new()),
        changed: Notify::new(),
        workers: tokio::sync::Mutex::new(HashMap::new()),
        notifier: desktop_notify::Notifier::default(),
    });

    let conn = zbus::connection::Builder::session()
        .name(ipc::BUS_NAME)
        .serve_at(ipc::OBJECT_PATH, DaemonService::new(shared.clone()))
        .build()
        .await
        .context("registering on the session bus (is another instance running?)")?;
    shared.notifier.init(conn.clone()).await;

    shared.apply_config().await?;

    // Coalesce change notifications into at most a few D-Bus signals per second.
    let signal_task = {
        let shared = shared.clone();
        let conn = conn.clone();
        tokio::spawn(async move {
            loop {
                shared.changed.notified().await;
                if let Err(e) = service::emit_changed(&conn).await {
                    tracing::debug!("emitting Changed: {e}");
                }
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
    };

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = sigterm.recv() => {},
    }
    tracing::info!("shutting down");
    signal_task.abort();
    let workers: Vec<Worker> = shared
        .workers
        .lock()
        .await
        .drain()
        .map(|(_, w)| w)
        .collect();
    for w in workers {
        w.stop().await;
    }
    Ok(())
}
