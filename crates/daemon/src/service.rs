//! The daemon's D-Bus interface (see `nas_sync_core::ipc` for the client side).

use std::collections::HashMap;
use std::sync::Arc;

use nas_sync_core::config::Config;
use nas_sync_core::ipc::{self, ConflictInfo, PairStatus};
use nas_sync_core::state::{Resolution, StateDb};
use uuid::Uuid;
use zbus::fdo;
use zbus::object_server::SignalEmitter;

use crate::Shared;

pub struct DaemonService {
    shared: Arc<Shared>,
}

impl DaemonService {
    pub fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }

    async fn trigger(&self, id: Uuid) {
        if let Some(w) = self.shared.workers.lock().await.get(&id) {
            w.trigger();
        }
    }
}

fn parse_id(s: &str) -> fdo::Result<Uuid> {
    Uuid::parse_str(s).map_err(|_| fdo::Error::InvalidArgs(format!("bad pair id {s:?}")))
}

fn failed(e: impl std::fmt::Display) -> fdo::Error {
    fdo::Error::Failed(e.to_string())
}

#[zbus::interface(name = "dev.rabol.nas_folder_sync.Daemon1")]
impl DaemonService {
    async fn status(&self) -> fdo::Result<Vec<PairStatus>> {
        let pairs: Vec<Uuid> = self
            .shared
            .config
            .read()
            .unwrap()
            .pairs
            .iter()
            .map(|p| p.id)
            .collect();
        let mut counts: HashMap<Uuid, u32> = HashMap::new();
        if let Ok(db) = StateDb::open_default() {
            for c in db.conflicts(None).map_err(failed)? {
                *counts.entry(c.pair_id).or_default() += 1;
            }
        }
        let statuses = self.shared.statuses.lock().unwrap();
        Ok(pairs
            .into_iter()
            .map(|id| {
                let mut s = statuses.get(&id).cloned().unwrap_or_else(|| PairStatus {
                    pair_id: id.to_string(),
                    state: ipc::STATE_STARTING.into(),
                    ..Default::default()
                });
                s.conflicts = counts.get(&id).copied().unwrap_or(0);
                s
            })
            .collect())
    }

    async fn conflicts(&self) -> fdo::Result<Vec<ConflictInfo>> {
        let db = StateDb::open_default().map_err(failed)?;
        Ok(db
            .conflicts(None)
            .map_err(failed)?
            .iter()
            .map(ConflictInfo::from)
            .collect())
    }

    async fn sync_now(&self, pair_id: &str) -> fdo::Result<()> {
        if pair_id.is_empty() {
            for w in self.shared.workers.lock().await.values() {
                w.trigger();
            }
        } else {
            self.trigger(parse_id(pair_id)?).await;
        }
        Ok(())
    }

    async fn resolve_conflict(
        &self,
        pair_id: &str,
        path: &str,
        resolution: &str,
    ) -> fdo::Result<()> {
        let id = parse_id(pair_id)?;
        let res = Resolution::parse(resolution)
            .ok_or_else(|| fdo::Error::InvalidArgs(format!("bad resolution {resolution:?}")))?;
        let db = StateDb::open_default().map_err(failed)?;
        if !db.set_resolution(id, path, res).map_err(failed)? {
            return Err(fdo::Error::InvalidArgs(format!("no conflict for {path}")));
        }
        self.shared.changed.notify_one();
        self.trigger(id).await;
        Ok(())
    }

    async fn allow_mass_delete(&self, pair_id: &str) -> fdo::Result<()> {
        let id = parse_id(pair_id)?;
        let db = StateDb::open_default().map_err(failed)?;
        let mut info = db.pair_info(id).map_err(failed)?;
        info.allow_mass_delete = true;
        db.set_pair_info(id, &info).map_err(failed)?;
        self.shared
            .set_status(id, |s| s.needs_delete_confirmation = false);
        self.trigger(id).await;
        Ok(())
    }

    async fn free_up_space(&self, pair_id: &str) -> fdo::Result<()> {
        let id = parse_id(pair_id)?;
        match self.shared.workers.lock().await.get(&id) {
            Some(w) => {
                w.free_up_space();
                Ok(())
            }
            None => Err(fdo::Error::Failed("this sync folder is not running".into())),
        }
    }

    async fn reload(&self) -> fdo::Result<()> {
        let config = Config::load().map_err(failed)?;
        config.validate().map_err(failed)?;
        *self.shared.config.write().unwrap() = config;
        self.shared.apply_config().await.map_err(failed)?;
        tracing::info!("configuration reloaded");
        Ok(())
    }

    #[zbus(property)]
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    #[zbus(signal)]
    async fn changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

pub async fn emit_changed(conn: &zbus::Connection) -> zbus::Result<()> {
    let iface = conn
        .object_server()
        .interface::<_, DaemonService>(ipc::OBJECT_PATH)
        .await?;
    DaemonService::changed(iface.signal_emitter()).await
}
