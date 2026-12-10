//! Persisted ignore list (`<app_data_dir>/scan_rules.json`).
//!
//! Deliberately not in SQLite: a schema bump wipes the DB and salvages only
//! the `roots` rows (`salvage_roots`, db.rs:788). Which folders the user
//! chose to leave alone must not live anywhere that gets wiped on a version
//! bump.
//!
//! `load`/`save` follow the same discipline as `immich.rs`: `load` returns
//! `Ok(None)` when the file does not exist yet, and `save` writes a temp
//! file in the same directory before renaming over the target, so a crash
//! mid-write can never leave a half-written `scan_rules.json`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Current on-disk shape. Nothing has needed migrating yet; `version` is
/// carried so a future change has somewhere to hang a compatibility check.
pub const CURRENT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ScanRules {
    pub version: u32,
    /// Absolute paths of ignored folders. A folder counts as ignored when
    /// its own path or any ancestor's path appears here (`is_ignored`).
    pub ignored: Vec<String>,
    /// Absolute paths of folders the face pass skips, matched the same way as
    /// `ignored`. Absent in files written before it, which load as an empty
    /// list.
    #[serde(default)]
    pub no_faces: Vec<String>,
}

impl ScanRules {
    /// Build the on-disk shape from the live sets, paths sorted so two saves
    /// of the same sets produce the same file rather than HashSet order.
    pub fn from_sets(ignored: &HashSet<PathBuf>, no_faces: &HashSet<PathBuf>) -> Self {
        Self { version: CURRENT_VERSION, ignored: sorted(ignored), no_faces: sorted(no_faces) }
    }
}

fn sorted(set: &HashSet<PathBuf>) -> Vec<String> {
    let mut paths: Vec<String> = set.iter().map(|p| p.display().to_string()).collect();
    paths.sort();
    paths
}

/// Read `scan_rules.json` at `path`. `Ok(None)` means the file does not
/// exist yet -- no folders ignored, not an error.
pub fn load(path: &Path) -> std::io::Result<Option<ScanRules>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let rules: ScanRules = serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(rules))
}

/// Write `rules` atomically: tmp file in the same directory, then rename
/// (same discipline as `immich::save`).
pub fn save(path: &Path, rules: &ScanRules) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(rules)
        .map_err(std::io::Error::other)?;
    let mut tmp = path.to_path_buf();
    tmp.set_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// True when `path` is ignored: it is itself in `ignored`, or it sits under
/// a folder that is.
///
/// Checked component-wise with `Path::starts_with`, not a string prefix --
/// `/a/photos-old` must not count as inside `/a/photos` just because the
/// string happens to start that way.
pub fn is_ignored(path: &Path, ignored: &HashSet<PathBuf>) -> bool {
    ignored.iter().any(|ig| path.starts_with(ig))
}

/// Drop an ignored entry that names a watched root's own path (the known gap:
/// `set_folder_ignored` refuses to write one, but a hand-edited
/// `scan_rules.json` can still carry one, and nothing checked it at load
/// time). Called once at startup in `lib.rs`, before the ignore set is shared
/// with any scan or watcher.
///
/// A root here means "currently in the `roots` table", online or not -- an
/// offline root is still watched, so an entry under it is kept, same as any
/// other entry under a root. An entry under no root at all is also kept: the
/// root may come back, and a stale entry costs nothing since no scan ever
/// reaches that path.
///
/// Returns the entries to honour and the entries dropped, the latter sorted
/// so a caller logging them gets a stable order.
pub fn validated(
    ignored: HashSet<PathBuf>,
    root_paths: &[PathBuf],
) -> (HashSet<PathBuf>, Vec<PathBuf>) {
    let mut kept = HashSet::new();
    let mut dropped = Vec::new();
    for path in ignored {
        if root_paths.contains(&path) {
            dropped.push(path);
        } else {
            kept.insert(path);
        }
    }
    dropped.sort();
    (kept, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // ── rules file round-trip ────────────────────────────────────────────

    #[test]
    fn missing_file_is_ok_none() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("scan_rules.json");
        assert_eq!(load(&path).unwrap(), None);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("scan_rules.json");
        let rules = ScanRules {
            version: CURRENT_VERSION,
            ignored: vec!["/mnt/photos/private".to_string()],
            no_faces: vec!["/mnt/photos/stock".to_string()],
        };
        save(&path, &rules).unwrap();
        assert_eq!(load(&path).unwrap().unwrap(), rules);
    }

    #[test]
    fn atomic_write_leaves_no_tmp_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("scan_rules.json");
        save(&path, &ScanRules { version: CURRENT_VERSION, ignored: vec![], no_faces: vec![] }).unwrap();

        assert!(path.exists());
        assert!(!dir.path().join("scan_rules.json.tmp").exists());
    }

    /// A file written before `no_faces` existed still loads.
    #[test]
    fn file_without_no_faces_loads_as_empty() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("scan_rules.json");
        std::fs::write(&path, r#"{"version":1,"ignored":["/a/private"]}"#).unwrap();
        let rules = load(&path).unwrap().unwrap();
        assert_eq!(rules.ignored, vec!["/a/private".to_string()]);
        assert!(rules.no_faces.is_empty());
    }

    // ── is_ignored ────────────────────────────────────────────────────────

    #[test]
    fn is_ignored_exact_match() {
        let mut set = HashSet::new();
        set.insert(PathBuf::from("/a/photos"));
        assert!(is_ignored(Path::new("/a/photos"), &set));
    }

    #[test]
    fn is_ignored_nested_child() {
        let mut set = HashSet::new();
        set.insert(PathBuf::from("/a/photos"));
        assert!(is_ignored(Path::new("/a/photos/2024/trip"), &set));
    }

    /// The trap: `"/a/photos-old".starts_with("/a/photos")` is true as a
    /// string comparison but `/a/photos-old` is not inside `/a/photos` --
    /// they are siblings. `Path::starts_with` compares components, so it
    /// gets this right where a string prefix check would not.
    #[test]
    fn is_ignored_sibling_with_shared_prefix_is_not_ignored() {
        let mut set = HashSet::new();
        set.insert(PathBuf::from("/a/photos"));
        assert!(!is_ignored(Path::new("/a/photos-old"), &set));
    }

    #[test]
    fn is_ignored_unrelated_path_is_not_ignored() {
        let mut set = HashSet::new();
        set.insert(PathBuf::from("/a/photos"));
        assert!(!is_ignored(Path::new("/b/other"), &set));
    }

    // ── validated ────────────────────────────────────────────────────────

    #[test]
    fn validated_drops_a_roots_own_path() {
        let mut ignored = HashSet::new();
        ignored.insert(PathBuf::from("/a/root"));
        let roots = vec![PathBuf::from("/a/root")];

        let (kept, dropped) = validated(ignored, &roots);

        assert!(kept.is_empty());
        assert_eq!(dropped, vec![PathBuf::from("/a/root")]);
    }

    /// An offline root is still a watched root, so an entry under it is kept
    /// like any other entry under a root.
    #[test]
    fn validated_keeps_an_entry_under_a_root() {
        let mut ignored = HashSet::new();
        ignored.insert(PathBuf::from("/a/root/private"));
        let roots = vec![PathBuf::from("/a/root")];

        let (kept, dropped) = validated(ignored, &roots);

        assert!(dropped.is_empty());
        assert!(kept.contains(Path::new("/a/root/private")));
    }

    /// A root the user removed, or has not added yet, may come back; the
    /// entry costs nothing to keep since no scan reaches it in the meantime.
    #[test]
    fn validated_keeps_an_entry_under_no_root() {
        let mut ignored = HashSet::new();
        ignored.insert(PathBuf::from("/b/orphaned"));
        let roots = vec![PathBuf::from("/a/root")];

        let (kept, dropped) = validated(ignored, &roots);

        assert!(dropped.is_empty());
        assert!(kept.contains(Path::new("/b/orphaned")));
    }

    #[test]
    fn validated_drop_list_is_sorted() {
        let mut ignored = HashSet::new();
        ignored.insert(PathBuf::from("/b/root"));
        ignored.insert(PathBuf::from("/a/root"));
        let roots = vec![PathBuf::from("/a/root"), PathBuf::from("/b/root")];

        let (_, dropped) = validated(ignored, &roots);

        assert_eq!(dropped, vec![PathBuf::from("/a/root"), PathBuf::from("/b/root")]);
    }
}
