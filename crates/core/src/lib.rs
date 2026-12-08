//! Core of NAS Folder Sync: configuration, keyring access, SMB/NFS backends, sync state
//! and the two-way sync engine. Shared by the daemon and the COSMIC app.

pub mod config;
pub mod ignore;
pub mod ipc;
pub mod ondemand;
pub mod paths;
pub mod remote;
pub mod scan;
pub mod secrets;
pub mod state;
pub mod sync;

pub use config::{Config, General, Protocol, Share, SyncMode, SyncPair};
