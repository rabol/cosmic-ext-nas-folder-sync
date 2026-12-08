//! Worker for an on-demand pair: shows the NAS folder at the pair's local folder (FUSE),
//! keeps track of whether the NAS is reachable and applies the retention period.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nas_sync_core::config::{General, Share, SyncPair};
use nas_sync_core::ignore::Ignore;
use nas_sync_core::ipc;
use nas_sync_core::ondemand::{self, Connector, Event, OnDemand, RemotePool};
use nas_sync_core::paths;
use nas_sync_core::remote;
use nas_sync_core::state::StateDb;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;

use crate::Shared;
use crate::worker::Trigger;

/// How often to check whether an unreachable NAS is back.
const PROBE_OFFLINE: Duration = Duration::from_secs(15);
/// How often to check that a NAS we think is reachable still is, when nothing is used.
const PROBE_ONLINE: Duration = Duration::from_secs(300);
/// How often to remove downloaded copies past the retention period.
const EVICT_EVERY: Duration = Duration::from_secs(3600);
/// At most one "unavailable offline" notification per this period.
const NOTICE_GAP: Duration = Duration::from_secs(60);

pub async fn run(
    shared: Arc<Shared>,
    pair: SyncPair,
    share: Share,
    general: General,
    retention_days: u32,
    mut rx: mpsc::Receiver<Trigger>,
) {
    let id = pair.id;
    shared.set_status(id, |s| {
        s.state = ipc::STATE_STARTING.into();
        s.message = "Connecting…".into();
        s.done = 0;
        s.total = 0;
        s.file_errors = 0;
        s.needs_delete_confirmation = false;
    });

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Event>();

    // ---- set up and mount; on failure wait for "sync now" (retry) or stop ----
    let od = loop {
        match setup(&pair, &share, retention_days, ev_tx.clone()).await {
            Ok(od) => break od,
            Err(e) => {
                report_error(&shared, &pair, format!("{e:#}"));
                if !wait_for_retry(&mut rx).await {
                    return;
                }
            }
        }
    };
    let source = format!("{}{}", share.protocol.display_url(), pair.remote_root());
    let session = loop {
        let (od2, mp, src) = (od.clone(), pair.local_path.clone(), source.clone());
        let res = tokio::task::spawn_blocking(move || ondemand::fuse::mount(od2, &mp, &src)).await;
        match res {
            Ok(Ok(s)) => break s,
            Ok(Err(e)) => report_error(
                &shared,
                &pair,
                format!(
                    "Could not show the NAS folder at {}: {e}",
                    pair.local_path.display()
                ),
            ),
            Err(e) => report_error(&shared, &pair, format!("mount task failed: {e}")),
        }
        if !wait_for_retry(&mut rx).await {
            return;
        }
    };
    tracing::info!(pair = %pair.name, at = %pair.local_path.display(), "on-demand folder mounted");

    probe(&od).await;
    update_status(&shared, id, &od).await;

    let mut probe_tick = tokio::time::interval(PROBE_OFFLINE);
    probe_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    probe_tick.tick().await; // the first tick is immediate; we just probed
    let mut last_probe = Instant::now();
    let mut evict_tick = tokio::time::interval(EVICT_EVERY);
    evict_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    let mut unavailable: Vec<String> = Vec::new();
    let mut last_notice: Option<Instant> = None;

    loop {
        tokio::select! {
            t = rx.recv() => match t {
                None => break,
                Some(Trigger::Now) => {
                    probe(&od).await;
                    last_probe = Instant::now();
                    update_status(&shared, id, &od).await;
                }
                Some(Trigger::FreeUpSpace) => {
                    let od2 = od.clone();
                    let (files, bytes) = tokio::task::spawn_blocking(move || od2.evict_all())
                        .await
                        .unwrap_or((0, 0));
                    tracing::info!(pair = %pair.name, files, bytes, "freed up space");
                    update_status(&shared, id, &od).await;
                }
                Some(Trigger::LocalChange) => {}
            },
            Some(ev) = ev_rx.recv() => match ev {
                Event::Downloaded { path, bytes } => {
                    tracing::debug!(pair = %pair.name, %path, bytes, "downloaded");
                    update_status(&shared, id, &od).await;
                }
                Event::UnavailableOffline(path) => {
                    if !unavailable.contains(&path) {
                        unavailable.push(path);
                    }
                    update_status(&shared, id, &od).await;
                }
            },
            _ = probe_tick.tick() => {
                let due = if od.is_online() { PROBE_ONLINE } else { PROBE_OFFLINE };
                if last_probe.elapsed() >= due {
                    probe(&od).await;
                    last_probe = Instant::now();
                }
                update_status(&shared, id, &od).await;
            }
            _ = evict_tick.tick() => {
                let od2 = od.clone();
                let _ = tokio::task::spawn_blocking(move || od2.evict_expired()).await;
                update_status(&shared, id, &od).await;
            }
        }

        // Tell the user about files that could not be opened, without flooding them.
        if !unavailable.is_empty() && last_notice.is_none_or(|t| t.elapsed() >= NOTICE_GAP) {
            if general.notifications {
                shared
                    .notifier
                    .unavailable_offline(&pair.name, &unavailable)
                    .await;
            }
            unavailable.clear();
            last_notice = Some(Instant::now());
        }
    }

    // ---- stop: unmount ----
    let name = pair.name.clone();
    let res = tokio::task::spawn_blocking(move || session.umount_and_join()).await;
    match res {
        Ok(Ok(())) => tracing::info!(pair = %name, "on-demand folder unmounted"),
        Ok(Err(e)) => tracing::warn!(pair = %name, "unmounting: {e}"),
        Err(e) => tracing::warn!(pair = %name, "unmount task failed: {e}"),
    }
}

async fn setup(
    pair: &SyncPair,
    share: &Share,
    retention_days: u32,
    events: mpsc::UnboundedSender<Event>,
) -> Result<Arc<OnDemand>> {
    let password = crate::worker::password(share).await?;
    let share = share.clone();
    let connector: Connector = Box::new(move || remote::connect(&share, password.as_deref()));
    let ignore = Ignore::new(&pair.ignore).context("ignore patterns")?;
    let cache = cache_dir_of(pair.id)?;
    let db = StateDb::open_default()?;
    let od = OnDemand::new(
        pair.id,
        pair.remote_root(),
        cache,
        retention_days,
        ignore,
        RemotePool::new(connector),
        db,
        Box::new(move |e| {
            let _ = events.send(e);
        }),
    )?;
    Ok(Arc::new(od))
}

/// Where an on-demand pair keeps its downloaded copies.
pub fn cache_dir_of(pair: uuid::Uuid) -> Result<std::path::PathBuf> {
    Ok(paths::cache_dir()?.join(pair.to_string()))
}

/// Remove the download folders of pairs that are gone or no longer on-demand.
pub fn remove_unused_caches(on_demand_pairs: &[uuid::Uuid]) {
    let Ok(root) = paths::cache_dir() else { return };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(id) = name.to_str().and_then(|n| uuid::Uuid::parse_str(n).ok()) else {
            continue;
        };
        if !on_demand_pairs.contains(&id) {
            tracing::info!(%id, "removing downloaded copies of a removed on-demand folder");
            if let Err(err) = std::fs::remove_dir_all(e.path()) {
                tracing::warn!("removing {}: {err}", e.path().display());
            }
        }
    }
}

async fn probe(od: &Arc<OnDemand>) {
    let od = od.clone();
    let _ = tokio::task::spawn_blocking(move || od.remote.probe()).await;
}

async fn update_status(shared: &Shared, id: uuid::Uuid, od: &Arc<OnDemand>) {
    let od2 = od.clone();
    let (files, bytes) = tokio::task::spawn_blocking(move || od2.cache_usage())
        .await
        .unwrap_or((0, 0));
    let online = od.is_online();
    let why = od.remote.last_error();
    shared.set_status(id, |s| {
        s.cached_files = files as u32;
        s.cached_bytes = bytes;
        if online {
            s.state = ipc::STATE_IDLE.into();
            s.message.clear();
        } else {
            s.state = ipc::STATE_OFFLINE.into();
            s.message = format!(
                "{}. Only downloaded files can be opened.",
                why.as_deref().unwrap_or("The NAS cannot be reached")
            );
        }
    });
}

fn report_error(shared: &Shared, pair: &SyncPair, msg: String) {
    tracing::warn!(pair = %pair.name, "on-demand folder not available: {msg}");
    shared.set_status(pair.id, |s| {
        s.state = ipc::STATE_ERROR.into();
        s.message = msg;
    });
}

/// Wait until the user asks to try again. `false` when the worker is being stopped.
async fn wait_for_retry(rx: &mut mpsc::Receiver<Trigger>) -> bool {
    loop {
        match rx.recv().await {
            None => return false,
            Some(Trigger::Now) => return true,
            Some(_) => {}
        }
    }
}
