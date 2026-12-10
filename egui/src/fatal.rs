//! Failures before or instead of the window: printed to stderr, and on Windows also
//! shown in a message box, since a GUI-subsystem exe has no console to print to.

/// Report `msg` and end the process.
pub fn exit(msg: &str) -> ! {
    show(msg);
    std::process::exit(1);
}

/// Keep the default panic report on stderr. On Windows, a panic on the main thread
/// also gets a message box: it ends the app, and nothing else would tell the user why.
pub fn install_panic_hook() {
    #[cfg(windows)]
    {
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            default(info);
            if std::thread::current().name() == Some("main") {
                let location = info.location().map(|l| format!("\n\nAt {}:{}", l.file(), l.line())).unwrap_or_default();
                let payload = info
                    .payload()
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| info.payload().downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".to_owned());
                message_box(&format!("qicasa stopped unexpectedly:\n\n{payload}{location}"));
            }
        }));
    }
}

fn show(msg: &str) {
    eprintln!("{msg}");
    #[cfg(windows)]
    message_box(msg);
}

#[cfg(windows)]
fn message_box(msg: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let (text, caption) = (wide(msg), wide("qicasa"));
    // SAFETY: both strings are NUL-terminated UTF-16 and live past the call.
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONERROR);
    }
}
