//! NFS v3/v4 backend using libnfs (userspace, no mount needed).
//!
//! The published `libnfs` crates target an older libnfs API, so this binds the few
//! synchronous calls we need directly against libnfs 6 or newer (tested with libnfs 7.0).

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::{self, Read, Write};
use std::ptr;

use anyhow::{Result, bail};

use super::{DirEntry, Kind, Meta, RemoteFs, TRANSFER_CHUNK};

#[allow(non_camel_case_types)]
mod ffi {
    use super::*;

    #[repr(C)]
    pub struct nfs_context {
        _p: [u8; 0],
    }
    #[repr(C)]
    pub struct nfsfh {
        _p: [u8; 0],
    }
    #[repr(C)]
    pub struct nfsdir {
        _p: [u8; 0],
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct nfs_stat_64 {
        pub nfs_dev: u64,
        pub nfs_ino: u64,
        pub nfs_mode: u64,
        pub nfs_nlink: u64,
        pub nfs_uid: u64,
        pub nfs_gid: u64,
        pub nfs_rdev: u64,
        pub nfs_size: u64,
        pub nfs_blksize: u64,
        pub nfs_blocks: u64,
        pub nfs_atime: u64,
        pub nfs_mtime: u64,
        pub nfs_ctime: u64,
        pub nfs_atime_nsec: u64,
        pub nfs_mtime_nsec: u64,
        pub nfs_ctime_nsec: u64,
        pub nfs_used: u64,
    }

    #[repr(C)]
    pub struct nfsdirent {
        pub next: *mut nfsdirent,
        pub name: *mut c_char,
        pub inode: u64,
        pub type_: u32,
        pub mode: u32,
        pub size: u64,
        pub atime: libc::timeval,
        pub mtime: libc::timeval,
        pub ctime: libc::timeval,
        pub uid: u32,
        pub gid: u32,
        pub nlink: u32,
        pub dev: u64,
        pub rdev: u64,
        pub blksize: u64,
        pub blocks: u64,
        pub used: u64,
        pub atime_nsec: u32,
        pub mtime_nsec: u32,
        pub ctime_nsec: u32,
    }

    pub const NF3REG: u32 = 1;
    pub const NF3DIR: u32 = 2;

    #[link(name = "nfs")]
    unsafe extern "C" {
        pub fn nfs_init_context() -> *mut nfs_context;
        pub fn nfs_destroy_context(nfs: *mut nfs_context);
        pub fn nfs_get_error(nfs: *mut nfs_context) -> *mut c_char;
        pub fn nfs_set_uid(nfs: *mut nfs_context, uid: c_int);
        pub fn nfs_set_gid(nfs: *mut nfs_context, gid: c_int);
        pub fn nfs_set_version(nfs: *mut nfs_context, version: c_int) -> c_int;
        pub fn nfs_set_nfsport(nfs: *mut nfs_context, port: c_int);
        pub fn nfs_set_mountport(nfs: *mut nfs_context, port: c_int);
        pub fn nfs_set_timeout(nfs: *mut nfs_context, milliseconds: c_int);
        pub fn nfs_mount(
            nfs: *mut nfs_context,
            server: *const c_char,
            export: *const c_char,
        ) -> c_int;
        pub fn nfs_umount(nfs: *mut nfs_context) -> c_int;
        pub fn nfs_stat64(
            nfs: *mut nfs_context,
            path: *const c_char,
            st: *mut nfs_stat_64,
        ) -> c_int;
        pub fn nfs_open2(
            nfs: *mut nfs_context,
            path: *const c_char,
            flags: c_int,
            mode: c_int,
            fh: *mut *mut nfsfh,
        ) -> c_int;
        pub fn nfs_close(nfs: *mut nfs_context, fh: *mut nfsfh) -> c_int;
        pub fn nfs_pread(
            nfs: *mut nfs_context,
            fh: *mut nfsfh,
            buf: *mut c_void,
            count: usize,
            offset: u64,
        ) -> c_int;
        pub fn nfs_pwrite(
            nfs: *mut nfs_context,
            fh: *mut nfsfh,
            buf: *const c_void,
            count: usize,
            offset: u64,
        ) -> c_int;
        pub fn nfs_ftruncate(nfs: *mut nfs_context, fh: *mut nfsfh, length: u64) -> c_int;
        pub fn nfs_fsync(nfs: *mut nfs_context, fh: *mut nfsfh) -> c_int;
        pub fn nfs_mkdir2(nfs: *mut nfs_context, path: *const c_char, mode: c_int) -> c_int;
        pub fn nfs_rmdir(nfs: *mut nfs_context, path: *const c_char) -> c_int;
        pub fn nfs_unlink(nfs: *mut nfs_context, path: *const c_char) -> c_int;
        pub fn nfs_rename(nfs: *mut nfs_context, old: *const c_char, new: *const c_char) -> c_int;
        pub fn nfs_utimes(
            nfs: *mut nfs_context,
            path: *const c_char,
            times: *mut libc::timeval,
        ) -> c_int;
        pub fn nfs_opendir(
            nfs: *mut nfs_context,
            path: *const c_char,
            dir: *mut *mut nfsdir,
        ) -> c_int;
        pub fn nfs_readdir(nfs: *mut nfs_context, dir: *mut nfsdir) -> *mut nfsdirent;
        pub fn nfs_closedir(nfs: *mut nfs_context, dir: *mut nfsdir);
    }
}

pub struct NfsRemote {
    ctx: *mut ffi::nfs_context,
}

// SAFETY: an nfs_context is not shared; NfsRemote owns it and needs `&mut self` to use it.
unsafe impl Send for NfsRemote {}

fn cpath(path: &str) -> io::Result<CString> {
    let p = if path.is_empty() { "/" } else { path };
    CString::new(p).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
}

impl NfsRemote {
    pub fn connect(
        server: &str,
        export: &str,
        version: u8,
        uid: Option<u32>,
        gid: Option<u32>,
        port: Option<u16>,
    ) -> Result<Self> {
        // SAFETY: plain libnfs API calls on a context we own.
        unsafe {
            let ctx = ffi::nfs_init_context();
            if ctx.is_null() {
                bail!("could not create NFS context");
            }
            let me = Self { ctx };
            ffi::nfs_set_timeout(ctx, 30_000);
            if let Some(port) = port {
                ffi::nfs_set_nfsport(ctx, port as c_int);
                ffi::nfs_set_mountport(ctx, port as c_int);
            }
            if version == 4 && ffi::nfs_set_version(ctx, 4) != 0 {
                bail!("this libnfs does not support NFSv4");
            }
            ffi::nfs_set_uid(ctx, uid.unwrap_or_else(|| libc::getuid()) as c_int);
            ffi::nfs_set_gid(ctx, gid.unwrap_or_else(|| libc::getgid()) as c_int);
            let server_c = CString::new(server.trim())?;
            let export_c = CString::new(export.trim())?;
            let rc = ffi::nfs_mount(ctx, server_c.as_ptr(), export_c.as_ptr());
            if rc != 0 {
                bail!(
                    "mounting nfs://{}{}: {}",
                    server.trim(),
                    export.trim(),
                    me.error_message()
                );
            }
            Ok(me)
        }
    }

    fn error_message(&self) -> String {
        // SAFETY: returns a pointer into the context, valid until the next call.
        unsafe {
            let p = ffi::nfs_get_error(self.ctx);
            if p.is_null() {
                "unknown NFS error".into()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    /// libnfs returns `-errno` on failure.
    fn check(&self, rc: c_int) -> io::Result<c_int> {
        if rc >= 0 {
            Ok(rc)
        } else {
            let os = io::Error::from_raw_os_error(-rc);
            Err(io::Error::new(
                os.kind(),
                format!("{} ({os})", self.error_message()),
            ))
        }
    }

    fn open(&mut self, path: &str, flags: c_int, mode: c_int) -> io::Result<*mut ffi::nfsfh> {
        let p = cpath(path)?;
        let mut fh = ptr::null_mut();
        // SAFETY: valid context, C string and out pointer.
        let rc = unsafe { ffi::nfs_open2(self.ctx, p.as_ptr(), flags, mode, &mut fh) };
        self.check(rc)?;
        Ok(fh)
    }
}

impl Drop for NfsRemote {
    fn drop(&mut self) {
        // SAFETY: the context is valid and dropped exactly once.
        unsafe {
            let _ = ffi::nfs_umount(self.ctx);
            ffi::nfs_destroy_context(self.ctx);
        }
    }
}

impl RemoteFs for NfsRemote {
    fn list_dir(&mut self, path: &str) -> io::Result<Vec<DirEntry>> {
        let p = cpath(path)?;
        let mut dir = ptr::null_mut();
        // SAFETY: valid context; entries are copied before closedir frees them.
        unsafe {
            self.check(ffi::nfs_opendir(self.ctx, p.as_ptr(), &mut dir))?;
            let mut out = Vec::new();
            loop {
                let ent = ffi::nfs_readdir(self.ctx, dir);
                if ent.is_null() {
                    break;
                }
                let ent = &*ent;
                let name = CStr::from_ptr(ent.name).to_string_lossy().into_owned();
                if name == "." || name == ".." {
                    continue;
                }
                let kind = match ent.type_ {
                    ffi::NF3REG => Some(Kind::File),
                    ffi::NF3DIR => Some(Kind::Dir),
                    _ => match ent.mode & libc::S_IFMT {
                        libc::S_IFREG => Some(Kind::File),
                        libc::S_IFDIR => Some(Kind::Dir),
                        _ => None, // symlinks, devices, sockets: not synced
                    },
                };
                if let Some(kind) = kind {
                    out.push(DirEntry {
                        name,
                        meta: Meta {
                            kind,
                            size: if kind == Kind::Dir { 0 } else { ent.size },
                            mtime: ent.mtime.tv_sec as i64,
                        },
                    });
                }
            }
            ffi::nfs_closedir(self.ctx, dir);
            Ok(out)
        }
    }

    fn stat(&mut self, path: &str) -> io::Result<Option<Meta>> {
        let p = cpath(path)?;
        let mut st = ffi::nfs_stat_64::default();
        // SAFETY: valid context, C string and out struct.
        let rc = unsafe { ffi::nfs_stat64(self.ctx, p.as_ptr(), &mut st) };
        if rc == -libc::ENOENT {
            return Ok(None);
        }
        self.check(rc)?;
        let kind = if (st.nfs_mode as u32 & libc::S_IFMT) == libc::S_IFDIR {
            Kind::Dir
        } else {
            Kind::File
        };
        Ok(Some(Meta {
            kind,
            size: if kind == Kind::Dir { 0 } else { st.nfs_size },
            mtime: st.nfs_mtime as i64,
        }))
    }

    fn read_into(&mut self, path: &str, out: &mut dyn Write) -> io::Result<u64> {
        let fh = self.open(path, libc::O_RDONLY, 0)?;
        let mut buf = vec![0u8; TRANSFER_CHUNK];
        let mut offset = 0u64;
        let result = loop {
            // SAFETY: buf is valid for buf.len() bytes.
            let rc =
                unsafe { ffi::nfs_pread(self.ctx, fh, buf.as_mut_ptr().cast(), buf.len(), offset) };
            match self.check(rc) {
                Ok(0) => break Ok(offset),
                Ok(n) => {
                    if let Err(e) = out.write_all(&buf[..n as usize]) {
                        break Err(e);
                    }
                    offset += n as u64;
                }
                Err(e) => break Err(e),
            }
        };
        // SAFETY: fh came from nfs_open2 on this context.
        unsafe { ffi::nfs_close(self.ctx, fh) };
        result
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let fh = self.open(path, libc::O_RDONLY, 0)?;
        let mut got = 0usize;
        let result = loop {
            if got == buf.len() {
                break Ok(got);
            }
            let want = (buf.len() - got).min(TRANSFER_CHUNK);
            // SAFETY: the slice is valid for `want` bytes.
            let rc = unsafe {
                ffi::nfs_pread(
                    self.ctx,
                    fh,
                    buf[got..].as_mut_ptr().cast(),
                    want,
                    offset + got as u64,
                )
            };
            match self.check(rc) {
                Ok(0) => break Ok(got),
                Ok(n) => got += n as usize,
                Err(e) => break Err(e),
            }
        };
        // SAFETY: fh came from nfs_open2 on this context.
        unsafe { ffi::nfs_close(self.ctx, fh) };
        result
    }

    fn write_from(&mut self, path: &str, src: &mut dyn Read) -> io::Result<u64> {
        let fh = self.open(path, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC, 0o644)?;
        let mut buf = vec![0u8; TRANSFER_CHUNK];
        let mut offset = 0u64;
        let result = (|| -> io::Result<u64> {
            // Some servers ignore O_TRUNC on open.
            // SAFETY: fh is open on this context.
            self.check(unsafe { ffi::nfs_ftruncate(self.ctx, fh, 0) })?;
            loop {
                let n = match src.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                let mut written = 0;
                while written < n {
                    // SAFETY: the slice is valid for the given length.
                    let rc = unsafe {
                        ffi::nfs_pwrite(
                            self.ctx,
                            fh,
                            buf[written..n].as_ptr().cast(),
                            n - written,
                            offset,
                        )
                    };
                    let w = self.check(rc)? as usize;
                    if w == 0 {
                        return Err(io::Error::new(io::ErrorKind::WriteZero, "NFS short write"));
                    }
                    written += w;
                    offset += w as u64;
                }
            }
            // SAFETY: fh is open on this context.
            self.check(unsafe { ffi::nfs_fsync(self.ctx, fh) })?;
            Ok(offset)
        })();
        // SAFETY: fh came from nfs_open2 on this context.
        unsafe { ffi::nfs_close(self.ctx, fh) };
        result
    }

    fn mkdir(&mut self, path: &str) -> io::Result<()> {
        let p = cpath(path)?;
        // SAFETY: valid context and C string.
        self.check(unsafe { ffi::nfs_mkdir2(self.ctx, p.as_ptr(), 0o755) })
            .map(|_| ())
    }

    fn remove_file(&mut self, path: &str) -> io::Result<()> {
        let p = cpath(path)?;
        // SAFETY: valid context and C string.
        self.check(unsafe { ffi::nfs_unlink(self.ctx, p.as_ptr()) })
            .map(|_| ())
    }

    fn remove_dir(&mut self, path: &str) -> io::Result<()> {
        let p = cpath(path)?;
        // SAFETY: valid context and C string.
        self.check(unsafe { ffi::nfs_rmdir(self.ctx, p.as_ptr()) })
            .map(|_| ())
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        let (f, t) = (cpath(from)?, cpath(to)?);
        // SAFETY: valid context and C strings.
        self.check(unsafe { ffi::nfs_rename(self.ctx, f.as_ptr(), t.as_ptr()) })
            .map(|_| ())
    }

    fn set_mtime(&mut self, path: &str, mtime: i64) -> io::Result<()> {
        let p = cpath(path)?;
        let tv = libc::timeval {
            tv_sec: mtime as libc::time_t,
            tv_usec: 0,
        };
        let mut times = [tv, tv];
        // SAFETY: times points at two timevals as libnfs expects.
        self.check(unsafe { ffi::nfs_utimes(self.ctx, p.as_ptr(), times.as_mut_ptr()) })
            .map(|_| ())
    }
}
