//! Well-known locations.

use std::path::PathBuf;

use anyhow::{Context, Result};

pub const APP_DIR: &str = "nas-folder-sync";

/// `$XDG_CONFIG_HOME/nas-folder-sync`
pub fn config_dir() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("no config directory")?
        .join(APP_DIR))
}

/// `$XDG_DATA_HOME/nas-folder-sync` – sync state databases.
pub fn data_dir() -> Result<PathBuf> {
    Ok(dirs::data_local_dir()
        .context("no data directory")?
        .join(APP_DIR))
}

/// Path of the sync-state database.
pub fn state_db() -> Result<PathBuf> {
    Ok(data_dir()?.join("state.sqlite3"))
}

/// `$XDG_CACHE_HOME/nas-folder-sync` – downloaded copies of on-demand files.
pub fn cache_dir() -> Result<PathBuf> {
    Ok(dirs::cache_dir()
        .context("no cache directory")?
        .join(APP_DIR))
}
