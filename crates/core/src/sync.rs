//! The two-way sync engine.
//!
//! Each pass scans both sides and compares every path against its *baseline* (what both
//! sides looked like after the last successful sync of that path):
//!
//! | local      | remote     | action                                         |
//! |------------|------------|------------------------------------------------|
//! | changed    | unchanged  | upload                                         |
//! | unchanged  | changed    | download                                       |
//! | changed    | changed    | same contents → record, otherwise **conflict** |
//! | deleted    | unchanged  | delete on NAS                                  |
//! | unchanged  | deleted    | delete locally (to trash)                      |
//! | changed    | deleted    | upload (an edit beats a delete)                |
//! | deleted    | changed    | download                                       |
//!
//! Conflicts are not resolved automatically: they are queued for the user, who picks
//! keep-local, keep-remote or keep-both. Every transfer writes a temp file and renames it
//! into place only after re-checking that neither side changed in the meantime, so a pass
//! can be interrupted at any point without losing data.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use uuid::Uuid;

use crate::config::{General, SyncPair};
use crate::ignore::{Ignore, TEMP_PREFIX};
use crate::remote::localdir::meta_of;
use crate::remote::{self, Kind, Meta, RemoteFs};
use crate::scan::{self, Tree};
use crate::state::{Baseline, Conflict, ConflictKind, PairInfo, Resolution, StateDb};

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("the NAS is not reachable: {0}")]
    Offline(String),
    #[error("local folder {0} is missing; not syncing so the NAS copy is not deleted")]
    LocalRootMissing(PathBuf),
    #[error("folder {0} is missing on the NAS; not syncing so local files are not deleted")]
    RemoteRootMissing(String),
    #[error(
        "paused: this sync would delete {local} local and {remote} NAS files. \
         Confirm in the app to continue"
    )]
    MassDelete { local: usize, remote: usize },
    #[error("cancelled")]
    Cancelled,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl SyncError {
    fn from_io(e: io::Error) -> Self {
        if remote::is_connection_error(&e) {
            SyncError::Offline(e.to_string())
        } else if e.kind() == io::ErrorKind::Interrupted {
            SyncError::Cancelled
        } else {
            SyncError::Other(e.into())
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub scanning: bool,
    pub done: usize,
    pub total: usize,
    pub current: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub uploaded: usize,
    pub downloaded: usize,
    pub deleted_local: usize,
    pub deleted_remote: usize,
    pub new_conflicts: Vec<String>,
    /// (path, error) for files that failed this pass; they are retried next pass.
    pub errors: Vec<(String, String)>,
}

impl Report {
    pub fn changes(&self) -> usize {
        self.uploaded + self.downloaded + self.deleted_local + self.deleted_remote
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Action {
    MkdirLocal(String),
    MkdirRemote(String),
    Download(String),
    Upload(String),
    /// Both sides are present files of equal size; compare bytes, then record or conflict.
    Compare(String, ConflictKind),
    Record(String),
    Forget(String),
    Conflict(String, ConflictKind),
    DeleteLocal(String, Kind),
    DeleteRemote(String, Kind),
}

fn changed(cur: Option<&Meta>, base: Option<Meta>) -> bool {
    match (cur, base) {
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
        (Some(c), Some(b)) => {
            c.kind != b.kind || (c.kind == Kind::File && (c.size != b.size || c.mtime != b.mtime))
        }
    }
}

fn is_under(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

/// Decide what to do for every path. Pure function, unit tested below.
pub(crate) fn plan(
    local: &Tree,
    remote: &Tree,
    base: &HashMap<String, Baseline>,
    conflicted: &HashSet<String>,
) -> Vec<Action> {
    let mut paths: Vec<&String> = local
        .keys()
        .chain(remote.keys())
        .chain(base.keys())
        .collect();
    paths.sort();
    paths.dedup();

    // Conflicts whose path vanished on one side are resolved implicitly.
    let live_conflicts: Vec<&String> = conflicted
        .iter()
        .filter(|c| local.contains_key(*c) && remote.contains_key(*c))
        .collect();
    let blocked = |p: &str| {
        live_conflicts
            .iter()
            .any(|c| p == c.as_str() || is_under(p, c))
    };

    let mut actions = Vec::new();
    for p in paths {
        if blocked(p) {
            continue;
        }
        let (l, r, b) = (local.get(p), remote.get(p), base.get(p));
        let p = p.clone();
        match (l, r) {
            (Some(l), Some(r)) if l.kind != r.kind => {
                actions.push(Action::Conflict(p, ConflictKind::TypeMismatch))
            }
            (Some(l), Some(_)) if l.is_dir() => {
                if b.is_none_or(|b| b.kind != Kind::Dir) {
                    actions.push(Action::Record(p));
                }
            }
            (Some(l), Some(r)) => match b {
                None if l.size == r.size => {
                    actions.push(Action::Compare(p, ConflictKind::BothCreated))
                }
                None => actions.push(Action::Conflict(p, ConflictKind::BothCreated)),
                Some(b) => {
                    let lc = changed(Some(l), Some(b.local()));
                    let rc = changed(Some(r), Some(b.remote()));
                    match (lc, rc) {
                        (false, false) => {}
                        (true, false) => actions.push(Action::Upload(p)),
                        (false, true) => actions.push(Action::Download(p)),
                        (true, true) if l.size == r.size => {
                            actions.push(Action::Compare(p, ConflictKind::BothModified))
                        }
                        (true, true) => {
                            actions.push(Action::Conflict(p, ConflictKind::BothModified))
                        }
                    }
                }
            },
            (Some(l), None) => {
                let unchanged = b.is_some_and(|b| !changed(Some(l), Some(b.local())));
                actions.push(match (unchanged, l.kind) {
                    (true, kind) => Action::DeleteLocal(p, kind),
                    (false, Kind::Dir) => Action::MkdirRemote(p),
                    (false, Kind::File) => Action::Upload(p),
                });
            }
            (None, Some(r)) => {
                let unchanged = b.is_some_and(|b| !changed(Some(r), Some(b.remote())));
                actions.push(match (unchanged, r.kind) {
                    (true, kind) => Action::DeleteRemote(p, kind),
                    (false, Kind::Dir) => Action::MkdirLocal(p),
                    (false, Kind::File) => Action::Download(p),
                });
            }
            (None, None) => actions.push(Action::Forget(p)),
        }
    }

    // A folder may only be deleted if everything inside it is being deleted too; otherwise
    // something in it still matters (an edit, a new file, a conflict) and the folder is
    // re-created on the other side instead.
    let del_local: HashSet<String> = actions
        .iter()
        .filter_map(|a| match a {
            Action::DeleteLocal(p, _) => Some(p.clone()),
            _ => None,
        })
        .collect();
    let del_remote: HashSet<String> = actions
        .iter()
        .filter_map(|a| match a {
            Action::DeleteRemote(p, _) => Some(p.clone()),
            _ => None,
        })
        .collect();
    for a in actions.iter_mut() {
        match a {
            Action::DeleteLocal(d, Kind::Dir) => {
                if local
                    .keys()
                    .any(|k| is_under(k, d) && !del_local.contains(k))
                {
                    *a = Action::MkdirRemote(d.clone());
                }
            }
            Action::DeleteRemote(d, Kind::Dir)
                if remote
                    .keys()
                    .any(|k| is_under(k, d) && !del_remote.contains(k)) =>
            {
                *a = Action::MkdirLocal(d.clone());
            }
            _ => {}
        }
    }
    // Unchanged files inside such a folder are still deleted individually, which is right:
    // they were deleted on the other side and nobody touched them here.
    actions
}

/// One sync pass over one pair.
pub struct Engine<'a> {
    pair: &'a SyncPair,
    general: &'a General,
    remote: &'a mut dyn RemoteFs,
    db: &'a mut StateDb,
    cancel: &'a AtomicBool,
    progress: &'a (dyn Fn(Progress) + Sync),
    ignore: Ignore,
    root: String,
    local_root: PathBuf,
}

impl<'a> Engine<'a> {
    pub fn new(
        pair: &'a SyncPair,
        general: &'a General,
        remote: &'a mut dyn RemoteFs,
        db: &'a mut StateDb,
        cancel: &'a AtomicBool,
        progress: &'a (dyn Fn(Progress) + Sync),
    ) -> Result<Self> {
        Ok(Self {
            ignore: Ignore::new(&pair.ignore)?,
            root: pair.remote_root(),
            local_root: pair.local_path.clone(),
            pair,
            general,
            remote,
            db,
            cancel,
            progress,
        })
    }

    fn id(&self) -> Uuid {
        self.pair.id
    }

    fn rpath(&self, rel: &str) -> String {
        remote::join(&self.root, rel)
    }

    fn lpath(&self, rel: &str) -> PathBuf {
        if rel.is_empty() {
            self.local_root.clone()
        } else {
            self.local_root.join(rel)
        }
    }

    fn check_cancel(&self) -> Result<(), SyncError> {
        if self.cancel.load(Ordering::Relaxed) {
            Err(SyncError::Cancelled)
        } else {
            Ok(())
        }
    }

    pub fn run(mut self) -> Result<Report, SyncError> {
        let mut info = self.db.pair_info(self.id())?;
        let result = self.run_inner(&mut info);
        match &result {
            Ok(_) => {
                info.last_sync = Some(chrono::Utc::now().timestamp());
                info.last_error = None;
            }
            Err(SyncError::Cancelled) => {}
            Err(e) => info.last_error = Some(e.to_string()),
        }
        self.db.set_pair_info(self.id(), &info)?;
        result
    }

    fn run_inner(&mut self, info: &mut PairInfo) -> Result<Report, SyncError> {
        let first_sync = self.db.baseline_count(self.id())? == 0;
        self.ensure_roots(first_sync)?;

        let mut report = Report::default();
        self.apply_resolutions(&mut report)?;

        (self.progress)(Progress {
            scanning: true,
            ..Default::default()
        });
        let local = scan::scan_local(&self.local_root, &self.ignore, self.cancel)
            .map_err(SyncError::from_io)?;
        let remote = scan::scan_remote(self.remote, &self.root, &self.ignore, self.cancel)
            .map_err(SyncError::from_io)?;
        let base = self.db.load_baseline(self.id())?;
        let conflicted: HashSet<String> = self
            .db
            .conflicts(Some(self.id()))?
            .into_iter()
            .map(|c| c.path)
            .collect();
        // Conflicts that resolved themselves (one side was removed) are dropped.
        for c in &conflicted {
            if !(local.contains_key(c) && remote.contains_key(c)) {
                self.db.remove_conflict(self.id(), c)?;
            }
        }

        let actions = plan(&local, &remote, &base, &conflicted);
        self.check_mass_delete(&actions, base.len(), info)?;

        let total = actions
            .iter()
            .filter(|a| {
                matches!(
                    a,
                    Action::Download(_) | Action::Upload(_) | Action::Compare(..)
                )
            })
            .count();
        let mut done = 0;

        // 1. folders, parents first (actions are in path order).
        // 2. file transfers and bookkeeping.
        // 3. deletions, deepest first.
        let (deletes, rest): (Vec<_>, Vec<_>) = actions
            .into_iter()
            .partition(|a| matches!(a, Action::DeleteLocal(..) | Action::DeleteRemote(..)));
        let (mkdirs, rest): (Vec<_>, Vec<_>) = rest
            .into_iter()
            .partition(|a| matches!(a, Action::MkdirLocal(_) | Action::MkdirRemote(_)));

        for action in mkdirs.iter().chain(rest.iter()) {
            self.check_cancel()?;
            if matches!(
                action,
                Action::Download(_) | Action::Upload(_) | Action::Compare(..)
            ) {
                done += 1;
            }
            let path = action_path(action).to_string();
            (self.progress)(Progress {
                scanning: false,
                done,
                total,
                current: Some(path.clone()),
            });
            if let Err(e) = self.execute(action, &local, &remote, &base, &mut report) {
                self.handle_error(&path, e, &mut report)?;
            }
        }
        self.execute_deletes(deletes, &local, &remote, &mut report)?;

        if info.allow_mass_delete {
            info.allow_mass_delete = false;
        }
        Ok(report)
    }

    /// The pair's root folders must exist. On the very first sync they are created;
    /// later a missing root means a disconnected disk or a renamed share, and syncing would
    /// wrongly delete everything on the other side.
    fn ensure_roots(&mut self, first_sync: bool) -> Result<(), SyncError> {
        match fs::metadata(&self.local_root) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(anyhow!("{} is not a folder", self.local_root.display()).into());
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound && first_sync => {
                fs::create_dir_all(&self.local_root)
                    .with_context(|| format!("creating {}", self.local_root.display()))?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(SyncError::LocalRootMissing(self.local_root.clone()));
            }
            Err(e) => return Err(anyhow::Error::from(e).into()),
        }
        let root = self.rpath("");
        match self.remote.stat(&root).map_err(SyncError::from_io)? {
            Some(m) if m.is_dir() => Ok(()),
            Some(_) => Err(anyhow!("{root} on the NAS is not a folder").into()),
            None if first_sync => self.remote.mkdir_all(&root).map_err(SyncError::from_io),
            None => Err(SyncError::RemoteRootMissing(root)),
        }
    }

    fn check_mass_delete(
        &self,
        actions: &[Action],
        tracked: usize,
        info: &PairInfo,
    ) -> Result<(), SyncError> {
        if info.allow_mass_delete {
            return Ok(());
        }
        let count = |pred: fn(&Action) -> bool| actions.iter().filter(|a| pred(a)).count();
        let local = count(|a| matches!(a, Action::DeleteLocal(_, Kind::File)));
        let remote = count(|a| matches!(a, Action::DeleteRemote(_, Kind::File)));
        let limit = (tracked as f32 * self.general.mass_delete_ratio) as usize;
        let too_many = |n: usize| n >= self.general.mass_delete_min_files && n > limit;
        if too_many(local) || too_many(remote) {
            return Err(SyncError::MassDelete { local, remote });
        }
        Ok(())
    }

    fn handle_error(
        &self,
        path: &str,
        e: anyhow::Error,
        report: &mut Report,
    ) -> Result<(), SyncError> {
        if let Some(io) = e.chain().find_map(|c| c.downcast_ref::<io::Error>())
            && remote::is_connection_error(io)
        {
            return Err(SyncError::Offline(io.to_string()));
        }
        tracing::warn!(pair = %self.pair.name, path, "sync failed: {e:#}");
        report.errors.push((path.to_string(), format!("{e:#}")));
        Ok(())
    }

    fn execute(
        &mut self,
        action: &Action,
        local: &Tree,
        remote: &Tree,
        base: &HashMap<String, Baseline>,
        report: &mut Report,
    ) -> Result<()> {
        match action {
            Action::MkdirLocal(p) => {
                fs::create_dir_all(self.lpath(p))?;
                let l = local_meta(&self.lpath(p))?.context("folder vanished")?;
                self.db
                    .set_baseline(self.id(), p, Baseline::new(l, remote[p]))?;
            }
            Action::MkdirRemote(p) => {
                let rp = self.rpath(p);
                self.remote.mkdir_all(&rp)?;
                let r = self
                    .remote
                    .stat(&rp)?
                    .context("folder vanished on the NAS")?;
                self.db
                    .set_baseline(self.id(), p, Baseline::new(local[p], r))?;
            }
            Action::Download(p) => {
                if self.download(p, remote[p], local.get(p).copied())? {
                    report.downloaded += 1;
                }
            }
            Action::Upload(p) => {
                if self.upload(p, local[p], remote.get(p).copied(), remote)? {
                    report.uploaded += 1;
                }
            }
            Action::Compare(p, kind) => {
                let (l, r) = (local[p], remote[p]);
                if self.same_contents(p)? {
                    self.db.set_baseline(self.id(), p, Baseline::new(l, r))?;
                } else {
                    self.conflict(p, *kind, Some(l), Some(r), report)?;
                }
            }
            Action::Record(p) => {
                self.db
                    .set_baseline(self.id(), p, Baseline::new(local[p], remote[p]))?;
            }
            Action::Forget(p) => {
                if base.contains_key(p) {
                    self.db.remove_baseline(self.id(), p)?;
                }
            }
            Action::Conflict(p, kind) => {
                self.conflict(
                    p,
                    *kind,
                    local.get(p).copied(),
                    remote.get(p).copied(),
                    report,
                )?;
            }
            Action::DeleteLocal(..) | Action::DeleteRemote(..) => unreachable!(),
        }
        Ok(())
    }

    fn conflict(
        &self,
        path: &str,
        kind: ConflictKind,
        local: Option<Meta>,
        remote: Option<Meta>,
        report: &mut Report,
    ) -> Result<()> {
        let new = self.db.add_conflict(&Conflict {
            pair_id: self.id(),
            path: path.to_string(),
            kind,
            local,
            remote,
            detected_at: chrono::Utc::now().timestamp(),
            resolution: None,
        })?;
        if new {
            tracing::info!(pair = %self.pair.name, path, ?kind, "conflict");
            report.new_conflicts.push(path.to_string());
        }
        Ok(())
    }

    /// Download `p` over the local file. Returns false if it was skipped because one side
    /// changed during the transfer (the next pass picks it up).
    fn download(&mut self, p: &str, r: Meta, expected_local: Option<Meta>) -> Result<bool> {
        let target = self.lpath(p);
        let parent = target.parent().context("no parent")?.to_path_buf();
        fs::create_dir_all(&parent)?;
        let tmp = parent.join(format!("{TEMP_PREFIX}{}", file_name(p)));
        let result = (|| -> Result<bool> {
            {
                let file = File::create(&tmp)?;
                let mut w = BufWriter::with_capacity(remote::TRANSFER_CHUNK, file);
                self.remote
                    .read_into(&self.rpath(p), &mut w)
                    .with_context(|| format!("downloading {p}"))?;
                let file = w.into_inner().map_err(|e| e.into_error())?;
                file.sync_all()?;
            }
            if let Ok(old) = fs::metadata(&target) {
                let _ = fs::set_permissions(&tmp, old.permissions());
            }
            crate::remote::localdir::set_local_mtime(&tmp, r.mtime)?;
            if self.remote.stat(&self.rpath(p))? != Some(r) {
                tracing::debug!(p, "changed on the NAS during download; retrying later");
                return Ok(false);
            }
            if local_meta(&target)? != expected_local {
                tracing::debug!(p, "changed locally during download; retrying later");
                return Ok(false);
            }
            fs::rename(&tmp, &target)?;
            let l = local_meta(&target)?.context("downloaded file vanished")?;
            self.db.set_baseline(self.id(), p, Baseline::new(l, r))?;
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Upload `p` over the remote file; see [`Self::download`] for the return value.
    fn upload(
        &mut self,
        p: &str,
        l: Meta,
        expected_remote: Option<Meta>,
        remote_tree: &Tree,
    ) -> Result<bool> {
        let target = self.rpath(p);
        let (parent_rel, name) = match p.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", p),
        };
        if !parent_rel.is_empty() && !remote_tree.contains_key(parent_rel) {
            self.remote.mkdir_all(&self.rpath(parent_rel))?;
        }
        let tmp = self.rpath(&if parent_rel.is_empty() {
            format!("{TEMP_PREFIX}{name}")
        } else {
            format!("{parent_rel}/{TEMP_PREFIX}{name}")
        });
        let result = (|| -> Result<bool> {
            let file = File::open(self.lpath(p))?;
            let mut r = BufReader::with_capacity(remote::TRANSFER_CHUNK, file);
            self.remote
                .write_from(&tmp, &mut r)
                .with_context(|| format!("uploading {p}"))?;
            if local_meta(&self.lpath(p))? != Some(l) {
                tracing::debug!(p, "changed locally during upload; retrying later");
                return Ok(false);
            }
            if self.remote.stat(&target)? != expected_remote {
                tracing::debug!(p, "changed on the NAS during upload; retrying later");
                return Ok(false);
            }
            self.remote.rename(&tmp, &target)?;
            if let Err(e) = self.remote.set_mtime(&target, l.mtime) {
                tracing::debug!(p, "could not set modification time on the NAS: {e}");
            }
            let r = self
                .remote
                .stat(&target)?
                .context("uploaded file vanished")?;
            self.db.set_baseline(self.id(), p, Baseline::new(l, r))?;
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            let _ = self.remote.remove_file(&tmp);
        }
        result
    }

    fn same_contents(&mut self, p: &str) -> Result<bool> {
        let mut cmp = CompareWriter {
            local: BufReader::with_capacity(remote::TRANSFER_CHUNK, File::open(self.lpath(p))?),
            equal: true,
            buf: Vec::new(),
        };
        match self.remote.read_into(&self.rpath(p), &mut cmp) {
            Ok(_) => {}
            Err(_) if !cmp.equal => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        // Local must not have extra bytes.
        let mut extra = [0u8; 1];
        Ok(cmp.equal && cmp.local.read(&mut extra)? == 0)
    }

    fn execute_deletes(
        &mut self,
        deletes: Vec<Action>,
        local: &Tree,
        remote: &Tree,
        report: &mut Report,
    ) -> Result<(), SyncError> {
        // Whole folders being deleted are handled as one unit (one trash entry locally).
        let local_dirs: Vec<String> = top_dirs(deletes.iter().filter_map(|a| match a {
            Action::DeleteLocal(p, Kind::Dir) => Some(p.as_str()),
            _ => None,
        }));
        let remote_dirs: Vec<String> = top_dirs(deletes.iter().filter_map(|a| match a {
            Action::DeleteRemote(p, Kind::Dir) => Some(p.as_str()),
            _ => None,
        }));

        for action in &deletes {
            self.check_cancel()?;
            let r = match action {
                Action::DeleteLocal(p, Kind::File)
                    if !local_dirs.iter().any(|d| is_under(p, d)) =>
                {
                    self.delete_local_file(p, local[p]).map(|done| {
                        if done {
                            report.deleted_local += 1
                        }
                    })
                }
                Action::DeleteRemote(p, Kind::File)
                    if !remote_dirs.iter().any(|d| is_under(p, d)) =>
                {
                    self.delete_remote_file(p, remote[p]).map(|done| {
                        if done {
                            report.deleted_remote += 1
                        }
                    })
                }
                _ => Ok(()),
            };
            if let Err(e) = r {
                self.handle_error(action_path(action), e, report)?;
            }
        }
        for d in &local_dirs {
            self.check_cancel()?;
            match self.delete_local_dir(d, local) {
                Ok(n) => report.deleted_local += n,
                Err(e) => self.handle_error(d, e, report)?,
            }
        }
        for d in &remote_dirs {
            self.check_cancel()?;
            match self.delete_remote_dir(d, remote) {
                Ok(n) => report.deleted_remote += n,
                Err(e) => self.handle_error(d, e, report)?,
            }
        }
        Ok(())
    }

    fn delete_local_file(&mut self, p: &str, expected: Meta) -> Result<bool> {
        let path = self.lpath(p);
        if local_meta(&path)? != Some(expected) {
            return Ok(false); // modified since the scan; reconsidered next pass
        }
        self.remove_local(&path)?;
        self.db.remove_baseline(self.id(), p)?;
        Ok(true)
    }

    fn delete_remote_file(&mut self, p: &str, expected: Meta) -> Result<bool> {
        let rp = self.rpath(p);
        if self.remote.stat(&rp)? != Some(expected) {
            return Ok(false);
        }
        self.remote.remove_file(&rp)?;
        self.db.remove_baseline(self.id(), p)?;
        Ok(true)
    }

    /// Delete a local folder whose whole content was deleted on the NAS. Re-scans it first
    /// and refuses if anything in it changed since the pass started.
    fn delete_local_dir(&mut self, d: &str, scanned: &Tree) -> Result<usize> {
        let path = self.lpath(d);
        let now = scan::scan_local(&path, &self.ignore, self.cancel)?;
        let expected: Vec<(&str, &Meta)> = scanned
            .range(format!("{d}/")..)
            .take_while(|(k, _)| is_under(k, d))
            .map(|(k, m)| (&k[d.len() + 1..], m))
            .collect();
        let same = now.len() == expected.len()
            && expected.iter().all(|(k, m)| {
                now.get(*k)
                    .is_some_and(|n| n.kind == m.kind && (n.is_dir() || n == *m))
            });
        if !same {
            return Ok(0);
        }
        self.remove_local(&path)?;
        self.db.remove_baseline(self.id(), d)?;
        Ok(expected.iter().filter(|(_, m)| !m.is_dir()).count())
    }

    fn delete_remote_dir(&mut self, d: &str, scanned: &Tree) -> Result<usize> {
        let mut entries: Vec<(&String, &Meta)> = scanned
            .range(format!("{d}/")..)
            .take_while(|(k, _)| is_under(k, d))
            .collect();
        entries.reverse(); // children before parents
        let mut files = 0;
        for (k, m) in entries {
            let rp = self.rpath(k);
            if m.is_dir() {
                self.remote.remove_dir(&rp)?;
            } else {
                if self.remote.stat(&rp)? != Some(*m) {
                    return Ok(files); // changed on the NAS; leave the rest
                }
                self.remote.remove_file(&rp)?;
                files += 1;
            }
            self.db.remove_baseline(self.id(), k)?;
        }
        self.remote.remove_dir(&self.rpath(d))?;
        self.db.remove_baseline(self.id(), d)?;
        Ok(files)
    }

    fn remove_local(&self, path: &Path) -> Result<()> {
        if self.pair.local_deletes_to_trash {
            match trash::delete(path) {
                Ok(()) => return Ok(()),
                Err(e) => tracing::warn!("could not move {} to trash: {e}", path.display()),
            }
        }
        if fs::symlink_metadata(path)?.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    // ---- conflict resolution ---------------------------------------------------------

    /// Apply the user's choices for queued conflicts. Works by adjusting the baseline so the
    /// normal planner performs the transfer (so it gets the same safety checks).
    fn apply_resolutions(&mut self, report: &mut Report) -> Result<(), SyncError> {
        let chosen: Vec<Conflict> = self
            .db
            .conflicts(Some(self.id()))?
            .into_iter()
            .filter(|c| c.resolution.is_some())
            .collect();
        for c in chosen {
            self.check_cancel()?;
            let res = c.resolution.expect("filtered");
            if let Err(e) = self.resolve(&c.path, res) {
                self.handle_error(&c.path, e, report)?;
            }
        }
        Ok(())
    }

    fn resolve(&mut self, p: &str, res: Resolution) -> Result<()> {
        let id = self.id();
        let l = local_meta(&self.lpath(p))?;
        let r = self.remote.stat(&self.rpath(p))?;
        let (Some(l), Some(r)) = (l, r) else {
            // One side vanished: nothing left to choose between.
            self.db.remove_conflict(id, p)?;
            return Ok(());
        };
        // Sentinel metadata that can never match a real scan, forcing "changed".
        let changed_marker = |m: Meta| Meta {
            size: u64::MAX,
            mtime: i64::MIN,
            ..m
        };
        match res {
            Resolution::KeepBoth => {
                let renamed = conflict_copy_name(&self.lpath(p));
                fs::rename(self.lpath(p), &renamed)
                    .with_context(|| format!("renaming {p} to keep both"))?;
                // `p` now exists only on the NAS (downloaded next) and the renamed copy only
                // locally (uploaded next).
                self.db.remove_baseline(id, p)?;
            }
            Resolution::KeepLocal if l.kind != r.kind => {
                self.remove_remote_tree(p, r)?;
                self.db.remove_baseline(id, p)?;
            }
            Resolution::KeepRemote if l.kind != r.kind => {
                self.remove_local(&self.lpath(p))?;
                self.db.remove_baseline(id, p)?;
            }
            Resolution::KeepLocal => {
                // Remote looks unchanged, local looks changed → upload.
                self.db
                    .set_baseline(id, p, Baseline::new(changed_marker(l), r))?;
            }
            Resolution::KeepRemote => {
                self.db
                    .set_baseline(id, p, Baseline::new(l, changed_marker(r)))?;
            }
        }
        self.db.remove_conflict(id, p)?;
        Ok(())
    }

    fn remove_remote_tree(&mut self, p: &str, m: Meta) -> Result<()> {
        let rp = self.rpath(p);
        if !m.is_dir() {
            return Ok(self.remote.remove_file(&rp)?);
        }
        let never = AtomicBool::new(false);
        let tree = scan::scan_remote(self.remote, &rp, &Ignore::new(&[])?, &never)?;
        for (k, m) in tree.iter().rev() {
            let child = remote::join(&rp, k);
            if m.is_dir() {
                self.remote.remove_dir(&child)?;
            } else {
                self.remote.remove_file(&child)?;
            }
        }
        // Ignored files (e.g. .DS_Store) were not scanned; best effort for the folder.
        self.remote.remove_dir(&rp)?;
        Ok(())
    }
}

/// Folders in `dirs` that are not inside another folder in `dirs`.
fn top_dirs<'a>(dirs: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut dirs: Vec<&str> = dirs.collect();
    dirs.sort();
    let mut out: Vec<String> = Vec::new();
    for d in dirs {
        if !out.iter().any(|o| is_under(d, o)) {
            out.push(d.to_string());
        }
    }
    out
}

fn action_path(a: &Action) -> &str {
    match a {
        Action::MkdirLocal(p)
        | Action::MkdirRemote(p)
        | Action::Download(p)
        | Action::Upload(p)
        | Action::Compare(p, _)
        | Action::Record(p)
        | Action::Forget(p)
        | Action::Conflict(p, _)
        | Action::DeleteLocal(p, _)
        | Action::DeleteRemote(p, _) => p,
    }
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn local_meta(path: &Path) -> io::Result<Option<Meta>> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(meta_of(&m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// `report.odt` → `report (conflict laptop 2026-12-05 1730).odt`, unique in its folder.
pub fn conflict_copy_name(path: &Path) -> PathBuf {
    let host = gethostname::gethostname().to_string_lossy().into_owned();
    let stamp = chrono::Local::now().format("%Y-%m-%d %H%M%S");
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && path.is_file() => (s.to_string(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    let mut n = 0;
    loop {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!(" {n}")
        };
        let candidate =
            path.with_file_name(format!("{stem} (conflict {host} {stamp}{suffix}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Compares a stream (the remote file) against a local reader without buffering either.
struct CompareWriter<R: Read> {
    local: R,
    equal: bool,
    buf: Vec<u8>,
}

impl<R: Read> Write for CompareWriter<R> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.resize(data.len(), 0);
        let mut got = 0;
        while got < data.len() {
            match self.local.read(&mut self.buf[got..])? {
                0 => break,
                n => got += n,
            }
        }
        if got != data.len() || self.buf[..got] != *data {
            self.equal = false;
            return Err(io::Error::other("contents differ"));
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
