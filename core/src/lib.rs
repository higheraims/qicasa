pub mod albums;
pub mod api;
pub mod contact_sheet;
pub mod db;
pub mod edits;
pub mod export;
pub mod faces;
pub mod geonames;
pub mod heic;
pub mod immich;
pub mod iptc;
pub mod picasa;
pub mod playback;
pub mod pathkey;
pub mod picasa_db3;
pub mod places;
pub mod raw_preview;
pub mod reply;
pub mod scan_rules;
pub mod scanner;
pub mod sched;
pub mod sfw;
pub mod sfw_arith;
pub mod sidecar;
pub mod state;
pub mod thumbnails;
pub mod types;
pub mod updates;
pub mod video;
pub mod watcher;

pub use state::AppState;

use std::path::Path;

use db::Db;

/// Ensure a file's SHA-1 hash is known, computing and persisting it if not.
///
/// Every sidecar entry must carry a hash: it is the key that re-associates a
/// renamed file with its metadata. `known_hash` is whatever the caller
/// already has on hand (e.g. `files.hash` from the DB, `None` if the quality
/// pass or `ensure_view` hasn't run yet); when it's `None` this reads the
/// file once, hashes it, and writes the result back to `files.hash` so later
/// callers see it as already known.
///
/// Shared by the sidecar write path (`set_rating`/`set_caption`) and the
/// Picasa importer (`picasa::import_root`), so the hashing logic lives in
/// exactly one place.
pub fn ensure_file_hash(
    db: &Db,
    file_id: i64,
    file_path: &Path,
    known_hash: Option<String>,
) -> Result<String, String> {
    if let Some(h) = known_hash {
        return Ok(h);
    }
    let hash = file_hash(file_path).map_err(|e| format!("cannot read {}: {e}", file_path.display()))?;
    db.set_file_hash(file_id, hash.clone())
        .map_err(|e| format!("DB error persisting hash: {e}"))?;
    Ok(hash)
}

/// The content hash of the file at `path`: SHA-1 of the whole file, or for a
/// video `video::partial_hash`, which reads only its two ends.
pub fn file_hash(path: &Path) -> std::io::Result<String> {
    if path.file_name().and_then(|n| n.to_str()).is_some_and(video::is_video_name) {
        return video::partial_hash(path);
    }
    use sha1::{Digest, Sha1};
    let bytes = std::fs::read(path)?;
    Ok(format!("{:x}", Sha1::digest(&bytes)))
}

/// Parse an RFC 3339 timestamp (as stored in album JSON) into Unix ms for
/// the DB mirror's `updated` column. An unparseable string (should not
/// happen for anything this app wrote) degrades to 0 rather than erroring --
/// the mirror is disposable cache, never the source of truth.
pub fn rfc3339_to_ms(s: &str) -> i64 {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .map(|dt| (dt.unix_timestamp_nanos() / 1_000_000) as i64)
        .unwrap_or(0)
}
