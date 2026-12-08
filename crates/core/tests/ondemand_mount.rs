//! Mounts an on-demand folder for real (FUSE) over a local "NAS" folder and uses it with
//! ordinary file operations. Skipped when FUSE is unavailable.

use std::fs;
use std::sync::Arc;

use nas_sync_core::ignore::Ignore;
use nas_sync_core::ondemand::{self, Connector, OnDemand, RemotePool};
use nas_sync_core::remote::{LocalDirRemote, RemoteFs};
use nas_sync_core::state::StateDb;
use uuid::Uuid;

#[test]
fn mount_browse_and_read() {
    if !std::path::Path::new("/dev/fuse").exists() {
        eprintln!("no /dev/fuse; skipping");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let nas = tmp.path().join("nas");
    fs::create_dir_all(nas.join("share/Photos/2026")).unwrap();
    fs::write(nas.join("share/readme.txt"), "hello from the NAS").unwrap();
    fs::write(nas.join("share/Photos/2026/pic.jpg"), vec![7u8; 300_000]).unwrap();

    let root = nas.clone();
    let connector: Connector =
        Box::new(move || Ok(Box::new(LocalDirRemote::new(&root)) as Box<dyn RemoteFs>));
    let od = Arc::new(
        OnDemand::new(
            Uuid::new_v4(),
            "/share".into(),
            tmp.path().join("cache"),
            30,
            Ignore::new(&[]).unwrap(),
            RemotePool::new(connector),
            StateDb::open_in_memory().unwrap(),
            Box::new(|_| {}),
        )
        .unwrap(),
    );

    let mnt = tmp.path().join("mnt");
    let session = ondemand::fuse::mount(od.clone(), &mnt, "test:/share").expect("mount");

    let mut names: Vec<String> = fs::read_dir(&mnt)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, vec!["Photos", "readme.txt"]);
    let md = fs::metadata(mnt.join("Photos/2026/pic.jpg")).unwrap();
    assert_eq!(md.len(), 300_000);
    assert_eq!(od.cache_usage().0, 0, "stat/list must not download");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(md.blocks(), 0, "not downloaded: no disk space used");

    assert_eq!(
        fs::read_to_string(mnt.join("readme.txt")).unwrap(),
        "hello from the NAS"
    );
    assert_eq!(
        fs::read(mnt.join("Photos/2026/pic.jpg")).unwrap().len(),
        300_000
    );
    assert_eq!(od.cache_usage(), (2, 300_018));
    // Downloaded now; the attribute cache (1 s) must expire first.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(
        fs::metadata(mnt.join("Photos/2026/pic.jpg"))
            .unwrap()
            .blocks()
            > 0
    );

    let err = fs::write(mnt.join("readme.txt"), "nope").unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::EROFS));
    assert!(fs::metadata(mnt.join("missing")).is_err());

    drop(session); // unmounts
    assert_eq!(fs::read_dir(&mnt).unwrap().count(), 0, "unmounted cleanly");
}
