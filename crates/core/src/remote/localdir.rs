//! A [`RemoteFs`] backed by a local directory. Used by tests, and handy for trying the
//! engine against an already-mounted share.

use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use super::{DirEntry, Kind, Meta, RemoteFs, copy_large};

pub struct LocalDirRemote {
    root: PathBuf,
}

impl LocalDirRemote {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn p(&self, path: &str) -> PathBuf {
        self.root.join(path.trim_start_matches('/'))
    }
}

pub(crate) fn meta_of(m: &fs::Metadata) -> Option<Meta> {
    use std::os::unix::fs::MetadataExt;
    let kind = if m.is_dir() {
        Kind::Dir
    } else if m.is_file() {
        Kind::File
    } else {
        return None;
    };
    Some(Meta {
        kind,
        size: if kind == Kind::Dir { 0 } else { m.len() },
        mtime: m.mtime(),
    })
}

impl RemoteFs for LocalDirRemote {
    fn list_dir(&mut self, path: &str) -> io::Result<Vec<DirEntry>> {
        let mut out = Vec::new();
        for e in fs::read_dir(self.p(path))? {
            let e = e?;
            if let Some(meta) = meta_of(&e.metadata()?) {
                out.push(DirEntry {
                    name: e.file_name().to_string_lossy().into_owned(),
                    meta,
                });
            }
        }
        Ok(out)
    }

    fn stat(&mut self, path: &str) -> io::Result<Option<Meta>> {
        match fs::symlink_metadata(self.p(path)) {
            Ok(m) => Ok(meta_of(&m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read_into(&mut self, path: &str, out: &mut dyn Write) -> io::Result<u64> {
        copy_large(&mut fs::File::open(self.p(path))?, out)
    }

    fn read_at(&mut self, path: &str, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        let f = fs::File::open(self.p(path))?;
        let mut got = 0;
        while got < buf.len() {
            match f.read_at(&mut buf[got..], offset + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(got)
    }

    fn write_from(&mut self, path: &str, src: &mut dyn Read) -> io::Result<u64> {
        copy_large(src, &mut fs::File::create(self.p(path))?)
    }

    fn mkdir(&mut self, path: &str) -> io::Result<()> {
        fs::create_dir(self.p(path))
    }

    fn remove_file(&mut self, path: &str) -> io::Result<()> {
        fs::remove_file(self.p(path))
    }

    fn remove_dir(&mut self, path: &str) -> io::Result<()> {
        fs::remove_dir(self.p(path))
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(self.p(from), self.p(to))
    }

    fn set_mtime(&mut self, path: &str, mtime: i64) -> io::Result<()> {
        set_local_mtime(&self.p(path), mtime)
    }
}

/// Set a local file's modification time (whole seconds since the epoch).
pub fn set_local_mtime(path: &std::path::Path, secs: i64) -> io::Result<()> {
    use std::time::{Duration, UNIX_EPOCH};
    let t = if secs >= 0 {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs())
    };
    fs::set_times(path, fs::FileTimes::new().set_modified(t))
}
