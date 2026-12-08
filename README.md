# NAS Folder Sync for COSMIC

Keep folders on your computer in sync with folders on a NAS, over **SMB** (Windows shares,
Samba, Synology/QNAP/TrueNAS…) or **NFS** (v3 and v4). No kernel mounts and no root:
the shares are accessed in userspace via libsmbclient and libnfs.

- **Offline sync**: every file in the NAS folder (and its sub-folders) is kept on this
  computer, and changes on either side are synced continuously both ways.
- **On-demand sync**: the whole NAS folder is visible on this computer, but a file is only
  downloaded when it is opened; downloaded copies not used for N days are removed again
  (read-only for now, see below).

## Requirements

**To build**

- Rust 1.85 or newer (`rustup` or your distribution's `rust`/`cargo`) and a C compiler
- [`just`](https://github.com/casey/just)
- `pkg-config`, `libxkbcommon`, `fontconfig`, `freetype`, `expat` (for libcosmic)
- `libsmbclient` (SMB) and `libnfs` **6.0 or newer** (NFS), with development headers

| Distribution        | Install command |
|---------------------|-----------------|
| Arch Linux          | `sudo pacman -S --needed base-devel rust just pkgconf libxkbcommon fontconfig freetype2 expat smbclient libnfs fuse3` |
| Fedora              | `sudo dnf install gcc rust cargo just pkgconf-pkg-config libxkbcommon-devel fontconfig-devel freetype-devel expat-devel libsmbclient-devel libnfs-devel fuse3-devel` |
| Debian / Ubuntu / Pop!_OS | `sudo apt install build-essential cargo just pkg-config libxkbcommon-dev libfontconfig-dev libfreetype-dev libexpat1-dev libsmbclient-dev libnfs-dev libfuse3-dev` |

`fuse3` (with `fusermount3`) is needed at run time for on-demand folders; `/dev/fuse` must
be available (it is on every desktop distribution).

> **NFS needs libnfs 6.0+.** Check with `pkg-config --modversion libnfs` (libnfs 6.x
> reports `16.x`, 7.x reports `17.x`). Older releases, such as Ubuntu/Pop!_OS 24.04
> (libnfs 5), are not supported for NFS yet; SMB works everywhere.

**To run**

- A COSMIC desktop (any Wayland desktop works, but the app follows COSMIC's look)
- A Secret Service keyring for SMB passwords: `oo7-daemon`, `gnome-keyring` or KeePassXC
  with Secret Service enabled
- `xdg-desktop-portal-cosmic` (or another portal) for the folder picker
- systemd user session (for the background service)

## Install

```sh
git clone https://github.com/rabol/cosmic-ext-nas-folder-sync.git
cd cosmic-ext-nas-folder-sync
just install
```

This builds a release version and installs, for the current user only (no root):

| File | Installed to |
|------|--------------|
| `nas-folder-syncd`, `cosmic-ext-nas-folder-sync` | `~/.local/bin` |
| desktop entry, icon | `~/.local/share/applications`, `~/.local/share/icons` |
| D-Bus activation file | `~/.local/share/dbus-1/services` |
| systemd user unit (enabled and started) | `~/.config/systemd/user/nas-folder-syncd.service` |

Make sure `~/.local/bin` is on your `PATH`.

Then open **NAS Folder Sync** from the app library:

1. **NAS shares → Add NAS share**: server (e.g. `192.168.1.10`), share name, user name and
   password; use **Test connection**. NFS: server and export path (`nas:2049` pins a port).
2. **Sync folders → Add sync folder**: pick the share, **Browse…** to the NAS folder, and
   choose the folder on this computer (default `~/NAS/<name>`; it is created for you).
   Do not choose a folder where the same share is already mounted.

**Update:** `git pull && just install`. **Remove:** `just uninstall` (settings in
`~/.config/nas-folder-sync` and sync state in `~/.local/share/nas-folder-sync` are kept;
delete them for a clean slate).

## Development

```sh
just run          # build the service and run the app; the app starts the service if needed
just run-daemon   # run the service in the foreground with debug logs
just test         # unit and engine tests
```

The service logs to the journal when installed: `journalctl --user -u nas-folder-syncd -f`.

## How syncing behaves

Each sync folder remembers what both sides looked like after the last sync (the
*baseline*). Every pass compares the local folder and the NAS folder against it:

| This computer | NAS        | Result                                   |
|---------------|------------|------------------------------------------|
| changed       | unchanged  | uploaded                                 |
| unchanged     | changed    | downloaded                               |
| changed       | changed    | **conflict**: you choose (see below)     |
| deleted       | unchanged  | deleted on the NAS                       |
| unchanged     | deleted    | moved to the trash locally (optional)    |
| edited        | deleted    | the edit wins and is synced back         |

- **Conflicts** are never resolved automatically. You get a notification, and the
  *Conflicts* page offers *Keep this computer's*, *Keep the NAS version* or *Keep both*
  (the local copy is renamed `name (conflict <host> <date>).ext` and both are synced).
  Files that changed on both sides but ended up identical are not conflicts.
- **Safe transfers**: files are written to a temporary `.nasync-tmp-*` file and renamed
  into place only after re-checking that neither side changed meanwhile. Modification
  times are preserved. Interrupting a sync at any point loses nothing.
- **Mass-delete guard**: a pass that would delete more than half of the tracked files
  (and at least 20) pauses and asks for confirmation. A missing local folder (unplugged
  drive) or NAS folder stops syncing instead of being treated as "everything deleted".
- **Change detection**: local changes are picked up immediately (inotify, 3 s debounce);
  the NAS is checked every minute by default (configurable globally and per folder).
  When the NAS is unreachable the service keeps retrying with backoff and catches up
  when it comes back.
- **Ignored by default**: `.DS_Store`, `._*`, `Thumbs.db`, `desktop.ini`, Office/LibreOffice
  lock files, `*.swp`, `*.part`, `*.crdownload`, `@eaDir`, `#recycle`, `$RECYCLE.BIN`,
  `.snapshot`, plus your own patterns per folder (`*.tmp`, `build/*`, …). Symlinks and
  special files are not synced.

## How on-demand folders behave

An on-demand folder shows the NAS folder in place of the local folder (a userspace FUSE
filesystem run by the service; no root needed). The local folder must be **empty** when
the folder is added.

- **Browsing downloads nothing**: names, sizes and dates come from the NAS and are
  remembered, so the folder can still be browsed when the NAS is unreachable.
- **Reading a file downloads the parts that are read**, in 1 MiB blocks, so a video starts
  playing at once and reading a picture's dimensions fetches only its first block. A
  file read to the end is kept whole. If the NAS has a newer version than the copy here,
  the newer one is fetched.
- **Offline**: completely downloaded files open as usual; opening a file that is not (or
  only partly) here fails ("Network is unreachable") and you get a notification. The service checks every
  15 seconds whether the NAS is back.
- **Retention**: downloaded copies that have not been opened for the configured number
  of days are removed (checked hourly); the files stay on the NAS and download again
  when opened. *Free up space* on the folder's card removes all downloaded copies now.
  Files that are open are never removed.
- **Read-only for now**: files cannot be created, changed or deleted in an on-demand
  folder yet. Writing back to the NAS (including edits made offline, uploaded later with
  a conflict if the NAS copy changed meanwhile) is the next stage.
- File managers make thumbnails of pictures they show, which reads (and so downloads)
  each picture the first time it is shown.

## Where things live

| What                       | Where                                               |
|----------------------------|-----------------------------------------------------|
| Settings (shares, folders) | `~/.config/nas-folder-sync/config.toml`             |
| Passwords                  | desktop keyring (Secret Service), never on disk     |
| Sync state, conflicts      | `~/.local/share/nas-folder-sync/state.sqlite3`      |
| Downloaded on-demand files | `~/.cache/nas-folder-sync/<folder id>/`             |
| Service logs               | `journalctl --user -u nas-folder-syncd`             |

## Layout

```
crates/core     nas-sync-core: config, keyring, SMB (pavao/libsmbclient) and NFS (libnfs FFI)
                backends, scanner, SQLite state, the sync engine, the on-demand
                filesystem (fuser), D-Bus contract
crates/daemon   nas-folder-syncd: one worker per sync folder, file watching, polling,
                reconnects, mounts, notifications; D-Bus service
                dev.rabol.nas-folder-sync.Daemon
crates/app      cosmic-ext-nas-folder-sync: the libcosmic app
res/            systemd user unit, D-Bus activation file, desktop entry, icon
```

The app edits `config.toml` and calls `Reload` on the service; the service reports status
and conflicts over D-Bus and emits `Changed` when anything changes.

### Testing against a real share

```sh
# NFS (host[:port]:/export); a port skips the portmapper
NAS_SYNC_TEST_NFS=nas.local:/volume1/scratch cargo test -p nas-sync-core --test live_share -- --nocapture
# SMB (host/share)
NAS_SYNC_TEST_SMB=nas.local/scratch NAS_SYNC_TEST_SMB_USER=me NAS_SYNC_TEST_SMB_PASS=… \
    cargo test -p nas-sync-core --test live_share -- --nocapture
```

The test works in a fresh `nas-sync-test-<uuid>` folder on the share and removes it.

## Known limitations / roadmap

- **On-demand folders are read-only** (stage 1). Next: writing back to the NAS with
  offline edits queued, "always keep on this computer" for chosen folders, and an
  optional cache size limit.
- Comparisons use whole-second modification times and sizes (SMB only reports seconds),
  so two edits to a file within the same second that keep its size identical are not
  detected until its next change.
- SMB is case-insensitive: two local files differing only in case collide on the NAS.
- NAS changes are found by polling (no SMB change notifications yet).
- One app window per launch (no single-instance yet); UI strings are English only.

## License

GPL-3.0-only. See [LICENSE](LICENSE).
