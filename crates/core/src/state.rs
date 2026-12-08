//! Persistent sync state: the baseline (what both sides looked like after the last
//! successful sync of each path), unresolved conflicts and per-pair bookkeeping.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::remote::{Kind, Meta};

/// One path's state at the last successful sync. Local and remote metadata are stored
/// separately, so the two sides never need matching timestamps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Baseline {
    pub kind: Kind,
    pub local_size: u64,
    pub local_mtime: i64,
    pub remote_size: u64,
    pub remote_mtime: i64,
}

impl Baseline {
    pub fn new(local: Meta, remote: Meta) -> Self {
        Self {
            kind: local.kind,
            local_size: local.size,
            local_mtime: local.mtime,
            remote_size: remote.size,
            remote_mtime: remote.mtime,
        }
    }

    pub fn local(&self) -> Meta {
        Meta {
            kind: self.kind,
            size: self.local_size,
            mtime: self.local_mtime,
        }
    }

    pub fn remote(&self) -> Meta {
        Meta {
            kind: self.kind,
            size: self.remote_size,
            mtime: self.remote_mtime,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictKind {
    /// The file was changed on both sides since the last sync.
    BothModified,
    /// The file appeared on both sides with different contents.
    BothCreated,
    /// A file on one side, a folder on the other.
    TypeMismatch,
}

impl ConflictKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConflictKind::BothModified => "both-modified",
            ConflictKind::BothCreated => "both-created",
            ConflictKind::TypeMismatch => "type-mismatch",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "both-created" => ConflictKind::BothCreated,
            "type-mismatch" => ConflictKind::TypeMismatch,
            _ => ConflictKind::BothModified,
        }
    }

    pub fn describe(&self) -> &'static str {
        match self {
            ConflictKind::BothModified => "Changed on this computer and on the NAS",
            ConflictKind::BothCreated => "Created on both sides with different contents",
            ConflictKind::TypeMismatch => "A file on one side and a folder on the other",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Resolution {
    KeepLocal,
    KeepRemote,
    KeepBoth,
}

impl Resolution {
    pub fn as_str(&self) -> &'static str {
        match self {
            Resolution::KeepLocal => "keep-local",
            Resolution::KeepRemote => "keep-remote",
            Resolution::KeepBoth => "keep-both",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "keep-local" => Resolution::KeepLocal,
            "keep-remote" => Resolution::KeepRemote,
            "keep-both" => Resolution::KeepBoth,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub pair_id: Uuid,
    pub path: String,
    pub kind: ConflictKind,
    pub local: Option<Meta>,
    pub remote: Option<Meta>,
    pub detected_at: i64,
    /// Set once the user has chosen; applied on the next sync pass.
    pub resolution: Option<Resolution>,
}

/// A file of an on-demand pair that has been (partly) downloaded. `size`/`mtime` describe
/// the NAS version the copy was made from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedCopy {
    pub path: String,
    pub size: u64,
    pub mtime: i64,
    pub last_access: i64,
    /// `None` when the whole file is here; otherwise a bitmap of the
    /// [`crate::ondemand::BLOCK`]-sized blocks that are.
    pub blocks: Option<Vec<u8>>,
}

impl CachedCopy {
    pub fn is_complete(&self) -> bool {
        self.blocks.is_none()
    }

    /// Bytes stored on this computer.
    pub fn stored_bytes(&self) -> u64 {
        let Some(map) = &self.blocks else {
            return self.size;
        };
        let bs = crate::ondemand::BLOCK as u64;
        let n = self.size.div_ceil(bs);
        (0..n)
            .filter(|i| {
                map.get((i / 8) as usize)
                    .is_some_and(|b| b & (1 << (i % 8)) != 0)
            })
            .map(|i| bs.min(self.size - i * bs))
            .sum()
    }
}

#[derive(Debug, Clone, Default)]
pub struct PairInfo {
    pub last_sync: Option<i64>,
    pub last_error: Option<String>,
    pub allow_mass_delete: bool,
}

pub struct StateDb {
    conn: Connection,
}

fn kind_to_i(k: Kind) -> i64 {
    match k {
        Kind::File => 0,
        Kind::Dir => 1,
    }
}

fn kind_from_i(i: i64) -> Kind {
    if i == 1 { Kind::Dir } else { Kind::File }
}

fn meta_cols(m: Option<Meta>) -> (Option<i64>, Option<i64>, Option<i64>) {
    match m {
        Some(m) => (Some(kind_to_i(m.kind)), Some(m.size as i64), Some(m.mtime)),
        None => (None, None, None),
    }
}

fn meta_from(kind: Option<i64>, size: Option<i64>, mtime: Option<i64>) -> Option<Meta> {
    Some(Meta {
        kind: kind_from_i(kind?),
        size: size.unwrap_or(0) as u64,
        mtime: mtime.unwrap_or(0),
    })
}

impl StateDb {
    pub fn open_default() -> Result<Self> {
        Self::open(&crate::paths::state_db()?)
    }

    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS baseline (
                pair_id TEXT NOT NULL,
                path TEXT NOT NULL,
                kind INTEGER NOT NULL,
                local_size INTEGER NOT NULL,
                local_mtime INTEGER NOT NULL,
                remote_size INTEGER NOT NULL,
                remote_mtime INTEGER NOT NULL,
                PRIMARY KEY (pair_id, path)
            );
            CREATE TABLE IF NOT EXISTS conflicts (
                pair_id TEXT NOT NULL,
                path TEXT NOT NULL,
                kind TEXT NOT NULL,
                local_kind INTEGER, local_size INTEGER, local_mtime INTEGER,
                remote_kind INTEGER, remote_size INTEGER, remote_mtime INTEGER,
                detected_at INTEGER NOT NULL,
                resolution TEXT,
                PRIMARY KEY (pair_id, path)
            );
            CREATE TABLE IF NOT EXISTS od_entries (
                pair_id TEXT NOT NULL,
                parent TEXT NOT NULL,
                name TEXT NOT NULL,
                kind INTEGER NOT NULL,
                size INTEGER NOT NULL,
                mtime INTEGER NOT NULL,
                PRIMARY KEY (pair_id, parent, name)
            );
            CREATE TABLE IF NOT EXISTS od_cache (
                pair_id TEXT NOT NULL,
                path TEXT NOT NULL,
                size INTEGER NOT NULL,
                mtime INTEGER NOT NULL,
                last_access INTEGER NOT NULL,
                PRIMARY KEY (pair_id, path)
            );
            CREATE TABLE IF NOT EXISTS pair_info (
                pair_id TEXT PRIMARY KEY,
                last_sync INTEGER,
                last_error TEXT,
                allow_mass_delete INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        // Added after the first release of on-demand folders: partly downloaded files.
        let has_blocks = conn
            .prepare("SELECT 1 FROM pragma_table_info('od_cache') WHERE name = 'blocks'")?
            .exists([])?;
        if !has_blocks {
            conn.execute_batch("ALTER TABLE od_cache ADD COLUMN blocks BLOB")?;
        }
        Ok(Self { conn })
    }

    pub fn load_baseline(&self, pair: Uuid) -> Result<HashMap<String, Baseline>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT path, kind, local_size, local_mtime, remote_size, remote_mtime
             FROM baseline WHERE pair_id = ?1",
        )?;
        let rows = stmt.query_map(params![pair.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Baseline {
                    kind: kind_from_i(r.get(1)?),
                    local_size: r.get::<_, i64>(2)? as u64,
                    local_mtime: r.get(3)?,
                    remote_size: r.get::<_, i64>(4)? as u64,
                    remote_mtime: r.get(5)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn baseline_count(&self, pair: Uuid) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM baseline WHERE pair_id = ?1",
            params![pair.to_string()],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    pub fn set_baseline(&self, pair: Uuid, path: &str, b: Baseline) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO baseline
                 (pair_id, path, kind, local_size, local_mtime, remote_size, remote_mtime)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![
                pair.to_string(),
                path,
                kind_to_i(b.kind),
                b.local_size as i64,
                b.local_mtime,
                b.remote_size as i64,
                b.remote_mtime
            ])?;
        Ok(())
    }

    /// Forget a path and everything below it.
    pub fn remove_baseline(&self, pair: Uuid, path: &str) -> Result<()> {
        self.conn
            .prepare_cached(
                "DELETE FROM baseline WHERE pair_id = ?1
                 AND (path = ?2 OR substr(path, 1, length(?2) + 1) = ?2 || '/')",
            )?
            .execute(params![pair.to_string(), path])?;
        Ok(())
    }

    pub fn clear_pair(&self, pair: Uuid) -> Result<()> {
        let id = pair.to_string();
        self.conn
            .execute("DELETE FROM baseline WHERE pair_id = ?1", params![id])?;
        self.conn
            .execute("DELETE FROM conflicts WHERE pair_id = ?1", params![id])?;
        self.conn
            .execute("DELETE FROM pair_info WHERE pair_id = ?1", params![id])?;
        self.conn
            .execute("DELETE FROM od_entries WHERE pair_id = ?1", params![id])?;
        self.conn
            .execute("DELETE FROM od_cache WHERE pair_id = ?1", params![id])?;
        Ok(())
    }

    // ---- on-demand: remote listing cache ----------------------------------------------

    /// Every remembered remote entry of an on-demand pair: (parent, name, meta).
    pub fn od_entries(&self, pair: Uuid) -> Result<Vec<(String, String, Meta)>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT parent, name, kind, size, mtime FROM od_entries WHERE pair_id = ?1",
        )?;
        let rows = stmt.query_map(params![pair.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                Meta {
                    kind: kind_from_i(r.get(2)?),
                    size: r.get::<_, i64>(3)? as u64,
                    mtime: r.get(4)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Replace the remembered contents of folder `parent` (one level).
    pub fn od_set_dir(
        &mut self,
        pair: Uuid,
        parent: &str,
        children: &[(String, Meta)],
    ) -> Result<()> {
        let id = pair.to_string();
        self.transaction(|db| {
            db.conn
                .prepare_cached("DELETE FROM od_entries WHERE pair_id = ?1 AND parent = ?2")?
                .execute(params![id, parent])?;
            let mut ins = db.conn.prepare_cached(
                "INSERT OR REPLACE INTO od_entries (pair_id, parent, name, kind, size, mtime)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for (name, m) in children {
                ins.execute(params![
                    id,
                    parent,
                    name,
                    kind_to_i(m.kind),
                    m.size as i64,
                    m.mtime
                ])?;
            }
            Ok(())
        })
    }

    pub fn od_set_entry(&self, pair: Uuid, parent: &str, name: &str, m: Meta) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO od_entries (pair_id, parent, name, kind, size, mtime)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                pair.to_string(),
                parent,
                name,
                kind_to_i(m.kind),
                m.size as i64,
                m.mtime
            ])?;
        Ok(())
    }

    /// Forget an entry and, if it was a folder, everything below it.
    pub fn od_remove_entry(&self, pair: Uuid, parent: &str, name: &str) -> Result<()> {
        let path = if parent.is_empty() {
            name.to_string()
        } else {
            format!("{parent}/{name}")
        };
        self.conn.execute(
            "DELETE FROM od_entries WHERE pair_id = ?1 AND (
                (parent = ?2 AND name = ?3) OR parent = ?4
                OR substr(parent, 1, length(?4) + 1) = ?4 || '/')",
            params![pair.to_string(), parent, name, path],
        )?;
        Ok(())
    }

    // ---- on-demand: downloaded copies -------------------------------------------------

    pub fn od_cached(&self, pair: Uuid, path: &str) -> Result<Option<CachedCopy>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT size, mtime, last_access, blocks FROM od_cache
                 WHERE pair_id = ?1 AND path = ?2",
            )?
            .query_row(params![pair.to_string(), path], |r| {
                Ok(CachedCopy {
                    path: path.to_string(),
                    size: r.get::<_, i64>(0)? as u64,
                    mtime: r.get(1)?,
                    last_access: r.get(2)?,
                    blocks: r.get(3)?,
                })
            })
            .optional()?)
    }

    pub fn od_cached_all(&self, pair: Uuid) -> Result<Vec<CachedCopy>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT path, size, mtime, last_access, blocks FROM od_cache WHERE pair_id = ?1",
        )?;
        let rows = stmt.query_map(params![pair.to_string()], |r| {
            Ok(CachedCopy {
                path: r.get(0)?,
                size: r.get::<_, i64>(1)? as u64,
                mtime: r.get(2)?,
                last_access: r.get(3)?,
                blocks: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn od_set_cached(&self, pair: Uuid, c: &CachedCopy) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO od_cache (pair_id, path, size, mtime, last_access, blocks)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                pair.to_string(),
                c.path,
                c.size as i64,
                c.mtime,
                c.last_access,
                c.blocks
            ])?;
        Ok(())
    }

    /// Record which blocks of a partly downloaded file are here (`None`: all of them).
    pub fn od_set_blocks(&self, pair: Uuid, path: &str, blocks: Option<&[u8]>) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE od_cache SET blocks = ?3 WHERE pair_id = ?1 AND path = ?2")?
            .execute(params![pair.to_string(), path, blocks])?;
        Ok(())
    }

    pub fn od_touch(&self, pair: Uuid, path: &str, when: i64) -> Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE od_cache SET last_access = ?3 WHERE pair_id = ?1 AND path = ?2",
            )?
            .execute(params![pair.to_string(), path, when])?;
        Ok(())
    }

    pub fn od_uncache(&self, pair: Uuid, path: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM od_cache WHERE pair_id = ?1 AND path = ?2")?
            .execute(params![pair.to_string(), path])?;
        Ok(())
    }

    /// Run `f` in a transaction (much faster for bulk baseline updates).
    pub fn transaction<T>(&mut self, f: impl FnOnce(&StateDb) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN")?;
        match f(self) {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    // ---- conflicts -------------------------------------------------------------------

    /// Record a conflict; returns true if it is new.
    pub fn add_conflict(&self, c: &Conflict) -> Result<bool> {
        let exists: bool = self
            .conn
            .query_row(
                "SELECT 1 FROM conflicts WHERE pair_id = ?1 AND path = ?2",
                params![c.pair_id.to_string(), c.path],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        let (lk, ls, lm) = meta_cols(c.local);
        let (rk, rs, rm) = meta_cols(c.remote);
        if exists {
            // Keep detected_at and any chosen resolution; refresh the metadata.
            self.conn.execute(
                "UPDATE conflicts SET kind=?3, local_kind=?4, local_size=?5, local_mtime=?6,
                 remote_kind=?7, remote_size=?8, remote_mtime=?9
                 WHERE pair_id = ?1 AND path = ?2",
                params![
                    c.pair_id.to_string(),
                    c.path,
                    c.kind.as_str(),
                    lk,
                    ls,
                    lm,
                    rk,
                    rs,
                    rm
                ],
            )?;
        } else {
            self.conn.execute(
                "INSERT INTO conflicts (pair_id, path, kind, local_kind, local_size, local_mtime,
                 remote_kind, remote_size, remote_mtime, detected_at, resolution)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)",
                params![
                    c.pair_id.to_string(),
                    c.path,
                    c.kind.as_str(),
                    lk,
                    ls,
                    lm,
                    rk,
                    rs,
                    rm,
                    c.detected_at
                ],
            )?;
        }
        Ok(!exists)
    }

    pub fn conflicts(&self, pair: Option<Uuid>) -> Result<Vec<Conflict>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT pair_id, path, kind, local_kind, local_size, local_mtime,
                    remote_kind, remote_size, remote_mtime, detected_at, resolution
             FROM conflicts WHERE (?1 IS NULL OR pair_id = ?1) ORDER BY detected_at, path",
        )?;
        let rows = stmt.query_map(params![pair.map(|p| p.to_string())], |r| {
            let id: String = r.get(0)?;
            Ok(Conflict {
                pair_id: Uuid::parse_str(&id).unwrap_or_default(),
                path: r.get(1)?,
                kind: ConflictKind::parse(&r.get::<_, String>(2)?),
                local: meta_from(r.get(3)?, r.get(4)?, r.get(5)?),
                remote: meta_from(r.get(6)?, r.get(7)?, r.get(8)?),
                detected_at: r.get(9)?,
                resolution: r
                    .get::<_, Option<String>>(10)?
                    .as_deref()
                    .and_then(Resolution::parse),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_resolution(&self, pair: Uuid, path: &str, res: Resolution) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE conflicts SET resolution = ?3 WHERE pair_id = ?1 AND path = ?2",
            params![pair.to_string(), path, res.as_str()],
        )?;
        Ok(n > 0)
    }

    pub fn remove_conflict(&self, pair: Uuid, path: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM conflicts WHERE pair_id = ?1 AND path = ?2",
            params![pair.to_string(), path],
        )?;
        Ok(())
    }

    // ---- pair info -------------------------------------------------------------------

    pub fn pair_info(&self, pair: Uuid) -> Result<PairInfo> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_sync, last_error, allow_mass_delete FROM pair_info WHERE pair_id = ?1",
                params![pair.to_string()],
                |r| {
                    Ok(PairInfo {
                        last_sync: r.get(0)?,
                        last_error: r.get(1)?,
                        allow_mass_delete: r.get::<_, i64>(2)? != 0,
                    })
                },
            )
            .optional()?
            .unwrap_or_default())
    }

    pub fn set_pair_info(&self, pair: Uuid, info: &PairInfo) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO pair_info (pair_id, last_sync, last_error, allow_mass_delete)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                pair.to_string(),
                info.last_sync,
                info.last_error,
                info.allow_mass_delete as i64
            ],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_prefix_removal() {
        let db = StateDb::open_in_memory().unwrap();
        let p = Uuid::new_v4();
        let m = Meta {
            kind: Kind::File,
            size: 1,
            mtime: 1,
        };
        for path in ["a", "a/b", "a/b/c", "ab", "a b"] {
            db.set_baseline(p, path, Baseline::new(m, m)).unwrap();
        }
        db.remove_baseline(p, "a").unwrap();
        let mut left: Vec<_> = db.load_baseline(p).unwrap().into_keys().collect();
        left.sort();
        assert_eq!(left, vec!["a b", "ab"]);
    }

    #[test]
    fn conflicts_roundtrip() {
        let db = StateDb::open_in_memory().unwrap();
        let p = Uuid::new_v4();
        let c = Conflict {
            pair_id: p,
            path: "x.txt".into(),
            kind: ConflictKind::BothModified,
            local: Some(Meta {
                kind: Kind::File,
                size: 3,
                mtime: 10,
            }),
            remote: None,
            detected_at: 5,
            resolution: None,
        };
        assert!(db.add_conflict(&c).unwrap());
        assert!(!db.add_conflict(&c).unwrap());
        db.set_resolution(p, "x.txt", Resolution::KeepBoth).unwrap();
        let all = db.conflicts(Some(p)).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].resolution, Some(Resolution::KeepBoth));
        assert_eq!(all[0].remote, None);
    }
}
