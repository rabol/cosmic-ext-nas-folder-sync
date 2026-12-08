//! SMB 2/3 backend using libsmbclient (through `pavao`).

use std::ffi::CString;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result};
use pavao::{
    SmbClient, SmbCredentials, SmbDirentType, SmbError, SmbMode, SmbOpenOptions, SmbOptions,
};

use super::{DirEntry, Kind, Meta, RemoteFs, TRANSFER_CHUNK};

/// libsmbclient keeps process-global state. pavao serialises its own calls, but we also make
/// a raw call (utimes) that bypasses pavao, so every SMB call in this process goes through
/// this lock.
static SMB_LOCK: Mutex<()> = Mutex::new(());

pub struct SmbRemote {
    client: SmbClient,
    base_url: String,
}

fn guard() -> std::sync::MutexGuard<'static, ()> {
    SMB_LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

fn to_io(e: SmbError) -> io::Error {
    match e {
        SmbError::Io(e) => e,
        SmbError::BadFileDescriptor => {
            io::Error::new(io::ErrorKind::NotFound, "could not open path on the share")
        }
        other => io::Error::other(other.to_string()),
    }
}

/// libsmbclient URL-decodes paths and treats `?` as the start of options, so encode
/// everything except unreserved characters and `/`.
fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    if out.is_empty() || !out.starts_with('/') {
        out.insert(0, '/');
    }
    out
}

/// Characters SMB servers reject in file names.
const ILLEGAL: &[char] = &['\\', ':', '*', '?', '"', '<', '>', '|'];

/// Turn the bare EINVAL servers return for bad names into an explanation.
fn explain(path: &str, e: io::Error) -> io::Error {
    let name = path.rsplit('/').next().unwrap_or(path);
    let name = name
        .strip_prefix(crate::ignore::TEMP_PREFIX)
        .unwrap_or(name);
    let bad: String = name.chars().filter(|c| ILLEGAL.contains(c)).collect();
    if e.kind() == io::ErrorKind::InvalidInput && !bad.is_empty() {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("“{name}” contains characters not allowed on the NAS ({bad})"),
        )
    } else if e.kind() == io::ErrorKind::InvalidInput
        && (name.ends_with(' ') || name.ends_with('.'))
    {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("“{name}” ends with a space or dot, which the NAS does not allow"),
        )
    } else {
        e
    }
}

fn secs(t: std::time::SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

impl SmbRemote {
    pub fn connect(
        server: &str,
        share: &str,
        username: &str,
        password: &str,
        workgroup: &str,
    ) -> Result<Self> {
        let server = server
            .trim()
            .trim_start_matches("smb://")
            .trim_end_matches('/');
        let share = share.trim().trim_matches('/');
        let mut creds = SmbCredentials::default()
            .server(format!("smb://{server}"))
            .share(format!("/{share}"));
        if !username.is_empty() {
            creds = creds.username(username).password(password);
        }
        if !workgroup.is_empty() {
            creds = creds.workgroup(workgroup);
        }
        let _g = guard();
        let client = SmbClient::new(creds, SmbOptions::default().one_share_per_server(true))
            .context("creating SMB client")?;
        let _ = client.set_timeout(Duration::from_secs(30));
        let me = Self {
            client,
            base_url: format!("smb://{server}/{share}"),
        };
        // libsmbclient connects lazily; force a round trip so bad credentials or an
        // unreachable server are reported here.
        me.client
            .list_dirplus("/")
            .map_err(to_io)
            .with_context(|| format!("connecting to {}", me.base_url))?;
        Ok(me)
    }
}

impl RemoteFs for SmbRemote {
    fn list_dir(&mut self, path: &str) -> io::Result<Vec<DirEntry>> {
        let _g = guard();
        let entries = self.client.list_dirplus(encode_path(path)).map_err(to_io)?;
        Ok(entries
            .into_iter()
            .map(|e| {
                let kind = match e.get_type() {
                    SmbDirentType::Dir => Kind::Dir,
                    _ => Kind::File,
                };
                DirEntry {
                    meta: Meta {
                        kind,
                        size: if kind == Kind::Dir { 0 } else { e.size },
                        mtime: secs(e.mtime),
                    },
                    name: e.name,
                }
            })
            .collect())
    }

    fn stat(&mut self, path: &str) -> io::Result<Option<Meta>> {
        let _g = guard();
        match self.client.stat(encode_path(path)) {
            Ok(st) => {
                let kind = if st.mode.is_dir() {
                    Kind::Dir
                } else {
                    Kind::File
                };
                Ok(Some(Meta {
                    kind,
                    size: if kind == Kind::Dir { 0 } else { st.size },
                    mtime: secs(st.modified),
                }))
            }
            Err(e) => {
                let e = to_io(e);
                if e.kind() == io::ErrorKind::NotFound {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    fn read_into(&mut self, path: &str, out: &mut dyn Write) -> io::Result<u64> {
        // Lock per chunk, not for the whole transfer, so other SMB work (another sync
        // folder, browsing an on-demand folder) is not blocked by a large download.
        let mut file = {
            let _g = guard();
            self.client
                .open_with(encode_path(path), SmbOpenOptions::default().read(true))
                .map_err(to_io)?
        };
        let mut buf = vec![0u8; TRANSFER_CHUNK];
        let mut total = 0u64;
        let result = loop {
            let n = {
                let _g = guard();
                file.read(&mut buf)
            };
            match n {
                Ok(0) => break Ok(total),
                Ok(n) => {
                    if let Err(e) = out.write_all(&buf[..n]) {
                        break Err(e);
                    }
                    total += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        let _g = guard();
        drop(file);
        result
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let _g = guard();
        let mut file = self
            .client
            .open_with(encode_path(path), SmbOpenOptions::default().read(true))
            .map_err(to_io)?;
        let result = (|| {
            file.seek(SeekFrom::Start(offset))?;
            let mut got = 0;
            while got < buf.len() {
                match file.read(&mut buf[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(got)
        })();
        drop(file);
        result
    }

    fn write_from(&mut self, path: &str, src: &mut dyn Read) -> io::Result<u64> {
        let mut file = {
            let _g = guard();
            self.client
                .open_with(
                    encode_path(path),
                    SmbOpenOptions::default()
                        .write(true)
                        .create(true)
                        .truncate(true)
                        .mode(0o644),
                )
                .map_err(|e| explain(path, to_io(e)))?
        };
        let mut buf = vec![0u8; TRANSFER_CHUNK];
        let mut total = 0u64;
        let result = loop {
            let n = match src.read(&mut buf) {
                Ok(0) => break Ok(total),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            };
            let w = {
                let _g = guard();
                file.write_all(&buf[..n])
            };
            if let Err(e) = w {
                break Err(e);
            }
            total += n as u64;
        };
        let _g = guard();
        drop(file);
        result
    }

    fn mkdir(&mut self, path: &str) -> io::Result<()> {
        let _g = guard();
        self.client
            .mkdir(encode_path(path), SmbMode::from(0o755))
            .map_err(|e| explain(path, to_io(e)))
    }

    fn remove_file(&mut self, path: &str) -> io::Result<()> {
        let _g = guard();
        self.client.unlink(encode_path(path)).map_err(to_io)
    }

    fn remove_dir(&mut self, path: &str) -> io::Result<()> {
        let _g = guard();
        self.client.rmdir(encode_path(path)).map_err(to_io)
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        let target = to.to_string();
        let (from, to) = (encode_path(from), encode_path(to));
        let _g = guard();
        match self.client.rename(from.clone(), to.clone()) {
            Ok(()) => Ok(()),
            Err(_) => {
                // Some servers refuse to rename over an existing file.
                let _ = self.client.unlink(to.clone());
                self.client
                    .rename(from, to)
                    .map_err(|e| explain(&target, to_io(e)))
            }
        }
    }

    fn set_mtime(&mut self, path: &str, mtime: i64) -> io::Result<()> {
        let url = CString::new(format!("{}{}", self.base_url, encode_path(path)))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let _g = guard();
        let ctx = self.client.ctx().map_err(to_io)?;
        // SAFETY: ctx is the client's live context and SMB_LOCK serialises every
        // libsmbclient call made by this process.
        unsafe {
            let utimes = pavao_sys::smbc_getFunctionUtimes(ctx)
                .ok_or_else(|| io::Error::other("utimes not supported"))?;
            let tv = libc::timeval {
                tv_sec: mtime as libc::time_t,
                tv_usec: 0,
            };
            let mut times = [tv, tv];
            if utimes(ctx, url.as_ptr(), times.as_mut_ptr().cast()) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::encode_path;

    #[test]
    fn encodes() {
        assert_eq!(encode_path(""), "/");
        assert_eq!(encode_path("/a b/c?d%"), "/a%20b/c%3Fd%25");
        assert_eq!(encode_path("/æ"), "/%C3%A6");
    }
}
