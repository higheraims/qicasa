//! Map tiles as decode-pool jobs. Tiles come only from core's `places::serve_tile`, the
//! function behind `tiles://`, so its disk cache, its fetch policy and the user's places
//! settings decide everything; this app makes no network request of its own.

use std::sync::{Arc, OnceLock};

use qicasa_core::places;
use qicasa_core::reply::Reply;
use qicasa_core::AppState;

use crate::thumbs::{decode_bytes, tile_key, Job};

/// The runtime `serve_tile` runs on: its HTTP client keeps connections that must outlive one
/// call, so every worker shares this one rather than building its own.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("tokio runtime"))
}

/// Run a core future from a background thread.
pub fn block_on<F: std::future::Future>(f: F) -> F::Output {
    runtime().block_on(f)
}

/// The decode job for tile (`z`, `x`, `y`), `x` already wrapped into the level's range.
pub fn job(state: &Arc<AppState>, z: u8, x: u32, y: u32) -> Job {
    let state = Arc::clone(state);
    Job::fetch(
        tile_key(z, x, y),
        Arc::new(move || {
            let config = state.places.lock().unwrap().clone();
            match block_on(places::serve_tile(&state.cache_dir, &config, &format!("/{z}/{x}/{y}"))) {
                Reply::Image { bytes, .. } => decode_bytes(&bytes),
                Reply::Missing { .. } => None,
            }
        }),
    )
}
