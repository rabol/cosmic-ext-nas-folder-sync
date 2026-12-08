//! End-to-end tests against a real share. Skipped unless configured:
//!
//! ```sh
//! # NFS: host[:port]:/export   (a port skips the portmapper)
//! NAS_SYNC_TEST_NFS=127.0.0.1:11111:/ cargo test -p nas-sync-core --test live_share -- --nocapture
//! # SMB: host/share[/folder], credentials optional
//! NAS_SYNC_TEST_SMB=nas.local/scratch NAS_SYNC_TEST_SMB_USER=me NAS_SYNC_TEST_SMB_PASS=secret \
//!     cargo test -p nas-sync-core --test live_share -- --nocapture
//! # or take user/password/domain from a mount.cifs credentials file
//! NAS_SYNC_TEST_SMB=nas.local/scratch NAS_SYNC_TEST_SMB_CREDENTIALS=~/.smbcredentials …
//! ```
//!
//! Everything happens inside a fresh `nas-sync-test-<uuid>` folder on the share, which is
//! removed afterwards.

use std::fs;
use std::sync::atomic::AtomicBool;

use nas_sync_core::config::{General, Protocol, Share, SyncMode, SyncPair};
use nas_sync_core::remote::{self, RemoteFs};
use nas_sync_core::state::{Resolution, StateDb};
use nas_sync_core::sync::{Engine, Progress, Report};
use uuid::Uuid;

/// `username=`, `password=`, `domain=` lines of a mount.cifs credentials file.
fn cifs_credentials() -> Option<(String, String, String)> {
    let path = std::env::var("NAS_SYNC_TEST_SMB_CREDENTIALS").ok()?;
    let text = std::fs::read_to_string(path).expect("reading the credentials file");
    let (mut user, mut pass, mut domain) = (String::new(), String::new(), String::new());
    for line in text.lines() {
        match line.trim().split_once('=') {
            Some(("username" | "user", v)) => user = v.trim().into(),
            Some(("password" | "pass", v)) => pass = v.trim().into(),
            Some(("domain" | "workgroup", v)) => domain = v.trim().into(),
            _ => {}
        }
    }
    Some((user, pass, domain))
}

fn share_from_env() -> Option<Share> {
    if let Ok(spec) = std::env::var("NAS_SYNC_TEST_NFS") {
        let (hostport, export) = spec.split_once(":/")?;
        let (server, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()),
            None => (hostport.to_string(), None),
        };
        return Some(Share {
            id: Uuid::new_v4(),
            name: "test".into(),
            protocol: Protocol::Nfs {
                server,
                export: format!("/{export}"),
                version: 3,
                uid: None,
                gid: None,
                port,
            },
        });
    }
    if let Ok(spec) = std::env::var("NAS_SYNC_TEST_SMB") {
        let (server, share) = spec.trim_start_matches('/').split_once('/')?;
        let (username, workgroup) = match cifs_credentials() {
            Some((u, _, d)) => (u, d),
            None => (
                std::env::var("NAS_SYNC_TEST_SMB_USER").unwrap_or_default(),
                String::new(),
            ),
        };
        return Some(Share {
            id: Uuid::new_v4(),
            name: "test".into(),
            protocol: Protocol::Smb {
                server: server.into(),
                share: share.into(),
                username,
                workgroup,
            },
        });
    }
    None
}

fn connect(share: &Share) -> Box<dyn RemoteFs> {
    let pw = cifs_credentials()
        .map(|(_, p, _)| p)
        .or_else(|| std::env::var("NAS_SYNC_TEST_SMB_PASS").ok());
    remote::connect(share, pw.as_deref()).expect("connect")
}

fn put(path: &std::path::Path, content: &str, mtime: i64) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    remote::localdir::set_local_mtime(path, mtime).unwrap();
}

fn read_remote(r: &mut dyn RemoteFs, path: &str) -> String {
    let mut buf = Vec::new();
    r.read_into(path, &mut buf).unwrap();
    String::from_utf8(buf).unwrap()
}

#[test]
fn live_roundtrip() {
    let Some(share) = share_from_env() else {
        eprintln!("NAS_SYNC_TEST_NFS / NAS_SYNC_TEST_SMB not set; skipping");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let folder = format!("/nas-sync-test-{}", Uuid::new_v4().simple());
    let pair = SyncPair {
        id: Uuid::new_v4(),
        name: "live".into(),
        share_id: share.id,
        remote_path: format!("{folder}/root"),
        local_path: tmp.path().join("local"),
        mode: SyncMode::Offline,
        enabled: true,
        poll_interval_secs: None,
        ignore: vec![],
        local_deletes_to_trash: false,
    };
    let general = General::default();
    let mut db = StateDb::open_in_memory().unwrap();
    let mut r = connect(&share);
    let root = pair.remote_root();
    // Remove the test folder even if an assertion fails.
    struct Cleanup(Share, String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let mut r = connect(&self.0);
            if r.stat(&self.1).ok().flatten().is_some() {
                remove_tree(r.as_mut(), &self.1);
            }
        }
    }
    let _cleanup = Cleanup(share.clone(), folder.clone());

    let sync = |r: &mut dyn RemoteFs, db: &mut StateDb| -> Report {
        let cancel = AtomicBool::new(false);
        let progress = |_p: Progress| {};
        Engine::new(&pair, &general, r, db, &cancel, &progress)
            .unwrap()
            .run()
            .unwrap()
    };

    // Remote listing / mkdir / write basics.
    r.mkdir_all(&format!("{root}/from nas/sub dir")).unwrap();
    r.write_from(
        &format!("{root}/from nas/sub dir/hello wörld & co.txt"),
        &mut "hi from the NAS".as_bytes(),
    )
    .unwrap();
    let big: String = "0123456789abcdef".repeat(200_000); // 3.2 MB, multiple chunks
    put(&pair.local_path.join("local/big.bin"), &big, 1_700_000_000);
    put(
        &pair.local_path.join("local/a.txt"),
        "local a",
        1_700_000_100,
    );

    let rep = sync(r.as_mut(), &mut db);
    eprintln!("first pass: {rep:?}");
    assert_eq!((rep.uploaded, rep.downloaded), (2, 1));
    assert_eq!(
        fs::read_to_string(
            pair.local_path
                .join("from nas/sub dir/hello wörld & co.txt")
        )
        .unwrap(),
        "hi from the NAS"
    );
    assert_eq!(
        read_remote(r.as_mut(), &format!("{root}/local/big.bin")).len(),
        big.len()
    );
    // Ranged reads (on-demand folders): middle, across the end, past the end.
    let big_path = format!("{root}/local/big.bin");
    let mut buf = vec![0u8; 100];
    assert_eq!(r.read_at(&big_path, 1_500_003, &mut buf).unwrap(), 100);
    assert_eq!(&buf[..], &big.as_bytes()[1_500_003..1_500_103]);
    assert_eq!(
        r.read_at(&big_path, big.len() as u64 - 40, &mut buf)
            .unwrap(),
        40
    );
    assert_eq!(&buf[..40], &big.as_bytes()[big.len() - 40..]);
    assert_eq!(
        r.read_at(&big_path, big.len() as u64 + 10, &mut buf)
            .unwrap(),
        0
    );
    let st = r.stat(&format!("{root}/local/a.txt")).unwrap().unwrap();
    assert_eq!(st.size, 7);
    assert_eq!(st.mtime, 1_700_000_100, "mtime preserved on upload");
    assert_eq!(sync(r.as_mut(), &mut db).changes(), 0, "stable");

    // Edit, delete, conflict.
    put(
        &pair.local_path.join("local/a.txt"),
        "local a v2",
        1_700_000_200,
    );
    fs::remove_file(pair.local_path.join("local/big.bin")).unwrap();
    let rep = sync(r.as_mut(), &mut db);
    assert_eq!((rep.uploaded, rep.deleted_remote), (1, 1));
    assert!(r.stat(&format!("{root}/local/big.bin")).unwrap().is_none());

    put(&pair.local_path.join("local/a.txt"), "mine!", 1_700_000_300);
    r.write_from(
        &format!("{root}/local/a.txt"),
        &mut "theirs, longer".as_bytes(),
    )
    .unwrap();
    let rep = sync(r.as_mut(), &mut db);
    assert_eq!(rep.new_conflicts, vec!["local/a.txt".to_string()]);
    db.set_resolution(pair.id, "local/a.txt", Resolution::KeepBoth)
        .unwrap();
    sync(r.as_mut(), &mut db);
    assert_eq!(
        fs::read_to_string(pair.local_path.join("local/a.txt")).unwrap(),
        "theirs, longer"
    );
    let names: Vec<String> = r
        .list_dir(&format!("{root}/local"))
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert!(
        names.iter().any(|n| n.starts_with("a (conflict ")),
        "{names:?}"
    );

    // Remote folder delete propagates locally.
    remove_tree(r.as_mut(), &format!("{root}/from nas"));
    assert!(sync(r.as_mut(), &mut db).deleted_local >= 1);
    assert!(!pair.local_path.join("from nas").exists());
}

fn remove_tree(r: &mut dyn RemoteFs, path: &str) {
    for e in r.list_dir(path).unwrap() {
        let child = format!("{path}/{}", e.name);
        if e.meta.is_dir() {
            remove_tree(r, &child);
        } else {
            r.remove_file(&child).unwrap();
        }
    }
    r.remove_dir(path).unwrap();
}
