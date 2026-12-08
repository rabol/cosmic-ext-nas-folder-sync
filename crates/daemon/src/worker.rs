//! One worker per enabled sync pair.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use nas_sync_core::config::{Config, General, Share, SyncMode, SyncPair};
use nas_sync_core::ignore::TEMP_PREFIX;
use nas_sync_core::ipc;
use nas_sync_core::remote::{self, RemoteFs};
use nas_sync_core::secrets;
use nas_sync_core::state::StateDb;
use nas_sync_core::sync::{Engine, Progress, SyncError};
use notify::{RecursiveMode, Watcher};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::Shared;

/// Quiet period after a local change before syncing (lets editors finish saving).
const DEBOUNCE: Duration = Duration::from_secs(3);
const MIN_POLL: Duration = Duration::from_secs(10);
const OFFLINE_RETRY_START: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy)]
pub enum Trigger {
    LocalChange,
    Now,
    /// On-demand pairs: drop every downloaded copy that is not open.
    FreeUpSpace,
}

pub struct Worker {
    pair: SyncPair,
    share: Share,
    general: General,
    trigger: mpsc::Sender<Trigger>,
    cancel: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Worker {
    pub fn spawn(shared: Arc<Shared>, pair: SyncPair, share: Share, general: General) -> Self {
        let (tx, rx) = mpsc::channel(64);
        let cancel = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(run(
            shared,
            pair.clone(),
            share.clone(),
            general.clone(),
            tx.clone(),
            rx,
            cancel.clone(),
        ));
        Self {
            pair,
            share,
            general,
            trigger: tx,
            cancel,
            task,
        }
    }

    /// Whether this worker still reflects the config (else it must be restarted).
    pub fn matches(&self, config: &Config, id: Uuid) -> bool {
        let Some(pair) = config.pair(id) else {
            return false;
        };
        pair.enabled
            && *pair == self.pair
            && config.share(pair.share_id) == Some(&self.share)
            && format!("{:?}", config.general) == format!("{:?}", self.general)
    }

    /// Where this pair syncs between (see [`location`]).
    pub fn location(&self) -> String {
        location(&self.pair, &self.share)
    }

    pub fn trigger(&self) {
        let _ = self.trigger.try_send(Trigger::Now);
    }

    pub fn free_up_space(&self) {
        let _ = self.trigger.try_send(Trigger::FreeUpSpace);
    }

    pub async fn stop(self) {
        self.cancel.store(true, Ordering::Relaxed);
        drop(self.trigger);
        // A running pass notices the cancel flag between files; an on-demand worker
        // unmounts its folder.
        if tokio::time::timeout(Duration::from_secs(30), self.task)
            .await
            .is_err()
        {
            tracing::warn!(pair = %self.pair.name, "worker did not stop in time");
        }
    }
}

/// Identity of a pair's two endpoints. When it changes, the pair's baseline is stale.
/// The mode is part of it: switching between offline and on-demand starts over too.
pub fn location(pair: &SyncPair, share: &Share) -> String {
    let mode = match pair.mode {
        SyncMode::Offline => "offline",
        SyncMode::OnDemand { .. } => "on-demand",
    };
    format!(
        "{}|{}|{}|{mode}",
        share.protocol.display_url(),
        pair.remote_root(),
        pair.local_path.display()
    )
}

async fn run(
    shared: Arc<Shared>,
    pair: SyncPair,
    share: Share,
    general: General,
    tx: mpsc::Sender<Trigger>,
    mut rx: mpsc::Receiver<Trigger>,
    cancel: Arc<AtomicBool>,
) {
    let id = pair.id;
    if let SyncMode::OnDemand { retention_days } = pair.mode {
        crate::ondemand_worker::run(shared, pair, share, general, retention_days, rx).await;
        return;
    }

    shared.set_status(id, |s| {
        s.state = ipc::STATE_STARTING.into();
        s.message.clear();
    });
    if let Ok(db) = StateDb::open_default()
        && let Ok(info) = db.pair_info(id)
    {
        shared.set_status(id, |s| s.last_sync = info.last_sync.unwrap_or(0));
    }

    // The watcher lives as long as this task. If the folder does not exist yet (first
    // sync) or is on a missing drive, it is set up again after each pass.
    let mut watcher = None;

    let poll = Duration::from_secs(
        pair.poll_interval_secs
            .unwrap_or(general.poll_interval_secs),
    )
    .max(MIN_POLL);
    let mut remote: Option<Box<dyn RemoteFs>> = None;
    let mut offline_retry = OFFLINE_RETRY_START;
    let mut wait = Duration::ZERO;

    loop {
        // ---- wait for a reason to sync ----
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            t = rx.recv() => match t {
                None => return,
                Some(Trigger::Now | Trigger::FreeUpSpace) => {}
                Some(Trigger::LocalChange) => {
                    // Debounce: wait until no change for DEBOUNCE.
                    loop {
                        tokio::select! {
                            _ = tokio::time::sleep(DEBOUNCE) => break,
                            t = rx.recv() => if t.is_none() { return },
                        }
                    }
                }
            },
        }
        if cancel.load(Ordering::Relaxed) {
            return;
        }

        // ---- connect ----
        if remote.is_none() {
            shared.set_status(id, |s| {
                s.state = ipc::STATE_SCANNING.into();
                s.message = "Connecting…".into();
            });
            match connect(&share).await {
                Ok(r) => {
                    remote = Some(r);
                    offline_retry = OFFLINE_RETRY_START;
                }
                Err(e) => {
                    tracing::info!(pair = %pair.name, "NAS unreachable: {e:#}");
                    shared.set_status(id, |s| {
                        s.state = ipc::STATE_OFFLINE.into();
                        s.message = format!("{e:#}");
                    });
                    wait = offline_retry;
                    offline_retry = (offline_retry * 2).min(poll.max(OFFLINE_RETRY_START));
                    continue;
                }
            }
        }

        // ---- sync pass ----
        if watcher.is_none() && pair.local_path.is_dir() {
            match watch_local(&pair, tx.clone()) {
                Ok(w) => watcher = Some(w),
                Err(e) => {
                    tracing::warn!(pair = %pair.name, "not watching local folder ({e:#}); relying on polling")
                }
            }
        }
        let conn = remote.take().expect("connected above");
        let (conn, result) = run_pass(
            shared.clone(),
            pair.clone(),
            general.clone(),
            conn,
            cancel.clone(),
        )
        .await;
        // Local changes seen during the pass (including our own downloads) stay queued and
        // cause one more pass after the debounce; that pass is a cheap no-op for our own.
        wait = poll;

        match result {
            Ok(report) => {
                remote = conn;
                shared.set_status(id, |s| {
                    s.state = ipc::STATE_IDLE.into();
                    s.message = if report.errors.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "{} file(s) could not be synced; will retry",
                            report.errors.len()
                        )
                    };
                    s.file_errors = report.errors.len() as u32;
                    s.last_sync = chrono::Utc::now().timestamp();
                    s.needs_delete_confirmation = false;
                    s.done = 0;
                    s.total = 0;
                });
                if report.changes() > 0 {
                    tracing::info!(
                        pair = %pair.name,
                        up = report.uploaded,
                        down = report.downloaded,
                        del_local = report.deleted_local,
                        del_nas = report.deleted_remote,
                        "synced"
                    );
                }
                if !report.new_conflicts.is_empty() && general.notifications {
                    shared
                        .notifier
                        .conflicts(&pair.name, &report.new_conflicts)
                        .await;
                }
            }
            Err(SyncError::Cancelled) => return,
            Err(SyncError::Offline(msg)) => {
                // Connection dropped: reconnect with backoff.
                shared.set_status(id, |s| {
                    s.state = ipc::STATE_OFFLINE.into();
                    s.message = msg;
                });
                wait = offline_retry;
            }
            Err(e @ SyncError::MassDelete { .. }) => {
                remote = conn;
                let msg = e.to_string();
                let first_time = !shared
                    .statuses
                    .lock()
                    .unwrap()
                    .get(&id)
                    .is_some_and(|s| s.needs_delete_confirmation);
                shared.set_status(id, |s| {
                    s.state = ipc::STATE_ERROR.into();
                    s.message = msg.clone();
                    s.needs_delete_confirmation = true;
                });
                if first_time && general.notifications {
                    shared.notifier.error(&pair.name, &msg).await;
                }
            }
            Err(e) => {
                // Drop the connection on unknown errors; it is re-established next time.
                let msg = e.to_string();
                tracing::warn!(pair = %pair.name, "sync failed: {msg}");
                shared.set_status(id, |s| {
                    s.state = ipc::STATE_ERROR.into();
                    s.message = msg;
                });
            }
        }
    }
}

pub(crate) async fn password(share: &Share) -> Result<Option<String>> {
    if share.protocol.needs_password() {
        secrets::get_password(&share.id)
            .await
            .context("reading the password from the keyring")
    } else {
        Ok(None)
    }
}

async fn connect(share: &Share) -> Result<Box<dyn RemoteFs>> {
    let password = password(share).await?;
    let share = share.clone();
    tokio::task::spawn_blocking(move || remote::connect(&share, password.as_deref()))
        .await
        .context("connect task")?
}

/// Run one pass on a blocking thread. Returns the connection back unless it broke.
async fn run_pass(
    shared: Arc<Shared>,
    pair: SyncPair,
    general: General,
    mut conn: Box<dyn RemoteFs>,
    cancel: Arc<AtomicBool>,
) -> (
    Option<Box<dyn RemoteFs>>,
    Result<nas_sync_core::sync::Report, SyncError>,
) {
    let id = pair.id;
    let task = tokio::task::spawn_blocking(move || {
        let progress = |p: Progress| {
            shared.set_status(id, |s| {
                if p.scanning {
                    s.state = ipc::STATE_SCANNING.into();
                    s.message = "Looking for changes…".into();
                } else {
                    s.state = ipc::STATE_SYNCING.into();
                    s.message = p.current.unwrap_or_default();
                    s.done = p.done as u32;
                    s.total = p.total as u32;
                }
            });
        };
        let result = (|| {
            let mut db = StateDb::open_default()?;
            let engine = Engine::new(&pair, &general, conn.as_mut(), &mut db, &cancel, &progress)?;
            engine.run()
        })();
        let result = result.map_err(|e| match e {
            SyncError::Other(e) => match e.downcast::<SyncError>() {
                Ok(inner) => inner,
                Err(e) => SyncError::Other(e),
            },
            other => other,
        });
        let keep = !matches!(
            result,
            Err(SyncError::Offline(_)) | Err(SyncError::Other(_))
        );
        (keep.then_some(conn), result)
    });
    match task.await {
        Ok(r) => r,
        Err(e) => (
            None,
            Err(SyncError::Other(anyhow::anyhow!("sync task panicked: {e}"))),
        ),
    }
}

fn watch_local(pair: &SyncPair, tx: mpsc::Sender<Trigger>) -> Result<notify::RecommendedWatcher> {
    let root = pair.local_path.clone();
    let mut watcher = notify::recommended_watcher(move |ev: notify::Result<notify::Event>| {
        let Ok(ev) = ev else { return };
        if ev.kind.is_access() {
            return;
        }
        let ours = ev.paths.iter().all(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(TEMP_PREFIX))
        });
        if !ours {
            let _ = tx.try_send(Trigger::LocalChange);
        }
    })?;
    // Never create the folder here: a missing folder (unplugged drive) must stay missing
    // so the engine refuses to sync instead of seeing "everything deleted".
    watcher
        .watch(&root, RecursiveMode::Recursive)
        .with_context(|| format!("watching {}", root.display()))?;
    Ok(watcher)
}
