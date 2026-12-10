//! Scheduling class for the background pools.
//!
//! The face pass and the ingest pass run worker threads for as long as an hour
//! on a freshly added root. They should take only the cycles nothing else in
//! the app wants, so the UI thread stays responsive. [`set_idle_priority`]
//! moves the calling thread to `SCHED_IDLE`, which yields to any normal-class
//! thread in the same cgroup. That includes the UI thread.
//!
//! This does not change the app's fair share against other applications'
//! cgroups: a build running in another terminal still competes on equal terms
//! with the app as a whole.

/// Moves the calling thread to the idle scheduling class. On Linux a pid of 0
/// means the calling thread, not the whole process. If `SCHED_IDLE` is
/// refused, falls back to nice 19. On Windows the calling thread enters
/// background mode (`THREAD_MODE_BACKGROUND_BEGIN`, which also lowers its I/O
/// and memory priority), falling back to `THREAD_PRIORITY_IDLE` if that is
/// refused. A no-op on other targets.
pub fn set_idle_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: both calls take plain integers and a pointer to a stack value
    // that outlives the call; they affect only the calling thread.
    unsafe {
        let param = libc::sched_param { sched_priority: 0 };
        if libc::sched_setscheduler(0, libc::SCHED_IDLE, &param) == -1 {
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        }
    }
    #[cfg(windows)]
    // SAFETY: `GetCurrentThread` returns a pseudo-handle that is always valid for the calling thread,
    // and `SetThreadPriority` takes it with a plain integer.
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN, THREAD_PRIORITY_IDLE,
        };
        if SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) == 0 {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_IDLE);
        }
    }
}
