//! Writes to people and faces: each runs on its own thread, then tells the library
//! that people changed so every view re-reads. The UI thread never waits on core.

use std::sync::Arc;

use qicasa_core::scanner::ScanEmitter;
use qicasa_core::AppState;

use crate::library::{EguiEmitter, Library};

/// Run `job` on a background thread. `done` runs on that thread with the result,
/// before `people_changed` goes out (a failed write may still have changed something).
pub fn spawn_core<T: Send + 'static>(
    lib: &Library,
    job: impl FnOnce(&AppState, &EguiEmitter) -> Result<T, String> + Send + 'static,
    done: impl FnOnce(&Result<T, String>) + Send + 'static,
) {
    let state: Arc<AppState> = lib.state();
    let emitter = lib.emitter();
    std::thread::spawn(move || {
        let result = job(&state, &emitter);
        if let Err(e) = &result {
            eprintln!("[egui] people write failed: {e}");
        }
        done(&result);
        emitter.emit_people_changed();
    });
}

/// `name_person`: rename, or merge into the person with that name.
pub fn rename(lib: &Library, person_id: i64, name: String) {
    spawn_core(lib, move |s, _| qicasa_core::api::faces::name_person(s, person_id, name).map(|_| ()), |_| {});
}

pub fn delete_person(lib: &Library, person_id: i64) {
    spawn_core(lib, move |s, e| qicasa_core::api::faces::delete_person(s, e, person_id).map(|_| ()), |_| {});
}

pub fn merge_people(lib: &Library, source: i64, target: i64) {
    spawn_core(lib, move |s, e| qicasa_core::api::faces::merge_people(s, e, source, target).map(|_| ()), |_| {});
}
