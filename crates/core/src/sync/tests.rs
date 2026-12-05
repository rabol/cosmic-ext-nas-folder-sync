use std::path::Path;

use tempfile::TempDir;

use super::*;
use crate::config::SyncMode;
use crate::remote::LocalDirRemote;

struct Fixture {
    _tmp: TempDir,
    local: PathBuf,
    nas: PathBuf,
    pair: SyncPair,
    general: General,
    db: StateDb,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let local = tmp.path().join("local");
        let nas = tmp.path().join("nas");
        fs::create_dir_all(nas.join("share")).unwrap();
        let pair = SyncPair {
            id: Uuid::new_v4(),
            name: "test".into(),
            share_id: Uuid::new_v4(),
            remote_path: "/share".into(),
            local_path: local.clone(),
            mode: SyncMode::Offline,
            enabled: true,
            poll_interval_secs: None,
            ignore: vec![],
            local_deletes_to_trash: false,
        };
        Self {
            _tmp: tmp,
            local,
            nas: nas.clone(),
            pair,
            general: General::default(),
            db: StateDb::open_in_memory().unwrap(),
        }
    }

    fn remote_dir(&self) -> PathBuf {
        self.nas.join("share")
    }

    fn sync(&mut self) -> Result<Report, SyncError> {
        let mut remote = LocalDirRemote::new(&self.nas);
        let cancel = AtomicBool::new(false);
        let progress = |_p: Progress| {};
        Engine::new(
            &self.pair,
            &self.general,
            &mut remote,
            &mut self.db,
            &cancel,
            &progress,
        )
        .unwrap()
        .run()
    }
}

static MTIME: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1_700_000_000);

/// Write a file with a fresh, unique mtime (the engine compares whole seconds).
fn put(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    let t = MTIME.fetch_add(10, Ordering::Relaxed);
    crate::remote::localdir::set_local_mtime(path, t).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn initial_sync_both_directions() {
    let mut f = Fixture::new();
    put(&f.remote_dir().join("from-nas/a.txt"), "nas");
    put(&f.local.join("from-local/b.txt"), "local");
    let rep = f.sync().unwrap();
    assert_eq!((rep.downloaded, rep.uploaded), (1, 1));
    assert_eq!(read(&f.local.join("from-nas/a.txt")), "nas");
    assert_eq!(read(&f.remote_dir().join("from-local/b.txt")), "local");
    // mtime preserved on download
    let m = fs::metadata(f.local.join("from-nas/a.txt")).unwrap();
    let r = fs::metadata(f.remote_dir().join("from-nas/a.txt")).unwrap();
    assert_eq!(m.modified().unwrap(), r.modified().unwrap());
    // second pass is a no-op
    let rep = f.sync().unwrap();
    assert_eq!(rep.changes(), 0);
}

#[test]
fn creates_missing_local_root_on_first_sync_only() {
    let mut f = Fixture::new();
    put(&f.remote_dir().join("x"), "1");
    f.sync().unwrap();
    fs::remove_dir_all(&f.local).unwrap();
    assert!(matches!(f.sync(), Err(SyncError::LocalRootMissing(_))));
    assert!(f.remote_dir().join("x").exists(), "NAS copy must survive");
}

#[test]
fn edits_propagate() {
    let mut f = Fixture::new();
    put(&f.local.join("doc.txt"), "v1");
    f.sync().unwrap();
    put(&f.local.join("doc.txt"), "v2 local");
    assert_eq!(f.sync().unwrap().uploaded, 1);
    assert_eq!(read(&f.remote_dir().join("doc.txt")), "v2 local");
    put(&f.remote_dir().join("doc.txt"), "v3 nas");
    assert_eq!(f.sync().unwrap().downloaded, 1);
    assert_eq!(read(&f.local.join("doc.txt")), "v3 nas");
}

#[test]
fn deletes_propagate() {
    let mut f = Fixture::new();
    put(&f.local.join("a.txt"), "a");
    put(&f.local.join("dir/b.txt"), "b");
    put(&f.local.join("dir/sub/c.txt"), "c");
    f.sync().unwrap();

    fs::remove_file(f.local.join("a.txt")).unwrap();
    assert_eq!(f.sync().unwrap().deleted_remote, 1);
    assert!(!f.remote_dir().join("a.txt").exists());

    fs::remove_dir_all(f.remote_dir().join("dir")).unwrap();
    let rep = f.sync().unwrap();
    assert_eq!(rep.deleted_local, 2);
    assert!(!f.local.join("dir").exists());
    assert_eq!(f.db.baseline_count(f.pair.id).unwrap(), 0);
}

#[test]
fn edit_wins_over_delete() {
    let mut f = Fixture::new();
    put(&f.local.join("dir/keep.txt"), "1");
    put(&f.local.join("dir/old.txt"), "1");
    f.sync().unwrap();
    // Folder deleted on the NAS while a file inside was edited locally.
    fs::remove_dir_all(f.remote_dir().join("dir")).unwrap();
    put(&f.local.join("dir/keep.txt"), "edited");
    let rep = f.sync().unwrap();
    assert_eq!(rep.uploaded, 1);
    assert_eq!(read(&f.remote_dir().join("dir/keep.txt")), "edited");
    assert!(!f.local.join("dir/old.txt").exists());
}

#[test]
fn conflict_is_queued_and_keep_both_works() {
    let mut f = Fixture::new();
    put(&f.local.join("plan.txt"), "base");
    f.sync().unwrap();
    put(&f.local.join("plan.txt"), "local edit");
    put(&f.remote_dir().join("plan.txt"), "nas edit!!");
    let rep = f.sync().unwrap();
    assert_eq!(rep.new_conflicts, vec!["plan.txt".to_string()]);
    // Untouched until resolved.
    assert_eq!(read(&f.local.join("plan.txt")), "local edit");
    assert_eq!(read(&f.remote_dir().join("plan.txt")), "nas edit!!");
    assert!(
        f.sync().unwrap().new_conflicts.is_empty(),
        "not re-reported"
    );

    f.db.set_resolution(f.pair.id, "plan.txt", Resolution::KeepBoth)
        .unwrap();
    f.sync().unwrap();
    assert!(f.db.conflicts(Some(f.pair.id)).unwrap().is_empty());
    assert_eq!(read(&f.local.join("plan.txt")), "nas edit!!");
    let copies: Vec<_> = fs::read_dir(f.remote_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.starts_with("plan (conflict "))
        .collect();
    assert_eq!(
        copies.len(),
        1,
        "local version uploaded under a conflict name"
    );
    assert_eq!(read(&f.remote_dir().join(&copies[0])), "local edit");
    assert_eq!(read(&f.local.join(&copies[0])), "local edit");
}

#[test]
fn keep_local_and_keep_remote() {
    let mut f = Fixture::new();
    put(&f.local.join("a.txt"), "base");
    put(&f.local.join("b.txt"), "base");
    f.sync().unwrap();
    for n in ["a.txt", "b.txt"] {
        put(&f.local.join(n), "local!");
        put(&f.remote_dir().join(n), "remote");
    }
    assert_eq!(f.sync().unwrap().new_conflicts.len(), 2);
    f.db.set_resolution(f.pair.id, "a.txt", Resolution::KeepLocal)
        .unwrap();
    f.db.set_resolution(f.pair.id, "b.txt", Resolution::KeepRemote)
        .unwrap();
    f.sync().unwrap();
    assert_eq!(read(&f.remote_dir().join("a.txt")), "local!");
    assert_eq!(read(&f.local.join("a.txt")), "local!");
    assert_eq!(read(&f.local.join("b.txt")), "remote");
    assert_eq!(read(&f.remote_dir().join("b.txt")), "remote");
    assert_eq!(f.sync().unwrap().changes(), 0);
}

#[test]
fn identical_edits_are_not_conflicts() {
    let mut f = Fixture::new();
    // Same file present on both sides before the first sync (e.g. an existing copy).
    put(&f.local.join("same.txt"), "identical");
    put(&f.remote_dir().join("same.txt"), "identical");
    put(&f.local.join("diff.txt"), "aaaa");
    put(&f.remote_dir().join("diff.txt"), "bbbb");
    let rep = f.sync().unwrap();
    assert_eq!(rep.new_conflicts, vec!["diff.txt".to_string()]);
    assert_eq!(rep.changes(), 0);
}

#[test]
fn type_mismatch_is_a_conflict() {
    let mut f = Fixture::new();
    put(&f.local.join("thing"), "file");
    put(&f.remote_dir().join("thing/inner.txt"), "in a folder");
    let rep = f.sync().unwrap();
    assert_eq!(rep.new_conflicts, vec!["thing".to_string()]);
    assert!(!f.local.join("thing").is_dir());
    f.db.set_resolution(f.pair.id, "thing", Resolution::KeepRemote)
        .unwrap();
    f.sync().unwrap();
    assert_eq!(read(&f.local.join("thing/inner.txt")), "in a folder");
}

#[test]
fn mass_delete_guard() {
    let mut f = Fixture::new();
    for i in 0..30 {
        put(&f.local.join(format!("f{i}.txt")), "x");
    }
    f.sync().unwrap();
    for i in 0..30 {
        fs::remove_file(f.remote_dir().join(format!("f{i}.txt"))).unwrap();
    }
    assert!(matches!(
        f.sync(),
        Err(SyncError::MassDelete { local: 30, .. })
    ));
    assert!(f.local.join("f0.txt").exists());
    let mut info = f.db.pair_info(f.pair.id).unwrap();
    info.allow_mass_delete = true;
    f.db.set_pair_info(f.pair.id, &info).unwrap();
    assert_eq!(f.sync().unwrap().deleted_local, 30);
    assert!(
        !f.db.pair_info(f.pair.id).unwrap().allow_mass_delete,
        "one-shot"
    );
}

#[test]
fn ignored_files_stay_put() {
    let mut f = Fixture::new();
    f.pair.ignore = vec!["*.log".into()];
    put(&f.local.join("app.log"), "noise");
    put(&f.local.join(".DS_Store"), "junk");
    put(&f.local.join("real.txt"), "data");
    assert_eq!(f.sync().unwrap().uploaded, 1);
    assert!(!f.remote_dir().join("app.log").exists());
}

#[test]
fn plan_table() {
    let file = |size, mtime| Meta {
        kind: Kind::File,
        size,
        mtime,
    };
    let b = |l: Meta, r: Meta| Baseline::new(l, r);
    let t = |items: &[(&str, Meta)]| -> Tree {
        items.iter().map(|(k, m)| (k.to_string(), *m)).collect()
    };
    let base: HashMap<String, Baseline> = [
        ("unchanged".to_string(), b(file(1, 1), file(1, 5))),
        ("local-edit".to_string(), b(file(1, 1), file(1, 5))),
        ("remote-gone".to_string(), b(file(1, 1), file(1, 5))),
        ("both-gone".to_string(), b(file(1, 1), file(1, 5))),
    ]
    .into();
    let local = t(&[
        ("unchanged", file(1, 1)),
        ("local-edit", file(2, 9)),
        ("remote-gone", file(1, 1)),
        ("new-local", file(3, 3)),
    ]);
    let remote = t(&[
        ("unchanged", file(1, 5)),
        ("local-edit", file(1, 5)),
        ("new-remote", file(3, 3)),
    ]);
    let actions = plan(&local, &remote, &base, &HashSet::new());
    assert_eq!(
        actions,
        vec![
            Action::Forget("both-gone".into()),
            Action::Upload("local-edit".into()),
            Action::Upload("new-local".into()),
            Action::Download("new-remote".into()),
            Action::DeleteLocal("remote-gone".into(), Kind::File),
        ]
    );
}
