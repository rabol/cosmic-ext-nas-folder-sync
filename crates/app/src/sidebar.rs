//! Pinning sync folders in the COSMIC Files sidebar.
//!
//! COSMIC Files keeps its sidebar in cosmic-config (`com.system76.CosmicFiles`, v1,
//! key `favorites`). The enum below mirrors cosmic-files' `Favorite` so the stored RON
//! round-trips. If the stored list cannot be parsed (a newer cosmic-files with new
//! variants), we refuse to write rather than risk dropping the user's favorites.

use std::path::{Path, PathBuf};

use cosmic::cosmic_config::{self, ConfigGet, ConfigSet};
use serde::{Deserialize, Serialize};

const FILES_ID: &str = "com.system76.CosmicFiles";
const FILES_VERSION: u64 = 1;
const KEY: &str = "favorites";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Favorite {
    Home,
    Documents,
    Downloads,
    Music,
    Pictures,
    Videos,
    Path(PathBuf),
    Network {
        uri: String,
        name: String,
        path: PathBuf,
    },
    Named {
        path: PathBuf,
        name: String,
    },
}

impl Favorite {
    fn path(&self) -> Option<&Path> {
        match self {
            Favorite::Path(p) | Favorite::Named { path: p, .. } => Some(p),
            _ => None,
        }
    }
}

fn defaults() -> Vec<Favorite> {
    use Favorite::*;
    vec![Home, Documents, Downloads, Music, Pictures, Videos]
}

fn load() -> Result<(cosmic_config::Config, Vec<Favorite>), String> {
    let cfg = cosmic_config::Config::new(FILES_ID, FILES_VERSION).map_err(|e| e.to_string())?;
    let favs = match cfg.get::<Vec<Favorite>>(KEY) {
        Ok(f) => f,
        Err(cosmic_config::Error::NoConfigDirectory) => defaults(),
        Err(e) if is_missing(&e) => defaults(),
        Err(e) => {
            return Err(format!(
                "COSMIC Files' sidebar settings use a format this app does not understand ({e}); \
                 not changing them"
            ));
        }
    };
    Ok((cfg, favs))
}

fn is_missing(e: &cosmic_config::Error) -> bool {
    match e {
        cosmic_config::Error::Io(io) => io.kind() == std::io::ErrorKind::NotFound,
        cosmic_config::Error::GetKey(_, io) => io.kind() == std::io::ErrorKind::NotFound,
        _ => false,
    }
}

pub fn contains(path: &Path) -> bool {
    load().is_ok_and(|(_, favs)| favs.iter().any(|f| f.path() == Some(path)))
}

/// Add or remove `path` (shown as `name`) in the sidebar.
pub fn set(path: &Path, name: &str, pinned: bool) -> Result<(), String> {
    let (cfg, mut favs) = load()?;
    let before = favs.clone();
    favs.retain(|f| f.path() != Some(path));
    if pinned {
        favs.push(Favorite::Named {
            path: path.to_path_buf(),
            name: name.to_string(),
        });
    }
    if favs != before {
        cfg.set(KEY, favs).map_err(|e| e.to_string())?;
    }
    Ok(())
}
