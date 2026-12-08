//! D-Bus contract between the sync daemon and the COSMIC app.
//!
//! The daemon owns [`BUS_NAME`] on the session bus and serves [`INTERFACE`] at
//! [`OBJECT_PATH`]. The app edits `config.toml` itself and then calls `Reload`.

use serde::{Deserialize, Serialize};
use zbus::proxy;
use zbus::zvariant::Type;

/// Reverse-DNS application id (desktop file, D-Bus names, COSMIC config).
pub const APP_ID: &str = "dev.rabol.nas-folder-sync";
pub const BUS_NAME: &str = "dev.rabol.nas-folder-sync.Daemon";
pub const OBJECT_PATH: &str = "/dev/rabol/nas_folder_sync";
pub const INTERFACE: &str = "dev.rabol.nas_folder_sync.Daemon1";

/// Live state of one sync pair.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Type)]
pub struct PairStatus {
    pub pair_id: String,
    /// One of the `STATE_*` constants.
    pub state: String,
    /// Human readable detail (error text, current file, …).
    pub message: String,
    /// Unix time of the last completed sync, 0 if never.
    pub last_sync: i64,
    pub conflicts: u32,
    pub done: u32,
    pub total: u32,
    /// The pass stopped because it would delete many files; `AllowMassDelete` continues.
    pub needs_delete_confirmation: bool,
    /// Errors from the last pass (files are retried next pass).
    pub file_errors: u32,
    /// On-demand pairs: downloaded copies currently kept on this computer.
    pub cached_files: u32,
    pub cached_bytes: u64,
}

pub const STATE_IDLE: &str = "idle";
pub const STATE_SCANNING: &str = "scanning";
pub const STATE_SYNCING: &str = "syncing";
pub const STATE_OFFLINE: &str = "offline";
pub const STATE_ERROR: &str = "error";
pub const STATE_DISABLED: &str = "disabled";
pub const STATE_UNSUPPORTED: &str = "unsupported";
pub const STATE_STARTING: &str = "starting";

/// A conflict waiting for the user.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Type)]
pub struct ConflictInfo {
    pub pair_id: String,
    pub path: String,
    /// `both-modified`, `both-created` or `type-mismatch`.
    pub kind: String,
    pub description: String,
    pub local_exists: bool,
    pub local_is_dir: bool,
    pub local_size: u64,
    pub local_mtime: i64,
    pub remote_exists: bool,
    pub remote_is_dir: bool,
    pub remote_size: u64,
    pub remote_mtime: i64,
    pub detected_at: i64,
    /// `keep-local`, `keep-remote`, `keep-both`, or empty while undecided.
    pub resolution: String,
}

impl From<&crate::state::Conflict> for ConflictInfo {
    fn from(c: &crate::state::Conflict) -> Self {
        Self {
            pair_id: c.pair_id.to_string(),
            path: c.path.clone(),
            kind: c.kind.as_str().into(),
            description: c.kind.describe().into(),
            local_exists: c.local.is_some(),
            local_is_dir: c.local.is_some_and(|m| m.is_dir()),
            local_size: c.local.map_or(0, |m| m.size),
            local_mtime: c.local.map_or(0, |m| m.mtime),
            remote_exists: c.remote.is_some(),
            remote_is_dir: c.remote.is_some_and(|m| m.is_dir()),
            remote_size: c.remote.map_or(0, |m| m.size),
            remote_mtime: c.remote.map_or(0, |m| m.mtime),
            detected_at: c.detected_at,
            resolution: c
                .resolution
                .map(|r| r.as_str().to_string())
                .unwrap_or_default(),
        }
    }
}

#[proxy(
    interface = "dev.rabol.nas_folder_sync.Daemon1",
    default_service = "dev.rabol.nas-folder-sync.Daemon",
    default_path = "/dev/rabol/nas_folder_sync"
)]
pub trait Daemon {
    /// Status of every configured pair.
    async fn status(&self) -> zbus::Result<Vec<PairStatus>>;
    /// Unresolved conflicts across all pairs.
    async fn conflicts(&self) -> zbus::Result<Vec<ConflictInfo>>;
    /// Start a sync pass now; an empty id means all pairs.
    async fn sync_now(&self, pair_id: &str) -> zbus::Result<()>;
    /// Record the user's choice (`keep-local`, `keep-remote`, `keep-both`) and sync.
    async fn resolve_conflict(
        &self,
        pair_id: &str,
        path: &str,
        resolution: &str,
    ) -> zbus::Result<()>;
    /// Let the next pass of a pair go ahead with a large deletion.
    async fn allow_mass_delete(&self, pair_id: &str) -> zbus::Result<()>;
    /// Re-read config.toml (after the app changed it).
    async fn reload(&self) -> zbus::Result<()>;
    /// On-demand pairs: remove downloaded copies that are not open (they stay on the NAS).
    async fn free_up_space(&self, pair_id: &str) -> zbus::Result<()>;
    /// Daemon version, also used as a liveness check.
    #[zbus(property)]
    fn version(&self) -> zbus::Result<String>;
    /// Emitted whenever any status or the conflict list changed.
    #[zbus(signal)]
    fn changed(&self) -> zbus::Result<()>;
}
