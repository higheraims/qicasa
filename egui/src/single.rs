//! One window per library: a second launch asks the first to raise itself.
//!
//! Unix: the running instance listens on `<data_dir>/qicasa.sock`. A new
//! process connects to it before opening the library, writes one line and
//! exits; the listener sets a flag the app reads each frame. A plain Unix
//! socket needs no extra crates and no session bus (a D-Bus name would need
//! zbus plumbing and does not work on a private test bus).
//!
//! Windows: the same protocol over a named pipe, `\\.\pipe\qicasa-<hash>`, where
//! the hash is taken from the data directory path so two libraries never share
//! a pipe. The listener creates the pipe once and keeps it for its lifetime, so
//! a client never finds a gap between connections; the client opens it as a
//! plain file.
//!
//! If another process holds the library lock, the
//! connect fails and the caller falls through to its "cannot open" message.
//!
//! Wayland: winit 0.30 only honours an xdg-activation token when a window is
//! created, and its `focus_window` does nothing, so the token the desktop
//! gives the launcher (`XDG_ACTIVATION_TOKEN`) cannot be used to raise an
//! existing window. It is not sent. The app asks for attention instead.

#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use eframe::egui;

#[cfg(unix)]
fn socket_path(data_dir: &Path) -> PathBuf {
    data_dir.join("qicasa.sock")
}

/// Tell a running instance to raise its window. True if one answered.
#[cfg(unix)]
pub fn notify_running(data_dir: &Path) -> bool {
    match UnixStream::connect(socket_path(data_dir)) {
        Ok(mut s) => s.write_all(b"raise\n").is_ok(),
        Err(_) => false,
    }
}

/// Listen for later launches. The caller holds the library lock, so any
/// socket file already there is left from a crash. The flag is set on each
/// request and the context is woken so the frame that reads it runs.
#[cfg(unix)]
pub fn listen(data_dir: &Path, ctx: egui::Context) -> Option<Arc<AtomicBool>> {
    let path = socket_path(data_dir);
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    let flag = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&flag);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut line = String::new();
            let _ = stream.read_to_string(&mut line);
            seen.store(true, Ordering::SeqCst);
            ctx.request_repaint();
        }
    });
    Some(flag)
}

/// The pipe name for a library: FNV-1a of the data directory path, so it is
/// stable across processes and differs between libraries.
#[cfg(windows)]
fn pipe_name(data_dir: &Path) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for c in data_dir.to_string_lossy().to_lowercase().encode_utf16() {
        for b in c.to_le_bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!(r"\\.\pipe\qicasa-{h:016x}")
}

/// Tell a running instance to raise its window. True if one answered.
#[cfg(windows)]
pub fn notify_running(data_dir: &Path) -> bool {
    use std::io::Write;
    match std::fs::OpenOptions::new().write(true).open(pipe_name(data_dir)) {
        Ok(mut f) => f.write_all(b"raise\n").is_ok(),
        Err(_) => false,
    }
}

/// Listen for later launches. The flag is set on each request and the context
/// is woken so the frame that reads it runs. None if the pipe cannot be made
/// (another process already owns the name).
#[cfg(windows)]
pub fn listen(data_dir: &Path, ctx: egui::Context) -> Option<Arc<AtomicBool>> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{ReadFile, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    let name: Vec<u16> = pipe_name(data_dir).encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `name` is NUL-terminated and outlives the call; a null security descriptor means defaults.
    let pipe = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            512,
            512,
            0,
            std::ptr::null(),
        )
    };
    if pipe == INVALID_HANDLE_VALUE {
        return None;
    }
    let pipe = pipe as usize; // raw handles are not Send; the thread owns this one for good
    let flag = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&flag);
    std::thread::spawn(move || {
        let pipe = pipe as windows_sys::Win32::Foundation::HANDLE;
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `pipe` is a valid server handle; the buffer and counts are live locals. A client that
            // connected before this call makes it fail with ERROR_PIPE_CONNECTED, which is also a connection.
            unsafe {
                ConnectNamedPipe(pipe, std::ptr::null_mut());
                let mut read = 0u32;
                ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, &mut read, std::ptr::null_mut());
                DisconnectNamedPipe(pipe);
            }
            seen.store(true, Ordering::SeqCst);
            ctx.request_repaint();
            // Keeps a pipe that keeps failing from spinning.
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
    Some(flag)
}

/// Raise and focus the window. `Focus` works on X11; on Wayland the compositor
/// decides, and the attention request is what reaches it.
pub fn raise(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Informational));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_launch_reaches_the_listener_and_no_listener_means_no_answer() {
        let dir = std::env::temp_dir().join(format!("qicasa-single-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!notify_running(&dir));
        let flag = listen(&dir, egui::Context::default()).unwrap();
        assert!(!flag.load(Ordering::SeqCst));
        assert!(notify_running(&dir));
        for _ in 0..50 {
            if flag.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(flag.load(Ordering::SeqCst));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
