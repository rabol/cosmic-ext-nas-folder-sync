//! The FUSE filesystem that presents an on-demand pair at its local folder.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenAccMode, OpenFlags, ReplyAttr, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyStatx, ReplyXattr,
    Request, StatxMask,
};

use super::{OnDemand, OpenFile, split};
use crate::remote::{Kind, Meta};

/// How long the kernel may cache attributes and names. Short, so NAS changes show up.
const TTL: Duration = Duration::from_secs(1);
const FUSE_THREADS: usize = 6;

/// Path ↔ inode numbers, stable for the lifetime of the mount.
struct Inodes {
    by_path: HashMap<String, u64>,
    by_ino: HashMap<u64, String>,
    next: u64,
}

impl Inodes {
    fn new() -> Self {
        let mut me = Self {
            by_path: HashMap::new(),
            by_ino: HashMap::new(),
            next: 2,
        };
        me.by_path.insert(String::new(), INodeNo::ROOT.0);
        me.by_ino.insert(INodeNo::ROOT.0, String::new());
        me
    }

    fn ino(&mut self, path: &str) -> u64 {
        if let Some(i) = self.by_path.get(path) {
            return *i;
        }
        let i = self.next;
        self.next += 1;
        self.by_path.insert(path.to_string(), i);
        self.by_ino.insert(i, path.to_string());
        i
    }

    fn path(&self, ino: INodeNo) -> Option<String> {
        self.by_ino.get(&ino.0).cloned()
    }
}

pub struct OnDemandFs {
    od: Arc<OnDemand>,
    inodes: Mutex<Inodes>,
    handles: Mutex<HashMap<u64, Arc<OpenFile>>>,
    next_fh: AtomicU64,
    uid: u32,
    gid: u32,
}

impl OnDemandFs {
    pub fn new(od: Arc<OnDemand>) -> Self {
        // SAFETY: trivial libc getters.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        Self {
            od,
            inodes: Mutex::new(Inodes::new()),
            handles: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            uid,
            gid,
        }
    }

    fn path(&self, ino: INodeNo) -> Result<String, Errno> {
        self.inodes.lock().unwrap().path(ino).ok_or(Errno::ENOENT)
    }

    /// Attributes of `path`. Files that are not downloaded take no disk space here, so
    /// `du` and `ls -s` show what is really stored on this computer.
    fn attr(&self, ino: u64, path: &str, m: Meta) -> FileAttr {
        let stored = m.kind != Kind::Dir && self.od.has_current_copy(path, m);
        let t = UNIX_EPOCH + Duration::from_secs(m.mtime.max(0) as u64);
        let dir = m.kind == Kind::Dir;
        FileAttr {
            ino: INodeNo(ino),
            size: m.size,
            blocks: if stored { m.size.div_ceil(512) } else { 0 },
            atime: t,
            mtime: t,
            ctime: t,
            crtime: t,
            kind: if dir {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if dir { 0o755 } else { 0o644 },
            nlink: if dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 128 * 1024,
            flags: 0,
        }
    }
}

fn kind(m: &Meta) -> FileType {
    if m.is_dir() {
        FileType::Directory
    } else {
        FileType::RegularFile
    }
}

impl Filesystem for OnDemandFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(name) = name.to_str() else {
            return reply.error(Errno::ENOENT);
        };
        let dir = match self.path(parent) {
            Ok(d) => d,
            Err(e) => return reply.error(e),
        };
        match self.od.lookup(&dir, name) {
            Some(m) => {
                let path = if dir.is_empty() {
                    name.to_string()
                } else {
                    format!("{dir}/{name}")
                };
                let ino = self.inodes.lock().unwrap().ino(&path);
                reply.entry(&TTL, &self.attr(ino, &path, m), Generation(0));
            }
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let path = match self.path(ino) {
            Ok(p) => p,
            Err(e) => return reply.error(e),
        };
        match self.od.meta(&path) {
            Some(m) => reply.attr(&TTL, &self.attr(ino.0, &path, m)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let dir = match self.path(ino) {
            Ok(p) => p,
            Err(e) => return reply.error(e),
        };
        if !self.od.meta(&dir).is_some_and(|m| m.is_dir()) {
            return reply.error(Errno::ENOTDIR);
        }
        // Only refresh at the start of a listing, not for every continuation call.
        let kids = if offset == 0 {
            self.od.list(&dir)
        } else {
            self.od.list_cached(&dir)
        };
        let parent_ino = {
            let mut inodes = self.inodes.lock().unwrap();
            inodes.ino(split(&dir).0)
        };
        let mut entries: Vec<(u64, FileType, String)> = Vec::with_capacity(kids.len() + 2);
        entries.push((ino.0, FileType::Directory, ".".into()));
        entries.push((
            if dir.is_empty() { ino.0 } else { parent_ino },
            FileType::Directory,
            "..".into(),
        ));
        {
            let mut inodes = self.inodes.lock().unwrap();
            for (name, m) in &kids {
                let path = if dir.is_empty() {
                    name.clone()
                } else {
                    format!("{dir}/{name}")
                };
                entries.push((inodes.ino(&path), kind(m), name.clone()));
            }
        }
        for (i, (ino, k, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(ino), (i + 1) as u64, k, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            // Stage 1 is read-only.
            return reply.error(Errno::EROFS);
        }
        let path = match self.path(ino) {
            Ok(p) => p,
            Err(e) => return reply.error(e),
        };
        if tracing::enabled!(tracing::Level::INFO)
            && let Some(m) = self.od.meta(&path)
            && !self.od.has_current_copy(&path, m)
        {
            tracing::info!(%path, by = %requester(req.pid()), "opening a file that is not downloaded");
        }
        match self.od.open_read(&path) {
            Ok(file) => {
                let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
                self.handles.lock().unwrap().insert(fh, Arc::new(file));
                // No FOPEN_KEEP_CACHE: pages cached from an older NAS version are dropped.
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(Errno::from_i32(e.errno())),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let file = self.handles.lock().unwrap().get(&fh.0).cloned();
        let Some(file) = file else {
            return reply.error(Errno::EBADF);
        };
        match self.od.read(&file, offset, size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(Errno::from_i32(e.errno())),
        }
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let file = self.handles.lock().unwrap().remove(&fh.0);
        if let Some(file) = file {
            self.od.closed(&file);
        }
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        // Report the space available for downloads (the cache's filesystem).
        match nix_statvfs(self.od.cache_root()) {
            Ok(s) => reply.statfs(s.0, s.1, s.2, s.3, s.4, s.5, 255, s.5),
            Err(_) => reply.statfs(0, 0, 0, 0, 0, 4096, 255, 4096),
        }
    }

    // Not supported. Answering ENOSYS makes the kernel stop asking (and use getattr in
    // place of statx); these overrides only avoid fuser's warning in the log.
    fn statx(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: Option<FileHandle>,
        _flags: u32,
        _mask: StatxMask,
        reply: ReplyStatx,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, _size: u32, reply: ReplyXattr) {
        reply.error(Errno::ENOSYS);
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: fuser::AccessFlags, reply: ReplyEmpty) {
        reply.ok();
    }
}

/// "process (thread)" of the program behind a request, from `/proc`. FUSE passes the
/// calling thread's id, which `/proc` also accepts.
fn requester(tid: u32) -> String {
    let read = |p: String| {
        std::fs::read_to_string(p)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "?".into())
    };
    let thread = read(format!("/proc/{tid}/comm"));
    let tgid = read(format!("/proc/{tid}/status"))
        .lines()
        .find_map(|l| l.strip_prefix("Tgid:").map(|v| v.trim().to_string()))
        .unwrap_or_default();
    let process = read(format!("/proc/{tgid}/comm"));
    format!("{process} [{tgid}] (thread {thread} [{tid}])")
}

/// (blocks, bfree, bavail, files, ffree, bsize)
fn nix_statvfs(path: &Path) -> io::Result<(u64, u64, u64, u64, u64, u32)> {
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: valid C string and out struct.
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((
            st.f_blocks as u64,
            st.f_bfree as u64,
            st.f_bavail as u64,
            st.f_files as u64,
            st.f_ffree as u64,
            st.f_frsize as u32,
        ))
    }
}

/// Mount the on-demand folder at `mountpoint`. Dropping the returned session unmounts it.
///
/// The folder must be empty (or a stale mount of ours, which is cleaned up): mounting over
/// existing files would hide them.
pub fn mount(od: Arc<OnDemand>, mountpoint: &Path, source: &str) -> io::Result<BackgroundSession> {
    clear_stale_mount(mountpoint);
    std::fs::create_dir_all(mountpoint)?;
    if std::fs::read_dir(mountpoint)?.next().is_some() {
        return Err(io::Error::new(
            io::ErrorKind::DirectoryNotEmpty,
            format!(
                "{} is not empty. On-demand sync shows the NAS folder in place of this \
                 folder, so it must be empty; choose an empty or new folder",
                mountpoint.display()
            ),
        ));
    }
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(source.to_string()),
        MountOption::Subtype("nas-folder-sync".into()),
        MountOption::RO,
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoAtime,
        MountOption::DefaultPermissions,
    ];
    config.n_threads = Some(FUSE_THREADS);
    fuser::spawn_mount(OnDemandFs::new(od), mountpoint, &config)
}

/// After a crash the mountpoint is left as a dead FUSE mount ("Transport endpoint is not
/// connected"); unmount it so we can mount again.
fn clear_stale_mount(mountpoint: &Path) {
    if let Err(e) = std::fs::metadata(mountpoint)
        && e.raw_os_error() == Some(libc::ENOTCONN)
    {
        tracing::info!("cleaning up stale mount at {}", mountpoint.display());
        let _ = std::process::Command::new("fusermount3")
            .args(["-u", "-z"])
            .arg(mountpoint)
            .status();
    }
}
