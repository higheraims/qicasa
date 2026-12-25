//! Show in File Manager. A file is selected in the user's file manager through
//! `org.freedesktop.FileManager1.ShowItems` on the session bus, which is the usual way
//! to reveal an item; a folder is opened with `xdg-open`. Both are run as child
//! processes (`dbus-send` and `xdg-open`), so this adds no crate. If the bus call
//! fails, the file's folder is opened instead.
//!
//! With `QICASA_EGUI_REVEAL_DRY` set the command is printed and not run, so a
//! test session never opens a window on a real desktop.
//!
//! On Windows a file is selected with `explorer /select,<path>` and a folder is
//! opened with `explorer <path>`. Explorer's exit code is unreliable (it is often
//! 1 on success), so it is never treated as a failure; only failing to start it is.
//!
//! On macOS a file is selected in Finder with `open -R <path>` and a folder is
//! opened with `open <path>`.

use std::path::Path;
use std::process::{Command, Stdio};

#[cfg(all(unix, not(target_os = "macos")))]
/// `file://` URI for an absolute path: everything but unreserved characters and `/` is %-encoded.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(all(unix, not(target_os = "macos")))]
/// The `dbus-send` arguments that ask the file manager to select `path`.
pub fn show_items_args(path: &Path) -> Vec<String> {
    vec![
        "--session".into(),
        "--print-reply".into(),
        "--dest=org.freedesktop.FileManager1".into(),
        "--type=method_call".into(),
        "/org/freedesktop/FileManager1".into(),
        "org.freedesktop.FileManager1.ShowItems".into(),
        format!("array:string:{}", file_uri(path)),
        "string:".into(),
    ]
}

fn dry() -> bool {
    std::env::var_os("QICASA_EGUI_REVEAL_DRY").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Run `program args`, true when it exits 0 (on Windows: when it ran at all,
/// since explorer's exit code means nothing). Output is dropped.
fn run(program: &str, args: &[String]) -> bool {
    if dry() {
        eprintln!("[egui] reveal (dry run): {program} {}", args.join(" "));
        return true;
    }
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| cfg!(windows) || s.success())
}

/// Select `path` in the file manager. Blocks until the command has run; call it off the UI thread.
#[cfg(windows)]
pub fn reveal_file(path: &Path) {
    // `/select,<path>` must be one argument; explorer rejects forward slashes there.
    let arg = format!("/select,{}", path.to_string_lossy().replace('/', "\\"));
    if !run("explorer", &[arg]) {
        eprintln!("[egui] could not start explorer for {}", path.display());
    }
}

/// Select `path` in Finder. Blocks until the command has run; call it off the UI thread.
#[cfg(target_os = "macos")]
pub fn reveal_file(path: &Path) {
    if !run("open", &["-R".to_owned(), path.to_string_lossy().into_owned()]) {
        eprintln!("[egui] Finder could not show {}", path.display());
    }
}

/// Select `path` in the file manager. Blocks until the command has run; call it off the UI thread.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn reveal_file(path: &Path) {
    if run("dbus-send", &show_items_args(path)) {
        return;
    }
    eprintln!("[egui] no file manager answered ShowItems, opening the folder instead");
    if let Some(parent) = path.parent() {
        open_folder(parent);
    }
}

/// Open a folder in the default file manager.
pub fn open_folder(path: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if !run(program, &[path.to_string_lossy().into_owned()]) {
        eprintln!("[egui] could not open {}", path.display());
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(unix, not(target_os = "macos")))]
    use super::*;

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn uris_encode_what_a_path_may_contain() {
        assert_eq!(file_uri(Path::new("/a/b c/d#1.jpg")), "file:///a/b%20c/d%231.jpg");
        assert_eq!(file_uri(Path::new("/x/\u{e9}.jpg")), "file:///x/%C3%A9.jpg");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn show_items_names_the_method_and_the_file() {
        let args = show_items_args(Path::new("/p/a.jpg"));
        assert!(args.contains(&"org.freedesktop.FileManager1.ShowItems".to_owned()));
        assert!(args.contains(&"array:string:file:///p/a.jpg".to_owned()));
        assert_eq!(args.last().map(String::as_str), Some("string:"));
    }
}
