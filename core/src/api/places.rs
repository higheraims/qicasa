//! Places-area operations: the Places collection, the tile-server settings,
//! place search and the per-file location. Distinct from the `crate::places`
//! tile server these call into.

use serde::Serialize;

use crate::state::AppState;
use crate::types::FileRow;
use crate::{db, geonames};

/// The Places collection's rows: nearest city and count.
pub fn list_places(state: &AppState) -> Result<Vec<db::PlaceCount>, String> {
    state.db.list_places().map_err(|e| e.to_string())
}

/// Files grouped under one `list_places` row.
pub fn list_files_in_place(state: &AppState, place: String) -> Result<Vec<FileRow>, String> {
    state.db.list_files_in_place(place).map_err(|e| e.to_string())
}

pub fn places_get_config(state: &AppState) -> Result<crate::places::PlacesConfig, String> {
    Ok(state.places.lock().unwrap().clone())
}

/// Saves the Places settings and applies them to the running tile server at
/// once.
pub fn places_set_config(
    state: &AppState,
    config: crate::places::PlacesConfig,
) -> Result<crate::places::PlacesConfig, String> {
    if !config.tile_url.contains("{z}") || !config.tile_url.contains("{x}") || !config.tile_url.contains("{y}") {
        return Err("tile URL must contain {z}, {x} and {y}".to_string());
    }
    crate::places::save_config(&state.places_config_path, &config).map_err(|e| format!("writing places config: {e}"))?;
    *state.places.lock().unwrap() = config.clone();
    Ok(config)
}

/// Search-and-pin: one Nominatim lookup per call, only while online tiles are
/// on; the error text is what the pane shows.
pub async fn places_search(state: &AppState, q: String) -> Result<Vec<crate::places::SearchHit>, String> {
    let config = state.places.lock().unwrap().clone();
    crate::places::search(&config, &q).await
}

#[derive(Debug, Clone, Serialize)]
pub struct TileCacheInfo {
    pub bytes: u64,
    pub files: u64,
}

pub fn tile_cache_info(state: &AppState) -> Result<TileCacheInfo, String> {
    let (bytes, files) = crate::places::cache_info(&state.cache_dir);
    Ok(TileCacheInfo { bytes, files })
}

pub fn clear_tile_cache(state: &AppState) -> Result<(), String> {
    crate::places::clear_cache(&state.cache_dir).map_err(|e| e.to_string())
}

/// Nearest town for a coordinate from the bundled GeoNames table: offline, no
/// consent needed. `None` when the table is absent on this build or nothing
/// lies within `geonames::MAX_KM`.
///
/// `async` so this runs on the async pool, not the main/UI thread.
pub fn place_name(lat: f64, lon: f64) -> Result<Option<geonames::PlaceName>, String> {
    Ok(geonames::nearest(lat, lon))
}

/// A photo's location as the grid and viewer see it. EXIF only, from the
/// `files.lat/lon` index the scan fills.
#[derive(Debug, Clone, Serialize)]
pub struct FileLocation {
    pub lat: f64,
    pub lon: f64,
    /// "user" / "picasa" (sidecar) or "exif" (the file).
    pub source: String,
    pub place: Option<geonames::PlaceName>,
}

/// `async` so this runs on the async pool, not the main/UI thread.
pub fn file_location(state: &AppState, file_id: i64) -> Result<Option<FileLocation>, String> {
    let loc = state.db.get_file_location(file_id).map_err(|e| e.to_string())?;
    Ok(loc.map(|(lat, lon, source)| FileLocation { lat, lon, source, place: geonames::nearest(lat, lon) }))
}
