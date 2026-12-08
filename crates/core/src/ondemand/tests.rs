use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tempfile::TempDir;

use super::*;
use crate::remote::{DirEntry, LocalDirRemote, RemoteFs};

/// A LocalDirRemote that can be "unplugged".
struct Flaky {
    inner: LocalDirRemote,
    up: Arc<AtomicBool>,
    reads: Arc<AtomicUsize>,
}

impl Flaky {
    fn check(&self) -> io::Result<()> {
        if self.up.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "NAS unplugged",
            ))
        }
    }
}

impl RemoteFs for Flaky {
    fn list_dir(&mut self, p: &str) -> io::Result<Vec<DirEntry>> {
        self.check()?;
        self.inner.list_dir(p)
    }
    fn stat(&mut self, p: &str) -> io::Result<Option<Meta>> {
        self.check()?;
        self.inner.stat(p)
    }
    fn read_into(&mut self, p: &str, out: &mut dyn io::Write) -> io::Result<u64> {
        self.check()?;
        self.inner.read_into(p, out)
    }
    fn read_at(&mut self, p: &str, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.check()?;
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read_at(p, off, buf)
    }
    fn write_from(&mut self, p: &str, src: &mut dyn io::Read) -> io::Result<u64> {
        self.check()?;
        self.inner.write_from(p, src)
    }
    fn mkdir(&mut self, p: &str) -> io::Result<()> {
        self.inner.mkdir(p)
    }
    fn remove_file(&mut self, p: &str) -> io::Result<()> {
        self.inner.remove_file(p)
    }
    fn remove_dir(&mut self, p: &str) -> io::Result<()> {
        self.inner.remove_dir(p)
    }
    fn rename(&mut self, a: &str, b: &str) -> io::Result<()> {
        self.inner.rename(a, b)
    }
    fn set_mtime(&mut self, p: &str, t: i64) -> io::Result<()> {
        self.inner.set_mtime(p, t)
    }
}

struct Fx {
    tmp: TempDir,
    up: Arc<AtomicBool>,
    /// Ranged reads made on the NAS.
    reads: Arc<AtomicUsize>,
    events: Arc<Mutex<Vec<String>>>,
    pair: Uuid,
}

impl Fx {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("nas/share")).unwrap();
        Self {
            tmp,
            up: Arc::new(AtomicBool::new(true)),
            reads: Arc::new(AtomicUsize::new(0)),
            events: Arc::new(Mutex::new(Vec::new())),
            pair: Uuid::new_v4(),
        }
    }

    fn nas(&self, rel: &str) -> PathBuf {
        self.tmp.path().join("nas/share").join(rel)
    }

    fn put(&self, rel: &str, content: &str, mtime: i64) {
        let p = self.nas(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, content).unwrap();
        crate::remote::localdir::set_local_mtime(&p, mtime).unwrap();
    }

    fn od(&self) -> OnDemand {
        let root = self.tmp.path().join("nas");
        let up = self.up.clone();
        let reads = self.reads.clone();
        let connector: Connector = Box::new(move || {
            if !up.load(Ordering::Relaxed) {
                anyhow::bail!("no route to host");
            }
            Ok(Box::new(Flaky {
                inner: LocalDirRemote::new(&root),
                up: up.clone(),
                reads: reads.clone(),
            }) as Box<dyn RemoteFs>)
        });
        let events = self.events.clone();
        OnDemand::new(
            self.pair,
            "/share".into(),
            self.tmp.path().join("cache"),
            30,
            Ignore::new(&["*.tmp".into()]).unwrap(),
            RemotePool::new(connector),
            StateDb::open(&self.tmp.path().join("state.db")).unwrap(),
            Box::new(move |e| events.lock().unwrap().push(format!("{e:?}"))),
        )
        .unwrap()
    }
}

/// Open, read completely and close `rel`.
fn read_all(od: &OnDemand, rel: &str) -> String {
    let f = od.open_read(rel).unwrap();
    let mut out = Vec::new();
    loop {
        let chunk = od.read(&f, out.len() as u64, 128 * 1024).unwrap();
        if chunk.is_empty() {
            break;
        }
        out.extend(chunk);
    }
    od.closed(&f);
    String::from_utf8(out).unwrap()
}

#[test]
fn lists_without_downloading() {
    let fx = Fx::new();
    fx.put("a.txt", "alpha", 100);
    fx.put("docs/b.txt", "bravo", 200);
    fx.put("junk.tmp", "x", 1);
    let od = fx.od();
    let names: Vec<String> = od.list("").into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, vec!["a.txt", "docs"]);
    assert_eq!(od.list("docs")[0].1.size, 5);
    assert_eq!(od.lookup("docs", "b.txt").unwrap().mtime, 200);
    assert_eq!(od.cache_usage(), (0, 0), "nothing downloaded by browsing");
}

#[test]
fn downloads_on_open_then_serves_from_cache() {
    let fx = Fx::new();
    fx.put("docs/b.txt", "bravo", 200);
    let od = fx.od();
    od.list("");
    od.list("docs");
    assert_eq!(read_all(&od, "docs/b.txt"), "bravo");
    assert_eq!(od.cache_usage(), (1, 5));
    assert!(fx.events.lock().unwrap()[0].starts_with("Downloaded"));

    // NAS gone: the downloaded copy still opens, a never-opened file does not.
    fx.put("docs/c.txt", "charlie", 300);
    od.tree.write().unwrap().listed.clear(); // pretend the listing TTL passed
    od.list("docs");
    fx.up.store(false, Ordering::Relaxed);
    assert_eq!(read_all(&od, "docs/b.txt"), "bravo");
    assert_eq!(od.open_read("docs/c.txt").unwrap_err(), OpenError::Offline);
    assert!(
        fx.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.contains("UnavailableOffline"))
    );
    assert!(!od.is_online());
}

#[test]
fn newer_nas_version_is_downloaded_again() {
    let fx = Fx::new();
    fx.put("a.txt", "v1", 100);
    let od = fx.od();
    od.list("");
    assert_eq!(read_all(&od, "a.txt"), "v1");
    fx.put("a.txt", "version 2", 200);
    assert_eq!(read_all(&od, "a.txt"), "version 2");
    assert_eq!(od.meta("a.txt").unwrap().size, 9);
}

#[test]
fn removed_on_nas() {
    let fx = Fx::new();
    fx.put("a.txt", "v1", 100);
    fx.put("dir/x.txt", "x", 100);
    let od = fx.od();
    od.list("");
    fs::remove_file(fx.nas("a.txt")).unwrap();
    assert_eq!(od.open_read("a.txt").unwrap_err(), OpenError::NotFound);
    assert!(od.meta("a.txt").is_none());
    // Folder replaced by a file of the same name.
    od.list("dir");
    fs::remove_dir_all(fx.nas("dir")).unwrap();
    fx.put("dir", "now a file", 100);
    od.tree.write().unwrap().listed.clear();
    let root = od.list("");
    assert!(root.iter().any(|(n, m)| n == "dir" && !m.is_dir()));
    assert!(od.meta("dir/x.txt").is_none());
}

#[test]
fn listing_survives_restart_offline() {
    let fx = Fx::new();
    fx.put("docs/b.txt", "bravo", 200);
    {
        let od = fx.od();
        od.list("");
        od.list("docs");
        read_all(&od, "docs/b.txt");
    }
    fx.up.store(false, Ordering::Relaxed);
    let od = fx.od();
    assert_eq!(od.list("docs")[0].0, "b.txt");
    assert_eq!(read_all(&od, "docs/b.txt"), "bravo");
}

#[test]
fn retention_evicts_unused_copies_only() {
    let fx = Fx::new();
    fx.put("old.txt", "old", 100);
    fx.put("new.txt", "new", 100);
    fx.put("open.txt", "open", 100);
    let od = fx.od();
    od.list("");
    for f in ["old.txt", "new.txt"] {
        read_all(&od, f);
    }
    let held = od.open_read("open.txt").unwrap();
    od.read(&held, 0, 100).unwrap();
    let long_ago = now() - 31 * 86_400;
    {
        let db = od.db.lock().unwrap();
        db.od_touch(fx.pair, "old.txt", long_ago).unwrap();
        db.od_touch(fx.pair, "open.txt", long_ago).unwrap();
    }
    assert_eq!(od.evict_expired(), (1, 3));
    assert!(!od.cache_path("old.txt").exists());
    assert!(od.cache_path("new.txt").exists());
    assert!(
        od.cache_path("open.txt").exists(),
        "open files are never evicted"
    );
    // Evicted files are still listed and download again when opened.
    assert!(od.meta("old.txt").is_some());
    assert_eq!(read_all(&od, "old.txt"), "old");
}

#[test]
fn probe_brings_it_back() {
    let fx = Fx::new();
    fx.put("a.txt", "a", 100);
    let od = fx.od();
    fx.up.store(false, Ordering::Relaxed);
    od.list("");
    assert!(!od.is_online());
    fx.up.store(true, Ordering::Relaxed);
    assert!(od.list("").is_empty(), "stays offline until probed");
    assert!(od.remote.probe());
    assert_eq!(od.list("").len(), 1);
}

#[test]
fn root_folder_has_the_nas_date() {
    let fx = Fx::new();
    fx.put("a.txt", "a", 100);
    crate::remote::localdir::set_local_mtime(&fx.nas(""), 1_700_000_000).unwrap();
    {
        let od = fx.od();
        od.list("");
        assert_eq!(od.meta("").unwrap().mtime, 1_700_000_000);
    }
    // Remembered across restarts, also offline.
    fx.up.store(false, Ordering::Relaxed);
    let od = fx.od();
    assert_eq!(od.meta("").unwrap().mtime, 1_700_000_000);
    assert_eq!(od.list("").len(), 1, "the root record is not a child");
}

fn put_bytes(fx: &Fx, rel: &str, data: &[u8]) {
    let p = fx.nas(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, data).unwrap();
    crate::remote::localdir::set_local_mtime(&p, 500).unwrap();
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn reads_only_the_parts_that_are_read() {
    let fx = Fx::new();
    let data = pattern(BLOCK * 3 + BLOCK / 2);
    put_bytes(&fx, "video.mkv", &data);
    let od = fx.od();
    od.list("");

    // Opening fetches nothing; a small read in the middle fetches one block.
    let f = od.open_read("video.mkv").unwrap();
    assert_eq!(fx.reads.load(Ordering::Relaxed), 0);
    let off = 2 * BLOCK + 10;
    assert_eq!(od.read(&f, off as u64, 100).unwrap(), &data[off..off + 100]);
    assert_eq!(fx.reads.load(Ordering::Relaxed), 1);
    // Reading it again is served locally.
    od.read(&f, off as u64 + 50, 100).unwrap();
    assert_eq!(fx.reads.load(Ordering::Relaxed), 1);
    od.closed(&f);
    assert_eq!(od.cache_usage(), (1, BLOCK as u64), "saved on close");
    assert!(!od.has_current_copy("video.mkv", od.meta("video.mkv").unwrap()));

    // The block is remembered across restarts.
    let od = fx.od();
    let f = od.open_read("video.mkv").unwrap();
    assert_eq!(od.read(&f, off as u64, 100).unwrap(), &data[off..off + 100]);
    assert_eq!(fx.reads.load(Ordering::Relaxed), 1);
    od.closed(&f);

    // Partly here and the NAS is gone: refuse to open.
    fx.up.store(false, Ordering::Relaxed);
    od.remote.with(|r| r.stat("/")); // notice
    assert_eq!(od.open_read("video.mkv").unwrap_err(), OpenError::Offline);
}

#[test]
fn reading_front_to_back_completes_the_copy() {
    let fx = Fx::new();
    let data = pattern(BLOCK * 3 + 7);
    put_bytes(&fx, "big.bin", &data);
    let od = fx.od();
    od.list("");
    let f = od.open_read("big.bin").unwrap();
    let mut out = Vec::new();
    loop {
        let chunk = od.read(&f, out.len() as u64, 128 * 1024).unwrap();
        if chunk.is_empty() {
            break;
        }
        out.extend(chunk);
    }
    od.closed(&f);
    assert_eq!(out, data);
    assert_eq!(
        fx.reads.load(Ordering::Relaxed),
        4,
        "each block fetched once"
    );
    assert!(od.has_current_copy("big.bin", od.meta("big.bin").unwrap()));
    assert_eq!(od.cache_usage(), (1, data.len() as u64));
    assert!(
        fx.events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.starts_with("Downloaded"))
    );

    // Complete copies open offline.
    fx.up.store(false, Ordering::Relaxed);
    od.remote.with(|r| r.stat("/"));
    let f = od.open_read("big.bin").unwrap();
    assert_eq!(od.read(&f, 0, 10).unwrap(), &data[..10]);
    od.closed(&f);
}

#[test]
fn empty_files_open() {
    let fx = Fx::new();
    put_bytes(&fx, "empty", b"");
    let od = fx.od();
    od.list("");
    assert_eq!(read_all(&od, "empty"), "");
    assert!(od.has_current_copy("empty", od.meta("empty").unwrap()));
}
