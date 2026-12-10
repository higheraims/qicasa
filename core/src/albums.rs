//! Album store -- one JSON per album under `<app_data_dir>/albums/<id>.json`.
//! Same discipline as `sidecar.rs`: atomic tmp+rename writes, unknown fields
//! preserved on read-modify-write.
//!
//! The DB `albums`/`album_files` tables (db.rs) are a pure mirror rebuilt
//! from this store at startup and updated after every write here -- this
//! module never talks to the DB.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AlbumPhoto {
    pub hash: String,
    pub path: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Album {
    pub qicasa_album: u32,
    pub id: String,
    pub name: String,
    pub created: String,
    pub updated: String,
    pub photos: Vec<AlbumPhoto>,
    /// Present only on albums created by a Picasa import; import keys on
    /// this, never on `name`, so a user rename survives re-import.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picasa_token: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Path of the album file for `id` within the albums dir.
pub fn album_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn tmp_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json.tmp"))
}

/// Read one album file at `path`. `Ok(None)` when the file does not exist.
pub fn load_one(path: &Path) -> std::io::Result<Option<Album>> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let album: Album = serde_json::from_slice(&bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(album))
}

/// Write `album` atomically (tmp file in the same directory, then rename).
pub fn save(dir: &Path, album: &Album) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(album)
        .map_err(std::io::Error::other)?;
    let tmp = tmp_path(dir, &album.id);
    std::fs::write(&tmp, &json)?;
    std::fs::rename(&tmp, album_path(dir, &album.id))?;
    Ok(())
}

/// Delete the album file for `id`. Not-found is not an error (already gone).
pub fn delete(dir: &Path, id: &str) -> std::io::Result<()> {
    match std::fs::remove_file(album_path(dir, id)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Create a new album with a fresh UUID v4 id and no photos, and write it.
pub fn create(dir: &Path, name: &str) -> std::io::Result<Album> {
    let now = now_rfc3339();
    let album = Album {
        qicasa_album: SCHEMA_VERSION,
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_owned(),
        created: now.clone(),
        updated: now,
        photos: Vec::new(),
        picasa_token: None,
        extra: BTreeMap::new(),
    };
    save(dir, &album)?;
    Ok(album)
}

/// Build a new album for Picasa import: same shape as `create`, but keyed to
/// `picasa_token` so a later import run finds it by token instead of
/// duplicating it, and with `created` taken from the caller (the album's
/// `[.album:]` section date, already converted to RFC 3339 UTC) when given,
/// falling back to "now" otherwise -- same fallback `create` uses for a
/// user-created album.
///
/// Unlike `create`, this does not write to disk: `import_root` resolves
/// every token for the whole root before deciding which albums actually
/// changed, and only those get saved.
pub fn new_from_picasa(name: &str, picasa_token: String, created: Option<String>) -> Album {
    let now = now_rfc3339();
    Album {
        qicasa_album: SCHEMA_VERSION,
        id: uuid::Uuid::new_v4().to_string(),
        name: name.to_owned(),
        created: created.unwrap_or_else(|| now.clone()),
        updated: now,
        photos: Vec::new(),
        picasa_token: Some(picasa_token),
        extra: BTreeMap::new(),
    }
}

/// Read every `<id>.json` in `dir`. A file that fails to parse is skipped
/// with a warning on stderr rather than aborting the load (the "never
/// silently dropped" rule is about photo entries within a valid album; a
/// whole corrupt album file degrades the same way a corrupt sidecar would --
/// this app has no fatal-on-one-bad-file paths). The corrupt file itself is
/// never rewritten; only `save` touches album files on disk.
pub fn load_all(dir: &Path) -> Vec<Album> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return out,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue; // skips *.json.tmp too (extension is "tmp")
        }
        match load_one(&path) {
            Ok(Some(album)) => out.push(album),
            Ok(None) => {}
            Err(e) => eprintln!("[albums] skipping unreadable album file {}: {e}", path.display()),
        }
    }
    out
}

/// Append `(hash, path)` entries not already present by hash (no-ops on a
/// duplicate hash) and bump `updated`.
///
/// Deferred: an already-member hash's `path` is NOT refreshed here. Full
/// opportunistic path refresh for existing members (updated opportunistically
/// when the indexer resolves the hash elsewhere") needs a hook into file
/// resolution/rescan that this slice does not add; only the path recorded at
/// add-time is stored today.
pub fn add_photos(album: &mut Album, entries: Vec<(String, String)>) {
    for (hash, path) in entries {
        if album.photos.iter().any(|p| p.hash == hash) {
            continue;
        }
        album.photos.push(AlbumPhoto { hash, path, extra: BTreeMap::new() });
    }
    album.updated = now_rfc3339();
}

/// Remove every photo whose hash is in `hashes` and bump `updated`.
pub fn remove_photos(album: &mut Album, hashes: &[String]) {
    album.photos.retain(|p| !hashes.contains(&p.hash));
    album.updated = now_rfc3339();
}

/// Rename the album and bump `updated`.
pub fn rename(album: &mut Album, name: &str) {
    album.name = name.to_owned();
    album.updated = now_rfc3339();
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn photo(hash: &str, path: &str) -> AlbumPhoto {
        AlbumPhoto { hash: hash.to_owned(), path: path.to_owned(), extra: BTreeMap::new() }
    }

    #[test]
    fn round_trip_preserves_unknown_fields() {
        let dir = TempDir::new().unwrap();

        let raw = serde_json::json!({
            "qicasa_album": 1,
            "id": "b1946ac9-2d54-4d4e-9a2c-1c2f0a3b4c5d",
            "name": "Summer 2019",
            "created": "2026-07-17T09:41:00Z",
            "updated": "2026-07-17T09:41:00Z",
            "future_top_level": "hello",
            "photos": [
                { "hash": "3c8ec487", "path": "/pics/a.jpg", "future_per_photo": 99 }
            ]
        });
        let path = album_path(dir.path(), "b1946ac9-2d54-4d4e-9a2c-1c2f0a3b4c5d");
        std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();

        let album = load_one(&path).unwrap().unwrap();
        assert_eq!(album.name, "Summer 2019");
        assert_eq!(
            album.extra.get("future_top_level").unwrap(),
            &serde_json::json!("hello")
        );
        assert_eq!(
            album.photos[0].extra.get("future_per_photo").unwrap(),
            &serde_json::json!(99)
        );

        save(dir.path(), &album).unwrap();
        let reloaded = load_one(&path).unwrap().unwrap();
        assert_eq!(
            reloaded.extra.get("future_top_level").unwrap(),
            &serde_json::json!("hello")
        );
        assert_eq!(
            reloaded.photos[0].extra.get("future_per_photo").unwrap(),
            &serde_json::json!(99)
        );
    }

    #[test]
    fn atomic_write_creates_final_file_not_tmp() {
        let dir = TempDir::new().unwrap();
        let album = create(dir.path(), "Trip").unwrap();

        assert!(album_path(dir.path(), &album.id).exists());
        assert!(!tmp_path(dir.path(), &album.id).exists());
    }

    #[test]
    fn duplicate_add_is_a_no_op() {
        let dir = TempDir::new().unwrap();
        let mut album = create(dir.path(), "Trip").unwrap();

        add_photos(&mut album, vec![("aaaa".to_owned(), "/pics/a.jpg".to_owned())]);
        assert_eq!(album.photos.len(), 1);

        // Same hash again, even with a different path -- no-op (membership,
        // not path, is what add_photos guards).
        add_photos(&mut album, vec![("aaaa".to_owned(), "/elsewhere/a.jpg".to_owned())]);
        assert_eq!(album.photos.len(), 1);
        assert_eq!(album.photos[0].path, "/pics/a.jpg");
    }

    #[test]
    fn delete_removes_the_json_file() {
        let dir = TempDir::new().unwrap();
        let album = create(dir.path(), "Trip").unwrap();
        let path = album_path(dir.path(), &album.id);
        assert!(path.exists());

        delete(dir.path(), &album.id).unwrap();
        assert!(!path.exists());

        // Deleting again (already gone) is not an error.
        delete(dir.path(), &album.id).unwrap();
    }

    #[test]
    fn missing_hash_entry_survives_load_save_cycle() {
        let dir = TempDir::new().unwrap();
        let mut album = create(dir.path(), "Trip").unwrap();
        album.photos.push(photo("deadbeef", "/offline/volume/b.jpg"));
        save(dir.path(), &album).unwrap();

        // A rename (or any mutation) round-trips through save/load; the
        // unresolvable hash is never dropped -- the "never silently dropped"
        // rule is about exactly this case (offline volume, renamed outside
        // the app, root not yet added).
        let mut reloaded = load_one(&album_path(dir.path(), &album.id)).unwrap().unwrap();
        rename(&mut reloaded, "Trip (renamed)");
        save(dir.path(), &reloaded).unwrap();

        let final_album = load_one(&album_path(dir.path(), &album.id)).unwrap().unwrap();
        assert_eq!(final_album.photos.len(), 1);
        assert_eq!(final_album.photos[0].hash, "deadbeef");
        assert_eq!(final_album.photos[0].path, "/offline/volume/b.jpg");
    }

    #[test]
    fn load_all_skips_corrupt_file_and_keeps_it_unmodified() {
        let dir = TempDir::new().unwrap();
        let good = create(dir.path(), "Good Album").unwrap();

        let corrupt_path = dir.path().join("not-an-album.json");
        std::fs::write(&corrupt_path, b"{ not json").unwrap();
        let corrupt_bytes_before = std::fs::read(&corrupt_path).unwrap();

        let loaded = load_all(dir.path());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, good.id);

        // The corrupt file is left exactly as it was -- load_all only reads.
        let corrupt_bytes_after = std::fs::read(&corrupt_path).unwrap();
        assert_eq!(corrupt_bytes_before, corrupt_bytes_after);
    }

    #[test]
    fn remove_photos_drops_only_named_hashes() {
        let dir = TempDir::new().unwrap();
        let mut album = create(dir.path(), "Trip").unwrap();
        add_photos(
            &mut album,
            vec![
                ("aaaa".to_owned(), "/pics/a.jpg".to_owned()),
                ("bbbb".to_owned(), "/pics/b.jpg".to_owned()),
            ],
        );

        remove_photos(&mut album, &["aaaa".to_owned()]);
        assert_eq!(album.photos.len(), 1);
        assert_eq!(album.photos[0].hash, "bbbb");
    }
}
