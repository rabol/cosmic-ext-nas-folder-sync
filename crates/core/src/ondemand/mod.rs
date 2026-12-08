//! On-demand sync: the NAS folder is presented as a local folder (FUSE, see [`fuse`]) whose
//! listing comes from the NAS, while file contents are only downloaded when a file is
//! opened. Downloaded copies live in a cache and are evicted after the retention period.
//!
//! This module holds the filesystem-independent logic, so it can be tested without
//! mounting anything:
//!
//! * a remembered copy of the NAS listing (persisted, so browsing works offline),
//! * freshness checks and downloads on open,
//! * the download cache with last-access tracking and retention.
//!
//! Stage 1 is read-only; writing back to the NAS comes next.

pub mod fuse;
mod pool;

use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use uuid::Uuid;

use crate::ignore::{Ignore, TEMP_PREFIX};
use crate::remote::{self, Kind, Meta};
use crate::state::{CachedCopy, StateDb};

pub use pool::{Connector, RemotePool};

/// Files are fetched from the NAS in blocks of this size, as they are read.
pub const BLOCK: usize = 1024 * 1024;
/// When a file is read from front to back, fetch this many blocks ahead.
const READ_AHEAD: u64 = 4;
/// Save which blocks of a partly downloaded file are here every this many blocks.
const SAVE_EVERY: u32 = 16;

/// Where the root folder's own metadata is remembered in the listing table (no real
/// path has this parent: relative paths never start with `/`).
const ROOT_PARENT: &str = "/";

/// How long a folder listing is trusted before asking the NAS again.
pub const LISTING_TTL: Duration = Duration::from_secs(30);

/// Something the daemon may want to tell the user about.
#[derive(Debug, Clone)]
pub enum Event {
    /// A file that is not downloaded was opened while the NAS is unreachable.
    UnavailableOffline(String),
    Downloaded {
        path: String,
        bytes: u64,
    },
}

/// Errors surfaced to applications opening files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    NotFound,
    IsDir,
    /// Not downloaded and the NAS is unreachable.
    Offline,
    Io(i32),
}

impl OpenError {
    pub fn errno(self) -> i32 {
        match self {
            OpenError::NotFound => libc::ENOENT,
            OpenError::IsDir => libc::EISDIR,
            OpenError::Offline => libc::ENETUNREACH,
            OpenError::Io(e) => e,
        }
    }
}

/// A file opened with [`OnDemand::open_read`]; read it with [`OnDemand::read`] and hand
/// it back with [`OnDemand::closed`].
pub struct OpenFile {
    rel: String,
    local: Arc<Local>,
}

impl OpenFile {
    pub fn path(&self) -> &str {
        &self.rel
    }
}

impl std::fmt::Debug for OpenFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenFile").field("path", &self.rel).finish()
    }
}

/// The local copy of an open file, filled in as it is read.
struct Local {
    /// The NAS version being served.
    meta: Meta,
    file: File,
    state: Mutex<Blocks>,
}

struct Blocks {
    /// Which blocks are here; `None` once the whole file is.
    map: Option<Vec<u8>>,
    /// Blocks fetched since the map was last saved.
    unsaved: u32,
    /// Bytes fetched while open.
    fetched: u64,
    started: Instant,
}

fn block_count(size: u64) -> u64 {
    size.div_ceil(BLOCK as u64)
}

fn has_block(map: &[u8], i: u64) -> bool {
    map.get((i / 8) as usize)
        .is_some_and(|b| b & (1 << (i % 8)) != 0)
}

fn io_err(e: io::Error) -> OpenError {
    OpenError::Io(e.raw_os_error().unwrap_or(libc::EIO))
}

#[derive(Default)]
struct Tree {
    entries: HashMap<String, Meta>,
    /// Folder → names of its children.
    children: HashMap<String, Vec<String>>,
    /// When each folder was last listed from the NAS (this session only).
    listed: HashMap<String, Instant>,
}

impl Tree {
    fn insert(&mut self, path: &str, m: Meta) {
        let (parent, name) = split(path);
        let kids = self.children.entry(parent.to_string()).or_default();
        if !kids.iter().any(|k| k == name) {
            kids.push(name.to_string());
        }
        self.entries.insert(path.to_string(), m);
    }

    fn remove(&mut self, path: &str) {
        let (parent, name) = split(path);
        if let Some(kids) = self.children.get_mut(parent) {
            kids.retain(|k| k != name);
        }
        let prefix = format!("{path}/");
        self.entries
            .retain(|k, _| k != path && !k.starts_with(&prefix));
        self.children
            .retain(|k, _| k != path && !k.starts_with(&prefix));
        self.listed
            .retain(|k, _| k != path && !k.starts_with(&prefix));
    }
}

/// `a/b/c` → (`a/b`, `c`); `c` → (``, `c`).
pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

pub struct OnDemand {
    pair_id: Uuid,
    /// Remote folder, absolute within the share (`` for the root).
    root: String,
    cache_dir: PathBuf,
    retention: Duration,
    ignore: Ignore,
    pub remote: RemotePool,
    db: Mutex<StateDb>,
    tree: RwLock<Tree>,
    /// Modification time of the NAS folder itself.
    root_mtime: AtomicI64,
    /// Paths currently open (never evicted).
    open: Mutex<HashMap<String, usize>>,
    /// Local copies of the files that are open, shared by all their openers.
    local: Mutex<HashMap<String, Arc<Local>>>,
    events: Box<dyn Fn(Event) + Send + Sync>,
}

impl OnDemand {
    /// `cache_dir` is this pair's own folder for downloaded copies.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        pair_id: Uuid,
        remote_root: String,
        cache_dir: PathBuf,
        retention_days: u32,
        ignore: Ignore,
        remote: RemotePool,
        db: StateDb,
        events: Box<dyn Fn(Event) + Send + Sync>,
    ) -> Result<Self> {
        fs::create_dir_all(&cache_dir)
            .with_context(|| format!("creating {}", cache_dir.display()))?;
        let mut tree = Tree::default();
        // Until the NAS has been asked, show the time the folder appeared here.
        let mut root_mtime = now();
        for (parent, name, meta) in db.od_entries(pair_id)? {
            if parent == ROOT_PARENT {
                root_mtime = meta.mtime;
            } else {
                tree.insert(&join(&parent, &name), meta);
            }
        }
        Ok(Self {
            pair_id,
            root: remote_root,
            cache_dir,
            retention: Duration::from_secs(u64::from(retention_days.max(1)) * 86_400),
            ignore,
            remote,
            db: Mutex::new(db),
            tree: RwLock::new(tree),
            root_mtime: AtomicI64::new(root_mtime),
            open: Mutex::new(HashMap::new()),
            local: Mutex::new(HashMap::new()),
            events,
        })
    }

    fn rpath(&self, rel: &str) -> String {
        remote::join(&self.root, rel)
    }

    /// Where the downloaded copy of `rel` lives.
    pub fn cache_path(&self, rel: &str) -> PathBuf {
        self.cache_dir.join("files").join(rel)
    }

    pub fn is_online(&self) -> bool {
        self.remote.is_online()
    }

    // ---- listing ---------------------------------------------------------------------

    /// Metadata of `rel` (`` is the root folder).
    pub fn meta(&self, rel: &str) -> Option<Meta> {
        if rel.is_empty() {
            return Some(Meta {
                kind: Kind::Dir,
                size: 0,
                mtime: self.root_mtime.load(Ordering::Relaxed),
            });
        }
        self.tree.read().unwrap().entries.get(rel).copied()
    }

    /// Refresh the listing of folder `dir` from the NAS if it is older than
    /// [`LISTING_TTL`]. Falls back to the remembered listing when offline.
    pub fn ensure_listed(&self, dir: &str) {
        let fresh = self
            .tree
            .read()
            .unwrap()
            .listed
            .get(dir)
            .is_some_and(|t| t.elapsed() < LISTING_TTL);
        if fresh {
            return;
        }
        let rp = self.rpath(dir);
        match self.remote.with(|r| r.list_dir(&rp)) {
            Some(Ok(list)) => {
                let kids: Vec<(String, Meta)> = list
                    .into_iter()
                    .filter(|e| {
                        !e.name.starts_with(TEMP_PREFIX)
                            && !self.ignore.is_ignored(&join(dir, &e.name))
                    })
                    .map(|e| (e.name, e.meta))
                    .collect();
                self.apply_listing(dir, &kids);
                if dir.is_empty() {
                    self.refresh_root_meta();
                }
            }
            Some(Err(e)) if e.kind() == io::ErrorKind::NotFound && !dir.is_empty() => {
                self.forget(dir);
            }
            Some(Err(e)) => tracing::debug!(dir, "listing failed: {e}"),
            None => {} // offline: keep what we remember
        }
    }

    /// Ask the NAS for the date of the folder itself and remember it.
    fn refresh_root_meta(&self) {
        let rp = self.rpath("");
        if let Some(Ok(Some(m))) = self.remote.with(|r| r.stat(&rp))
            && m.is_dir()
        {
            self.root_mtime.store(m.mtime, Ordering::Relaxed);
            let _ = self
                .db
                .lock()
                .unwrap()
                .od_set_entry(self.pair_id, ROOT_PARENT, "", m);
        }
    }

    fn apply_listing(&self, dir: &str, kids: &[(String, Meta)]) {
        {
            let mut tree = self.tree.write().unwrap();
            let old: Vec<String> = tree.children.get(dir).cloned().unwrap_or_default();
            for name in old {
                let path = join(dir, &name);
                let gone = !kids.iter().any(|(n, _)| *n == name);
                let became_other_kind = kids.iter().any(|(n, m)| {
                    *n == name && tree.entries.get(&path).is_some_and(|o| o.kind != m.kind)
                });
                if gone || became_other_kind {
                    tree.remove(&path);
                }
            }
            for (name, m) in kids {
                tree.insert(&join(dir, name), *m);
            }
            tree.children.insert(
                dir.to_string(),
                kids.iter().map(|(n, _)| n.clone()).collect(),
            );
            tree.listed.insert(dir.to_string(), Instant::now());
        }
        let mut db = self.db.lock().unwrap();
        if let Err(e) = db.od_set_dir(self.pair_id, dir, kids) {
            tracing::warn!("saving listing of {dir:?}: {e:#}");
        }
    }

    fn forget(&self, path: &str) {
        self.tree.write().unwrap().remove(path);
        let (parent, name) = split(path);
        let _ = self
            .db
            .lock()
            .unwrap()
            .od_remove_entry(self.pair_id, parent, name);
    }

    /// Children of folder `dir`, refreshing the listing first if needed.
    pub fn list(&self, dir: &str) -> Vec<(String, Meta)> {
        self.ensure_listed(dir);
        self.list_cached(dir)
    }

    /// Children of folder `dir` as currently remembered (no NAS access).
    pub fn list_cached(&self, dir: &str) -> Vec<(String, Meta)> {
        let tree = self.tree.read().unwrap();
        let mut out: Vec<(String, Meta)> = tree
            .children
            .get(dir)
            .map(|kids| {
                kids.iter()
                    .filter_map(|n| tree.entries.get(&join(dir, n)).map(|m| (n.clone(), *m)))
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Look up `name` in folder `dir`.
    pub fn lookup(&self, dir: &str, name: &str) -> Option<Meta> {
        let path = join(dir, name);
        if let Some(m) = self.meta(&path) {
            // Known: answer from memory; the folder listing refreshes on its own schedule.
            let stale = !self
                .tree
                .read()
                .unwrap()
                .listed
                .get(dir)
                .is_some_and(|t| t.elapsed() < LISTING_TTL);
            if !stale {
                return Some(m);
            }
        }
        self.ensure_listed(dir);
        self.meta(&path)
    }

    // ---- opening and reading ---------------------------------------------------------

    /// Open `rel` for reading. Nothing is downloaded yet: [`Self::read`] fetches the parts
    /// that are read. Fails with [`OpenError::Offline`] (and tells the user) when the file
    /// is not completely here and the NAS is unreachable.
    pub fn open_read(&self, rel: &str) -> Result<OpenFile, OpenError> {
        let mut meta = self.meta(rel).ok_or(OpenError::NotFound)?;
        if meta.is_dir() {
            return Err(OpenError::IsDir);
        }
        // Make sure we serve the NAS's current version when we can reach it.
        let rp = self.rpath(rel);
        match self.remote.with(|r| r.stat(&rp)) {
            Some(Ok(Some(m))) if m.is_dir() => return Err(OpenError::IsDir),
            Some(Ok(Some(m))) => {
                if m != meta {
                    self.update_entry(rel, m);
                    meta = m;
                }
            }
            Some(Ok(None)) => {
                self.forget(rel);
                return Err(OpenError::NotFound);
            }
            Some(Err(e)) => tracing::debug!(rel, "stat failed: {e}"),
            None => {}
        }

        let local = {
            let mut map = self.local.lock().unwrap();
            match map.get(rel) {
                // Already open: share it (a newer NAS version is used once all are closed).
                Some(l) => l.clone(),
                None => {
                    let l = Arc::new(self.prepare_local(rel, meta)?);
                    map.insert(rel.to_string(), l.clone());
                    l
                }
            }
        };
        *self
            .open
            .lock()
            .unwrap()
            .entry(rel.to_string())
            .or_default() += 1;
        let _ = self.db.lock().unwrap().od_touch(self.pair_id, rel, now());
        Ok(OpenFile {
            rel: rel.to_string(),
            local,
        })
    }

    /// The local copy of `rel` to serve `meta` from: the existing one if it is of that
    /// version, else a new empty (sparse) file.
    fn prepare_local(&self, rel: &str, meta: Meta) -> Result<Local, OpenError> {
        let path = self.cache_path(rel);
        let rec = self
            .db
            .lock()
            .unwrap()
            .od_cached(self.pair_id, rel)
            .ok()
            .flatten();
        let reusable = rec.filter(|r| {
            r.size == meta.size
                && r.mtime == meta.mtime
                && fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() == meta.size)
        });
        let blocks = match reusable {
            Some(r) => r.blocks,
            None => {
                if !self.remote.is_online() {
                    (self.events)(Event::UnavailableOffline(rel.to_string()));
                    return Err(OpenError::Offline);
                }
                let parent = path.parent().expect("cache path has a parent");
                prepare_dir(&self.cache_dir.join("files"), parent).map_err(io_err)?;
                if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                    let _ = fs::remove_dir_all(&path);
                }
                let f = File::create(&path).map_err(io_err)?;
                f.set_len(meta.size).map_err(io_err)?;
                let blocks =
                    (meta.size > 0).then(|| vec![0u8; block_count(meta.size).div_ceil(8) as usize]);
                let rec = CachedCopy {
                    path: rel.to_string(),
                    size: meta.size,
                    mtime: meta.mtime,
                    last_access: now(),
                    blocks: blocks.clone(),
                };
                let _ = self.db.lock().unwrap().od_set_cached(self.pair_id, &rec);
                blocks
            }
        };
        if blocks.is_some() && !self.remote.is_online() {
            // Partly here: refuse rather than fail half way through reading.
            (self.events)(Event::UnavailableOffline(rel.to_string()));
            return Err(OpenError::Offline);
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(io_err)?;
        Ok(Local {
            meta,
            file,
            state: Mutex::new(Blocks {
                map: blocks,
                unsaved: 0,
                fetched: 0,
                started: Instant::now(),
            }),
        })
    }

    /// Read up to `size` bytes at `offset`, fetching missing parts from the NAS first.
    pub fn read(&self, f: &OpenFile, offset: u64, size: u32) -> Result<Vec<u8>, OpenError> {
        let total = f.local.meta.size;
        if offset >= total || size == 0 {
            return Ok(Vec::new());
        }
        let end = (offset + u64::from(size)).min(total);
        self.fetch(&f.rel, &f.local, offset, end)?;
        let mut buf = vec![0u8; (end - offset) as usize];
        let mut got = 0;
        while got < buf.len() {
            match f.local.file.read_at(&mut buf[got..], offset + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io_err(e)),
            }
        }
        buf.truncate(got);
        Ok(buf)
    }

    /// Make sure bytes `start..end` of the local copy are here.
    fn fetch(&self, rel: &str, l: &Local, start: u64, end: u64) -> Result<(), OpenError> {
        let mut st = l.state.lock().unwrap();
        let Blocks {
            map,
            unsaved,
            fetched,
            started,
        } = &mut *st;
        let Some(bits) = map.as_mut() else {
            return Ok(()); // complete
        };
        let total = l.meta.size;
        let bs = BLOCK as u64;
        let n = block_count(total);
        let first = start / bs;
        let last = (end - 1) / bs;
        // Reading front to back (copying, playing): fetch a little ahead.
        let upto = if first > 0 && has_block(bits, first - 1) {
            (last + READ_AHEAD).min(n - 1)
        } else {
            last
        };
        let rp = self.rpath(rel);
        let mut buf = vec![0u8; BLOCK];
        for i in first..=upto {
            if has_block(bits, i) {
                continue;
            }
            let ahead = i > last; // failures while reading ahead do not matter
            let off = i * bs;
            let len = bs.min(total - off) as usize;
            let got = match self.remote.with(|r| r.read_at(&rp, off, &mut buf[..len])) {
                Some(Ok(got)) => got,
                _ if ahead => break,
                None => {
                    (self.events)(Event::UnavailableOffline(rel.to_string()));
                    return Err(OpenError::Offline);
                }
                Some(Err(e)) => {
                    tracing::warn!(rel, "reading from the NAS failed: {e}");
                    return Err(io_err(e));
                }
            };
            if got < len {
                if ahead {
                    break;
                }
                tracing::warn!(rel, "the file got shorter on the NAS while being read");
                return Err(OpenError::Io(libc::EIO));
            }
            l.file.write_all_at(&buf[..len], off).map_err(io_err)?;
            bits[(i / 8) as usize] |= 1 << (i % 8);
            *unsaved += 1;
            *fetched += len as u64;
        }

        if (0..n).all(|i| has_block(bits, i)) {
            let _ = l.file.sync_data();
            *map = None;
            *unsaved = 0;
            let _ = self
                .db
                .lock()
                .unwrap()
                .od_set_blocks(self.pair_id, rel, None);
            tracing::info!(
                rel,
                bytes = total,
                secs = started.elapsed().as_secs_f32(),
                "downloaded"
            );
            (self.events)(Event::Downloaded {
                path: rel.to_string(),
                bytes: total,
            });
        } else if *unsaved >= SAVE_EVERY {
            let _ = l.file.sync_data();
            let _ = self
                .db
                .lock()
                .unwrap()
                .od_set_blocks(self.pair_id, rel, Some(bits));
            *unsaved = 0;
        }
        Ok(())
    }

    /// Call when a file returned by [`Self::open_read`] is closed.
    pub fn closed(&self, f: &OpenFile) {
        let rel = f.rel.as_str();
        let last = {
            let mut open = self.open.lock().unwrap();
            match open.get_mut(rel) {
                Some(n) if *n > 1 => {
                    *n -= 1;
                    false
                }
                Some(_) => {
                    open.remove(rel);
                    true
                }
                None => false,
            }
        };
        if !last {
            return;
        }
        self.local.lock().unwrap().remove(rel);
        let st = f.local.state.lock().unwrap();
        if let Some(bits) = &st.map {
            if st.unsaved > 0 {
                let _ = f.local.file.sync_data();
                let _ = self
                    .db
                    .lock()
                    .unwrap()
                    .od_set_blocks(self.pair_id, rel, Some(bits));
            }
            tracing::debug!(rel, bytes = st.fetched, "closed a partly downloaded file");
        }
    }

    fn update_entry(&self, rel: &str, m: Meta) {
        self.tree.write().unwrap().insert(rel, m);
        let (parent, name) = split(rel);
        let _ = self
            .db
            .lock()
            .unwrap()
            .od_set_entry(self.pair_id, parent, name, m);
    }

    /// Whether the whole NAS version described by `meta` is on this computer.
    pub fn has_current_copy(&self, rel: &str, meta: Meta) -> bool {
        let rec = self
            .db
            .lock()
            .unwrap()
            .od_cached(self.pair_id, rel)
            .ok()
            .flatten();
        let Some(rec) = rec else { return false };
        rec.is_complete()
            && rec.size == meta.size
            && rec.mtime == meta.mtime
            && fs::metadata(self.cache_path(rel)).is_ok_and(|m| m.is_file() && m.len() == meta.size)
    }

    // ---- cache housekeeping ---------------------------------------------------------

    /// Remove downloaded copies not opened within the retention period.
    /// Returns (files, bytes) removed.
    pub fn evict_expired(&self) -> (usize, u64) {
        let cutoff = now() - self.retention.as_secs() as i64;
        self.evict_where(|c| c.last_access < cutoff)
    }

    /// Remove every downloaded copy that is not open ("free up space").
    pub fn evict_all(&self) -> (usize, u64) {
        self.evict_where(|_| true)
    }

    fn evict_where(&self, pred: impl Fn(&CachedCopy) -> bool) -> (usize, u64) {
        let all = match self.db.lock().unwrap().od_cached_all(self.pair_id) {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!("reading cache records: {e:#}");
                return (0, 0);
            }
        };
        let open = self.open.lock().unwrap().clone();
        let (mut files, mut bytes) = (0, 0);
        for c in all
            .iter()
            .filter(|c| pred(c) && !open.contains_key(&c.path))
        {
            let p = self.cache_path(&c.path);
            match fs::remove_file(&p) {
                Ok(()) => {
                    files += 1;
                    bytes += c.stored_bytes();
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!("removing {}: {e}", p.display());
                    continue;
                }
            }
            let _ = self.db.lock().unwrap().od_uncache(self.pair_id, &c.path);
            remove_empty_parents(&self.cache_dir.join("files"), &p);
        }
        if files > 0 {
            tracing::info!(files, bytes, "removed downloaded copies");
        }
        (files, bytes)
    }

    /// (files, bytes) currently on this computer, counting partly downloaded files.
    pub fn cache_usage(&self) -> (usize, u64) {
        self.db
            .lock()
            .unwrap()
            .od_cached_all(self.pair_id)
            .map(|all| (all.len(), all.iter().map(CachedCopy::stored_bytes).sum()))
            .unwrap_or((0, 0))
    }

    pub fn cache_root(&self) -> &Path {
        &self.cache_dir
    }
}

/// `create_dir_all`, replacing any stale cached *file* that sits where a folder is needed
/// (a NAS file that later became a folder).
fn prepare_dir(base: &Path, dir: &Path) -> io::Result<()> {
    match fs::create_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e)
            if e.kind() == io::ErrorKind::NotADirectory
                || e.kind() == io::ErrorKind::AlreadyExists =>
        {
            let mut cur = base.to_path_buf();
            for comp in dir.strip_prefix(base).unwrap_or(dir).components() {
                cur.push(comp);
                if fs::symlink_metadata(&cur).is_ok_and(|m| !m.is_dir()) {
                    fs::remove_file(&cur)?;
                }
            }
            fs::create_dir_all(dir)
        }
        Err(e) => Err(e),
    }
}

fn remove_empty_parents(base: &Path, file: &Path) {
    let mut cur = file.parent();
    while let Some(dir) = cur {
        if dir == base || !dir.starts_with(base) || fs::remove_dir(dir).is_err() {
            break;
        }
        cur = dir.parent();
    }
}

#[cfg(test)]
mod tests;
