//! Exclusion patterns.

use anyhow::Result;
use globset::{Glob, GlobSet, GlobSetBuilder};

/// Prefix of in-flight transfer files. Always ignored.
pub const TEMP_PREFIX: &str = ".nasync-tmp-";

/// Junk that should never be synced.
pub const DEFAULT_IGNORES: &[&str] = &[
    ".DS_Store",
    "._*",
    "Thumbs.db",
    "desktop.ini",
    "~$*",
    ".~lock.*#",
    "*.swp",
    "*.crdownload",
    "*.part",
    ".Trash-*",
    "@eaDir",
    "#recycle",
    "$RECYCLE.BIN",
    ".snapshot",
];

/// Matches against the entry's file name, and against its relative path for patterns
/// containing `/`.
pub struct Ignore {
    names: GlobSet,
    paths: GlobSet,
}

impl Ignore {
    pub fn new(extra: &[String]) -> Result<Self> {
        let mut names = GlobSetBuilder::new();
        let mut paths = GlobSetBuilder::new();
        names.add(Glob::new(&format!("{TEMP_PREFIX}*"))?);
        for pat in DEFAULT_IGNORES
            .iter()
            .copied()
            .chain(extra.iter().map(String::as_str))
        {
            let pat = pat.trim();
            if pat.is_empty() {
                continue;
            }
            if pat.contains('/') {
                paths.add(Glob::new(pat.trim_start_matches('/'))?);
            } else {
                names.add(Glob::new(pat)?);
            }
        }
        Ok(Self {
            names: names.build()?,
            paths: paths.build()?,
        })
    }

    /// `rel` is the `/`-separated path relative to the sync root.
    pub fn is_ignored(&self, rel: &str) -> bool {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        self.names.is_match(name) || self.paths.is_match(rel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches() {
        let ig = Ignore::new(&["build/*.o".into(), "*.bak".into()]).unwrap();
        assert!(ig.is_ignored("a/.DS_Store"));
        assert!(ig.is_ignored(".nasync-tmp-foo"));
        assert!(ig.is_ignored("x.bak"));
        assert!(ig.is_ignored("build/x.o"));
        assert!(!ig.is_ignored("src/x.o"));
        assert!(!ig.is_ignored("docs/report.odt"));
    }
}
