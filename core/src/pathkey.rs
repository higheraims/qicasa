//! Canonical string form ("key") of filesystem paths.
//!
//! Folder and root paths are stored in the DB and compared as `String`s, and
//! much of the code splits/joins/prefix-matches them on `/`. A key is the
//! path with a uniform `/` separator, so that logic is platform-independent:
//!
//! * Unix: the path exactly as `to_string_lossy` gives it.
//! * Windows: verbatim prefixes stripped and `\` replaced by `/`, e.g.
//!   `C:\photos\a` -> `C:/photos/a`, `\\server\share\x` -> `//server/share/x`.
//!
//! Windows filesystem APIs accept `/`, so `PathBuf::from(key)` keeps working
//! and `format!("{key}/{name}")` stays valid.

use std::borrow::Cow;
use std::path::{Component, Path, PathBuf};

/// Key for an OS path. See the module docs.
pub fn to_key(p: &Path) -> String {
    key_from_str(&p.to_string_lossy(), cfg!(windows))
}

/// Normalise an incoming path string (user input, dialog result, CLI arg).
pub fn normalize(s: &str) -> String {
    key_from_str(s, cfg!(windows))
}

/// Pure conversion behind [`to_key`]; `windows` selects Windows rules.
/// With `windows == false` the input is returned unchanged.
pub fn key_from_str(s: &str, windows: bool) -> String {
    if !windows {
        return s.to_owned();
    }
    let stripped: String = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        s.to_owned()
    };
    let mut key = stripped.replace('\\', "/");
    // Drive letters are case-insensitive; one spelling keeps `c:/x` and `C:/x`
    // from becoming two keys.
    let b = key.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_lowercase() && b[1] == b':' {
        key[..1].make_ascii_uppercase();
    }
    key
}

/// Key for a path that enters from outside the scan (dialog, API argument,
/// settings): like [`to_key`], but on Windows each existing component takes
/// the on-disk letter case, so it equals what a scan below it would store.
/// Symlinks, junctions and mapped drives are not resolved. On Unix this is
/// exactly [`to_key`]. Does filesystem reads: for entry points, not for
/// per-folder scan work (walkdir already yields on-disk case).
pub fn exact_key(p: &Path) -> String {
    to_key(&exact_case_path(p, cfg!(windows)))
}

/// Replace each existing component of `p` with its on-disk spelling when
/// `case_insensitive`; otherwise return `p` unchanged. A component matches
/// exactly first, else under `to_lowercase()`. From the first missing
/// component on, the rest is kept as given.
pub fn exact_case_path(p: &Path, case_insensitive: bool) -> PathBuf {
    if !case_insensitive {
        return p.to_path_buf();
    }
    let mut cur = PathBuf::new();
    let mut exists = true;
    for comp in p.components() {
        let Component::Normal(name) = comp else {
            cur.push(comp.as_os_str());
            continue;
        };
        if exists {
            if let Some(found) = on_disk_name(&cur, name) {
                cur.push(found);
                continue;
            }
            exists = false;
        }
        cur.push(name);
    }
    cur
}

fn on_disk_name(dir: &Path, name: &std::ffi::OsStr) -> Option<std::ffi::OsString> {
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    let want = name.to_string_lossy().to_lowercase();
    let mut folded: Option<std::ffi::OsString> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let got = entry.file_name();
        if got == name {
            return Some(got);
        }
        if folded.is_none() && got.to_string_lossy().to_lowercase() == want {
            folded = Some(got);
        }
    }
    folded
}

/// Comparison form of a key or name: lowercase on Windows, unchanged on
/// Unix. For matching external strings against keys when the path cannot be
/// canonicalised with [`exact_key`] (it need not exist on disk).
pub fn fold(s: &str) -> Cow<'_, str> {
    fold_with(s, cfg!(windows))
}

/// Pure form of [`fold`]; `windows` selects Windows rules.
pub fn fold_with(s: &str, windows: bool) -> Cow<'_, str> {
    if windows {
        Cow::Owned(s.to_lowercase())
    } else {
        Cow::Borrowed(s)
    }
}

/// Strip trailing `/` from a key without destroying a root: `/` stays `/`,
/// `C:/` stays `C:/` (`C:` alone means "current dir on drive C"),
/// `//server/share/` becomes `//server/share`.
pub fn trim_key(s: &str) -> &str {
    let t = s.trim_end_matches('/');
    if t.is_empty() {
        // All slashes (or empty): "/" for a root, "" stays "".
        return if s.is_empty() { s } else { &s[..1] };
    }
    if is_drive(t) {
        // "C:" + the slash that was trimmed.
        return &s[..t.len() + 1.min(s.len() - t.len())];
    }
    t
}

/// Form of a folder key to bind as a subtree-match prefix in SQL, where the
/// queries compare `path = prefix OR path starts with prefix || '/'`. A root
/// key must lose its trailing separator for that to hold: `C:/` -> `C:`
/// (matches `C:/` and `C:/x`), `/` -> `` (matches every absolute path).
pub fn sql_prefix(s: &str) -> &str {
    s.trim_end_matches('/')
}

fn is_drive(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// True when the (trimmed) key is a filesystem root: `/`, `C:/` or `C:`.
pub fn is_root_key(s: &str) -> bool {
    let t = s.trim_end_matches('/');
    t.is_empty() && !s.is_empty() || is_drive(t)
}

/// Join a directory key and a child name without doubling the separator
/// (`C:/` + `a` -> `C:/a`, `/p` + `a` -> `/p/a`).
pub fn join_key(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Last path component of a key for display. A root yields something
/// sensible: `/` -> `/`, `C:/` -> `C:`, `//server/share` -> `share`.
pub fn key_name(s: &str) -> &str {
    let t = trim_key(s);
    if t == "/" {
        return t;
    }
    if is_drive(t.trim_end_matches('/')) {
        return t.trim_end_matches('/');
    }
    t.rsplit('/').next().unwrap_or(t)
}

/// Parent directory key, or `None` for a root. `C:/a` -> `C:/`,
/// `/a` -> `/`, `//server/share/x` -> `//server/share`.
pub fn key_parent(s: &str) -> Option<&str> {
    let t = trim_key(s);
    if is_root_key(t) {
        return None;
    }
    // UNC share root has no parent.
    if let Some(rest) = t.strip_prefix("//") {
        if rest.matches('/').count() <= 1 && !rest.starts_with('/') {
            return None;
        }
    }
    let i = t.rfind('/')?;
    let head = &t[..i];
    if head.is_empty() {
        Some("/")
    } else if is_drive(head) {
        Some(&t[..i + 1])
    } else {
        Some(head)
    }
}

/// If `path` is strictly inside `root` (or equal), the remainder without a
/// leading `/` (empty when equal). Respects component boundaries and works
/// for roots like `/`, `C:/` and `//server/share`.
pub fn strip_root<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let r = trim_key(root);
    let rest = path.strip_prefix(r)?;
    if rest.is_empty() {
        return Some("");
    }
    if r.ends_with('/') {
        return Some(rest.trim_start_matches('/'));
    }
    rest.strip_prefix('/').map(|x| x.trim_start_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_unchanged() {
        assert_eq!(key_from_str("/a/b", false), "/a/b");
        assert_eq!(key_from_str(r"/a\b", false), r"/a\b");
        assert_eq!(key_from_str("/a/b/", false), "/a/b/");
    }

    #[test]
    fn windows_conversion() {
        assert_eq!(key_from_str(r"C:\photos\a", true), "C:/photos/a");
        assert_eq!(key_from_str(r"C:\", true), "C:/");
        assert_eq!(key_from_str(r"C:/photos\a", true), "C:/photos/a");
        assert_eq!(key_from_str(r"\\?\C:\x", true), "C:/x");
        assert_eq!(key_from_str(r"\\?\UNC\server\share\x", true), "//server/share/x");
        assert_eq!(key_from_str(r"\\server\share\x", true), "//server/share/x");
        assert_eq!(key_from_str(r"\\server\share\", true), "//server/share/");
    }

    #[test]
    fn windows_drive_letter_uppercased() {
        assert_eq!(key_from_str(r"c:\photos", true), "C:/photos");
        assert_eq!(key_from_str("c:/x", true), "C:/x");
        assert_eq!(key_from_str(r"\\?\c:\x", true), "C:/x");
        assert_eq!(key_from_str("c:/x", false), "c:/x");
        assert_eq!(key_from_str("//server/c:/x", true), "//server/c:/x");
    }

    #[test]
    fn exact_case_path_uses_on_disk_spelling() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Canonical, so a temp dir given as an 8.3 short name (RUNNER~1) is spelled the
        // way the directory listing spells it.
        let base = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(base.join("Photos/Sub")).unwrap();
        let input = base.join("photos/SUB");
        assert_eq!(exact_case_path(&input, true), base.join("Photos/Sub"));
        assert_eq!(exact_case_path(&input, false), input);
        // Missing components keep their given case.
        let missing = base.join("PHOTOS/sub/New/Dir");
        assert_eq!(exact_case_path(&missing, true), base.join("Photos/Sub/New/Dir"));
        let gone = base.join("Other/sub");
        assert_eq!(exact_case_path(&gone, true), gone);
        let part = base.join("Photos/SUB/New");
        assert_eq!(exact_case_path(&part, true), base.join("Photos/Sub/New"));
    }

    #[test]
    fn fold_by_platform() {
        assert_eq!(fold_with("C:/Photos/A.JPG", true), "c:/photos/a.jpg");
        assert_eq!(fold_with("/Photos/A.JPG", false), "/Photos/A.JPG");
        assert!(matches!(fold_with("/A", false), Cow::Borrowed(_)));
    }

    #[test]
    fn trim() {
        assert_eq!(trim_key("/"), "/");
        assert_eq!(trim_key("//"), "/");
        assert_eq!(trim_key(""), "");
        assert_eq!(trim_key("/a/b/"), "/a/b");
        assert_eq!(trim_key("/a/b"), "/a/b");
        assert_eq!(trim_key("C:/"), "C:/");
        assert_eq!(trim_key("C:"), "C:");
        assert_eq!(trim_key("C:///"), "C:/");
        assert_eq!(trim_key("C:/a/"), "C:/a");
        assert_eq!(trim_key("//server/share/"), "//server/share");
        assert_eq!(trim_key("//server/share"), "//server/share");
    }

    #[test]
    fn sql_prefixes() {
        assert_eq!(sql_prefix("C:/"), "C:");
        assert_eq!(sql_prefix("/"), "");
        assert_eq!(sql_prefix("/a/b/"), "/a/b");
        assert_eq!(sql_prefix("//s/sh/"), "//s/sh");
    }

    #[test]
    fn roots() {
        assert!(is_root_key("/"));
        assert!(is_root_key("C:/"));
        assert!(is_root_key("C:"));
        assert!(!is_root_key("C:/a"));
        assert!(!is_root_key("/a"));
        assert!(!is_root_key(""));
    }

    #[test]
    fn join() {
        assert_eq!(join_key("C:/", "a"), "C:/a");
        assert_eq!(join_key("/", "a"), "/a");
        assert_eq!(join_key("/p", "a"), "/p/a");
        assert_eq!(join_key("//s/sh", "a"), "//s/sh/a");
    }

    #[test]
    fn names() {
        assert_eq!(key_name("/a/b"), "b");
        assert_eq!(key_name("/a/b/"), "b");
        assert_eq!(key_name("/"), "/");
        assert_eq!(key_name("C:/"), "C:");
        assert_eq!(key_name("C:/photos"), "photos");
        assert_eq!(key_name("//server/share"), "share");
    }

    #[test]
    fn parents() {
        assert_eq!(key_parent("/a/b"), Some("/a"));
        assert_eq!(key_parent("/a"), Some("/"));
        assert_eq!(key_parent("/"), None);
        assert_eq!(key_parent("C:/a"), Some("C:/"));
        assert_eq!(key_parent("C:/a/b"), Some("C:/a"));
        assert_eq!(key_parent("C:/"), None);
        assert_eq!(key_parent("//server/share/x"), Some("//server/share"));
        assert_eq!(key_parent("//server/share"), None);
    }

    #[test]
    fn strip() {
        assert_eq!(strip_root("/a/b/c", "/a/b"), Some("c"));
        assert_eq!(strip_root("/a/b", "/a/b/"), Some(""));
        assert_eq!(strip_root("/a/bc", "/a/b"), None);
        assert_eq!(strip_root("/a", "/"), Some("a"));
        assert_eq!(strip_root("C:/x/y", "C:/"), Some("x/y"));
        assert_eq!(strip_root("C:/", "C:/"), Some(""));
        assert_eq!(strip_root("D:/x", "C:/"), None);
        assert_eq!(strip_root("//s/sh/x", "//s/sh"), Some("x"));
        assert_eq!(strip_root("//s/shx/x", "//s/sh"), None);
    }
}
