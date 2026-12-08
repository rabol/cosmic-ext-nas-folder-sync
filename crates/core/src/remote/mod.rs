//! Userspace access to NAS shares (no kernel mounts, no root).
//!
//! Both backends are blocking; callers run them on a blocking thread.

pub mod localdir;
mod nfs;
mod smb;

use std::io::{self, Read, Write};

use anyhow::Result;

use crate::config::{Protocol, Share};

pub use localdir::LocalDirRemote;
pub use nfs::NfsRemote;
pub use smb::SmbRemote;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    File,
    Dir,
}

/// The metadata the sync engine compares. `mtime` is whole seconds since the epoch,
/// because SMB through libsmbclient only reports second precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Meta {
    pub kind: Kind,
    pub size: u64,
    pub mtime: i64,
}

impl Meta {
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub meta: Meta,
}

/// Size of the buffer used for transfers. Large reads/writes matter a lot for SMB/NFS
/// throughput since each call is a network round trip.
pub const TRANSFER_CHUNK: usize = 1024 * 1024;

/// Operations on a remote share. Paths are absolute within the share, `/`-separated,
/// e.g. `/Documents/report.odt`; `` or `/` is the share root.
pub trait RemoteFs: Send {
    fn list_dir(&mut self, path: &str) -> io::Result<Vec<DirEntry>>;
    /// `Ok(None)` if the path does not exist.
    fn stat(&mut self, path: &str) -> io::Result<Option<Meta>>;
    /// Stream the file's contents into `out`, returning the number of bytes copied.
    fn read_into(&mut self, path: &str, out: &mut dyn Write) -> io::Result<u64>;
    /// Read from `offset` into `buf`, filling it completely unless the file ends first.
    /// Returns the number of bytes read.
    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    /// Create or truncate `path` and fill it from `src`.
    fn write_from(&mut self, path: &str, src: &mut dyn Read) -> io::Result<u64>;
    fn mkdir(&mut self, path: &str) -> io::Result<()>;
    fn remove_file(&mut self, path: &str) -> io::Result<()>;
    fn remove_dir(&mut self, path: &str) -> io::Result<()>;
    /// Rename, replacing `to` if it is an existing file.
    fn rename(&mut self, from: &str, to: &str) -> io::Result<()>;
    fn set_mtime(&mut self, path: &str, mtime: i64) -> io::Result<()>;

    /// `mkdir -p`.
    fn mkdir_all(&mut self, path: &str) -> io::Result<()> {
        let mut cur = String::new();
        for part in path.split('/').filter(|s| !s.is_empty()) {
            cur.push('/');
            cur.push_str(part);
            match self.stat(&cur)? {
                Some(m) if m.is_dir() => {}
                Some(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{cur} exists and is not a folder"),
                    ));
                }
                None => self.mkdir(&cur)?,
            }
        }
        Ok(())
    }
}

/// Connect to a share. `password` is only used for SMB shares with a username.
pub fn connect(share: &Share, password: Option<&str>) -> Result<Box<dyn RemoteFs>> {
    Ok(match &share.protocol {
        Protocol::Smb {
            server,
            share: name,
            username,
            workgroup,
        } => Box::new(SmbRemote::connect(
            server,
            name,
            username,
            password.unwrap_or_default(),
            workgroup,
        )?),
        Protocol::Nfs {
            server,
            export,
            version,
            uid,
            gid,
            port,
        } => Box::new(NfsRemote::connect(
            server, export, *version, *uid, *gid, *port,
        )?),
    })
}

/// Errors that mean "the NAS went away" rather than "this one file failed".
pub fn is_connection_error(err: &io::Error) -> bool {
    use io::ErrorKind::*;
    if matches!(
        err.kind(),
        TimedOut
            | ConnectionReset
            | ConnectionAborted
            | ConnectionRefused
            | NotConnected
            | BrokenPipe
            | HostUnreachable
            | NetworkUnreachable
            | NetworkDown
    ) {
        return true;
    }
    matches!(
        err.raw_os_error(),
        Some(libc::ETIMEDOUT | libc::ECONNRESET | libc::ENOTCONN | libc::EPIPE | libc::EHOSTDOWN)
    )
}

/// Copy with a large buffer (see [`TRANSFER_CHUNK`]).
pub(crate) fn copy_large(src: &mut dyn Read, dst: &mut dyn Write) -> io::Result<u64> {
    let mut buf = vec![0u8; TRANSFER_CHUNK];
    let mut total = 0u64;
    loop {
        let n = match src.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        dst.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok(total)
}

/// Join a remote base path and a relative `a/b` path.
pub fn join(base: &str, rel: &str) -> String {
    match (base.trim_end_matches('/'), rel.trim_matches('/')) {
        ("", "") => "/".to_string(),
        (b, "") => b.to_string(),
        (b, r) => format!("{b}/{r}"),
    }
}

#[cfg(test)]
mod tests {
    use super::join;

    #[test]
    fn joins() {
        assert_eq!(join("", ""), "/");
        assert_eq!(join("", "a/b"), "/a/b");
        assert_eq!(join("/x", "a"), "/x/a");
        assert_eq!(join("/x/", ""), "/x");
    }
}
