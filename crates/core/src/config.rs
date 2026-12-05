//! User configuration: NAS shares and the folder pairs synced from them.
//!
//! Stored as TOML in `$XDG_CONFIG_HOME/nas-folder-sync/config.toml`. Passwords are
//! never written here; they live in the Secret Service keyring (see [`crate::secrets`]).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::paths;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub shares: Vec<Share>,
    #[serde(default)]
    pub pairs: Vec<SyncPair>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct General {
    /// How often to re-scan the NAS for changes when no explicit interval is set on a pair.
    pub poll_interval_secs: u64,
    /// Refuse to propagate a deletion batch larger than this fraction of the tracked files
    /// (protects against an unmounted / emptied folder wiping the other side).
    pub mass_delete_ratio: f32,
    /// Only applies the mass-delete guard when at least this many files would be deleted.
    pub mass_delete_min_files: usize,
    /// Show desktop notifications for conflicts and errors.
    pub notifications: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            poll_interval_secs: 60,
            mass_delete_ratio: 0.5,
            mass_delete_min_files: 20,
            notifications: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Share {
    pub id: Uuid,
    /// Display name, e.g. "Home NAS – Documents".
    pub name: String,
    pub protocol: Protocol,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Protocol {
    Smb {
        /// Host name or IP address, without `smb://`.
        server: String,
        /// Share name, e.g. `documents`.
        share: String,
        #[serde(default)]
        username: String,
        #[serde(default)]
        workgroup: String,
    },
    Nfs {
        server: String,
        /// Export path, e.g. `/volume1/documents`.
        export: String,
        /// NFS protocol version: 3 or 4.
        #[serde(default = "default_nfs_version")]
        version: u8,
        /// AUTH_SYS uid to present to the server; defaults to the current user.
        #[serde(default)]
        uid: Option<u32>,
        #[serde(default)]
        gid: Option<u32>,
        /// Fixed NFS/MOUNT port, for servers without a portmapper (e.g. userspace servers).
        #[serde(default)]
        port: Option<u16>,
    },
}

fn default_nfs_version() -> u8 {
    3
}

impl Protocol {
    pub fn label(&self) -> &'static str {
        match self {
            Protocol::Smb { .. } => "SMB",
            Protocol::Nfs { .. } => "NFS",
        }
    }

    /// Human readable location, e.g. `smb://nas/documents`.
    pub fn display_url(&self) -> String {
        match self {
            Protocol::Smb { server, share, .. } => format!("smb://{server}/{share}"),
            Protocol::Nfs { server, export, .. } => format!("nfs://{server}{export}"),
        }
    }

    pub fn needs_password(&self) -> bool {
        matches!(self, Protocol::Smb { username, .. } if !username.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncPair {
    pub id: Uuid,
    pub name: String,
    pub share_id: Uuid,
    /// Folder inside the share, `/`-separated; empty or `/` means the share root.
    #[serde(default)]
    pub remote_path: String,
    /// Local folder the remote folder is mirrored into.
    pub local_path: PathBuf,
    pub mode: SyncMode,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Override of [`General::poll_interval_secs`].
    #[serde(default)]
    pub poll_interval_secs: Option<u64>,
    /// Extra glob patterns to exclude, in addition to [`DEFAULT_IGNORES`](crate::ignore::DEFAULT_IGNORES).
    #[serde(default)]
    pub ignore: Vec<String>,
    /// Move files deleted on the NAS to the desktop trash instead of deleting them locally.
    #[serde(default = "yes")]
    pub local_deletes_to_trash: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum SyncMode {
    /// Every file is kept locally and changes are synced both ways continuously.
    Offline,
    /// Files are listed but only downloaded when opened; local copies not accessed for
    /// `retention_days` are evicted and remain only on the NAS.
    OnDemand { retention_days: u32 },
}

impl SyncMode {
    pub fn label(&self) -> &'static str {
        match self {
            SyncMode::Offline => "Offline",
            SyncMode::OnDemand { .. } => "On demand",
        }
    }
}

impl SyncPair {
    /// Remote folder normalised to `/a/b` form (or `` for the share root).
    pub fn remote_root(&self) -> String {
        normalize_remote(&self.remote_path)
    }
}

/// Normalise a remote path to `/a/b` (no trailing slash), or `` for the root.
pub fn normalize_remote(p: &str) -> String {
    let parts: Vec<&str> = p
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("/{}", parts.join("/"))
    }
}

impl Config {
    pub fn path() -> Result<PathBuf> {
        Ok(paths::config_dir()?.join("config.toml"))
    }

    /// Load the config, returning an empty one if the file does not exist yet.
    pub fn load() -> Result<Self> {
        Self::load_from(&Self::path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let cfg: Config =
                    toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Atomically write the config file.
    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::path()?)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self)?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn share(&self, id: Uuid) -> Option<&Share> {
        self.shares.iter().find(|s| s.id == id)
    }

    pub fn pair(&self, id: Uuid) -> Option<&SyncPair> {
        self.pairs.iter().find(|p| p.id == id)
    }

    /// Check for problems that would make syncing unsafe.
    pub fn validate(&self) -> Result<()> {
        for pair in &self.pairs {
            if self.share(pair.share_id).is_none() {
                bail!("sync pair '{}' refers to an unknown share", pair.name);
            }
            if !pair.local_path.is_absolute() {
                bail!(
                    "sync pair '{}': local folder must be an absolute path",
                    pair.name
                );
            }
            if let Some(home) = dirs::home_dir()
                && (pair.local_path == home || pair.local_path == Path::new("/"))
            {
                bail!(
                    "sync pair '{}': refusing to sync directly into {}",
                    pair.name,
                    pair.local_path.display()
                );
            }
        }
        // Two pairs must not overlap locally, or they would fight over the same files.
        for (i, a) in self.pairs.iter().enumerate() {
            for b in self.pairs.iter().skip(i + 1) {
                if a.local_path.starts_with(&b.local_path)
                    || b.local_path.starts_with(&a.local_path)
                {
                    bail!(
                        "sync pairs '{}' and '{}' use overlapping local folders",
                        a.name,
                        b.name
                    );
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let share = Share {
            id: Uuid::new_v4(),
            name: "NAS".into(),
            protocol: Protocol::Smb {
                server: "nas.local".into(),
                share: "docs".into(),
                username: "me".into(),
                workgroup: String::new(),
            },
        };
        let cfg = Config {
            general: General::default(),
            pairs: vec![SyncPair {
                id: Uuid::new_v4(),
                name: "Docs".into(),
                share_id: share.id,
                remote_path: "/work".into(),
                local_path: "/tmp/docs".into(),
                mode: SyncMode::OnDemand { retention_days: 30 },
                enabled: true,
                poll_interval_secs: None,
                ignore: vec![],
                local_deletes_to_trash: true,
            }],
            shares: vec![share],
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.pairs, cfg.pairs);
        assert_eq!(back.shares, cfg.shares);
    }

    #[test]
    fn normalize() {
        assert_eq!(normalize_remote(""), "");
        assert_eq!(normalize_remote("/"), "");
        assert_eq!(normalize_remote("a//b/"), "/a/b");
        assert_eq!(normalize_remote("/a/./b"), "/a/b");
    }
}
