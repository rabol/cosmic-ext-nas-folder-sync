//! Editable state for the share and sync-folder forms shown in the context drawer.

use std::path::PathBuf;

use nas_sync_core::config::{Protocol, Share, SyncMode, SyncPair, normalize_remote};
use uuid::Uuid;

pub const PROTOCOLS: [&str; 2] = ["SMB (Windows, Samba, most NAS)", "NFS"];
pub const NFS_VERSIONS: [&str; 2] = ["NFS v3", "NFS v4"];

#[derive(Debug, Clone, Default)]
pub struct ShareForm {
    pub id: Option<Uuid>,
    pub name: String,
    /// Index into [`PROTOCOLS`].
    pub protocol: usize,
    pub server: String,
    pub share: String,
    pub username: String,
    /// Empty when editing means "keep the saved password".
    pub password: String,
    pub password_hidden: bool,
    pub workgroup: String,
    pub export: String,
    pub nfs_version: usize,
    pub testing: bool,
    pub test_result: Option<Result<String, String>>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ShareMsg {
    Name(String),
    Protocol(usize),
    Server(String),
    Share(String),
    Username(String),
    Password(String),
    TogglePassword,
    Workgroup(String),
    Export(String),
    NfsVersion(usize),
}

impl ShareForm {
    pub fn new() -> Self {
        Self {
            password_hidden: true,
            ..Default::default()
        }
    }

    pub fn edit(s: &Share) -> Self {
        let mut f = Self {
            id: Some(s.id),
            name: s.name.clone(),
            password_hidden: true,
            ..Default::default()
        };
        match &s.protocol {
            Protocol::Smb {
                server,
                share,
                username,
                workgroup,
            } => {
                f.protocol = 0;
                f.server = server.clone();
                f.share = share.clone();
                f.username = username.clone();
                f.workgroup = workgroup.clone();
            }
            Protocol::Nfs {
                server,
                export,
                version,
                port,
                ..
            } => {
                f.protocol = 1;
                f.server = match port {
                    Some(p) => format!("{server}:{p}"),
                    None => server.clone(),
                };
                f.export = export.clone();
                f.nfs_version = usize::from(*version == 4);
            }
        }
        f
    }

    pub fn update(&mut self, msg: ShareMsg) {
        self.test_result = None;
        self.error = None;
        match msg {
            ShareMsg::Name(v) => self.name = v,
            ShareMsg::Protocol(v) => self.protocol = v,
            ShareMsg::Server(v) => self.server = v,
            ShareMsg::Share(v) => self.share = v,
            ShareMsg::Username(v) => self.username = v,
            ShareMsg::Password(v) => self.password = v,
            ShareMsg::TogglePassword => self.password_hidden = !self.password_hidden,
            ShareMsg::Workgroup(v) => self.workgroup = v,
            ShareMsg::Export(v) => self.export = v,
            ShareMsg::NfsVersion(v) => self.nfs_version = v,
        }
    }

    pub fn is_smb(&self) -> bool {
        self.protocol == 0
    }

    /// Build the share, accepting pasted URLs like `smb://nas/docs` or `nas:/export`.
    pub fn to_share(&self) -> Result<Share, String> {
        let mut server = self.server.trim().to_string();
        for prefix in ["smb://", "nfs://", "\\\\"] {
            if let Some(rest) = server.strip_prefix(prefix) {
                server = rest.to_string();
            }
        }
        let server = server.trim_end_matches(['/', '\\']).to_string();
        if server.is_empty() {
            return Err("Enter the NAS server name or IP address".into());
        }
        if server.contains(['/', '\\']) {
            return Err("Enter only the server name here, e.g. “nas.local”".into());
        }
        let protocol = if self.is_smb() {
            let share = self.share.trim().trim_matches(['/', '\\']).to_string();
            if share.is_empty() {
                return Err("Enter the name of the share".into());
            }
            Protocol::Smb {
                server: server.clone(),
                share,
                username: self.username.trim().to_string(),
                workgroup: self.workgroup.trim().to_string(),
            }
        } else {
            let export = self.export.trim();
            if !export.starts_with('/') {
                return Err("The NFS export path must start with “/”, e.g. /volume1/data".into());
            }
            // `nas:2049` pins the port (servers without a portmapper).
            let (host, port) = match server.rsplit_once(':') {
                Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => {
                    (h.to_string(), p.parse().ok())
                }
                _ => (server.clone(), None),
            };
            Protocol::Nfs {
                server: host,
                export: export.trim_end_matches('/').to_string(),
                version: if self.nfs_version == 1 { 4 } else { 3 },
                uid: None,
                gid: None,
                port,
            }
        };
        let name = match self.name.trim() {
            "" => protocol.display_url(),
            n => n.to_string(),
        };
        Ok(Share {
            id: self.id.unwrap_or_else(Uuid::new_v4),
            name,
            protocol,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Browse {
    pub path: String,
    pub dirs: Vec<String>,
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PairForm {
    pub id: Option<Uuid>,
    pub name: String,
    /// Index into `config.shares`.
    pub share: Option<usize>,
    pub remote_path: String,
    pub local_path: String,
    /// The user typed a local path; stop suggesting one from the name.
    pub local_edited: bool,
    pub on_demand: bool,
    pub retention_days: u32,
    /// 0 = use the global default.
    pub poll_minutes: u32,
    pub ignore: String,
    pub to_trash: bool,
    pub sidebar: bool,
    pub enabled: bool,
    pub browse: Option<Browse>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PairMsg {
    Name(String),
    Share(usize),
    Remote(String),
    Local(String),
    OnDemand(bool),
    Retention(u32),
    Poll(u32),
    Ignore(String),
    Trash(bool),
    Sidebar(bool),
}

fn default_local(name: &str) -> String {
    let base = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("/"))
        .join("NAS");
    let clean: String = name
        .chars()
        .map(|c| if c == '/' || c == '\0' { '-' } else { c })
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        base.display().to_string()
    } else {
        base.join(clean).display().to_string()
    }
}

impl PairForm {
    pub fn new(share: Option<usize>) -> Self {
        Self {
            id: None,
            name: String::new(),
            share,
            remote_path: "/".into(),
            local_path: default_local(""),
            local_edited: false,
            on_demand: false,
            retention_days: 30,
            poll_minutes: 0,
            ignore: String::new(),
            to_trash: true,
            sidebar: true,
            enabled: true,
            browse: None,
            error: None,
        }
    }

    pub fn edit(p: &SyncPair, shares: &[Share], in_sidebar: bool) -> Self {
        let (on_demand, retention_days) = match p.mode {
            SyncMode::Offline => (false, 30),
            SyncMode::OnDemand { retention_days } => (true, retention_days),
        };
        Self {
            id: Some(p.id),
            name: p.name.clone(),
            share: shares.iter().position(|s| s.id == p.share_id),
            remote_path: if p.remote_root().is_empty() {
                "/".into()
            } else {
                p.remote_root()
            },
            local_path: p.local_path.display().to_string(),
            local_edited: true,
            on_demand,
            retention_days,
            poll_minutes: p.poll_interval_secs.map_or(0, |s| (s / 60) as u32),
            ignore: p.ignore.join(", "),
            to_trash: p.local_deletes_to_trash,
            sidebar: in_sidebar,
            enabled: p.enabled,
            browse: None,
            error: None,
        }
    }

    pub fn update(&mut self, msg: PairMsg) {
        self.error = None;
        match msg {
            PairMsg::Name(v) => {
                self.name = v;
                if !self.local_edited {
                    self.local_path = default_local(&self.name);
                }
            }
            PairMsg::Share(i) => {
                self.share = Some(i);
                self.browse = None;
            }
            PairMsg::Remote(v) => self.remote_path = v,
            PairMsg::Local(v) => {
                self.local_path = v;
                self.local_edited = true;
            }
            PairMsg::OnDemand(v) => self.on_demand = v,
            PairMsg::Retention(v) => self.retention_days = v.clamp(1, 3650),
            PairMsg::Poll(v) => self.poll_minutes = v.min(24 * 60),
            PairMsg::Ignore(v) => self.ignore = v,
            PairMsg::Trash(v) => self.to_trash = v,
            PairMsg::Sidebar(v) => self.sidebar = v,
        }
    }

    pub fn set_local(&mut self, path: PathBuf) {
        self.local_path = path.display().to_string();
        self.local_edited = true;
        if self.name.trim().is_empty()
            && let Some(n) = path.file_name()
        {
            self.name = n.to_string_lossy().into_owned();
        }
    }

    pub fn local_path(&self) -> Result<PathBuf, String> {
        let raw = self.local_path.trim();
        let expanded = match raw.strip_prefix("~") {
            Some(rest) => {
                let home = dirs::home_dir().ok_or("no home folder")?;
                home.join(rest.trim_start_matches('/'))
            }
            None => PathBuf::from(raw),
        };
        if !expanded.is_absolute() {
            return Err("Choose a local folder (an absolute path)".into());
        }
        Ok(expanded)
    }

    pub fn to_pair(&self, shares: &[Share]) -> Result<SyncPair, String> {
        let share = self
            .share
            .and_then(|i| shares.get(i))
            .ok_or("Choose a NAS share")?;
        let local_path = self.local_path()?;
        let remote_path = normalize_remote(&self.remote_path);
        let name = match self.name.trim() {
            "" => local_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| share.name.clone()),
            n => n.to_string(),
        };
        Ok(SyncPair {
            id: self.id.unwrap_or_else(Uuid::new_v4),
            name,
            share_id: share.id,
            remote_path: if remote_path.is_empty() {
                "/".into()
            } else {
                remote_path
            },
            local_path,
            mode: if self.on_demand {
                SyncMode::OnDemand {
                    retention_days: self.retention_days,
                }
            } else {
                SyncMode::Offline
            },
            enabled: self.enabled,
            poll_interval_secs: (self.poll_minutes > 0).then(|| self.poll_minutes as u64 * 60),
            ignore: self
                .ignore
                .split([',', '\n'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect(),
            local_deletes_to_trash: self.to_trash,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_accepts_pasted_url() {
        let mut f = ShareForm::new();
        f.server = "smb://nas.local/".into();
        f.share = "/docs/".into();
        let s = f.to_share().unwrap();
        assert_eq!(s.protocol.display_url(), "smb://nas.local/docs");
        assert_eq!(s.name, "smb://nas.local/docs");
    }

    #[test]
    fn nfs_needs_absolute_export() {
        let mut f = ShareForm::new();
        f.protocol = 1;
        f.server = "nas".into();
        f.export = "volume1".into();
        assert!(f.to_share().is_err());
        f.export = "/volume1/".into();
        assert!(
            matches!(f.to_share().unwrap().protocol, Protocol::Nfs { ref export, .. } if export == "/volume1")
        );
    }

    #[test]
    fn pair_from_form() {
        let share = ShareForm {
            server: "nas".into(),
            share: "d".into(),
            ..ShareForm::new()
        }
        .to_share()
        .unwrap();
        let mut f = PairForm::new(Some(0));
        f.update(PairMsg::Name("Work".into()));
        assert!(f.local_path.ends_with("NAS/Work"));
        f.update(PairMsg::Remote("Projects//2026/".into()));
        f.update(PairMsg::Ignore("*.tmp, build/*".into()));
        let p = f.to_pair(std::slice::from_ref(&share)).unwrap();
        assert_eq!(p.remote_path, "/Projects/2026");
        assert_eq!(p.ignore, vec!["*.tmp", "build/*"]);
        assert_eq!(p.share_id, share.id);
    }
}
