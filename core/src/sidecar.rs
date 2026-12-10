use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::edits::EditOp;

pub const SIDECAR_FILENAME: &str = ".qicasa.json";
pub const SIDECAR_TMP: &str = ".qicasa.json.tmp";
const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidecarFile {
    pub qicasa_sidecar: u32,
    // Folder-level metadata. Mirrors Picasa's `.picasa.ini` `[Picasa]` section
    // (name, date, description). Placed ahead of `files` so it serialises near
    // the top of the JSON, next to `qicasa_sidecar`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<FolderMeta>,
    pub files: BTreeMap<String, SidecarEntry>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl SidecarFile {
    pub fn new() -> Self {
        Self {
            qicasa_sidecar: SCHEMA_VERSION,
            folder: None,
            files: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }
}

impl Default for SidecarFile {
    fn default() -> Self {
        Self::new()
    }
}

/// Folder-level override: a top-level `folder` object in `.qicasa.json`, the
/// sidecar's equivalent of Picasa's `[Picasa]` section in `.picasa.ini`.
/// Absent unless the user (or the Picasa importer) has set something.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct FolderMeta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Calendar date, `YYYY-MM-DD`. A folder date is a day, as in Picasa's
    /// folder header; no time zone is carried.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Picasa's Folder > Hide: the folder-level counterpart of a file entry's
    /// `hidden`. Absent unless true, so older sidecars load as not hidden and
    /// an unhidden folder writes no key.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl FolderMeta {
    /// True if this carries no folder metadata at all -- the state that
    /// should be written as an absent `folder` key rather than `{}`.
    pub fn is_empty(&self) -> bool {
        self.name.is_none() && self.date.is_none() && self.description.is_none() && !self.hidden && self.extra.is_empty()
    }
}

/// Trim, drop empties, keep the first spelling of each tag (case-insensitive).
pub fn normalize_tags<'a>(tags: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in tags {
        let t = t.trim();
        if !t.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            out.push(t.to_owned());
        }
    }
    out
}

/// Parse `YYYY-MM-DD HH:MM:SS` (or EXIF's `YYYY:MM:DD HH:MM:SS`) into Unix ms,
/// assuming UTC exactly as the scanner reads EXIF DateTimeOriginal, so a
/// sidecar `taken` sorts against camera dates on equal terms.
pub fn datetime_to_ms(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() != 19 || !s.is_char_boundary(19) {
        return None;
    }
    let b = s.as_bytes();
    let sep_ok = |i: usize| b[i] == b'-' || b[i] == b':';
    if !(sep_ok(4) && sep_ok(7) && b[10] == b' ' && b[13] == b':' && b[16] == b':') {
        return None;
    }
    let year: i32 = s[0..4].parse().ok()?;
    let month: u8 = s[5..7].parse().ok()?;
    let day: u8 = s[8..10].parse().ok()?;
    let hour: u8 = s[11..13].parse().ok()?;
    let min: u8 = s[14..16].parse().ok()?;
    let sec: u8 = s[17..19].parse().ok()?;
    let month = time::Month::try_from(month).ok()?;
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    let t = time::Time::from_hms(hour, min, sec).ok()?;
    Some(time::PrimitiveDateTime::new(date, t).assume_utc().unix_timestamp() * 1000)
}

/// Parse a `YYYY-MM-DD` calendar date into Unix ms at midnight UTC. `None`
/// for anything that isn't exactly that shape (wrong separator, wrong field
/// order, out-of-range month/day).
pub fn date_to_ms(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u8 = parts.next()?.parse().ok()?;
    let day: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None; // trailing junk after the third field
    }
    let month = time::Month::try_from(month).ok()?;
    let date = time::Date::from_calendar_date(year, month, day).ok()?;
    let dt = date.midnight().assume_utc();
    Some(dt.unix_timestamp() * 1000)
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SidecarEntry {
    pub hash: String,
    // `default` matters here, not just `skip_serializing_if`: an entry with a
    // caption but no rating (e.g. an import writes one before the other) omits
    // `rating` on write, and without `default` that omission fails to parse
    // back on the next load: `Option<T>` fields get an implicit default from
    // serde, but a bare `u8` does not.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub rating: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    // Picasa's Hide: the photo stays on disk and in the DB but is left out of
    // every view unless "Hidden Pictures" is on. Durable here; the reconcile
    // mirrors it into `files.hidden`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    // Picasa's Adjust Date and Time: the date this photo was taken, replacing
    // the file's EXIF date in every view and sort. The original is never
    // touched. `YYYY-MM-DD HH:MM:SS`, no zone, read exactly like an EXIF
    // DateTimeOriginal (`datetime_to_ms`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taken: Option<String>,
    // Picasa's Tags: free-text keywords the user added here. Keywords already
    // inside the file (IPTC / XMP) are read at scan time and shown beside
    // these, never copied in. Empty-means-absent like `faces`.
    #[serde(default, skip_serializing_if = "is_empty_tags")]
    pub tags: Option<Vec<String>>,
    // Where the photo was taken, as the user placed it: wins over the file's
    // EXIF GPS everywhere, is never written into the file, and removing it
    // reveals the EXIF value again. `source` records who set it ("user", or
    // "picasa" for an imported `geotag=`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    // Ordered edit-op list. `skip_serializing_if` covers both `None` and
    // `Some(vec![])` so clearing the last edit removes the field entirely;
    // entries collapse back to the pre-edit-log shape.
    #[serde(default, skip_serializing_if = "is_empty_edits")]
    pub edits: Option<Vec<EditOp>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
    // Set when a reconcile first finds this entry's file absent; cleared when
    // the file is seen again. Not part of `is_default_meta` -- an entry with
    // only `hash` and `missing_since` is still default meta.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_since: Option<String>,
    // Named face tags: the durable record of who is in this photo. Only
    // confirmed faces of named people are ever written here -- an unconfirmed
    // clustering suggestion never reaches a sidecar. `faces.db` is derived and
    // rebuildable from this list alone (`faces::seed::apply_tags`), so a
    // dropped/corrupt `faces.db` loses nothing durable. Same
    // empty-list-means-absent rule as `edits`.
    #[serde(default, skip_serializing_if = "is_empty_faces")]
    pub faces: Option<Vec<FaceTag>>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// A sidecar location.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Location {
    pub lat: f64,
    pub lon: f64,
    pub source: String,
}

/// One named face, written into a sidecar entry by the Picasa importer or the
/// persister. `rect` is `l, t, r, b`, normalised to the oriented image the
/// same way `faces.db`'s own rects are -- so an overlay drawn against the
/// displayed image needs no further transform.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FaceTag {
    pub rect: [f32; 4],
    pub name: String,
}

fn is_zero(v: &u8) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_empty_edits(v: &Option<Vec<EditOp>>) -> bool {
    v.as_ref().is_none_or(|ops| ops.is_empty())
}

fn is_empty_tags(v: &Option<Vec<String>>) -> bool {
    v.as_ref().is_none_or(|t| t.is_empty())
}

fn is_empty_faces(v: &Option<Vec<FaceTag>>) -> bool {
    v.as_ref().is_none_or(|tags| tags.is_empty())
}

impl SidecarEntry {
    /// Returns true if this entry carries no user metadata (only a hash).
    /// Entries in this state are dropped on save.
    pub fn is_default_meta(&self) -> bool {
        self.rating == 0
            && self.caption.is_none()
            && !self.hidden
            && self.taken.is_none()
            && !self.has_tags()
            && self.location.is_none()
            && !self.has_edits()
            && !self.has_faces()
            && self.extra.is_empty()
    }

    /// True if the edit log is present and non-empty. Empty list and absent
    /// field both mean "no edits"; this is the single place that rule is
    /// decided, mirrored into the DB's `has_edits` cache column on every
    /// sidecar read/write.
    pub fn has_edits(&self) -> bool {
        self.edits.as_ref().is_some_and(|ops| !ops.is_empty())
    }

    /// Digest of the edit log for cache-busting the rendered thumbnail URL, or
    /// `None` when there are no edits.
    pub fn edit_digest(&self) -> Option<String> {
        self.edits
            .as_ref()
            .filter(|ops| !ops.is_empty())
            .map(|ops| crate::edits::edit_digest(ops))
    }

    /// True if this entry carries at least one named face tag. Empty list and
    /// absent field both mean "no tags", same rule as `has_edits`.
    pub fn has_faces(&self) -> bool {
        self.faces.as_ref().is_some_and(|tags| !tags.is_empty())
    }

    pub fn has_tags(&self) -> bool {
        self.tags.as_ref().is_some_and(|t| !t.is_empty())
    }

    /// The sidecar tags, trimmed and case-insensitively deduplicated, in
    /// order.
    pub fn tag_list(&self) -> Vec<String> {
        normalize_tags(self.tags.iter().flatten().map(String::as_str))
    }
}

/// Process-wide lock over a sidecar's load-modify-save span.
/// `persist::process_batch`, `lib.rs`'s `write_sidecar_field`, and
/// `picasa::import_root` each `load` a folder's `.qicasa.json`, mutate it, and
/// `save` it back with nothing else guarding the file, so two of them landing
/// on the same folder inside the persister's 1s coalesce window could each
/// load before the other's save and drop one side's change (a caption edit and
/// a face confirmation in the same folder, say). One lock for every folder,
/// not one per folder: sidecar writes are rare and take milliseconds, so the
/// extra contention this could in theory cause between unrelated folders never
/// shows up in practice. Hold it for the whole load-to-save span; never hold
/// it across a call that could itself block on a sidecar write (the DB writer
/// thread, notably); never nest it.
static SIDECAR_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Takes the lock documented on [`SIDECAR_WRITE_LOCK`]. Callers hold the
/// returned guard for exactly one load-modify-save span.
pub fn write_lock() -> std::sync::MutexGuard<'static, ()> {
    SIDECAR_WRITE_LOCK.lock().unwrap()
}

pub fn load(dir: &Path) -> std::io::Result<Option<SidecarFile>> {
    let path = dir.join(SIDECAR_FILENAME);
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let sf: SidecarFile =
        serde_json::from_slice(&bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(sf))
}

/// Write sidecar atomically. Drops entries with all-default metadata. If the
/// resulting map is empty and there is no folder metadata either, deletes
/// the sidecar file instead of writing an empty one.
pub fn save(dir: &Path, sf: &SidecarFile) -> std::io::Result<()> {
    let kept: BTreeMap<String, SidecarEntry> = sf
        .files
        .iter()
        .filter(|(_, e)| !e.is_default_meta())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    // An empty FolderMeta ({}) is the same "nothing set" state as an absent
    // one, so it is normalised to None before deciding whether to delete.
    let folder = sf.folder.clone().filter(|f| !f.is_empty());

    let sidecar_path = dir.join(SIDECAR_FILENAME);

    if kept.is_empty() && folder.is_none() {
        // Delete if it exists; ignore NotFound.
        match std::fs::remove_file(&sidecar_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        return Ok(());
    }

    let to_write = SidecarFile {
        qicasa_sidecar: sf.qicasa_sidecar,
        folder,
        files: kept,
        extra: sf.extra.clone(),
    };

    let json = serde_json::to_vec_pretty(&to_write)
        .map_err(std::io::Error::other)?;

    let tmp_path = dir.join(SIDECAR_TMP);
    std::fs::write(&tmp_path, &json)?;
    std::fs::rename(&tmp_path, &sidecar_path)?;
    Ok(())
}

/// Move an entry to a new filename key (rename survival).
pub fn re_key(sf: &mut SidecarFile, old_name: &str, new_name: &str) {
    if let Some(mut entry) = sf.files.remove(old_name) {
        // The file exists under the new name, so it is not missing.
        entry.missing_since = None;
        sf.files.insert(new_name.to_owned(), entry);
    }
}

/// How long an orphaned entry (file absent from disk) is held before a
/// reconcile removes it. Matched to desktop trash retention defaults: a photo
/// still sitting in the trash after 30 days is unusual, and an entry whose
/// file comes back before then is left untouched.
pub const ORPHAN_HOLD: time::Duration = time::Duration::days(30);

/// Stamp or clear `missing_since` for every entry against `is_present`, and
/// drop entries that have been missing longer than `ORPHAN_HOLD`. Returns
/// `true` if any entry was changed or removed.
pub fn reconcile_orphans(
    sf: &mut SidecarFile,
    is_present: impl Fn(&str) -> bool,
    now: time::OffsetDateTime,
) -> bool {
    let mut changed = false;
    sf.files.retain(|name, entry| {
        if is_present(name) {
            if entry.missing_since.is_some() {
                entry.missing_since = None;
                changed = true;
            }
            return true;
        }

        match entry.missing_since.as_deref().map(|s| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        }) {
            None => {
                // First time this entry has been seen absent.
                entry.missing_since = Some(now_rfc3339(now));
                changed = true;
                true
            }
            Some(Ok(stamp)) if stamp < now - ORPHAN_HOLD => {
                // Held past the hold window: drop it.
                changed = true;
                false
            }
            Some(Ok(_)) => true, // still within the hold, leave the stamp alone
            Some(Err(_)) => {
                // Unparseable stamp: treat as freshly seen rather than fail.
                entry.missing_since = Some(now_rfc3339(now));
                changed = true;
                true
            }
        }
    });
    changed
}

fn now_rfc3339(now: time::OffsetDateTime) -> String {
    now.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A location round-trips and counts as meta.
    #[test]
    fn location_round_trips_and_counts_as_meta() {
        let mut e = SidecarEntry { hash: "h".into(), ..Default::default() };
        e.location = Some(Location { lat: -33.9, lon: 151.2, source: "user".into() });
        assert!(!e.is_default_meta());
        let back: SidecarEntry = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back.location.unwrap().source, "user");
        let none = SidecarEntry { hash: "h".into(), ..Default::default() };
        assert!(!serde_json::to_string(&none).unwrap().contains("location"));
    }

    /// Tags round-trip, normalise, and count as meta.
    #[test]
    fn tags_round_trip_and_normalise() {
        let mut e = SidecarEntry { hash: "h".into(), ..Default::default() };
        e.tags = Some(vec![" beach ".into(), "Beach".into(), "".into(), "family".into()]);
        assert!(!e.is_default_meta());
        assert_eq!(e.tag_list(), vec!["beach", "family"]);
        let back: SidecarEntry = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back.tags.unwrap().len(), 4, "stored as given; normalised on read");
        let mut none = SidecarEntry { hash: "h".into(), ..Default::default() };
        none.tags = Some(Vec::new());
        assert!(none.is_default_meta());
        assert!(!serde_json::to_string(&none).unwrap().contains("tags"));
    }

    /// `taken` parses like an EXIF date and counts as meta.
    #[test]
    fn taken_override_parses_and_counts_as_meta() {
        assert_eq!(datetime_to_ms("2023-03-12 10:15:00"), datetime_to_ms("2023:03:12 10:15:00"));
        assert_eq!(datetime_to_ms("1970-01-01 00:00:01"), Some(1000));
        assert_eq!(datetime_to_ms("2023-13-12 10:15:00"), None);
        assert_eq!(datetime_to_ms("2023-03-12"), None);
        let mut e = SidecarEntry { hash: "h".into(), ..Default::default() };
        e.taken = Some("2023-03-12 10:15:00".into());
        assert!(!e.is_default_meta());
        let back: SidecarEntry = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back.taken.as_deref(), Some("2023-03-12 10:15:00"));
    }

    /// `hidden` is written only when set, read back as false when absent, and
    /// on its own keeps an entry from being dropped as all-default.
    #[test]
    fn hidden_flag_round_trips_and_counts_as_meta() {
        let mut e = SidecarEntry { hash: "h".into(), ..Default::default() };
        assert!(e.is_default_meta());
        assert!(!serde_json::to_string(&e).unwrap().contains("hidden"));
        e.hidden = true;
        assert!(!e.is_default_meta());
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"hidden\":true"), "{json}");
        let back: SidecarEntry = serde_json::from_str(&json).unwrap();
        assert!(back.hidden);
        let old: SidecarEntry = serde_json::from_str(r#"{"hash":"h","rating":3}"#).unwrap();
        assert!(!old.hidden, "pre-058 entries load as not hidden");
    }

    fn make_entry_with_rating(hash: &str, rating: u8) -> SidecarEntry {
        SidecarEntry {
            hash: hash.to_owned(),
            rating,
            ..Default::default()
        }
    }

    #[test]
    fn round_trip_preserves_unknown_fields() {
        let dir = TempDir::new().unwrap();

        // Build a sidecar with an extra top-level field and an extra per-entry field.
        let raw = serde_json::json!({
            "qicasa_sidecar": 1,
            "future_top_level": "hello",
            "files": {
                "IMG_0001.JPG": {
                    "hash": "aabbcc",
                    "rating": 4,
                    "future_per_entry": 99
                }
            }
        });

        let tmp = dir.path().join(SIDECAR_FILENAME);
        std::fs::write(&tmp, serde_json::to_vec(&raw).unwrap()).unwrap();

        let mut sf = load(dir.path()).unwrap().unwrap();
        assert_eq!(sf.qicasa_sidecar, 1);
        assert_eq!(sf.files["IMG_0001.JPG"].rating, 4);
        assert_eq!(
            sf.extra.get("future_top_level").unwrap(),
            &serde_json::json!("hello")
        );
        assert_eq!(
            sf.files["IMG_0001.JPG"].extra.get("future_per_entry").unwrap(),
            &serde_json::json!(99)
        );

        // Save and reload — unknown fields must survive.
        save(dir.path(), &sf).unwrap();
        let sf2 = load(dir.path()).unwrap().unwrap();
        assert_eq!(
            sf2.extra.get("future_top_level").unwrap(),
            &serde_json::json!("hello")
        );
        assert_eq!(
            sf2.files["IMG_0001.JPG"].extra.get("future_per_entry").unwrap(),
            &serde_json::json!(99)
        );

        // re_key
        re_key(&mut sf, "IMG_0001.JPG", "IMG_0001_renamed.JPG");
        assert!(sf.files.contains_key("IMG_0001_renamed.JPG"));
        assert!(!sf.files.contains_key("IMG_0001.JPG"));
    }

    #[test]
    fn atomic_save_creates_and_deletes_file() {
        let dir = TempDir::new().unwrap();
        let sidecar_path = dir.path().join(SIDECAR_FILENAME);

        // File should not exist yet.
        assert!(!sidecar_path.exists());

        let mut sf = SidecarFile::new();
        sf.files.insert(
            "photo.jpg".to_owned(),
            make_entry_with_rating("deadbeef", 5),
        );
        save(dir.path(), &sf).unwrap();
        assert!(sidecar_path.exists());

        // Drop the rating so the entry becomes default-meta → file should be deleted.
        sf.files.get_mut("photo.jpg").unwrap().rating = 0;
        save(dir.path(), &sf).unwrap();
        assert!(!sidecar_path.exists());
    }

    /// A caption with no rating omits `rating` from the JSON (skip_serializing_if
    /// is_zero); the round-trip must still succeed rather than fail to parse.
    #[test]
    fn caption_only_entry_round_trips_without_rating() {
        let dir = TempDir::new().unwrap();

        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc0000000000000000000000000000000001".to_owned(),
                caption: Some("No rating set".to_owned()),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();

        let sf2 = load(dir.path()).unwrap().unwrap();
        assert_eq!(sf2.files["img.jpg"].rating, 0);
        assert_eq!(sf2.files["img.jpg"].caption.as_deref(), Some("No rating set"));
    }

    #[test]
    fn absent_sidecar_returns_none() {
        let dir = TempDir::new().unwrap();
        let result = load(dir.path()).unwrap();
        assert!(result.is_none());
    }

    // ── Write-path tests ───────────────────────────────────────────────────

    /// create-on-first-write: a folder with no `.qicasa.json` gets one when
    /// we upsert an entry and call save().
    #[test]
    fn create_on_first_write() {
        let dir = TempDir::new().unwrap();
        let sidecar_path = dir.path().join(SIDECAR_FILENAME);

        // No sidecar initially.
        assert!(!sidecar_path.exists());

        let mut sf = load(dir.path()).unwrap().unwrap_or_default();
        let entry = sf.files.entry("photo.jpg".to_owned()).or_default();
        entry.hash = "aabbcc0000000000000000000000000000000001".to_owned();
        entry.rating = 3;
        save(dir.path(), &sf).unwrap();

        assert!(sidecar_path.exists(), "sidecar should be created on first write");

        // Reload and verify.
        let sf2 = load(dir.path()).unwrap().unwrap();
        assert_eq!(sf2.files["photo.jpg"].rating, 3);
        assert_eq!(sf2.files["photo.jpg"].hash, "aabbcc0000000000000000000000000000000001");
    }

    /// Unknown fields in both the top-level and per-entry objects are preserved
    /// across a subsequent read-modify-write (upsert another field).
    #[test]
    fn unknown_fields_preserved_across_edit() {
        let dir = TempDir::new().unwrap();

        // Write a sidecar with unknown fields.
        let raw = serde_json::json!({
            "qicasa_sidecar": 1,
            "future_global": 42,
            "files": {
                "img.jpg": {
                    "hash": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                    "rating": 2,
                    "future_entry_field": true
                }
            }
        });
        std::fs::write(dir.path().join(SIDECAR_FILENAME), serde_json::to_vec(&raw).unwrap()).unwrap();

        // Read-modify-write: change the caption.
        let mut sf = load(dir.path()).unwrap().unwrap();
        sf.files.get_mut("img.jpg").unwrap().caption = Some("Mountain view".to_owned());
        save(dir.path(), &sf).unwrap();

        // Reload and verify unknown fields survived.
        let sf2 = load(dir.path()).unwrap().unwrap();
        assert_eq!(sf2.files["img.jpg"].caption.as_deref(), Some("Mountain view"));
        assert_eq!(sf2.files["img.jpg"].rating, 2, "rating must survive");
        assert_eq!(
            sf2.extra.get("future_global").unwrap(),
            &serde_json::json!(42),
            "top-level unknown field must survive"
        );
        assert_eq!(
            sf2.files["img.jpg"].extra.get("future_entry_field").unwrap(),
            &serde_json::json!(true),
            "per-entry unknown field must survive"
        );
    }

    /// Clearing rating to 0 with no caption removes the entry from the map,
    /// and an empty map causes the sidecar file to be deleted.
    #[test]
    fn clear_to_default_deletes_entry_and_file() {
        let dir = TempDir::new().unwrap();
        let sidecar_path = dir.path().join(SIDECAR_FILENAME);

        // Write a sidecar with one entry.
        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc0000000000000000000000000000000001".to_owned(),
                rating: 4,
                caption: Some("Caption".to_owned()),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();
        assert!(sidecar_path.exists());

        // Clear rating and caption (simulate "unset").
        let entry = sf.files.get_mut("img.jpg").unwrap();
        entry.rating = 0;
        entry.caption = None;
        save(dir.path(), &sf).unwrap();

        // Entry with all-default meta is dropped; empty map → file deleted.
        assert!(!sidecar_path.exists(), "sidecar should be deleted when all entries are default");
        let result = load(dir.path()).unwrap();
        assert!(result.is_none(), "load should return None after sidecar deletion");
    }

    // ── Edit log ─────────────────────────

    /// A `rotate` op round-trips through save/load unchanged.
    #[test]
    fn edits_round_trip_rotate() {
        let dir = TempDir::new().unwrap();

        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc0000000000000000000000000000000001".to_owned(),
                edits: Some(vec![EditOp::Rotate { turns: 1 }]),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();

        let sf2 = load(dir.path()).unwrap().unwrap();
        assert_eq!(
            sf2.files["img.jpg"].edits,
            Some(vec![EditOp::Rotate { turns: 1 }])
        );
        assert!(sf2.files["img.jpg"].has_edits());
    }

    /// The colour and red-eye ops (`redeye`, `autolight`, `autocolor`,
    /// `enhance`) round-trip through save/load unchanged, same as `rotate`
    /// above.
    #[test]
    fn edits_round_trip_colour_and_redeye_ops() {
        let dir = TempDir::new().unwrap();

        let ops = vec![
            EditOp::Redeye { rects: vec![crate::edits::RedeyeRect { l: 0.1, t: 0.1, r: 0.2, b: 0.2 }] },
            EditOp::AutoLight,
            EditOp::AutoColor,
            EditOp::Enhance,
        ];

        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc0000000000000000000000000000000001".to_owned(),
                edits: Some(ops.clone()),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();

        let sf2 = load(dir.path()).unwrap().unwrap();
        assert_eq!(sf2.files["img.jpg"].edits, Some(ops));
        assert!(sf2.files["img.jpg"].has_edits());
    }

    /// An op this build does not recognise is preserved on read-modify-write
    /// (same contract as unknown fields) and marks the log unrenderable.
    #[test]
    fn unknown_op_preserved_and_marks_unrenderable() {
        let dir = TempDir::new().unwrap();

        let raw = serde_json::json!({
            "qicasa_sidecar": 1,
            "files": {
                "img.jpg": {
                    "hash": "aabbcc0000000000000000000000000000000001",
                    "edits": [
                        { "op": "rotate", "turns": 1 },
                        { "op": "sepia", "amount": 0.5 }
                    ]
                }
            }
        });
        std::fs::write(dir.path().join(SIDECAR_FILENAME), serde_json::to_vec(&raw).unwrap()).unwrap();

        let sf = load(dir.path()).unwrap().unwrap();
        let ops = sf.files["img.jpg"].edits.clone().unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0], EditOp::Rotate { turns: 1 });
        assert!(matches!(ops[1], EditOp::Unknown(_)));
        assert!(!crate::edits::is_renderable(&ops), "an unknown op must block rendering");

        // Read-modify-write: the unknown op survives.
        save(dir.path(), &sf).unwrap();
        let sf2 = load(dir.path()).unwrap().unwrap();
        let ops2 = sf2.files["img.jpg"].edits.clone().unwrap();
        assert_eq!(
            ops2[1],
            EditOp::Unknown(serde_json::json!({ "op": "sepia", "amount": 0.5 }))
        );
    }

    /// Empty list and absent field both mean "no edits": an entry whose only
    /// content is an empty `edits` list is default-meta and gets dropped, same
    /// as an entry with `edits` entirely absent.
    #[test]
    fn empty_edits_list_means_no_edits() {
        let entry = SidecarEntry {
            hash: "aabbcc0000000000000000000000000000000001".to_owned(),
            edits: Some(vec![]),
            ..Default::default()
        };
        assert!(!entry.has_edits());
        assert!(entry.is_default_meta());
        assert_eq!(entry.edit_digest(), None);
    }

    /// Clearing the last edit (setting the list back to empty) removes the
    /// `edits` field from the written JSON, same as clearing rating/caption.
    #[test]
    fn clearing_last_edit_omits_field_on_write() {
        let dir = TempDir::new().unwrap();

        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc0000000000000000000000000000000001".to_owned(),
                rating: 3, // keep the entry alive so save() doesn't drop it
                edits: Some(vec![EditOp::Rotate { turns: 1 }]),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();

        // Clear the edit (as push_rotate would after a cancelling rotate).
        sf.files.get_mut("img.jpg").unwrap().edits = Some(vec![]);
        save(dir.path(), &sf).unwrap();

        let raw = std::fs::read_to_string(dir.path().join(SIDECAR_FILENAME)).unwrap();
        assert!(!raw.contains("\"edits\""), "edits field should be omitted once empty: {raw}");
    }

    /// `clear_edits` ("undo all edits") drops the whole log at once, not one
    /// op at a time like the push_* cancel paths above -- a multi-op log still
    /// collapses the entry back to the pre-edit-log shape and other fields
    /// survive.
    #[test]
    fn clearing_full_edit_log_at_once_omits_field_on_write() {
        let dir = TempDir::new().unwrap();

        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc0000000000000000000000000000000001".to_owned(),
                rating: 2,
                edits: Some(vec![
                    EditOp::Rotate { turns: 1 },
                    EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 },
                    EditOp::Tilt { angle: 3.0 },
                ]),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();

        // clear_edits: drop the whole log at once, same as setting it to None.
        sf.files.get_mut("img.jpg").unwrap().edits = None;
        save(dir.path(), &sf).unwrap();

        let sf2 = load(dir.path()).unwrap().unwrap();
        assert!(!sf2.files["img.jpg"].has_edits());
        assert_eq!(sf2.files["img.jpg"].rating, 2, "rating must survive clearing edits");
        let raw = std::fs::read_to_string(dir.path().join(SIDECAR_FILENAME)).unwrap();
        assert!(!raw.contains("\"edits\""), "edits field should be omitted once cleared: {raw}");
    }

    // ── Orphan stamp-and-hold ────────────────────────────────────

    fn stamp_days_ago(now: time::OffsetDateTime, days: i64) -> String {
        (now - time::Duration::days(days))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    }

    #[test]
    fn reconcile_orphans_clears_stamp_when_present() {
        let now = time::OffsetDateTime::now_utc();
        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc".to_owned(),
                rating: 3,
                missing_since: Some(stamp_days_ago(now, 5)),
                ..Default::default()
            },
        );

        let changed = reconcile_orphans(&mut sf, |_| true, now);

        assert!(changed);
        assert!(sf.files["img.jpg"].missing_since.is_none());
    }

    #[test]
    fn reconcile_orphans_stamps_when_absent() {
        let now = time::OffsetDateTime::now_utc();
        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            make_entry_with_rating("aabbcc", 3),
        );

        let changed = reconcile_orphans(&mut sf, |_| false, now);

        assert!(changed);
        let stamp = sf.files["img.jpg"].missing_since.as_deref().unwrap();
        assert_eq!(
            time::OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339).unwrap(),
            now
        );
    }

    #[test]
    fn reconcile_orphans_removes_entry_past_hold() {
        let now = time::OffsetDateTime::now_utc();
        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc".to_owned(),
                rating: 3,
                missing_since: Some(stamp_days_ago(now, 31)),
                ..Default::default()
            },
        );

        let changed = reconcile_orphans(&mut sf, |_| false, now);

        assert!(changed);
        assert!(!sf.files.contains_key("img.jpg"));
    }

    #[test]
    fn reconcile_orphans_keeps_entry_within_hold() {
        let now = time::OffsetDateTime::now_utc();
        let stamp = stamp_days_ago(now, 29);
        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc".to_owned(),
                rating: 3,
                missing_since: Some(stamp.clone()),
                ..Default::default()
            },
        );

        let changed = reconcile_orphans(&mut sf, |_| false, now);

        assert!(!changed, "an entry still within the hold is untouched");
        assert_eq!(sf.files["img.jpg"].missing_since.as_deref(), Some(stamp.as_str()));
    }

    #[test]
    fn reconcile_orphans_overwrites_unparseable_stamp() {
        let now = time::OffsetDateTime::now_utc();
        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc".to_owned(),
                rating: 3,
                missing_since: Some("not a timestamp".to_owned()),
                ..Default::default()
            },
        );

        let changed = reconcile_orphans(&mut sf, |_| false, now);

        assert!(changed);
        assert!(sf.files.contains_key("img.jpg"), "an unparseable stamp must not be treated as expired");
        let stamp = sf.files["img.jpg"].missing_since.as_deref().unwrap();
        assert_eq!(
            time::OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339).unwrap(),
            now
        );
    }

    #[test]
    fn reconcile_orphans_returns_false_when_nothing_changed() {
        let now = time::OffsetDateTime::now_utc();
        let mut sf = SidecarFile::new();
        sf.files.insert("img.jpg".to_owned(), make_entry_with_rating("aabbcc", 3));

        // Present, no stamp to clear: nothing to do.
        let changed = reconcile_orphans(&mut sf, |_| true, now);

        assert!(!changed);
    }

    /// `missing_since` round-trips through save/load like any other field, and
    /// `re_key` clears it because the file exists again under the new name.
    #[test]
    fn missing_since_round_trips_and_re_key_clears_it() {
        let dir = TempDir::new().unwrap();
        let now = time::OffsetDateTime::now_utc();

        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc".to_owned(),
                rating: 3,
                missing_since: Some(stamp_days_ago(now, 5)),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();

        let mut sf2 = load(dir.path()).unwrap().unwrap();
        assert!(sf2.files["img.jpg"].missing_since.is_some(), "missing_since must survive save/load");

        re_key(&mut sf2, "img.jpg", "img_renamed.jpg");
        assert!(sf2.files["img_renamed.jpg"].missing_since.is_none());
    }

    // ── Folder metadata ──────────────────────────────────────────

    /// A `folder` object with all three fields round-trips through save/load.
    #[test]
    fn folder_meta_round_trips() {
        let dir = TempDir::new().unwrap();

        let mut sf = SidecarFile::new();
        sf.folder = Some(FolderMeta {
            name: Some("Trip to the lake".to_owned()),
            date: Some("2009-09-18".to_owned()),
            description: Some("Labor Day weekend".to_owned()),
            ..Default::default()
        });
        save(dir.path(), &sf).unwrap();

        let sf2 = load(dir.path()).unwrap().unwrap();
        let folder = sf2.folder.unwrap();
        assert_eq!(folder.name.as_deref(), Some("Trip to the lake"));
        assert_eq!(folder.date.as_deref(), Some("2009-09-18"));
        assert_eq!(folder.description.as_deref(), Some("Labor Day weekend"));
    }

    /// A sidecar with only a folder object and no file entries is still
    /// written -- `save` must not treat "no files" as "nothing to keep".
    #[test]
    fn folder_only_sidecar_is_written_not_deleted() {
        let dir = TempDir::new().unwrap();
        let sidecar_path = dir.path().join(SIDECAR_FILENAME);

        let mut sf = SidecarFile::new();
        sf.folder = Some(FolderMeta {
            name: Some("Empty but named".to_owned()),
            ..Default::default()
        });
        save(dir.path(), &sf).unwrap();

        assert!(sidecar_path.exists(), "a folder-only sidecar must be written");
        let sf2 = load(dir.path()).unwrap().unwrap();
        assert_eq!(sf2.folder.unwrap().name.as_deref(), Some("Empty but named"));
        assert!(sf2.files.is_empty());
    }

    /// An empty `FolderMeta` ({}) is normalised to an absent `folder` key on
    /// write, same as a default-meta file entry.
    #[test]
    fn empty_folder_meta_serialises_as_absent() {
        let dir = TempDir::new().unwrap();

        let mut sf = SidecarFile::new();
        // Keep a file entry alive so the sidecar itself isn't deleted.
        sf.files.insert("img.jpg".to_owned(), make_entry_with_rating("aabbcc", 3));
        sf.folder = Some(FolderMeta::default());
        save(dir.path(), &sf).unwrap();

        let raw = std::fs::read_to_string(dir.path().join(SIDECAR_FILENAME)).unwrap();
        assert!(!raw.contains("\"folder\""), "an empty folder object should be omitted: {raw}");

        let sf2 = load(dir.path()).unwrap().unwrap();
        assert!(sf2.folder.is_none());
    }

    /// `hidden` round-trips, is absent from the JSON when false, and an older
    /// folder object (no `hidden` key) loads as not hidden. A hidden-only
    /// folder object is not "empty", so it is kept on save.
    #[test]
    fn folder_hidden_round_trips_and_defaults_false() {
        let dir = TempDir::new().unwrap();

        let mut sf = SidecarFile::new();
        sf.folder = Some(FolderMeta { hidden: true, ..Default::default() });
        save(dir.path(), &sf).unwrap();
        let raw = std::fs::read_to_string(dir.path().join(SIDECAR_FILENAME)).unwrap();
        assert!(raw.contains("\"hidden\""), "hidden-only folder must be written: {raw}");
        assert!(load(dir.path()).unwrap().unwrap().folder.unwrap().hidden);

        let mut sf = SidecarFile::new();
        sf.folder = Some(FolderMeta { name: Some("Named".to_owned()), ..Default::default() });
        save(dir.path(), &sf).unwrap();
        let raw = std::fs::read_to_string(dir.path().join(SIDECAR_FILENAME)).unwrap();
        assert!(!raw.contains("hidden"), "false must be omitted: {raw}");
        assert!(!load(dir.path()).unwrap().unwrap().folder.unwrap().hidden);

        let pre: FolderMeta = serde_json::from_str(r#"{"name":"Old"}"#).unwrap();
        assert!(!pre.hidden);
    }

    // ── Face tags ─────────────────────────────────────────

    /// A `faces` list round-trips through save/load unchanged, and an entry
    /// that carries only face tags (no rating/caption/edits) is still kept
    /// on save rather than dropped as default-meta.
    #[test]
    fn face_tags_round_trip_and_keep_the_entry() {
        let dir = TempDir::new().unwrap();

        let tags = vec![
            FaceTag { rect: [0.1, 0.2, 0.3, 0.4], name: "Alice".to_owned() },
            FaceTag { rect: [0.5, 0.5, 0.6, 0.6], name: "Bob".to_owned() },
        ];
        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc0000000000000000000000000000000001".to_owned(),
                faces: Some(tags.clone()),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();
        assert!(dir.path().join(SIDECAR_FILENAME).exists(), "a faces-only entry must be kept");

        let sf2 = load(dir.path()).unwrap().unwrap();
        assert_eq!(sf2.files["img.jpg"].faces, Some(tags));
        assert!(sf2.files["img.jpg"].has_faces());
    }

    /// An empty `faces` list is the same "nothing set" state as an absent
    /// field: it is omitted on write and does not keep an otherwise-default
    /// entry alive, same as an empty `edits` list.
    #[test]
    fn empty_faces_list_means_no_faces() {
        let entry = SidecarEntry {
            hash: "aabbcc0000000000000000000000000000000001".to_owned(),
            faces: Some(vec![]),
            ..Default::default()
        };
        assert!(!entry.has_faces());
        assert!(entry.is_default_meta());
    }

    /// Clearing the tag list back to empty removes the `faces` field from
    /// the written JSON, same as clearing the last edit.
    #[test]
    fn clearing_faces_omits_field_on_write() {
        let dir = TempDir::new().unwrap();

        let mut sf = SidecarFile::new();
        sf.files.insert(
            "img.jpg".to_owned(),
            SidecarEntry {
                hash: "aabbcc0000000000000000000000000000000001".to_owned(),
                rating: 3, // keep the entry alive so save() doesn't drop it
                faces: Some(vec![FaceTag { rect: [0.0, 0.0, 0.1, 0.1], name: "Alice".to_owned() }]),
                ..Default::default()
            },
        );
        save(dir.path(), &sf).unwrap();

        sf.files.get_mut("img.jpg").unwrap().faces = Some(vec![]);
        save(dir.path(), &sf).unwrap();

        let raw = std::fs::read_to_string(dir.path().join(SIDECAR_FILENAME)).unwrap();
        assert!(!raw.contains("\"faces\""), "faces field should be omitted once empty: {raw}");
    }

    // ── write_lock ────────────────────────────────────

    /// Two threads doing load-modify-save on the same folder under
    /// `write_lock` must not lose either side's change, even when both start
    /// racing for the lock at the same instant (a `Barrier` lines them up).
    /// Without the lock this is exactly the race the persister, the sidecar
    /// write path, and the Picasa importer can hit: both threads load the
    /// same on-disk state, and whichever saves last wins outright, dropping
    /// the other's field.
    #[test]
    fn write_lock_serializes_two_racing_read_modify_writes() {
        let dir = TempDir::new().unwrap();
        let dir_path = dir.path().to_path_buf();

        let mut seed = SidecarFile::new();
        seed.files.insert("img.jpg".to_owned(), make_entry_with_rating("aabbcc", 1));
        save(&dir_path, &seed).unwrap();

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));

        let dp1 = dir_path.clone();
        let b1 = std::sync::Arc::clone(&barrier);
        let t1 = std::thread::spawn(move || {
            b1.wait();
            let _lock = write_lock();
            let mut sf = load(&dp1).unwrap().unwrap();
            sf.files.get_mut("img.jpg").unwrap().caption = Some("Caption".to_owned());
            save(&dp1, &sf).unwrap();
        });

        let dp2 = dir_path.clone();
        let b2 = std::sync::Arc::clone(&barrier);
        let t2 = std::thread::spawn(move || {
            b2.wait();
            let _lock = write_lock();
            let mut sf = load(&dp2).unwrap().unwrap();
            sf.files.get_mut("img.jpg").unwrap().faces =
                Some(vec![FaceTag { rect: [0.1, 0.1, 0.2, 0.2], name: "Alice".to_owned() }]);
            save(&dp2, &sf).unwrap();
        });

        t1.join().unwrap();
        t2.join().unwrap();

        let sf2 = load(&dir_path).unwrap().unwrap();
        let entry = &sf2.files["img.jpg"];
        assert_eq!(entry.caption.as_deref(), Some("Caption"), "the caption write must not be lost");
        assert!(entry.has_faces(), "the face-tag write must not be lost");
        assert_eq!(entry.rating, 1, "the seeded rating must survive both writes");
    }

    #[test]
    fn date_to_ms_parses_known_value() {
        assert_eq!(date_to_ms("2009-09-18"), Some(1_253_232_000_000));
    }

    #[test]
    fn date_to_ms_rejects_wrong_shape() {
        assert_eq!(date_to_ms("18/09/2009"), None);
    }
}
