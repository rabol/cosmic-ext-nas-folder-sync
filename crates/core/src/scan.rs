//! Building complete pictures of the local and remote trees.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::ignore::{Ignore, TEMP_PREFIX};
use crate::remote::localdir::meta_of;
use crate::remote::{self, Meta, RemoteFs};

/// Relative `/`-separated path → metadata. BTreeMap order puts a folder before its contents.
pub type Tree = BTreeMap<String, Meta>;

fn rel_join(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{parent}/{name}")
    }
}

fn cancelled() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "cancelled")
}

/// Scan the local folder. Symlinks and special files are skipped. Leftover temp files
/// from interrupted downloads older than an hour are removed.
pub fn scan_local(root: &Path, ignore: &Ignore, cancel: &AtomicBool) -> io::Result<Tree> {
    let mut tree = Tree::new();
    let mut stack = vec![String::new()];
    while let Some(rel) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        let dir = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel)
        };
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                tracing::warn!("skipping non UTF-8 file name in {}", dir.display());
                continue;
            };
            let child = rel_join(&rel, &name);
            if name.starts_with(TEMP_PREFIX) {
                remove_stale_temp(&entry.path());
                continue;
            }
            if ignore.is_ignored(&child) {
                continue;
            }
            let md = match entry.metadata() {
                Ok(md) => md,
                // Vanished between readdir and stat: treat as absent this round.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let Some(meta) = meta_of(&md) else { continue };
            if meta.is_dir() {
                stack.push(child.clone());
            }
            tree.insert(child, meta);
        }
    }
    Ok(tree)
}

fn remove_stale_temp(path: &Path) {
    let old = fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age > Duration::from_secs(3600));
    if old {
        let _ = fs::remove_file(path);
    }
}

/// Scan the remote folder rooted at `root` (absolute within the share). Any listing error
/// aborts the scan: a partial listing must never be mistaken for deletions.
pub fn scan_remote(
    fs: &mut dyn RemoteFs,
    root: &str,
    ignore: &Ignore,
    cancel: &AtomicBool,
) -> io::Result<Tree> {
    let mut tree = Tree::new();
    let mut stack = vec![String::new()];
    while let Some(rel) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        for entry in fs.list_dir(&remote::join(root, &rel))? {
            if entry.name.starts_with(TEMP_PREFIX) {
                continue;
            }
            let child = rel_join(&rel, &entry.name);
            if ignore.is_ignored(&child) {
                continue;
            }
            if entry.meta.is_dir() {
                stack.push(child.clone());
            }
            tree.insert(child, entry.meta);
        }
    }
    Ok(tree)
}
