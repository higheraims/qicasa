//! The Picasa `.picasa.ini` / `Picasa.ini` importer: stars/captions,
//! rotate/crop/tone edits into the edit log, and `[.album:]` sections into
//! albums.
//!
//! Four pieces live here:
//!   - A tolerant, hand-rolled ini parser (`PicasaIni`) that reads the full
//!     per-file grammar (star, caption, rotate, albums, crop, filters, faces)
//!     plus the `[.album:<hex>]` section grammar (name, date).
//!   - `build_edit_ops`, which maps one parsed `FileEntry` to the
//!     `edits::EditOp` list the importer produces: quarter-turn rotate, a
//!     normalised crop (from `crop64` or the legacy pixel form), and the three
//!     parameterless tone toggles. Named filter effects and `tilt` chains are
//!     deliberately out of scope (see its doc comment).
//!   - `import_root`, which walks a root's already-indexed folders, fills
//!     blank rating/caption/edits fields from the ini, and writes through the
//!     qicasa sidecar module.
//!   - `apply_album_import`, the step that resolves every `[.album:]` token
//!     collected while scanning the root into a qicasa album keyed on
//!     `picasa_token`, run once after every folder has been scanned (a token's
//!     section and its member files can live in different folders).
//!
//! Invariants (mandatory):
//!   - The importer never writes to, modifies, or deletes a Picasa ini file;
//!     every read goes through `std::fs::read`, never `write`.
//!   - Existing qicasa data wins: a sidecar field that is already set is
//!     never overwritten. A second run is a no-op.
//!   - Parsing is tolerant: duplicate sections merge instead of erroring,
//!     unknown keys and malformed lines are ignored, and UTF-8 is decoded
//!     lossily (a mid-write Picasa crash can leave partial byte sequences).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use quick_xml::events::Event;
use quick_xml::Reader;
use serde::Serialize;

use crate::albums::{self, Album};
use crate::db::Db;
use crate::edits::{self, EditOp};
use crate::picasa_db3;
use crate::scanner::{self, ScanEmitter};
use crate::sidecar;
use crate::types::{FileRow, SidecarMeta};

// ── Parser ────────────────────────────────────────────────────────────────────

/// A parsed crop rectangle. Picasa used two incompatible encodings across
/// versions, so the two are kept distinct rather than normalised into one
/// shape: `rect64` coordinates are already fractions of [0, 1); the legacy
/// form is raw pixel coordinates.
#[derive(Debug, Clone, PartialEq)]
pub enum Crop {
    /// `crop=rect64(<hex>)`. left/top/right/bottom, each in [0, 1).
    Normalized { left: f64, top: f64, right: f64, bottom: f64 },
    /// `crop=rect(N N N N)`, legacy `Picasa.ini` only. Pixel coordinates.
    LegacyPixels { left: i64, top: i64, right: i64, bottom: i64 },
}

/// Everything one per-file `[<filename>]` section can carry. The rating and
/// caption import reads only `star` and `caption`; the rest is parsed up front
/// so the edit import (rotate/crop) and the album import don't need a second
/// parser.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileEntry {
    pub star: bool,
    pub caption: Option<String>,
    /// Quarter turns clockwise, 0..=3.
    pub rotate: Option<u8>,
    /// `[.album:<hex>]` membership tokens, in file order.
    pub albums: Vec<String>,
    pub crop: Option<Crop>,
    /// Raw `filters=` chain, unparsed (the edit import handles it).
    pub filters: Option<String>,
    /// Raw `faces=` string, unparsed (out of scope: qicasa has no face model).
    pub faces: Option<String>,
    /// `geotag=lat,lon`, validated; 0/0 and out-of-range values are dropped
    /// like `scanner::parse_gps` does for EXIF.
    pub geotag: Option<(f64, f64)>,
}

/// One `[.album:<hex>]` section's payload: `name` is the display name (`None`
/// when the key is absent or empty -- the section is still kept, since the
/// token itself identifies the album), and `date` is the raw
/// `YYYY-MM-DDTHH:MM:SS±HH:MM` string, unparsed here. `import_root` only tries
/// to parse it into a timestamp when a token has no existing album yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AlbumSection {
    pub name: Option<String>,
    pub date: Option<String>,
}

/// The `[Picasa]` section: folder-level metadata, qicasa's `folder` sidecar
/// object's Picasa source. `date` is the raw OLE float string;
/// `ole_date_to_ymd` does the conversion.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PicasaSection {
    pub name: Option<String>,
    pub date: Option<String>,
    pub description: Option<String>,
}

/// A parsed ini file: section name -> its key/value pairs, with duplicate
/// section headers merged (a later occurrence's keys overwrite an earlier
/// one's; the corpus's only strict-INI parse failure was two files that
/// repeat `[encoding]`, and this is how a tolerant parser survives that).
#[derive(Debug, Default)]
pub struct PicasaIni {
    sections: BTreeMap<String, BTreeMap<String, String>>,
}

impl PicasaIni {
    /// Parse raw bytes. UTF-8 is decoded lossily and no input can produce an
    /// error: a line the parser doesn't understand is dropped, not fatal.
    pub fn parse(bytes: &[u8]) -> Self {
        let text = String::from_utf8_lossy(bytes);
        let mut sections: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut current: Option<String> = None;

        // `str::lines()` splits on '\n' and strips a trailing '\r', so CRLF
        // and LF input parse identically.
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }

            if let Some(rest) = line.strip_prefix('[') {
                if let Some(name) = rest.strip_suffix(']') {
                    current = Some(name.to_owned());
                    sections.entry(name.to_owned()).or_default();
                }
                // Unclosed bracket ("[foo" with no "]"): malformed, ignore
                // the line and leave the current section as it was.
                continue;
            }

            let Some(section) = current.as_ref() else {
                continue; // key=value before any section header
            };
            let Some((key, value)) = line.split_once('=') else {
                continue; // no '=': malformed, ignore
            };
            sections
                .get_mut(section)
                .expect("section was inserted above")
                .insert(key.trim().to_owned(), value.to_owned());
        }

        Self { sections }
    }

    /// Section names in the file, sorted.
    pub fn section_names(&self) -> impl Iterator<Item = &str> {
        self.sections.keys().map(String::as_str)
    }

    /// Merge `other` on top of `self`: for any key present in both, `other`'s
    /// value wins. Used to combine `Picasa.ini` (base) with `.picasa.ini`
    /// (overlay) so the dotted, newer file wins per key.
    pub fn merge_onto(mut self, other: Self) -> Self {
        for (name, kv) in other.sections {
            let entry = self.sections.entry(name).or_default();
            for (k, v) in kv {
                entry.insert(k, v);
            }
        }
        self
    }

    /// Parse the `[<name>]` section into a `FileEntry`, if the section exists.
    pub fn file_entry(&self, name: &str) -> Option<FileEntry> {
        let kv = self.sections.get(name)?;
        Some(FileEntry {
            star: kv.get("star").map(|v| v == "yes").unwrap_or(false),
            caption: kv.get("caption").filter(|v| !v.is_empty()).cloned(),
            rotate: kv.get("rotate").and_then(|v| parse_rotate(v)),
            albums: kv.get("albums").map(|v| parse_albums(v)).unwrap_or_default(),
            crop: kv.get("crop").and_then(|v| parse_crop(v)),
            filters: kv.get("filters").cloned(),
            faces: kv.get("faces").cloned(),
            geotag: kv.get("geotag").and_then(|v| parse_geotag(v)),
        })
    }

    /// Parse the `[.album:<token>]` section, if it exists in this ini. A
    /// section with a header but no keys still returns `Some` (both fields
    /// `None`) -- the token identifies the album even with no name or date.
    pub fn album_section(&self, token: &str) -> Option<AlbumSection> {
        let kv = self.sections.get(&format!(".album:{token}"))?;
        Some(AlbumSection {
            name: kv.get("name").filter(|v| !v.is_empty()).cloned(),
            date: kv.get("date").filter(|v| !v.is_empty()).cloned(),
        })
    }

    /// Parse the `[Contacts2]` section, if this ini has one: hex id -> display
    /// name, the name being the first `;`-separated field of the value
    /// (`<hex>=<name>;<email>;`).
    ///
    /// `[Contacts]`, the pre-Contacts2 legacy section, is a different
    /// grammar entirely in the corpus (`<hex>=<owner_tag>,<hex>`, no name at
    /// all) and is deliberately not read here -- it does not "parse
    /// identically" to Contacts2, so there is nothing to gain by trying.
    pub fn contacts2(&self) -> HashMap<String, String> {
        let Some(kv) = self.sections.get("Contacts2") else { return HashMap::new() };
        kv.iter()
            .filter_map(|(id, value)| {
                let name = value.split(';').next()?.trim();
                if name.is_empty() { None } else { Some((id.clone(), name.to_owned())) }
            })
            .collect()
    }

    /// Parse the top-level `[Picasa]` section, if this ini has one:
    /// folder-level name/date/description. `date` is the raw OLE float string,
    /// unparsed here -- `ole_date_to_ymd` converts it.
    pub fn picasa_section(&self) -> Option<PicasaSection> {
        let kv = self.sections.get("Picasa")?;
        Some(PicasaSection {
            name: kv.get("name").filter(|v| !v.is_empty()).cloned(),
            date: kv.get("date").filter(|v| !v.is_empty()).cloned(),
            description: kv.get("description").filter(|v| !v.is_empty()).cloned(),
        })
    }
}

/// `geotag=lat,lon` -> (lat, lon), in range and not the 0/0 "no fix" pair.
fn parse_geotag(v: &str) -> Option<(f64, f64)> {
    let (lat, lon) = v.split_once(',')?;
    let (lat, lon) = (lat.trim().parse::<f64>().ok()?, lon.trim().parse::<f64>().ok()?);
    let ok = (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon) && (lat != 0.0 || lon != 0.0);
    ok.then_some((lat, lon))
}

/// `rotate(N)` -> N, only for N in 0..=3 (quarter turns clockwise). Anything
/// else (missing parens, out-of-range N, non-numeric) is ignored.
fn parse_rotate(v: &str) -> Option<u8> {
    let inner = v.strip_prefix("rotate(")?.strip_suffix(')')?;
    let n: u8 = inner.parse().ok()?;
    (n <= 3).then_some(n)
}

/// `<hex>[,<hex>...]` -> trimmed, non-empty tokens.
fn parse_albums(v: &str) -> Vec<String> {
    v.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

fn parse_crop(v: &str) -> Option<Crop> {
    if let Some(inner) = v.strip_prefix("rect64(").and_then(|s| s.strip_suffix(')')) {
        return parse_rect64(inner);
    }
    if let Some(inner) = v.strip_prefix("rect(").and_then(|s| s.strip_suffix(')')) {
        return parse_legacy_rect(inner);
    }
    None
}

/// Decode a rect64 hex payload. Picasa's writer strips leading zeros, so
/// payloads run 2 to 16 hex digits; left-pad to 16 (64 bits) before splitting
/// into four 16-bit words, in order left, top, right, bottom, each divided
/// by 65536 to land in [0, 1).
///
/// `pub`: shared with the face import, which parses the same `rect64(<hex>)`
/// payload the `crop=` key already uses here.
pub fn parse_rect64(hex: &str) -> Option<Crop> {
    if hex.is_empty() || hex.len() > 16 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let padded = format!("{hex:0>16}");
    let word = |i: usize| -> Option<f64> {
        u16::from_str_radix(&padded[i * 4..i * 4 + 4], 16).ok().map(|w| f64::from(w) / 65536.0)
    };
    Some(Crop::Normalized { left: word(0)?, top: word(1)?, right: word(2)?, bottom: word(3)? })
}

/// Legacy `rect(N N N N)`: four space-separated decimal pixel coordinates.
/// (Public writeups claim a five-number comma form; the corpus refutes that.)
fn parse_legacy_rect(s: &str) -> Option<Crop> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() != 4 {
        return None;
    }
    let n = |i: usize| parts[i].parse::<i64>().ok();
    Some(Crop::LegacyPixels { left: n(0)?, top: n(1)?, right: n(2)?, bottom: n(3)? })
}

/// One token from a `filters=` chain (`name=1[,param...]` or a bare `name=1`),
/// in file order. Corpus-verified: `;`-separated tokens, a token name can
/// repeat (`crop64` twice in one chain is real), and a parameterless tone
/// token appears with no trailing params (`autolight=1`).
#[derive(Debug, Clone, PartialEq)]
pub struct FilterToken {
    pub name: String,
    /// Everything after the token's `=`, split on `,`. `fields[0]` is
    /// Picasa's literal `"1"` enable flag on every token observed in the
    /// corpus; later fields are the token's own payload (e.g. `fields[1]` is
    /// the rect64 hex for `crop64`, or the straighten amount for `tilt`).
    pub fields: Vec<String>,
}

/// Parse a `filters=` chain into its ordered tokens. `;`-separated; each
/// segment must contain `=` to become a token. A segment without `=`
/// (including the empty segment every corpus chain's trailing `;` produces)
/// is dropped rather than erroring -- the chain grammar is tolerant the same
/// way `PicasaIni::parse` is tolerant of a malformed ini line, so one bad
/// segment never kills the rest of the chain.
pub fn parse_filters(raw: &str) -> Vec<FilterToken> {
    raw.split(';')
        .filter_map(|segment| {
            let segment = segment.trim();
            if segment.is_empty() {
                return None;
            }
            let (name, value) = segment.split_once('=')?;
            let fields = value.split(',').map(str::to_owned).collect();
            Some(FilterToken { name: name.trim().to_owned(), fields })
        })
        .collect()
}

/// Section names that are never per-file: folder metadata, the encoding flag,
/// contact tables, and album definitions. Everything else is a candidate
/// filename to match against qicasa's index.
fn is_reserved_section(name: &str) -> bool {
    name == "Picasa"
        || name == "encoding"
        || name == "Contacts"
        || name == "Contacts2"
        || name.starts_with(".album:")
}

/// True if any path component is `.picasaoriginals` or `Originals`: Picasa's
/// two names for the folder it stashes edited originals in. `.picasaoriginals`
/// is hidden so the scanner's stat pass never indexes it, but `Originals` is
/// not hidden and can end up as an ordinary qicasa folder; this check is what
/// keeps the importer out of it.
fn is_originals_dir(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(c, std::path::Component::Normal(name) if name == ".picasaoriginals" || name == "Originals")
    })
}

// ── Faces ─────────────────────────────────────────────

/// Sentinel contact id for an unconfirmed Picasa face suggestion: not a real
/// contact, and never counted as unresolved.
const UNCONFIRMED_CONTACT_ID: &str = "ffffffffffffffff";

/// Parses a `faces=rect64(<hex>),<contactid>;...` value into
/// `(rect, contact_id)` pairs, in file order. A segment that doesn't parse
/// (bad hex, missing comma) is dropped rather than erroring, same tolerance
/// as the rest of this parser.
fn parse_faces(raw: &str) -> Vec<(Crop, String)> {
    raw.split(';')
        .filter_map(|segment| {
            let segment = segment.trim();
            if segment.is_empty() {
                return None;
            }
            let (rect_part, id) = segment.split_once(',')?;
            let hex = rect_part.strip_prefix("rect64(")?.strip_suffix(')')?;
            let crop = parse_rect64(hex)?;
            Some((crop, id.trim().to_owned()))
        })
        .collect()
}

/// Resolves one file's `faces=` value into `FaceTag`s against the root-wide
/// contact map, rotating each rect from Picasa's raw-JPEG space into the
/// oriented space `faces.db` and sidecars both use (measurement,
/// `faces::rotate_rect_raw_to_oriented`). Returns the tags, each paired with
/// the contact id it resolved from -- `import_root` tests that id against the
/// set of ids Picasa's own data folder named to pick which merge rule applies
/// -- plus a count of rects whose contact id had no resolvable name; the
/// sentinel (unconfirmed suggestion) id is skipped without counting at all.
fn resolve_face_tags(
    raw: &str,
    contact_names: &HashMap<String, String>,
    orientation: Option<i64>,
) -> (Vec<(sidecar::FaceTag, String)>, u32) {
    let mut tags = Vec::new();
    let mut unresolved = 0u32;
    for (crop, contact_id) in parse_faces(raw) {
        if contact_id == UNCONFIRMED_CONTACT_ID {
            continue;
        }
        let Some(name) = contact_names.get(&contact_id) else {
            unresolved += 1;
            continue;
        };
        let Crop::Normalized { left, top, right, bottom } = crop else {
            continue; // faces= is always rect64 in the corpus
        };
        let raw_rect = [left as f32, top as f32, right as f32, bottom as f32];
        let rect = crate::faces::rotate_rect_raw_to_oriented(raw_rect, orientation);
        tags.push((sidecar::FaceTag { rect, name: name.clone() }, contact_id));
    }
    (tags, unresolved)
}

/// Same as [`resolve_face_tags`], but for a file the quick pass hasn't
/// reached yet (`orientation` is `None`): reads `file_path`'s own EXIF
/// header rather than let `rotate_rect_raw_to_oriented` treat the unknown
/// orientation as 1, which would write Picasa's rect unrotated into the
/// sidecar and never get corrected once the real orientation is known.
/// Reads only the prefix the scanner's own quick pass reads, not the whole
/// file. If even that read fails, there is nothing to rotate against: every
/// tag on this line is counted unresolved and none are written, rather than
/// guessing.
fn resolve_face_tags_for_file(
    raw: &str,
    contact_names: &HashMap<String, String>,
    orientation: Option<i64>,
    file_path: &Path,
) -> (Vec<(sidecar::FaceTag, String)>, u32) {
    let orientation = match orientation {
        Some(o) => Some(o),
        None => match scanner::read_file_prefix(file_path, scanner::QUICK_PREFIX_BYTES) {
            Ok(prefix) => scanner::orientation_of(&prefix, file_path.extension().and_then(|e| e.to_str()).unwrap_or("")),
            Err(_) => {
                let unresolved = parse_faces(raw)
                    .into_iter()
                    .filter(|(_, id)| id != UNCONFIRMED_CONTACT_ID)
                    .count() as u32;
                return (Vec::new(), unresolved);
            }
        },
    };
    resolve_face_tags(raw, contact_names, orientation)
}

/// True if `s` is exactly 16 lowercase hex digits -- the contact-id shape
/// `[Contacts2]` and `faces=` both use.
fn is_contact_id_hex16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses Picasa's `contacts.xml` (`%LocalAppData%\Google\Picasa2\contacts\
/// contacts.xml` on the machine that wrote it) into id -> name, the same shape
/// `PicasaIni::contacts2` produces so the two sources merge with a plain
/// `HashMap::extend`.
///
/// Only `<contact id=".." name=".."/>` elements are read; every other
/// attribute (`modified_time`, `local_contact`) and element is ignored. An
/// entry is kept only if `id`, lowercased, is exactly 16 hex digits (the
/// same shape `[Contacts2]`/`faces=` use) and `name`, trimmed, is
/// non-empty. Malformed XML returns whatever contacts were read before the
/// parse failed, same tolerance `PicasaIni::parse` gives a malformed ini.
pub fn parse_contacts_xml(xml: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    loop {
        let event = match reader.read_event() {
            Ok(Event::Eof) => break,
            Ok(event) => event,
            Err(_) => break, // malformed XML: keep whatever was read so far
        };
        let start = match &event {
            Event::Start(e) | Event::Empty(e) => e,
            _ => continue,
        };
        if start.local_name().as_ref() != b"contact" {
            continue;
        }
        let mut id: Option<String> = None;
        let mut name: Option<String> = None;
        for attr in start.attributes().filter_map(Result::ok) {
            match attr.key.local_name().as_ref() {
                b"id" => id = attr.unescape_value().ok().map(|v| v.into_owned()),
                b"name" => name = attr.unescape_value().ok().map(|v| v.into_owned()),
                _ => {}
            }
        }
        let (Some(id), Some(name)) = (id, name) else { continue };
        let id = id.to_ascii_lowercase();
        let name = name.trim();
        if is_contact_id_hex16(&id) && !name.is_empty() {
            out.insert(id, name.to_owned());
        }
    }
    out
}

/// Convert a `[Picasa] date=` OLE Automation date to `YYYY-MM-DD`: a whole
/// number of days since 1899-12-30, the fractional part being time of day,
/// which a folder date has no use for and this drops by truncating. `None` for
/// a negative value or a year outside 1900..2100 -- the ini corpus has no
/// legitimate folder date outside that range, so anything there is corrupt.
fn ole_date_to_ymd(f: f64) -> Option<String> {
    if !f.is_finite() || f < 0.0 {
        return None;
    }
    let base = time::Date::from_calendar_date(1899, time::Month::December, 30).ok()?;
    let date = base.checked_add(time::Duration::days(f.trunc() as i64))?;
    if date.year() < 1900 || date.year() > 2100 {
        return None;
    }
    Some(format!("{:04}-{:02}-{:02}", date.year(), u8::from(date.month()), date.day()))
}

// ── Edits: ini FileEntry -> edit-log ops ──────────────────────────────────

/// Convert a legacy `crop=rect(N N N N)` pixel rect into a normalised crop,
/// against `(width, height)`.
///
/// `width`/`height` are `files.width`/`files.height` from the DB row, which
/// `scanner::parse_exif` fills from the EXIF `PixelXDimension`/
/// `PixelYDimension` tags (falling back to `image::image_dimensions` on the
/// raw bytes when EXIF has no dimension tags). Neither path applies the EXIF
/// orientation transform, so these are the file's *as-stored* dimensions --
/// the same space a 90-degree EXIF orientation would swap. This function
/// assumes Picasa's legacy pixel coordinates are defined in that same
/// as-stored space, swapping `width`/`height` when `rotated_odd` (a
/// `rotate=rotate(1|3)` op precedes this crop) so the normalised rect lands
/// against the dimensions the ROTATE op actually produces -- mirroring how
/// `crop64` rects are normalised against the already-rotated image. Unverified
/// against real photos: legacy pixel crops are 22 files in the whole corpus,
/// all `Picasa.ini`-only; flagged here for a follow-up eyeball pass.
///
/// Returns `None` when either dimension is unavailable (0 or absent).
fn legacy_crop_to_normalized(
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
    width: i64,
    height: i64,
    rotated_odd: bool,
) -> Option<(f32, f32, f32, f32)> {
    let (w, h) = if rotated_odd { (height, width) } else { (width, height) };
    if w <= 0 || h <= 0 {
        return None;
    }
    let l = left as f64 / w as f64;
    let t = top as f64 / h as f64;
    let r = right as f64 / w as f64;
    let b = bottom as f64 / h as f64;
    Some((l as f32, t as f32, r as f32, b as f32))
}

/// Tallies produced while building one file's edit-op list, folded into
/// `ImportReport` by `import_root` -- but only for a file that ends up with a
/// non-empty op list; see `import_root`'s comment on the edits block for why
/// (idempotency: a file whose whole chain skips to nothing must report
/// nothing, or a second run over the same untouched ini would re-report the
/// same skips every time).
#[derive(Debug, Default, PartialEq)]
struct OpBuildStats {
    /// The chain contained `tilt` (set once per file, regardless of chain
    /// length or how many crop64s it took down with it).
    tilt_chain_skipped: bool,
    /// Filter-chain (or standalone-crop) tokens seen but not turned into an
    /// op: an unrecognized token, a repeated tone token, a degenerate or
    /// unparseable crop rect. Does NOT include `tilt` itself or a crop64
    /// dropped because of it -- `tilt_chain_skipped` already accounts for
    /// those; counting them here too would double-report the same decision.
    filters_tokens_skipped: u32,
}

/// Build the edit-op list imported for one file's parsed ini entry. `dims` is
/// the file's stored `(width, height)` from the DB row (`None` when either is
/// unknown), needed only for a legacy pixel crop.
///
/// Op order:
///   1. `rotate=rotate(N)`, N in 1..=3, first (Picasa applies orientation
///      before the filter chain; the chain's crop64 rects are normalised
///      against the rotated image).
///   2. The `filters=` chain, in chain order: `crop64` decodes via the same
///      rect64 decoder as the standalone `crop=` key; `enhance`/`autolight`/
///      `autocolor` toggle on, at most one each (a repeat keeps the first);
///      every other token (finetune2, fill, sat, redeye, glow2, warm, sepia,
///      named Picasa-3.9 effects, anything unrecognized) is skipped and
///      tallied. EXCEPT: if the chain contains `tilt`, the tilt and every
///      `crop64` in that chain are dropped instead of imported (see the
///      block below), tone toggles and rotate still apply.
///   3. A standalone `crop=` key, ONLY when the chain contributed no crop64
///      for this file.
///
/// Crops are pushed via `edits::push_crop`, which replaces a trailing crop
/// rather than composing with it -- correct here too: a chain with two
/// crop64 tokens (corpus-observed) should keep the later one, not stack them.
fn build_edit_ops(entry: &FileEntry, dims: Option<(i64, i64)>) -> (Vec<EditOp>, OpBuildStats) {
    let mut ops = Vec::new();
    let mut stats = OpBuildStats::default();

    // 1. Rotate first.
    if let Some(n) = entry.rotate {
        if (1..=3).contains(&n) {
            ops.push(EditOp::Rotate { turns: n });
        }
    }
    let rotated_odd = matches!(entry.rotate, Some(1) | Some(3));

    // 2. The filter chain, in order.
    let mut crop_from_chain = false;
    if let Some(raw) = &entry.filters {
        let tokens = parse_filters(raw);
        let has_tilt = tokens.iter().any(|t| t.name == "tilt");
        if has_tilt {
            // TILT RULE: our own Tilt op auto-zooms internally, and every tilt
            // in the corpus is followed by a crop64 that looks like Picasa's
            // own companion crop for the rotation -- importing both would
            // double-crop. The amount-to-degrees mapping is also unverified
            // (only 24 corpus files carry tilt). Deferred to a follow-up with
            // eyeball verification against real photos.
            stats.tilt_chain_skipped = true;
        }

        let mut enhance_seen = false;
        let mut autolight_seen = false;
        let mut autocolor_seen = false;
        for token in &tokens {
            match token.name.as_str() {
                "tilt" => {} // accounted for above, not per-token
                "crop64" if has_tilt => {} // dropped along with the tilt chain
                "crop64" => match token.fields.get(1).and_then(|hex| parse_rect64(hex)) {
                    Some(Crop::Normalized { left, top, right, bottom })
                        if left < right && top < bottom =>
                    {
                        edits::push_crop(
                            &mut ops,
                            left as f32,
                            top as f32,
                            right as f32,
                            bottom as f32,
                        );
                        crop_from_chain = true;
                    }
                    _ => stats.filters_tokens_skipped += 1, // degenerate or unparseable
                },
                "enhance" if !enhance_seen => {
                    ops.push(EditOp::Enhance);
                    enhance_seen = true;
                }
                "autolight" if !autolight_seen => {
                    ops.push(EditOp::AutoLight);
                    autolight_seen = true;
                }
                "autocolor" if !autocolor_seen => {
                    ops.push(EditOp::AutoColor);
                    autocolor_seen = true;
                }
                // Unrecognized token, or a repeat of a tone token already seen.
                _ => stats.filters_tokens_skipped += 1,
            }
        }
    }

    // 3. Standalone crop, only when the chain contributed none.
    if !crop_from_chain {
        match &entry.crop {
            Some(Crop::Normalized { left, top, right, bottom }) => {
                if left < right && top < bottom {
                    edits::push_crop(&mut ops, *left as f32, *top as f32, *right as f32, *bottom as f32);
                } else {
                    stats.filters_tokens_skipped += 1;
                }
            }
            Some(Crop::LegacyPixels { left, top, right, bottom }) => {
                let normalized = dims.and_then(|(w, h)| {
                    legacy_crop_to_normalized(*left, *top, *right, *bottom, w, h, rotated_odd)
                });
                match normalized {
                    Some((l, t, r, b)) if l < r && t < b => edits::push_crop(&mut ops, l, t, r, b),
                    _ => stats.filters_tokens_skipped += 1,
                }
            }
            None => {}
        }
    }

    (ops, stats)
}

// ── Import ────────────────────────────────────────────────────────────────────

/// Summary of one import run, returned to the caller.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ImportReport {
    /// Per-file sections whose name matched a file qicasa has indexed.
    pub files_matched: u32,
    /// Files where a blank rating was filled with a 5-star rating.
    pub stars_applied: u32,
    /// Files where a blank caption was filled from the ini.
    pub captions_applied: u32,
    /// Per-file sections whose name did not match any indexed file.
    pub sections_skipped: u32,
    /// `Picasa.ini` / `.picasa.ini` files that exist but could not be read.
    pub ini_files_unparseable: u32,
    /// Folders where a `[Picasa]` name/date/description was applied to the
    /// sidecar `folder` object. One per folder, regardless of how many of the
    /// three fields were set.
    pub folder_meta_applied: u32,

    // ── Edits: edits ───────────
    /// Files that gained a new edit log this run.
    pub edits_files: u32,
    /// Rotate ops imported (0 or 1 per file).
    pub rotates: u32,
    /// Crop ops imported, from a filter-chain `crop64` or a standalone
    /// `crop=` key (0 or 1 per file).
    pub crops: u32,
    /// Tone-toggle ops imported: enhance, autolight, autocolor combined
    /// (0-3 per file).
    pub tone_ops: u32,
    /// Files whose `filters=` chain contained `tilt`: the tilt and every
    /// crop64 in that chain were dropped (see `build_edit_ops`). Only
    /// tallied for a file that ended up with a non-empty op list.
    pub tilt_chains_skipped: u32,
    /// Filter-chain (or standalone-crop) tokens seen but not turned into an
    /// op: unrecognized tokens, a repeated tone token, a degenerate or
    /// unparseable crop rect. Same non-empty-op-list gating as
    /// `tilt_chains_skipped`.
    pub filters_tokens_skipped: u32,
    /// Files where the ini had edit data to import but the sidecar already
    /// carried an edit log (qicasa's own, or an earlier import run): the
    /// plan's "existing qicasa data wins" invariant, applied to edits.
    pub edits_skipped_existing: u32,

    // ── Album pass: albums ───────────────────────────────────────
    /// New albums created from a `[.album:<hex>]` token with no existing
    /// `picasa_token` match.
    pub picasa_albums_created: u32,
    /// Photo memberships actually appended to an album this run. A file
    /// already a member of the album adds nothing and is not counted.
    pub picasa_memberships_added: u32,

    // ── Places ───────────────────────
    /// `geotag=` values written to the sidecar as a `source: "picasa"`
    /// location: the file had no EXIF GPS and no sidecar location yet.
    pub geotags_applied: u32,
    /// `geotag=` values recorded here only, because the file carries EXIF
    /// GPS (the camera's record wins; the ini value is never written).
    pub geotag_skipped_has_exif: u32,

    // ── Faces ────────────────────────────────────
    /// `FaceTag`s newly written into sidecars from `[Contacts2]` + `faces=`
    /// data, or from a name Picasa's own data folder resolved. Both paths only
    /// ever add a tag with no overlapping existing rect; an id resolved from
    /// the data folder that instead lands on an existing rect renames it
    /// (counted in `faces_renamed`) rather than being dropped. A second run
    /// typically adds zero even though the same file is revisited, and an XMP
    /// import that already named the rect blocks an older `[Contacts2]`-only
    /// spelling of the same face.
    pub faces_imported: u32,
    /// `faces=` rects whose contact id had no resolvable name -- not
    /// counting the `ffffffffffffffff` unconfirmed-suggestion sentinel,
    /// which is skipped entirely.
    pub faces_unresolved: u32,
    /// Existing same-rect tags renamed because the resolved name came from
    /// Picasa's own data folder: that folder's `db3` and `contacts.xml` are
    /// both newer generations than any in-scope `[Contacts2]` cache, so for
    /// these ids alone a same-rect tag is renamed instead of left alone. A
    /// name resolved only through `[Contacts2]` never renames anything.
    pub faces_renamed: u32,
    /// Names read from the configured Picasa data folder this run
    /// (`picasa_db3::picasa_names`), combining its `db3` and `contacts.xml`
    /// sources, if `picasa_data_dir` was set. These names win over
    /// `[Contacts2]` on a shared id, since both sources postdate every ini in
    /// scope.
    pub picasa_names_loaded: u32,
    /// `picasa_data_dir` was set but its `db3` folder could not be read
    /// (missing, or a `.pmp` file didn't parse); the import still ran on
    /// whatever `[Contacts2]` and `contacts.xml` names it had.
    pub picasa_db3_error: Option<String>,
    /// `picasa_data_dir` was set but its `contacts/contacts.xml` could not be
    /// read; the import still ran on whatever `[Contacts2]` and `db3` names
    /// it had.
    pub picasa_contacts_error: Option<String>,

    // ── Faces from db3 itself ─────────────────────
    /// `FaceTag`s newly written from Picasa's own per-image face rects in
    /// `db3` (person-linked rows only), for photos where no existing tag
    /// overlaps at IoU > 0.5. Rects the ini's `faces=` already supplied dedup
    /// against it and are not counted.
    pub db3_faces_imported: u32,
    /// Person-linked `db3` faces whose contact id had no resolvable name (or
    /// whose file's orientation could not be read to rotate the rect).
    pub db3_faces_unresolved: u32,
    /// Why `db3`'s face rects were skipped or partly skipped, if they were:
    /// a data folder with no "Picasa saw this library at" prefix set, or a
    /// `db3` whose `thumbindex.db`/face columns could not be read.
    pub db3_faces_note: Option<String>,
}

/// Read and parse an ini file at `path`. Returns `None` if the file doesn't
/// exist (the common case: not every folder has one); bumps
/// `ini_files_unparseable` and returns `None` on any other read error.
fn read_ini(path: &Path, report: &mut ImportReport) -> Option<PicasaIni> {
    match std::fs::read(path) {
        Ok(bytes) => Some(PicasaIni::parse(&bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => {
            report.ini_files_unparseable += 1;
            None
        }
    }
}

/// Run the rating and caption import for every already-indexed folder under
/// `root_id`.
///
/// For each folder: read `Picasa.ini` and `.picasa.ini` (read-only; neither
/// is ever written to), apply the legacy file first and the dotted file
/// second so the dotted file's values win per key, then fill blank
/// rating/caption fields only. The sidecar is loaded and saved once per
/// folder (not once per file), matching the write path `set_rating` /
/// `set_caption` use elsewhere, and `library:folder-changed` fires once per
/// folder that actually changed.
pub fn import_root<E: ScanEmitter>(
    db: &Db,
    emitter: &E,
    albums_dir: &Path,
    root_id: i64,
    picasa_dir: Option<&Path>,
) -> Result<ImportReport, String> {
    import_root_with_db3_faces(db, emitter, albums_dir, root_id, picasa_dir, None)
}

/// [`import_root`] plus Picasa's own per-image face rects from `db3`.
///
/// `picasa_path_prefix` is where Picasa saw this root (a path on the machine
/// that wrote `db3`), mapped onto the root's own path to find each face row's
/// file; with a `picasa_dir` but no prefix the `db3` faces are skipped and
/// `db3_faces_note` says so. Person-linked rects resolve through the same id
/// -> name map as `faces=` and dedup against whatever tags the sidecar already
/// holds (IoU > 0.5) -- including the ones this run's ini pass just wrote --
/// without ever renaming an existing tag.
pub fn import_root_with_db3_faces<E: ScanEmitter>(
    db: &Db,
    emitter: &E,
    albums_dir: &Path,
    root_id: i64,
    picasa_dir: Option<&Path>,
    picasa_path_prefix: Option<&str>,
) -> Result<ImportReport, String> {
    let mut report = ImportReport::default();

    // Album import state, accumulated across every folder in this root and
    // resolved once at the end: a token's `[.album:]` section and its member
    // files can live in different folders (corpus-verified), so nothing about
    // one token can be decided mid-scan.
    let mut album_sections: HashMap<String, AlbumSection> = HashMap::new();
    let mut album_memberships: HashMap<String, Vec<(String, String)>> = HashMap::new();

    let folders = db.list_folders().map_err(|e| e.to_string())?;

    // Faces: the id-to-name map is built over every ini under the root before
    // any `faces=` line is resolved below, since a contact's name mostly lives
    // in the root ini but repeats in some folder inis too (corpus-verified) --
    // a `faces=` line in a folder scanned early must still resolve against a
    // name defined in a folder scanned later. A throwaway report absorbs this
    // pass's own unparseable-ini counting so the real per-folder loop below is
    // the only thing that tallies `ini_files_unparseable`.
    let mut contact_names: HashMap<String, String> = HashMap::new();
    for folder in folders.iter().filter(|f| f.root_id == root_id) {
        let folder_path = PathBuf::from(&folder.path);
        if is_originals_dir(&folder_path) {
            continue;
        }
        let mut discard = ImportReport::default();
        let legacy = read_ini(&folder_path.join("Picasa.ini"), &mut discard);
        let dotted = read_ini(&folder_path.join(".picasa.ini"), &mut discard);
        let merged = match (legacy, dotted) {
            (None, None) => continue,
            (Some(p), None) => p,
            (None, Some(d)) => d,
            (Some(p), Some(d)) => p.merge_onto(d),
        };
        contact_names.extend(merged.contacts2());
    }

    // Faces, Picasa's own data folder (db3 and contacts.xml): a newer name
    // source than any in-scope ini, read once for the root after the ini pass
    // above so a shared id resolves to db3's or contacts.xml's spelling rather
    // than an ini's. `picasa_ids` records which ids it named at all -- that
    // set, not the name, is what tells the per-file loop below which merge
    // rule a given tag's id gets.
    let mut picasa_ids: HashSet<String> = HashSet::new();
    if let Some(dir) = picasa_dir {
        let picasa = picasa_db3::picasa_names(dir);
        report.picasa_names_loaded = picasa.names.len() as u32;
        report.picasa_db3_error = picasa.db3_error;
        report.picasa_contacts_error = picasa.contacts_error;
        picasa_ids.extend(picasa.names.keys().cloned());
        contact_names.extend(picasa.names);
    }

    // Picasa's own per-image face rects: read once, keyed by the local file
    // path the prefix rule maps each row to. Needs both the data folder and
    // the prefix; the prefix maps onto this root.
    // Keyed by `lookup_key`: Picasa's recorded case need not match the disk's
    // on Windows.
    let mut db3_faces: HashMap<String, Vec<picasa_db3::Db3Face>> = HashMap::new();
    if let Some(dir) = picasa_dir {
        let root_path = db
            .list_roots()
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|r| r.id == root_id)
            .map(|r| PathBuf::from(r.path));
        let prefix = effective_picasa_prefix(
            picasa_path_prefix,
            root_path.as_deref().map(crate::pathkey::to_key).as_deref(),
            cfg!(windows),
        );
        match prefix {
            None => {
                report.db3_faces_note = Some(
                    "db3's own face rects were skipped: set \"Picasa saw this library at\" to read them".to_owned(),
                );
            }
            Some(prefix) => {
                if let Some(root_path) = root_path {
                    let (_, db3_dir) = picasa_db3::resolve_dirs(dir);
                    match picasa_db3::face_tags(&db3_dir, &[(prefix, root_path)]) {
                        Ok(rows) => {
                            for (path, faces) in rows {
                                db3_faces.entry(lookup_key(&path, cfg!(windows))).or_default().extend(faces);
                            }
                        }
                        Err(e) => report.db3_faces_note = Some(format!("db3's own face rects could not be read: {e}")),
                    }
                }
            }
        }
    }
    let db3_dirs: HashSet<String> = db3_faces
        .keys()
        .filter_map(|k| crate::pathkey::key_parent(k).map(str::to_owned))
        .collect();

    for folder in folders.into_iter().filter(|f| f.root_id == root_id) {
        let folder_path = PathBuf::from(&folder.path);
        if is_originals_dir(&folder_path) {
            continue;
        }

        let files = db.list_files(folder.id).map_err(|e| e.to_string())?;
        if files.is_empty() {
            continue;
        }

        let legacy = read_ini(&folder_path.join("Picasa.ini"), &mut report);
        let dotted = read_ini(&folder_path.join(".picasa.ini"), &mut report);
        let merged = match (legacy, dotted) {
            // No ini, but db3 holds faces for a file here: carry on with an
            // empty ini so the db3 pass below still runs.
            (None, None) if db3_dirs.contains(&lookup_key(&folder_path, cfg!(windows))) => PicasaIni::parse(b""),
            (None, None) => continue,
            (Some(p), None) => p,
            (None, Some(d)) => d,
            (Some(p), Some(d)) => p.merge_onto(d),
        };

        // Albums: fold this folder's `[.album:<hex>]` sections into the
        // root-wide token map before the per-file loop below skips them as
        // reserved sections. The same token's section repeats across folders
        // with the same name in the corpus; see `merge_album_section` for the
        // dedupe rule.
        for token in merged.section_names().filter_map(|n| n.strip_prefix(".album:")) {
            let section = merged.album_section(token).unwrap_or_default();
            album_sections
                .entry(token.to_owned())
                .and_modify(|existing| merge_album_section(existing, section.clone()))
                .or_insert(section);
        }

        // Keyed by folded name: an ini section's case need not match the file's.
        let by_name: HashMap<String, &FileRow> =
            files.iter().map(|f| (name_key(&f.name, cfg!(windows)).into_owned(), f)).collect();

        // Held for this folder's whole load-to-save span:
        // `write_sidecar_field` or the face persister could touch the same
        // folder while this per-file loop runs. Dropped explicitly right after
        // `save` below on the write path; on the no-op path (`continue` a few
        // lines down) it drops on its own when the iteration ends.
        let sidecar_lock = sidecar::write_lock();
        let mut sf = sidecar::load(&folder_path)
            .map_err(|e| format!("sidecar load error in {}: {e}", folder_path.display()))?
            .unwrap_or_else(sidecar::SidecarFile::new);

        let mut touched: Vec<String> = Vec::new();

        // Folder metadata: fill the sidecar's `folder` object from `[Picasa]`
        // name/date/description, same don't-overwrite-existing rule as the
        // per-file fields below.
        let mut folder_meta_touched = false;
        if let Some(picasa) = merged.picasa_section() {
            let fm = sf.folder.get_or_insert_with(Default::default);
            if fm.name.is_none() {
                if let Some(name) = picasa.name {
                    fm.name = Some(name);
                    folder_meta_touched = true;
                }
            }
            if fm.date.is_none() {
                let parsed = picasa.date.as_deref().and_then(|d| d.parse::<f64>().ok()).and_then(ole_date_to_ymd);
                if let Some(date) = parsed {
                    fm.date = Some(date);
                    folder_meta_touched = true;
                }
            }
            if fm.description.is_none() {
                if let Some(description) = picasa.description {
                    fm.description = Some(description);
                    folder_meta_touched = true;
                }
            }
            if folder_meta_touched {
                report.folder_meta_applied += 1;
            }
        }

        for name in merged.section_names() {
            if is_reserved_section(name) {
                continue;
            }
            let Some(&file_row) = by_name.get(name_key(name, cfg!(windows)).as_ref()) else {
                report.sections_skipped += 1;
                continue;
            };
            report.files_matched += 1;
            let entry = merged.file_entry(name).unwrap_or_default();
            // From here on the file's own spelling: it keys the sidecar, the
            // path and the album entry (identical to the section name off Windows).
            let name = file_row.name.as_str();

            let sidecar_entry = sf.files.entry(name.to_owned()).or_default();
            let mut this_touched = false;

            if entry.star && sidecar_entry.rating == 0 {
                sidecar_entry.rating = 5;
                report.stars_applied += 1;
                this_touched = true;
            }

            // Edits: runs before the caption block below borrows
            // `entry.caption` out by value -- this only ever borrows `entry`,
            // so it has to come first. Existing qicasa edits are never touched
            // (same rule as rating/caption above): a file whose sidecar entry
            // already carries an edit log is counted and left alone, its ini
            // rotate/crop/filters never even parsed. This also makes
            // report-idempotency trivial for that side: whether the ini has
            // anything importable or not, "already has edits" is the same fact
            // on every run.
            //
            // The other side (`build_edit_ops` below) needs its own care: its
            // per-token tallies (`tilt_chains_skipped`, `filters_tokens_skipped`)
            // are only added to the report when the resulting op list is
            // non-empty. A file whose whole chain skips to nothing (e.g. a
            // bare tilt+crop64 pair with no other data) writes nothing to the
            // sidecar, so with no op list ever written there's no "already
            // has edits" fact for a later run to key off -- it would
            // re-parse the same ini and land on the same empty result every
            // time. Gating the tally on a non-empty result keeps that case
            // silent (and idempotent) rather than re-reporting the same skip
            // forever.
            if sidecar_entry.edits.is_none() {
                let dims = match (file_row.width, file_row.height) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
                    _ => None,
                };
                let (ops, stats) = build_edit_ops(&entry, dims);
                if !ops.is_empty() {
                    report.rotates +=
                        ops.iter().filter(|op| matches!(op, EditOp::Rotate { .. })).count() as u32;
                    report.crops +=
                        ops.iter().filter(|op| matches!(op, EditOp::Crop { .. })).count() as u32;
                    report.tone_ops += ops
                        .iter()
                        .filter(|op| {
                            matches!(op, EditOp::Enhance | EditOp::AutoLight | EditOp::AutoColor)
                        })
                        .count() as u32;
                    if stats.tilt_chain_skipped {
                        report.tilt_chains_skipped += 1;
                    }
                    report.filters_tokens_skipped += stats.filters_tokens_skipped;

                    sidecar_entry.edits = Some(ops);
                    report.edits_files += 1;
                    this_touched = true;
                }
            } else {
                // qicasa's own edits (or an earlier import run's) already won
                // for this file; the ini's rotate/crop/filters, if any, are
                // never even parsed. This is also what makes a second run
                // idempotent in report terms: every file the first run wrote
                // edits for now takes this branch instead of the one above.
                report.edits_skipped_existing += 1;
            }

            if let Some(caption) = entry.caption {
                if sidecar_entry.caption.is_none() {
                    sidecar_entry.caption = Some(caption);
                    report.captions_applied += 1;
                    this_touched = true;
                }
            }

            // Places: `geotag=` becomes the sidecar location with source
            // "picasa" only when nothing else locates the file. An existing
            // sidecar location (qicasa's own, or an earlier run) wins
            // silently, which also keeps a re-run a no-op; otherwise
            // `file_row.lat` can only be the EXIF value, and EXIF wins, so the
            // ini value is merely counted.
            if let Some((lat, lon)) = entry.geotag {
                if sidecar_entry.location.is_none() {
                    if file_row.lat.is_some() {
                        report.geotag_skipped_has_exif += 1;
                    } else {
                        sidecar_entry.location =
                            Some(sidecar::Location { lat, lon, source: "picasa".to_string() });
                        report.geotags_applied += 1;
                        this_touched = true;
                    }
                }
            }

            // Faces: resolve this file's `faces=` line, if any, against the
            // root-wide contact map built above, and merge the result into the
            // sidecar entry's tag list. Two tiers, by where the resolved name
            // came from:
            //   - `[Contacts2]` only: the older rule. A tag is added if its
            //     rect has no existing tag at IoU > 0.5; otherwise it is
            //     dropped outright, never renaming what is there -- the ini
            //     and an XMP import can tag the same rect under different
            //     spellings, the ini being the older generation, so an ini
            //     import running after an XMP import must not clobber a
            //     name that import already wrote.
            //   - Picasa's own data folder (db3 and/or contacts.xml): newer
            //     than any in-scope `[Contacts2]` cache (db3 is Picasa's live
            //     store; contacts.xml is written after Picasa wrote XMP into
            //     the files), so a same-rect match is renamed rather than
            //     dropped, via `faces::merge_tags_prefer_new` -- the same
            //     rule 8.7 uses for XMP over ini.
            if let Some(faces_raw) = &entry.faces {
                let file_path = folder_path.join(name);
                let (new_tags, unresolved) =
                    resolve_face_tags_for_file(faces_raw, &contact_names, file_row.orientation, &file_path);
                report.faces_unresolved += unresolved;
                let existing = sidecar_entry.faces.get_or_insert_with(Vec::new);

                let (from_picasa_dir, from_ini_only): (Vec<_>, Vec<_>) =
                    new_tags.into_iter().partition(|(_, id)| picasa_ids.contains(id));

                if !from_picasa_dir.is_empty() {
                    let incoming: Vec<sidecar::FaceTag> =
                        from_picasa_dir.into_iter().map(|(tag, _)| tag).collect();
                    let merge = crate::faces::merge_tags_prefer_new(existing, incoming);
                    report.faces_imported += merge.added;
                    report.faces_renamed += merge.renamed;
                    if merge.added > 0 || merge.renamed > 0 {
                        this_touched = true;
                    }
                }

                for (tag, _) in from_ini_only {
                    let is_dup = existing.iter().any(|t| crate::faces::rect_iou(t.rect, tag.rect) > 0.5);
                    if !is_dup {
                        existing.push(tag);
                        report.faces_imported += 1;
                        this_touched = true;
                    }
                }
            }

            // A sidecar entry must carry a hash (sidecar design): it is the
            // key that re-associates a renamed file with its metadata, and
            // under the on-demand hashing model most files have no
            // `files.hash` yet at import time. The album import needs the same
            // hash to key membership by content rather than path, so both
            // reasons share one `ensure_file_hash` call per file: cost stays
            // proportional to what import actually changes, and a file that
            // qualifies for both never gets hashed twice.
            let needs_hash = this_touched || !entry.albums.is_empty();
            let resolved_hash = if needs_hash {
                let known = if sidecar_entry.hash.is_empty() {
                    file_row.hash.clone()
                } else {
                    Some(sidecar_entry.hash.clone())
                };
                let file_path = folder_path.join(name);
                Some(crate::ensure_file_hash(db, file_row.id, &file_path, known)?)
            } else {
                None
            };

            if this_touched {
                if let Some(hash) = &resolved_hash {
                    sidecar_entry.hash = hash.clone();
                }
                touched.push(name.to_owned());
            }

            // Albums: stash this file's album memberships by token.
            // `apply_album_import` resolves tokens to albums once every folder
            // in the root has been scanned, so a token whose section lives in
            // a different folder (or in none at all -- the corpus's defensive
            // case) still lands its members correctly.
            if !entry.albums.is_empty() {
                let hash = resolved_hash
                    .clone()
                    .expect("resolved_hash is Some whenever entry.albums is non-empty");
                let path_str = crate::pathkey::to_key(&folder_path.join(name));
                for token in &entry.albums {
                    album_memberships
                        .entry(token.clone())
                        .or_default()
                        .push((hash.clone(), path_str.clone()));
                }
            }
        }

        // db3's own face rects: person-linked faces Picasa holds per image,
        // including photos with no ini section at all. Rects are raw-JPEG
        // space like `faces=` (identical to the ini's rect on every face both
        // carry) so they rotate the same way. Add-only: a tag already
        // overlapping at IoU > 0.5 -- the ini's, an XMP import's, or one made
        // in qicasa -- is left as it is.
        for file_row in &files {
            let file_path = folder_path.join(&file_row.name);
            let Some(faces) = db3_faces.get(&lookup_key(&file_path, cfg!(windows))) else { continue };
            let orientation = match file_row.orientation {
                Some(o) => Some(o),
                None => match scanner::read_file_prefix(&file_path, scanner::QUICK_PREFIX_BYTES) {
                    Ok(prefix) => scanner::orientation_of(&prefix, file_path.extension().and_then(|e| e.to_str()).unwrap_or("")),
                    Err(_) => {
                        report.db3_faces_unresolved += faces.len() as u32;
                        continue;
                    }
                },
            };
            let mut tags = sf.files.get(&file_row.name).and_then(|e| e.faces.clone()).unwrap_or_default();
            let mut added = 0u32;
            for face in faces {
                let Some(name) = contact_names.get(&face.contact_id) else {
                    report.db3_faces_unresolved += 1;
                    continue;
                };
                let rect = crate::faces::rotate_rect_raw_to_oriented(face.rect, orientation);
                if !tags.iter().any(|t| crate::faces::rect_iou(t.rect, rect) > 0.5) {
                    tags.push(sidecar::FaceTag { rect, name: name.clone() });
                    added += 1;
                }
            }
            if added == 0 {
                continue;
            }
            report.db3_faces_imported += added;
            let entry = sf.files.entry(file_row.name.clone()).or_default();
            entry.faces = Some(tags);
            // Same hash-before-write rule as the per-section loop above.
            let known = if entry.hash.is_empty() { file_row.hash.clone() } else { Some(entry.hash.clone()) };
            entry.hash = crate::ensure_file_hash(db, file_row.id, &file_path, known)?;
            if !touched.contains(&file_row.name) {
                touched.push(file_row.name.clone());
            }
        }

        if touched.is_empty() && !folder_meta_touched {
            continue; // nothing to write: keeps a re-run a true no-op
        }

        // Write the sidecar once for the whole folder, then update the DB
        // cache through the same two calls the scanner uses when it reloads
        // a changed sidecar (apply_sidecar_meta + set_folder_sidecar_mtime),
        // so the stored mtime matches disk and a rescan doesn't re-detect
        // this write as an external change.
        sidecar::save(&folder_path, &sf)
            .map_err(|e| format!("sidecar save error in {}: {e}", folder_path.display()))?;
        drop(sidecar_lock);

        let metas: Vec<SidecarMeta> = touched
            .iter()
            .map(|name| {
                let e = sf.files.get(name);
                SidecarMeta {
                    name: name.clone(),
                    rating: e.map(|e| i64::from(e.rating)).unwrap_or(0),
                    caption: e.and_then(|e| e.caption.clone()),
                    hidden: e.map(|e| e.hidden).unwrap_or(false),
                    date_override: e.and_then(|e| e.taken.as_deref().and_then(crate::sidecar::datetime_to_ms)),
                    updated_at: e.and_then(|e| e.updated.as_deref().map(crate::rfc3339_to_ms)),
                    tags: e.map(|e| e.tag_list()).unwrap_or_default(),
                    location: e.and_then(|e| e.location.as_ref().map(|l| (l.lat, l.lon, l.source.clone()))),
                    has_edits: e.map(|e| e.has_edits()).unwrap_or(false),
                    edit_digest: e.and_then(|e| e.edit_digest()),
                }
            })
            .collect();
        db.apply_sidecar_meta(folder.id, metas).map_err(|e| e.to_string())?;

        let new_mtime = folder_path
            .join(".qicasa.json")
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);
        db.set_folder_sidecar_mtime(folder.id, new_mtime).map_err(|e| e.to_string())?;

        if folder_meta_touched {
            let (name, date_ms, hidden) = match &sf.folder {
                Some(fm) => (fm.name.clone(), fm.date.as_deref().and_then(sidecar::date_to_ms), fm.hidden),
                None => (None, None, false),
            };
            db.set_folder_meta(folder.id, name, date_ms, None, hidden).map_err(|e| e.to_string())?;
        }

        emitter.emit_folder_changed(folder.id);
    }

    let albums_changed =
        apply_album_import(db, albums_dir, album_sections, album_memberships, &mut report)?;
    if albums_changed {
        emitter.emit_albums_changed();
    }

    Ok(report)
}

/// Merge one folder's `[.album:<token>]` section onto the root-wide entry for
/// that token (the album-pass dedupe rule): a non-empty field wins over an
/// empty one regardless of scan order; when both are non-empty, the
/// later-scanned folder's value wins. In practice the corpus's repeated
/// sections agree, so this only matters for the degenerate case of two folders
/// disagreeing.
fn merge_album_section(existing: &mut AlbumSection, incoming: AlbumSection) {
    if incoming.name.is_some() {
        existing.name = incoming.name;
    }
    if incoming.date.is_some() {
        existing.date = incoming.date;
    }
}

/// Parse a `[.album:<hex>] date=` value (`YYYY-MM-DDTHH:MM:SS±HH:MM`) into an
/// RFC 3339 UTC timestamp for a new album's `created` field. `None` on
/// anything that doesn't parse as RFC 3339 (missing date, or a shape the
/// corpus doesn't produce); `apply_album_import` falls back to "now" in that
/// case, same as `albums::create` does for a user-created album.
fn parse_album_date(raw: &str) -> Option<String> {
    let dt = time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339).ok()?;
    dt.to_offset(time::UtcOffset::UTC)
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// The album pass: resolve every album token collected while scanning the root
/// -- referenced by a section, by a file's membership, or both -- into a
/// qicasa album keyed on `picasa_token`, so a rename survives re-import and a
/// second run over unchanged inis writes nothing.
///
/// "Changed" is tracked explicitly per album (new, or gained at least one
/// membership) rather than inferred from the report counts, so an unchanged
/// album is never re-saved: `add_photos` always bumps `updated` even when it
/// adds nothing, and that in-memory bump must not reach disk on a no-op run.
/// Returns whether any album changed, so the caller emits `albums:changed`
/// at most once for the whole run.
fn apply_album_import(
    db: &Db,
    albums_dir: &Path,
    album_sections: HashMap<String, AlbumSection>,
    mut album_memberships: HashMap<String, Vec<(String, String)>>,
    report: &mut ImportReport,
) -> Result<bool, String> {
    let all_tokens: BTreeSet<String> =
        album_sections.keys().cloned().chain(album_memberships.keys().cloned()).collect();
    if all_tokens.is_empty() {
        return Ok(false);
    }

    let mut by_token: HashMap<String, Album> = albums::load_all(albums_dir)
        .into_iter()
        .filter_map(|a| a.picasa_token.clone().map(|token| (token, a)))
        .collect();

    let mut any_changed = false;
    for token in &all_tokens {
        let (mut album, just_created) = match by_token.remove(token) {
            Some(existing) => (existing, false),
            None => {
                let section = album_sections.get(token).cloned().unwrap_or_default();
                let name = section.name.unwrap_or_else(|| {
                    format!("Picasa album {}", &token[..token.len().min(8)])
                });
                let created = section.date.as_deref().and_then(parse_album_date);
                (albums::new_from_picasa(&name, token.clone(), created), true)
            }
        };

        let entries = album_memberships.remove(token).unwrap_or_default();
        let before = album.photos.len();
        albums::add_photos(&mut album, entries);
        let added = (album.photos.len() - before) as u32;

        if just_created {
            report.picasa_albums_created += 1;
        }
        report.picasa_memberships_added += added;

        if just_created || added > 0 {
            albums::save(albums_dir, &album).map_err(|e| format!("album write error: {e}"))?;
            let updated_ms = crate::rfc3339_to_ms(&album.updated);
            let hashes: Vec<String> = album.photos.iter().map(|p| p.hash.clone()).collect();
            db.upsert_album_mirror(&album.id, &album.name, updated_ms, &hashes)
                .map_err(|e| e.to_string())?;
            any_changed = true;
        }
    }

    Ok(any_changed)
}

/// The prefix the db3 path map starts from. A non-empty user setting wins.
/// Left empty it is skipped (`None`), except on a Windows host, where Picasa
/// recorded this machine's own paths: the root's own key maps onto itself.
fn effective_picasa_prefix(prefix: Option<&str>, root_key: Option<&str>, windows: bool) -> Option<String> {
    match prefix.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => Some(p.to_owned()),
        None if windows => root_key.map(str::to_owned),
        None => None,
    }
}

/// Folded form of a file name for matching ini section names to files.
fn name_key(name: &str, windows: bool) -> std::borrow::Cow<'_, str> {
    crate::pathkey::fold_with(name, windows)
}

/// Folded key of a local path, for joining Picasa's recorded paths to
/// folder/file paths from the DB (case-insensitive on Windows only).
fn lookup_key(path: &Path, windows: bool) -> String {
    let key = crate::pathkey::key_from_str(&path.to_string_lossy(), windows);
    crate::pathkey::fold_with(&key, windows).into_owned()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picasa_prefix_defaults_to_the_root_only_on_windows() {
        assert_eq!(effective_picasa_prefix(None, Some("C:/photos"), true).as_deref(), Some("C:/photos"));
        assert_eq!(effective_picasa_prefix(Some("  "), Some("C:/photos"), true).as_deref(), Some("C:/photos"));
        assert_eq!(effective_picasa_prefix(Some(" D:/old "), Some("C:/photos"), true).as_deref(), Some("D:/old"));
        assert_eq!(effective_picasa_prefix(None, Some("/lib"), false), None);
        assert_eq!(effective_picasa_prefix(Some(""), Some("/lib"), false), None);
        assert_eq!(effective_picasa_prefix(Some("D:/old"), Some("/lib"), false).as_deref(), Some("D:/old"));
        assert_eq!(effective_picasa_prefix(None, None, true), None);
    }

    #[test]
    fn picasa_joins_fold_case_on_windows_only() {
        assert_eq!(name_key("A.JPG", true), name_key("a.jpg", true));
        assert_ne!(name_key("A.JPG", false), name_key("a.jpg", false));
        let a = lookup_key(Path::new("C:/Photos/Trip/A.JPG"), true);
        assert_eq!(a, lookup_key(Path::new("c:/photos/trip/a.jpg"), true));
        assert_ne!(lookup_key(Path::new("/p/A.jpg"), false), lookup_key(Path::new("/p/a.jpg"), false));
    }

    // ── Parser: grammar ──────────────────────────────────────────────────────

    #[test]
    fn parses_star_caption_rotate_albums() {
        let ini = PicasaIni::parse(
            b"[img.jpg]\nstar=yes\ncaption=Sunset\nrotate=rotate(2)\nalbums=abc123,def456\n",
        );
        let entry = ini.file_entry("img.jpg").unwrap();
        assert_eq!(
            entry,
            FileEntry {
                star: true,
                caption: Some("Sunset".to_owned()),
                rotate: Some(2),
                albums: vec!["abc123".to_owned(), "def456".to_owned()],
                crop: None,
                filters: None,
                faces: None,
                geotag: None,
            }
        );
    }

    #[test]
    fn star_only_yes_is_true_other_values_ignored() {
        let ini = PicasaIni::parse(b"[a.jpg]\nstar=yes\n[b.jpg]\nstar=no\n[c.jpg]\ncaption=x\n");
        assert!(ini.file_entry("a.jpg").unwrap().star);
        assert!(!ini.file_entry("b.jpg").unwrap().star);
        assert!(!ini.file_entry("c.jpg").unwrap().star);
    }

    #[test]
    fn rotate_out_of_range_is_ignored() {
        let ini = PicasaIni::parse(b"[a.jpg]\nrotate=rotate(9)\n");
        assert_eq!(ini.file_entry("a.jpg").unwrap().rotate, None);
    }

    // ── Parser: duplicate-section merge ──────────────────────────────────────

    #[test]
    fn duplicate_sections_merge_instead_of_erroring() {
        // Corpus's own failure case: a repeated [encoding] header. Also cover
        // a per-file section split across two occurrences.
        let ini = PicasaIni::parse(
            b"[encoding]\nutf8=1\n[encoding]\nutf8=1\n[a.jpg]\nstar=yes\n[a.jpg]\ncaption=Later\n",
        );
        let entry = ini.file_entry("a.jpg").unwrap();
        assert!(entry.star, "star from the first occurrence must survive the merge");
        assert_eq!(entry.caption.as_deref(), Some("Later"));
    }

    // ── Parser: crop ──────────────────────────────────────────────────────────

    #[test]
    fn legacy_rect_crop_parses_four_pixel_ints() {
        let ini = PicasaIni::parse(b"[a.jpg]\ncrop=rect(10 20 300 400)\n");
        assert_eq!(
            ini.file_entry("a.jpg").unwrap().crop,
            Some(Crop::LegacyPixels { left: 10, top: 20, right: 300, bottom: 400 })
        );
    }

    #[test]
    fn rect64_full_length_decodes_in_left_top_right_bottom_order() {
        // 0x8000/0x4000/0x2000/0x1000 -> 0.5 / 0.25 / 0.125 / 0.0625.
        let ini = PicasaIni::parse(b"[a.jpg]\ncrop=rect64(8000400020001000)\n");
        assert_eq!(
            ini.file_entry("a.jpg").unwrap().crop,
            Some(Crop::Normalized { left: 0.5, top: 0.25, right: 0.125, bottom: 0.0625 })
        );
    }

    #[test]
    fn rect64_short_hex_is_left_padded_to_16_digits() {
        // A single hex digit is the last nibble of the bottom word: pads to
        // "000000000000000a" -> bottom = 0x000a / 65536.
        let ini = PicasaIni::parse(b"[a.jpg]\ncrop=rect64(a)\n");
        assert_eq!(
            ini.file_entry("a.jpg").unwrap().crop,
            Some(Crop::Normalized { left: 0.0, top: 0.0, right: 0.0, bottom: 10.0 / 65536.0 })
        );
    }

    // ── Faces: Contacts2 and faces= parsing ────────────────
    // Every id/name/hex value below is synthetic -- never copied from the
    // corpus, which is personal data.

    #[test]
    fn contacts2_parses_name_as_the_first_semicolon_field() {
        let ini = PicasaIni::parse(
            b"[Contacts2]\naaaa1111aaaa1111=Test Person;test@example.com;\nbbbb2222bbbb2222=Nobody Home;;\n",
        );
        let contacts = ini.contacts2();
        assert_eq!(contacts.get("aaaa1111aaaa1111").map(String::as_str), Some("Test Person"));
        assert_eq!(contacts.get("bbbb2222bbbb2222").map(String::as_str), Some("Nobody Home"));
    }

    #[test]
    fn contacts2_is_empty_when_the_section_is_absent() {
        let ini = PicasaIni::parse(b"[a.jpg]\nstar=yes\n");
        assert!(ini.contacts2().is_empty());
    }

    /// `[Contacts]` (no `2`) is a different, unrelated grammar in the
    /// corpus and must never be read as if it were Contacts2.
    #[test]
    fn legacy_contacts_section_is_ignored() {
        let ini = PicasaIni::parse(b"[Contacts]\naaaa1111aaaa1111=owner_tag,deadbeef\n");
        assert!(ini.contacts2().is_empty());
    }

    // ── parse_contacts_xml ──────────────────

    #[test]
    fn parse_contacts_xml_reads_good_entries_and_skips_bad_ones() {
        let xml = r#"<contacts>
 <contact id="aaaa1111aaaa1111" name="Person_A" modified_time="2024-01-29T11:47:21+11:00" local_contact="1"/>
 <contact id="BBBB2222BBBB2222" name="Person_B" modified_time="2024-01-29T11:47:21+11:00" local_contact="1"/>
 <contact id="not-hex-at-all!!" name="Person_C" modified_time="2024-01-29T11:47:21+11:00" local_contact="1"/>
 <contact id="cccc3333cccc3333" name="   " modified_time="2024-01-29T11:47:21+11:00" local_contact="1"/>
</contacts>"#;
        let contacts = parse_contacts_xml(xml);
        assert_eq!(contacts.len(), 2, "the non-hex id and the blank name are both skipped");
        assert_eq!(contacts.get("aaaa1111aaaa1111").map(String::as_str), Some("Person_A"));
        assert_eq!(
            contacts.get("bbbb2222bbbb2222").map(String::as_str),
            Some("Person_B"),
            "id is lowercased before the hex check"
        );
    }

    #[test]
    fn parse_contacts_xml_malformed_input_does_not_panic() {
        let xml = r#"<contacts><contact id="aaaa1111aaaa1111" name="Person_A"/><contact id="bbbb"#;
        let contacts = parse_contacts_xml(xml);
        assert_eq!(
            contacts.get("aaaa1111aaaa1111").map(String::as_str),
            Some("Person_A"),
            "the complete entry before the truncation is still kept"
        );
    }

    #[test]
    fn parse_contacts_xml_of_empty_input_is_empty() {
        assert!(parse_contacts_xml("").is_empty());
        assert!(parse_contacts_xml("<contacts></contacts>").is_empty());
    }

    #[test]
    fn parse_faces_extracts_rect_and_contact_id_pairs() {
        let pairs = parse_faces("rect64(a),aaaa1111aaaa1111;rect64(b),bbbb2222bbbb2222");
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0].1, "aaaa1111aaaa1111");
        assert_eq!(pairs[1].1, "bbbb2222bbbb2222");
    }

    #[test]
    fn resolve_face_tags_skips_the_unconfirmed_sentinel_without_counting_it() {
        let raw = "rect64(a),ffffffffffffffff";
        let names = HashMap::new();
        let (tags, unresolved) = resolve_face_tags(raw, &names, None);
        assert!(tags.is_empty());
        assert_eq!(unresolved, 0, "the sentinel id is skipped, not counted as unresolved");
    }

    #[test]
    fn resolve_face_tags_counts_an_unknown_id_as_unresolved() {
        let raw = "rect64(a),aaaa1111aaaa1111";
        let names = HashMap::new(); // no entry for this id
        let (tags, unresolved) = resolve_face_tags(raw, &names, None);
        assert!(tags.is_empty());
        assert_eq!(unresolved, 1);
    }

    #[test]
    fn resolve_face_tags_resolves_a_known_id_and_rotates_by_orientation() {
        let raw = "rect64(3ff23b8e4de6540a),aaaa1111aaaa1111";
        let mut names = HashMap::new();
        names.insert("aaaa1111aaaa1111".to_owned(), "Test Person".to_owned());

        let (tags_raw, _) = resolve_face_tags(raw, &names, None);
        assert_eq!(tags_raw.len(), 1);
        assert_eq!(tags_raw[0].0.name, "Test Person");
        assert_eq!(tags_raw[0].1, "aaaa1111aaaa1111", "the contact id rides alongside the tag");

        let (tags_rotated, _) = resolve_face_tags(raw, &names, Some(6));
        assert_ne!(
            tags_rotated[0].0.rect, tags_raw[0].0.rect,
            "orientation 6 must actually rotate the rect, not pass it through"
        );
    }

    /// `orientation: None` (the quick pass hasn't reached this file yet)
    /// falls back to reading the file's own EXIF header, and rotates the
    /// rect exactly as passing the same orientation in directly would.
    #[test]
    fn resolve_face_tags_for_file_reads_exif_orientation_when_missing() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("a.jpg");

        let img = image::RgbImage::from_pixel(4, 3, image::Rgb([200u8, 100, 50]));
        let mut jpeg_bytes = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut jpeg_bytes), image::ImageFormat::Jpeg)
            .unwrap();
        let mut metadata = little_exif::metadata::Metadata::new();
        metadata.set_tag(little_exif::exif_tag::ExifTag::Orientation(vec![6u16]));
        metadata
            .write_to_vec(&mut jpeg_bytes, little_exif::filetype::FileExtension::JPEG)
            .unwrap();
        std::fs::write(&path, &jpeg_bytes).unwrap();

        let raw = "rect64(3ff23b8e4de6540a),aaaa1111aaaa1111";
        let mut names = HashMap::new();
        names.insert("aaaa1111aaaa1111".to_owned(), "Test Person".to_owned());

        let (tags, unresolved) = resolve_face_tags_for_file(raw, &names, None, &path);
        assert_eq!(unresolved, 0);
        let (expected, _) = resolve_face_tags(raw, &names, Some(6));
        assert_eq!(tags, expected, "orientation read from the file's own EXIF must match a passed-in Some(6)");
    }

    /// A file that cannot even be read (deleted, unreadable) has nothing to
    /// rotate its rects against: every tag on its `faces=` line is counted
    /// unresolved rather than written with a guessed orientation.
    #[test]
    fn resolve_face_tags_for_file_counts_unresolved_when_file_unreadable() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("missing.jpg"); // never written

        let raw = "rect64(3ff23b8e4de6540a),aaaa1111aaaa1111;rect64(a),bbbb2222bbbb2222";
        let mut names = HashMap::new();
        names.insert("aaaa1111aaaa1111".to_owned(), "Test Person".to_owned());

        let (tags, unresolved) = resolve_face_tags_for_file(raw, &names, None, &path);
        assert!(tags.is_empty(), "nothing can be rotated correctly without an orientation");
        assert_eq!(unresolved, 2, "both tags on the line are counted, not guessed at orientation 1");
    }

    // ── Parser: tolerance ─────────────────────────────────────────────────────

    #[test]
    fn malformed_lines_are_ignored() {
        let ini = PicasaIni::parse(
            b"stray key=value before any section\n\
              [unclosed\n\
              [a.jpg]\n\
              nonsense line without an equals sign\n\
              star=yes\n\
              caption=Hello\n",
        );
        let entry = ini.file_entry("a.jpg").unwrap();
        assert!(entry.star);
        assert_eq!(entry.caption.as_deref(), Some("Hello"));
        // The stray pre-section line and the unclosed header must not have
        // created a bogus section.
        assert!(ini.file_entry("unclosed").is_none());
    }

    #[test]
    fn crlf_input_parses_the_same_as_lf() {
        let ini = PicasaIni::parse(b"[a.jpg]\r\nstar=yes\r\ncaption=Hi\r\n");
        let entry = ini.file_entry("a.jpg").unwrap();
        assert!(entry.star);
        assert_eq!(entry.caption.as_deref(), Some("Hi"));
    }

    // ── Parser: merge_onto (basename precedence) ─────────────────────────────

    #[test]
    fn merge_onto_prefers_the_overlay_per_key() {
        let base = PicasaIni::parse(b"[a.jpg]\ncaption=Old\nstar=yes\n");
        let overlay = PicasaIni::parse(b"[a.jpg]\ncaption=New\n");
        let merged = base.merge_onto(overlay);
        let entry = merged.file_entry("a.jpg").unwrap();
        assert_eq!(entry.caption.as_deref(), Some("New"), "overlay's caption must win");
        assert!(entry.star, "base-only key must survive the merge");
    }

    // ── Import ────────────────────────────────────────────────────────────────

    use crate::db::Db;
    use crate::scanner::NoopEmitter;
    use crate::types::{FileKind, FileStat};
    use tempfile::TempDir;

    /// Build a temp DB + folder with the given files already indexed (as the
    /// stat pass would have left them) and return (db, root_id, pics_dir,
    /// albums_dir).
    ///
    /// Also writes real bytes to disk for each file: `ensure_file_hash` reads
    /// the file when a touched entry has no DB hash yet, so the fixture needs
    /// something on disk to read, matching the on-demand hashing model where
    /// most files have no `files.hash` until browsed or imported.
    fn fixture(work: &TempDir, files: &[&str]) -> (Db, i64, PathBuf, PathBuf) {
        let pics = work.path().join("pics");
        std::fs::create_dir(&pics).unwrap();
        let albums_dir = work.path().join("albums");
        std::fs::create_dir_all(&albums_dir).unwrap();
        let db = Db::open(&work.path().join("test.db")).unwrap();
        let root_id = db.add_root(&pics, None).unwrap();
        let folder_id = db.upsert_folder(root_id, &pics).unwrap();
        let stats = files
            .iter()
            .enumerate()
            .map(|(i, name)| {
                std::fs::write(pics.join(name), format!("fixture bytes for {name}")).unwrap();
                FileStat {
                    folder_id,
                    name: (*name).to_owned(),
                    size: i as i64 + 1,
                    mtime: i as i64 + 1,
                    kind: FileKind::SupportedImage,
                }
            })
            .collect();
        db.upsert_files_stat(stats).unwrap();
        (db, root_id, pics, albums_dir)
    }

    /// Build a temp DB with a single root containing two folders (`f1`, `f2`),
    /// each with the given files already indexed. The album import's
    /// cross-folder cases (token dedupe, a section in one folder with a member
    /// file in another) need two folders in the same root; `fixture` only ever
    /// builds one.
    fn two_folder_fixture(
        work: &TempDir,
        f1_files: &[&str],
        f2_files: &[&str],
    ) -> (Db, i64, PathBuf, PathBuf, PathBuf) {
        let root = work.path().join("pics");
        let f1 = root.join("f1");
        let f2 = root.join("f2");
        std::fs::create_dir_all(&f1).unwrap();
        std::fs::create_dir_all(&f2).unwrap();
        let albums_dir = work.path().join("albums");
        std::fs::create_dir_all(&albums_dir).unwrap();

        let db = Db::open(&work.path().join("test.db")).unwrap();
        let root_id = db.add_root(&root, None).unwrap();
        let f1_id = db.upsert_folder(root_id, &f1).unwrap();
        let f2_id = db.upsert_folder(root_id, &f2).unwrap();

        let mut stats = Vec::new();
        for (i, name) in f1_files.iter().enumerate() {
            std::fs::write(f1.join(name), format!("fixture bytes for {name}")).unwrap();
            stats.push(FileStat {
                folder_id: f1_id,
                name: (*name).to_owned(),
                size: i as i64 + 1,
                mtime: i as i64 + 1,
                kind: FileKind::SupportedImage,
            });
        }
        for (i, name) in f2_files.iter().enumerate() {
            std::fs::write(f2.join(name), format!("fixture bytes for {name}")).unwrap();
            stats.push(FileStat {
                folder_id: f2_id,
                name: (*name).to_owned(),
                size: i as i64 + 100,
                mtime: i as i64 + 100,
                kind: FileKind::SupportedImage,
            });
        }
        db.upsert_files_stat(stats).unwrap();
        (db, root_id, f1, f2, albums_dir)
    }

    // ── [Picasa] folder metadata ─────────────────────────────────

    #[test]
    fn ole_date_to_ymd_known_value() {
        // 1899-12-30 + 40074 days = 2009-09-18.
        assert_eq!(ole_date_to_ymd(40074.0).as_deref(), Some("2009-09-18"));
    }

    #[test]
    fn ole_date_to_ymd_drops_time_of_day_fraction() {
        assert_eq!(ole_date_to_ymd(40074.75).as_deref(), Some("2009-09-18"));
    }

    #[test]
    fn ole_date_to_ymd_rejects_negative() {
        assert_eq!(ole_date_to_ymd(-5.0), None);
    }

    #[test]
    fn import_fills_blank_rating_and_caption() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg", "b.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[a.jpg]\r\nstar=yes\r\n[b.jpg]\r\ncaption=Nice shot\r\n",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.files_matched, 2);
        assert_eq!(report.stars_applied, 1);
        assert_eq!(report.captions_applied, 1);
        assert_eq!(report.sections_skipped, 0);
        assert_eq!(report.ini_files_unparseable, 0);

        let files = db.list_files(db.list_folders().unwrap()[0].id).unwrap();
        let a = files.iter().find(|f| f.name == "a.jpg").unwrap();
        let b = files.iter().find(|f| f.name == "b.jpg").unwrap();
        assert_eq!(a.rating, 5);
        assert_eq!(b.caption.as_deref(), Some("Nice shot"));

        let sf = sidecar::load(&pics).unwrap().unwrap();
        assert_eq!(sf.files["a.jpg"].rating, 5);
        assert_eq!(sf.files["b.jpg"].caption.as_deref(), Some("Nice shot"));
    }

    #[test]
    fn geotag_parses_and_rejects_bad_values() {
        assert_eq!(parse_geotag("-33.8688,151.2093"), Some((-33.8688, 151.2093)));
        assert_eq!(parse_geotag(" 51.5 , -0.12 "), Some((51.5, -0.12)));
        assert_eq!(parse_geotag("0,0"), None);
        assert_eq!(parse_geotag("95,10"), None);
        assert_eq!(parse_geotag("10"), None);
        assert_eq!(parse_geotag("a,b"), None);
    }

    /// `geotag=` lands as a "picasa" sidecar location for a file without EXIF
    /// GPS; a file with EXIF GPS only bumps the report; an existing sidecar
    /// location is never replaced; a second run is a no-op.
    #[test]
    fn import_geotag_fills_missing_location_only() {
        use crate::types::{FileIngest, ThumbState};
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["plain.jpg", "exif.jpg", "mine.jpg"]);
        let folder_id = db.list_folders().unwrap()[0].id;
        let exif_id = db.list_files(folder_id).unwrap().iter().find(|f| f.name == "exif.jpg").unwrap().id;
        db.update_file_ingest(FileIngest {
            duration_ms: None,
            id: exif_id,
            hash: "h-exif".into(),
            taken_at: None,
            width: None,
            height: None,
            orientation: None,
            lat: Some(51.5),
            lon: Some(-0.12),
            keywords: Vec::new(),
            thumb_state: ThumbState::Generated,
        })
        .unwrap();
        let mut sf = sidecar::SidecarFile::new();
        let mine = sf.files.entry("mine.jpg".to_owned()).or_default();
        mine.hash = "h-mine".into();
        mine.location = Some(sidecar::Location { lat: 1.0, lon: 2.0, source: "user".into() });
        sidecar::save(&pics, &sf).unwrap();
        std::fs::write(
            pics.join(".picasa.ini"),
            "[plain.jpg]
geotag=-33.8688,151.2093
[exif.jpg]
geotag=10,20
[mine.jpg]
geotag=30,40
",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.geotags_applied, 1);
        assert_eq!(report.geotag_skipped_has_exif, 1);

        let sf = sidecar::load(&pics).unwrap().unwrap();
        let loc = sf.files["plain.jpg"].location.as_ref().unwrap();
        assert_eq!((loc.lat, loc.lon, loc.source.as_str()), (-33.8688, 151.2093, "picasa"));
        assert!(sf.files.get("exif.jpg").is_none_or(|e| e.location.is_none()), "EXIF is never overridden");
        assert_eq!(sf.files["mine.jpg"].location.as_ref().unwrap().source, "user");

        let rows = db.list_files(folder_id).unwrap();
        let plain = rows.iter().find(|f| f.name == "plain.jpg").unwrap();
        assert_eq!((plain.lat, plain.location_source.as_deref()), (Some(-33.8688), Some("picasa")));

        let again = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(again.geotags_applied, 0, "second run is a no-op");
    }

    /// Import writes a `FaceTag` for a resolvable id, counts an unknown id
    /// as unresolved, and skips the unconfirmed-suggestion sentinel
    /// entirely -- then a second run adds nothing further (dedup). Every
    /// id/name/hex value here is synthetic, not corpus data.
    #[test]
    fn import_writes_face_tags_and_counts_resolved_and_unresolved() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[Contacts2]\naaaa1111aaaa1111=Test Person;;\n\
             [a.jpg]\n\
             faces=rect64(3ff23b8e4de6540a),aaaa1111aaaa1111;rect64(a),bbbb2222bbbb2222;rect64(b),ffffffffffffffff\n",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.faces_imported, 1, "only the id with a known name is written");
        assert_eq!(report.faces_unresolved, 1, "the unknown id is counted, the sentinel is not");

        let sf = sidecar::load(&pics).unwrap().unwrap();
        let tags = sf.files["a.jpg"].faces.as_ref().expect("a tag should have been written");
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "Test Person");

        // Second run: dedup means nothing new is added.
        let report2 = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report2.faces_imported, 0);
    }

    /// Dedup is IoU > 0.5 with any existing tag, not "same name and IoU >
    /// 0.5". A sidecar tag an XMP import already wrote (a different, later
    /// spelling of the same person) must block the ini's older spelling on the
    /// same rect rather than adding a second tag for it. Names here are
    /// synthetic, not corpus data.
    #[test]
    fn import_face_tag_is_blocked_by_an_existing_differently_named_tag_on_the_same_rect() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);

        let mut names = HashMap::new();
        names.insert("aaaa1111aaaa1111".to_owned(), "Family_Given".to_owned());
        let (resolved, _) = resolve_face_tags("rect64(3ff23b8e4de6540a),aaaa1111aaaa1111", &names, None);
        let xmp_rect = resolved[0].0.rect;

        // Seed the sidecar as if an XMP import had already named this rect
        // under its own, newer spelling.
        let mut sf = sidecar::SidecarFile::new();
        sf.files.insert(
            "a.jpg".to_owned(),
            sidecar::SidecarEntry {
                hash: "deadbeef".to_owned(),
                faces: Some(vec![sidecar::FaceTag { rect: xmp_rect, name: "Old_Nickname".to_owned() }]),
                ..Default::default()
            },
        );
        sidecar::save(&pics, &sf).unwrap();

        std::fs::write(
            pics.join(".picasa.ini"),
            "[Contacts2]\naaaa1111aaaa1111=Family_Given;;\n\
             [a.jpg]\n\
             faces=rect64(3ff23b8e4de6540a),aaaa1111aaaa1111\n",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.faces_imported, 0, "the ini tag must be blocked, not added alongside the XMP one");
        assert_eq!(
            report.faces_renamed, 0,
            "a name resolved through [Contacts2] alone (no contacts file configured) never renames"
        );

        let sf2 = sidecar::load(&pics).unwrap().unwrap();
        let tags = sf2.files["a.jpg"].faces.as_ref().unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "Old_Nickname", "the existing tag is left alone, not renamed -- only skipped");
    }

    /// An id with no `[Contacts2]` entry anywhere in scope, but named by the
    /// Picasa data folder's `contacts.xml`, still resolves and is written:
    /// that file names ids no in-scope ini defines. Every id/name/hex value
    /// here is synthetic, not corpus data.
    #[test]
    fn import_resolves_a_tag_from_the_picasa_data_folder_alone() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(pics.join(".picasa.ini"), "[a.jpg]\nfaces=rect64(3ff23b8e4de6540a),aaaa1111aaaa1111\n")
            .unwrap();
        let picasa_dir = work.path().join("Picasa2");
        std::fs::create_dir_all(picasa_dir.join("contacts")).unwrap();
        std::fs::write(
            picasa_dir.join("contacts/contacts.xml"),
            r#"<contacts><contact id="aaaa1111aaaa1111" name="Person_A"/></contacts>"#,
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, Some(&picasa_dir)).unwrap();
        assert_eq!(report.picasa_names_loaded, 1);
        assert_eq!(report.faces_imported, 1, "the id has no [Contacts2] entry anywhere in scope");
        assert_eq!(report.faces_renamed, 0);
        assert!(report.picasa_db3_error.is_some(), "no db3 folder was created in this fixture");
        assert!(report.picasa_contacts_error.is_none());

        let sf = sidecar::load(&pics).unwrap().unwrap();
        let tags = sf.files["a.jpg"].faces.as_ref().unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "Person_A");
    }

    /// A sidecar tag under an old ini spelling, on the same rect, is renamed
    /// rather than skipped when Picasa's own `db3` supplies the id: `db3` is
    /// Picasa's live store, newer than any in-scope `[Contacts2]` cache. Names
    /// here are synthetic, not corpus data.
    #[test]
    fn import_renames_an_existing_tag_when_db3_supplies_the_id() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);

        let mut names = HashMap::new();
        names.insert("aaaa1111aaaa1111".to_owned(), "Family_Given".to_owned());
        let (resolved, _) = resolve_face_tags("rect64(3ff23b8e4de6540a),aaaa1111aaaa1111", &names, None);
        let rect = resolved[0].0.rect;

        let mut sf = sidecar::SidecarFile::new();
        sf.files.insert(
            "a.jpg".to_owned(),
            sidecar::SidecarEntry {
                hash: "deadbeef".to_owned(),
                faces: Some(vec![sidecar::FaceTag { rect, name: "nickname".to_owned() }]),
                ..Default::default()
            },
        );
        sidecar::save(&pics, &sf).unwrap();

        std::fs::write(pics.join(".picasa.ini"), "[a.jpg]\nfaces=rect64(3ff23b8e4de6540a),aaaa1111aaaa1111\n")
            .unwrap();

        // A synthetic db3 whose People table names 0xaaaa1111aaaa1111
        // "Family_Given" -- see picasa_db3.rs for the .pmp layout this fakes.
        let picasa_dir = work.path().join("Picasa2");
        let db3_dir = picasa_dir.join("db3");
        std::fs::create_dir_all(&db3_dir).unwrap();
        picasa_db3::write_pmp(&db3_dir.join("catdata_name.pmp"), &picasa_db3::PmpColumn::Str(vec!["People".to_owned()]));
        picasa_db3::write_pmp(&db3_dir.join("albumdata_category.pmp"), &picasa_db3::PmpColumn::U32(vec![0]));
        picasa_db3::write_pmp(
            &db3_dir.join("albumdata_albumcontactids.pmp"),
            &picasa_db3::PmpColumn::U64(vec![0xaaaa1111aaaa1111]),
        );
        picasa_db3::write_pmp(
            &db3_dir.join("albumdata_name.pmp"),
            &picasa_db3::PmpColumn::Str(vec!["Family_Given".to_owned()]),
        );

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, Some(&picasa_dir)).unwrap();
        assert!(report.picasa_db3_error.is_none(), "{:?}", report.picasa_db3_error);
        assert_eq!(report.faces_renamed, 1);
        assert_eq!(report.faces_imported, 0, "renamed, not added as a second tag");

        let sf2 = sidecar::load(&pics).unwrap().unwrap();
        let tags = sf2.files["a.jpg"].faces.as_ref().unwrap();
        assert_eq!(tags.len(), 1, "no duplicate tag on the same rect");
        assert_eq!(tags[0].name, "Family_Given");
    }

    /// A configured Picasa data folder with neither a `db3` nor a
    /// `contacts.xml` under it sets both error fields rather than failing
    /// the whole import, which still completes on `[Contacts2]` names alone.
    #[test]
    fn import_with_empty_picasa_data_dir_sets_both_errors_and_still_completes() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(pics.join(".picasa.ini"), "[Contacts2]\naaaa1111aaaa1111=Test Person;;\n[a.jpg]\nstar=yes\n")
            .unwrap();
        let empty_picasa_dir = work.path().join("does-not-exist");

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, Some(&empty_picasa_dir)).unwrap();
        assert!(report.picasa_db3_error.is_some());
        assert!(report.picasa_contacts_error.is_some());
        assert_eq!(report.picasa_names_loaded, 0);
        assert_eq!(report.stars_applied, 1, "the rest of the import still ran");
    }

    // ── db3's own face rects ─────────────────────────────
    // Ids, names and rects are synthetic. The db3 below fakes both the People
    // table (names) and the face rows (see picasa_db3::write_synthetic_face_db3).

    /// `rect64(3ff23b8e4de6540a)`'s word, and a second, far-away rect.
    const DB3_RECT_1: u64 = 0x3ff2_3b8e_4de6_540a;
    const DB3_RECT_2: u64 = 0x0800_0800_1800_1800;

    /// Writes a Picasa data folder whose db3 has one file `a.jpg` under the
    /// Windows folder `C:\Photos\Pics\`, carrying the given face rows
    /// `(rect word, personalbumid)`; album row 1 is `aaaa1111aaaa1111`
    /// ("Person_A"), row 2 is `bbbb2222bbbb2222` with no name.
    fn write_face_picasa_dir(work: &TempDir, faces: Vec<(u64, u32)>) -> PathBuf {
        let picasa_dir = work.path().join("Picasa2");
        let db3_dir = picasa_dir.join("db3");
        let contacts = [0, 0xaaaa1111aaaa1111, 0xbbbb2222bbbb2222];
        picasa_db3::write_synthetic_face_db3(&db3_dir, "C:\\Photos\\Pics\\", &[("a.jpg", faces)], &contacts);
        picasa_db3::write_pmp(&db3_dir.join("catdata_name.pmp"), &picasa_db3::PmpColumn::Str(vec!["People".to_owned()]));
        picasa_db3::write_pmp(&db3_dir.join("albumdata_category.pmp"), &picasa_db3::PmpColumn::U32(vec![0, 0, 0]));
        picasa_db3::write_pmp(&db3_dir.join("albumdata_albumcontactids.pmp"), &picasa_db3::PmpColumn::U64(contacts.to_vec()));
        picasa_db3::write_pmp(
            &db3_dir.join("albumdata_name.pmp"),
            &picasa_db3::PmpColumn::Str(vec!["".to_owned(), "Person_A".to_owned(), "".to_owned()]),
        );
        picasa_dir
    }

    /// A photo with no ini at all still gets its db3 face: the named one is
    /// written, the unnamed id is counted, the id-less detection is ignored,
    /// and a second run adds nothing.
    #[test]
    fn import_adds_db3_faces_for_a_file_with_no_ini() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        let picasa_dir = write_face_picasa_dir(&work, vec![(DB3_RECT_1, 1), (DB3_RECT_2, 2), (DB3_RECT_2, 0)]);

        let report = import_root_with_db3_faces(
            &db, &NoopEmitter, &albums_dir, root_id, Some(&picasa_dir), Some("c:\\photos\\pics"),
        )
        .unwrap();
        assert!(report.db3_faces_note.is_none(), "{:?}", report.db3_faces_note);
        assert_eq!(report.db3_faces_imported, 1);
        assert_eq!(report.db3_faces_unresolved, 1, "album row 2 has no name; the unlinked rect is not counted");
        assert_eq!(report.faces_imported, 0, "no ini faces= line here");

        let sf = sidecar::load(&pics).unwrap().unwrap();
        let entry = &sf.files["a.jpg"];
        let tags = entry.faces.as_ref().unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "Person_A");
        assert!((tags[0].rect[0] - 0x3ff2 as f32 / 65536.0).abs() < 1e-6);
        assert!(!entry.hash.is_empty(), "a sidecar entry always carries a hash");

        let report2 = import_root_with_db3_faces(
            &db, &NoopEmitter, &albums_dir, root_id, Some(&picasa_dir), Some("c:\\photos\\pics"),
        )
        .unwrap();
        assert_eq!(report2.db3_faces_imported, 0, "second run: the rect already has a tag");
    }

    /// A db3 face on the same rect as the ini's `faces=` tag dedups against it
    /// (IoU > 0.5) -- counted once, by the ini -- while a second db3 rect with
    /// no counterpart is added.
    #[test]
    fn import_db3_faces_dedup_against_the_ini_tags() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[Contacts2]\naaaa1111aaaa1111=Person_A;;\n[a.jpg]\nfaces=rect64(3ff23b8e4de6540a),aaaa1111aaaa1111\n",
        )
        .unwrap();
        let picasa_dir = write_face_picasa_dir(&work, vec![(DB3_RECT_1, 1), (DB3_RECT_2, 1)]);

        let report = import_root_with_db3_faces(
            &db, &NoopEmitter, &albums_dir, root_id, Some(&picasa_dir), Some("C:\\Photos\\Pics"),
        )
        .unwrap();
        assert_eq!(report.faces_imported, 1, "the ini's own rect");
        assert_eq!(report.db3_faces_imported, 1, "only the rect the ini lacks");

        let sf = sidecar::load(&pics).unwrap().unwrap();
        assert_eq!(sf.files["a.jpg"].faces.as_ref().unwrap().len(), 2);
    }

    /// A db3 face never renames or replaces an existing tag on its rect,
    /// whatever that tag is called.
    #[test]
    fn import_db3_faces_never_rename_an_existing_tag() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        let rect = [0x3ff2 as f32 / 65536.0, 0x3b8e as f32 / 65536.0, 0x4de6 as f32 / 65536.0, 0x540a as f32 / 65536.0];
        let mut sf = sidecar::SidecarFile::new();
        sf.files.insert(
            "a.jpg".to_owned(),
            sidecar::SidecarEntry {
                hash: "deadbeef".to_owned(),
                faces: Some(vec![sidecar::FaceTag { rect, name: "typed_in_qicasa".to_owned() }]),
                ..Default::default()
            },
        );
        sidecar::save(&pics, &sf).unwrap();
        let picasa_dir = write_face_picasa_dir(&work, vec![(DB3_RECT_1, 1)]);

        let report = import_root_with_db3_faces(
            &db, &NoopEmitter, &albums_dir, root_id, Some(&picasa_dir), Some("C:\\Photos\\Pics"),
        )
        .unwrap();
        assert_eq!(report.db3_faces_imported, 0);
        let sf2 = sidecar::load(&pics).unwrap().unwrap();
        let tags = sf2.files["a.jpg"].faces.as_ref().unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "typed_in_qicasa");
    }

    /// No path prefix configured: db3's face rects are skipped with a note,
    /// and the rest of the import is unaffected. On Windows the prefix
    /// defaults to the root instead, which matches nothing here, so there is
    /// no note.
    #[test]
    fn import_skips_db3_faces_without_a_path_prefix_and_says_so() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        let picasa_dir = write_face_picasa_dir(&work, vec![(DB3_RECT_1, 1)]);

        for prefix in [None, Some("  ")] {
            let report =
                import_root_with_db3_faces(&db, &NoopEmitter, &albums_dir, root_id, Some(&picasa_dir), prefix).unwrap();
            if cfg!(windows) {
                assert!(report.db3_faces_note.is_none());
            } else {
                assert!(report.db3_faces_note.as_deref().is_some_and(|n| n.contains("Picasa saw this library at")));
            }
            assert_eq!(report.db3_faces_imported, 0);
        }
        assert!(sidecar::load(&pics).unwrap().is_none(), "nothing was written");

        // A prefix that matches nothing in db3 imports nothing, quietly.
        let report = import_root_with_db3_faces(
            &db, &NoopEmitter, &albums_dir, root_id, Some(&picasa_dir), Some("D:\\Elsewhere"),
        )
        .unwrap();
        assert!(report.db3_faces_note.is_none());
        assert_eq!(report.db3_faces_imported, 0);
    }

    /// A `[Picasa] name=/date=` section sets the sidecar `folder` object and
    /// the `folders` row cache; a second run is a no-op.
    #[test]
    fn import_applies_folder_meta_and_second_run_is_noop() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(pics.join(".picasa.ini"), "[Picasa]\r\nname=Trip\r\ndate=40074.0\r\n").unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.folder_meta_applied, 1);

        let sf = sidecar::load(&pics).unwrap().unwrap();
        let folder = sf.folder.unwrap();
        assert_eq!(folder.name.as_deref(), Some("Trip"));
        assert_eq!(folder.date.as_deref(), Some("2009-09-18"));

        let folder_id = db.list_folders().unwrap()[0].id;
        let section = db.get_library_section(folder_id).unwrap().unwrap();
        assert_eq!(section.display_name.as_deref(), Some("Trip"));
        assert_eq!(section.date, sidecar::date_to_ms("2009-09-18"));

        // Re-running is a no-op: nothing already set gets overwritten, and
        // the report reflects that no folder gained new metadata.
        let second = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(second.folder_meta_applied, 0);
    }

    /// Under the on-demand hashing model most files have no `files.hash` until
    /// they are browsed. A file that gets a star or caption from the import
    /// must have its hash computed and persisted to both the sidecar entry and
    /// the DB row (every sidecar entry must carry a hash, since it is the key
    /// that re-associates a renamed file with its metadata).
    #[test]
    fn import_computes_and_persists_hash_for_touched_file_with_no_db_hash() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(pics.join(".picasa.ini"), "[a.jpg]\nstar=yes\n").unwrap();

        let folder_id = db.list_folders().unwrap()[0].id;
        let before = db.list_files(folder_id).unwrap();
        assert!(before[0].hash.is_none(), "fixture must start with no DB hash");

        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();

        let sf = sidecar::load(&pics).unwrap().unwrap();
        let hash = sf.files["a.jpg"].hash.clone();
        assert_eq!(hash.len(), 40, "sidecar entry must carry a real SHA-1 hash");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "hash must be hex");

        let after = db.list_files(folder_id).unwrap();
        assert_eq!(after[0].hash.as_deref(), Some(hash.as_str()), "DB row must be updated too");
    }

    #[test]
    fn import_never_overwrites_existing_values() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);

        // qicasa already has a rating for a.jpg; the ini's star must not touch it.
        let mut sf = sidecar::SidecarFile::new();
        sf.files.insert(
            "a.jpg".to_owned(),
            sidecar::SidecarEntry { hash: "deadbeef".to_owned(), rating: 3, ..Default::default() },
        );
        sidecar::save(&pics, &sf).unwrap();

        std::fs::write(pics.join(".picasa.ini"), "[a.jpg]\nstar=yes\n").unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.stars_applied, 0, "existing rating must win over the ini");

        let sf2 = sidecar::load(&pics).unwrap().unwrap();
        assert_eq!(sf2.files["a.jpg"].rating, 3);
    }

    #[test]
    fn import_second_run_reports_zero_changes() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg", "b.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[a.jpg]\nstar=yes\n[b.jpg]\ncaption=Nice shot\n",
        )
        .unwrap();

        let first = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(first.stars_applied, 1);
        assert_eq!(first.captions_applied, 1);

        let second = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(second.stars_applied, 0, "second run must apply zero stars");
        assert_eq!(second.captions_applied, 0, "second run must apply zero captions");
    }

    #[test]
    fn import_never_writes_the_source_ini() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        let ini_path = pics.join(".picasa.ini");
        std::fs::write(&ini_path, "[a.jpg]\nstar=yes\ncaption=Hi\n").unwrap();
        let original = std::fs::read(&ini_path).unwrap();

        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap(); // run twice for good measure

        let after = std::fs::read(&ini_path).unwrap();
        assert_eq!(original, after, "the source ini must be byte-identical after import");
    }

    #[test]
    fn import_dotted_ini_wins_over_legacy_basename() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(pics.join("Picasa.ini"), "[a.jpg]\ncaption=Old\n").unwrap();
        std::fs::write(pics.join(".picasa.ini"), "[a.jpg]\ncaption=New\n").unwrap();

        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();

        let sf = sidecar::load(&pics).unwrap().unwrap();
        assert_eq!(sf.files["a.jpg"].caption.as_deref(), Some("New"));
    }

    #[test]
    fn import_unindexed_file_section_counts_as_skipped_not_error() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        // c.raw is not indexed by qicasa (this fixture never stats it), so
        // the ini section naming it must be skipped, not treated as an error.
        std::fs::write(
            pics.join(".picasa.ini"),
            "[a.jpg]\nstar=yes\n[c.raw]\nstar=yes\n",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.files_matched, 1);
        assert_eq!(report.sections_skipped, 1);
        assert_eq!(report.stars_applied, 1);
    }

    #[test]
    fn import_reserved_sections_are_not_counted_at_all() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[Picasa]\nname=Trip\n[encoding]\nutf8=1\n[.album:abc123]\nname=Trip\n[a.jpg]\nstar=yes\n",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.files_matched, 1);
        assert_eq!(report.sections_skipped, 0, "folder/encoding/album sections are not files");
    }

    #[test]
    fn import_skips_originals_directory() {
        let work = TempDir::new().unwrap();
        let pics = work.path().join("pics");
        let originals = pics.join("Originals");
        std::fs::create_dir_all(&originals).unwrap();

        let albums_dir = work.path().join("albums");
        std::fs::create_dir_all(&albums_dir).unwrap();
        let db = Db::open(&work.path().join("test.db")).unwrap();
        let root_id = db.add_root(&pics, None).unwrap();
        // Simulate the scanner having indexed Originals/ as an ordinary folder
        // (it is not hidden, unlike .picasaoriginals).
        let orig_folder_id = db.upsert_folder(root_id, &originals).unwrap();
        db.upsert_files_stat(vec![FileStat {
            folder_id: orig_folder_id,
            name: "backup.jpg".to_owned(),
            size: 1,
            mtime: 1,
            kind: FileKind::SupportedImage,
        }])
        .unwrap();
        std::fs::write(originals.join(".picasa.ini"), "[backup.jpg]\nstar=yes\n").unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.files_matched, 0, "Originals/ must be skipped entirely");
        assert_eq!(report.stars_applied, 0);
    }

    // ── Edits: filter-chain parsing (parse_filters) ────────────────────────

    #[test]
    fn parse_filters_preserves_order_and_repeated_tokens() {
        let tokens = parse_filters("crop64=1,aaa;tilt=1,-0.1,0.0;crop64=1,bbb;");
        assert_eq!(
            tokens,
            vec![
                FilterToken { name: "crop64".to_owned(), fields: vec!["1".to_owned(), "aaa".to_owned()] },
                FilterToken {
                    name: "tilt".to_owned(),
                    fields: vec!["1".to_owned(), "-0.1".to_owned(), "0.0".to_owned()]
                },
                FilterToken { name: "crop64".to_owned(), fields: vec!["1".to_owned(), "bbb".to_owned()] },
            ]
        );
    }

    #[test]
    fn parse_filters_bare_tone_token_has_a_single_field() {
        let tokens = parse_filters("autolight=1");
        assert_eq!(tokens, vec![FilterToken { name: "autolight".to_owned(), fields: vec!["1".to_owned()] }]);
    }

    #[test]
    fn parse_filters_malformed_segment_is_ignored_without_killing_the_chain() {
        // "bogus" has no '=': dropped. The empty segment after the trailing
        // ';' is also dropped, same tolerance rule, not a malformed segment.
        let tokens = parse_filters("bogus;crop64=1,aaa;");
        assert_eq!(tokens, vec![FilterToken { name: "crop64".to_owned(), fields: vec!["1".to_owned(), "aaa".to_owned()] }]);
    }

    #[test]
    fn parse_filters_empty_string_is_empty() {
        assert_eq!(parse_filters(""), Vec::new());
    }

    // ── Edits: op building (build_edit_ops) ─────────────────────────────────

    #[test]
    fn build_edit_ops_rotate_then_chain_in_order() {
        let entry = FileEntry {
            rotate: Some(2),
            filters: Some("autolight=1".to_owned()),
            ..Default::default()
        };
        let (ops, stats) = build_edit_ops(&entry, None);
        assert_eq!(ops, vec![EditOp::Rotate { turns: 2 }, EditOp::AutoLight]);
        assert_eq!(stats, OpBuildStats::default());
    }

    #[test]
    fn build_edit_ops_crop64_wins_over_standalone_crop() {
        // rect64(10002000c000e000) -> 0.0625/0.125/0.75/0.875. The standalone
        // crop is a different rect entirely, so if it won instead the
        // assertion below would catch it.
        let entry = FileEntry {
            filters: Some("crop64=1,10002000c000e000".to_owned()),
            crop: Some(Crop::Normalized { left: 0.1, top: 0.1, right: 0.9, bottom: 0.9 }),
            ..Default::default()
        };
        let (ops, _stats) = build_edit_ops(&entry, None);
        assert_eq!(ops, vec![EditOp::Crop { l: 0.0625, t: 0.125, r: 0.75, b: 0.875 }]);
    }

    #[test]
    fn build_edit_ops_tilt_rule_drops_tilt_and_its_crop64_keeps_tone_and_rotate() {
        let entry = FileEntry {
            rotate: Some(1),
            filters: Some("tilt=1,-0.1,0.0;crop64=1,10002000c000e000;autolight=1".to_owned()),
            ..Default::default()
        };
        let (ops, stats) = build_edit_ops(&entry, None);
        assert_eq!(ops, vec![EditOp::Rotate { turns: 1 }, EditOp::AutoLight]);
        assert!(stats.tilt_chain_skipped);
        // The crop64 dropped alongside tilt must not also land in
        // filters_tokens_skipped -- tilt_chain_skipped already accounts for it.
        assert_eq!(stats.filters_tokens_skipped, 0);
    }

    #[test]
    fn build_edit_ops_duplicate_tone_token_keeps_first_counts_the_rest() {
        let entry = FileEntry {
            filters: Some("enhance=1;enhance=1".to_owned()),
            ..Default::default()
        };
        let (ops, stats) = build_edit_ops(&entry, None);
        assert_eq!(ops, vec![EditOp::Enhance]);
        assert_eq!(stats.filters_tokens_skipped, 1);
    }

    #[test]
    fn build_edit_ops_unknown_token_is_skipped_and_counted() {
        let entry = FileEntry {
            filters: Some("finetune2=1,0,0,0,ff989dae,0;autolight=1".to_owned()),
            ..Default::default()
        };
        let (ops, stats) = build_edit_ops(&entry, None);
        assert_eq!(ops, vec![EditOp::AutoLight]);
        assert_eq!(stats.filters_tokens_skipped, 1);
    }

    #[test]
    fn build_edit_ops_degenerate_crop64_rect_is_skipped_and_counted() {
        // left word > right word after decode (l >= r).
        let entry = FileEntry {
            filters: Some("crop64=1,4000000020000000".to_owned()),
            ..Default::default()
        };
        let (ops, stats) = build_edit_ops(&entry, None);
        assert!(ops.is_empty());
        assert_eq!(stats.filters_tokens_skipped, 1);
    }

    #[test]
    fn build_edit_ops_legacy_pixel_crop_converts_against_dims() {
        let entry = FileEntry {
            crop: Some(Crop::LegacyPixels { left: 10, top: 20, right: 300, bottom: 400 }),
            ..Default::default()
        };
        let (ops, stats) = build_edit_ops(&entry, Some((1000, 500)));
        assert_eq!(
            ops,
            vec![EditOp::Crop { l: 0.01, t: 0.04, r: 0.3, b: 0.8 }]
        );
        assert_eq!(stats.filters_tokens_skipped, 0);
    }

    #[test]
    fn build_edit_ops_legacy_pixel_crop_without_dims_is_skipped_and_counted() {
        let entry = FileEntry {
            crop: Some(Crop::LegacyPixels { left: 10, top: 20, right: 300, bottom: 400 }),
            ..Default::default()
        };
        let (ops, stats) = build_edit_ops(&entry, None);
        assert!(ops.is_empty());
        assert_eq!(stats.filters_tokens_skipped, 1);
    }

    #[test]
    fn build_edit_ops_legacy_pixel_crop_swaps_dims_for_an_odd_rotate() {
        // dims are the as-stored (1000, 500); a 1-turn rotate precedes the
        // crop, so the conversion swaps to (500, 1000) per
        // `legacy_crop_to_normalized`'s documented assumption.
        let entry = FileEntry {
            rotate: Some(1),
            crop: Some(Crop::LegacyPixels { left: 50, top: 100, right: 450, bottom: 900 }),
            ..Default::default()
        };
        let (ops, _stats) = build_edit_ops(&entry, Some((1000, 500)));
        assert_eq!(
            ops,
            vec![
                EditOp::Rotate { turns: 1 },
                EditOp::Crop { l: 0.1, t: 0.1, r: 0.9, b: 0.9 },
            ]
        );
    }

    #[test]
    fn build_edit_ops_empty_when_nothing_supported() {
        let entry = FileEntry {
            filters: Some("finetune2=1,0,0,0,ff989dae,0;sat=1,0.5".to_owned()),
            ..Default::default()
        };
        let (ops, stats) = build_edit_ops(&entry, None);
        assert!(ops.is_empty());
        assert_eq!(stats.filters_tokens_skipped, 2);
    }

    #[test]
    fn build_edit_ops_rotate_zero_is_not_imported() {
        let entry = FileEntry { rotate: Some(0), ..Default::default() };
        let (ops, _stats) = build_edit_ops(&entry, None);
        assert!(ops.is_empty());
    }

    // ── Edits: import application ───────────────────────────────────────────

    #[test]
    fn import_fills_blank_edits_from_rotate_and_filters() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[a.jpg]\r\nrotate=rotate(1)\r\nfilters=autolight=1;\r\n",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.edits_files, 1);
        assert_eq!(report.rotates, 1);
        assert_eq!(report.tone_ops, 1);
        assert_eq!(report.crops, 0);
        assert_eq!(report.edits_skipped_existing, 0);

        let expected_ops = vec![edits::EditOp::Rotate { turns: 1 }, edits::EditOp::AutoLight];
        let expected_digest = edits::edit_digest(&expected_ops);

        let sf = sidecar::load(&pics).unwrap().unwrap();
        assert_eq!(sf.files["a.jpg"].edits, Some(expected_ops));

        let folder_id = db.list_folders().unwrap()[0].id;
        let row = db.list_files(folder_id).unwrap().into_iter().find(|f| f.name == "a.jpg").unwrap();
        assert_eq!(row.edit_digest, Some(expected_digest), "DB row must carry the matching digest");
    }

    #[test]
    fn import_never_overwrites_existing_edits() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);

        let existing_ops = vec![edits::EditOp::Tilt { angle: 3.0 }];
        let mut sf = sidecar::SidecarFile::new();
        sf.files.insert(
            "a.jpg".to_owned(),
            sidecar::SidecarEntry {
                hash: "deadbeef".to_owned(),
                edits: Some(existing_ops.clone()),
                ..Default::default()
            },
        );
        sidecar::save(&pics, &sf).unwrap();

        std::fs::write(pics.join(".picasa.ini"), "[a.jpg]\nrotate=rotate(2)\n").unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.edits_files, 0, "existing edits must win over the ini");
        assert_eq!(report.edits_skipped_existing, 1);
        assert_eq!(report.rotates, 0);

        let sf2 = sidecar::load(&pics).unwrap().unwrap();
        assert_eq!(sf2.files["a.jpg"].edits, Some(existing_ops));
    }

    #[test]
    fn import_edits_second_run_reports_zero_changes() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg", "b.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[a.jpg]\nrotate=rotate(1)\n[b.jpg]\nfilters=enhance=1;autolight=1;autocolor=1;\n",
        )
        .unwrap();

        let first = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(first.edits_files, 2);
        assert_eq!(first.rotates, 1);
        assert_eq!(first.tone_ops, 3);
        assert_eq!(first.edits_skipped_existing, 0);

        let second = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(second.edits_files, 0);
        assert_eq!(second.rotates, 0);
        assert_eq!(second.crops, 0);
        assert_eq!(second.tone_ops, 0);
        assert_eq!(second.tilt_chains_skipped, 0);
        assert_eq!(second.filters_tokens_skipped, 0);
        assert_eq!(second.edits_skipped_existing, 2, "both files now have edits from the first run");
    }

    #[test]
    fn import_edits_report_tallies_on_a_synthetic_folder() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) =
            fixture(&work, &["rotate_only.jpg", "crop_chain.jpg", "tilt_chain.jpg", "duplicate_tone.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[rotate_only.jpg]\r\n\
             rotate=rotate(3)\r\n\
             [crop_chain.jpg]\r\n\
             filters=crop64=1,10002000c000e000;enhance=1;\r\n\
             [tilt_chain.jpg]\r\n\
             rotate=rotate(1)\r\n\
             filters=tilt=1,-0.1,0.0;crop64=1,10002000c000e000;\r\n\
             [duplicate_tone.jpg]\r\n\
             filters=autolight=1;autolight=1;fill=1,0.5;\r\n",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.files_matched, 4);
        assert_eq!(report.edits_files, 4, "every file ends with a non-empty op list");
        assert_eq!(report.rotates, 2, "rotate_only + tilt_chain");
        assert_eq!(report.crops, 1, "crop_chain only -- tilt_chain's crop64 is dropped with the tilt");
        assert_eq!(report.tone_ops, 2, "crop_chain's enhance + duplicate_tone's first autolight");
        assert_eq!(report.tilt_chains_skipped, 1);
        assert_eq!(report.filters_tokens_skipped, 2, "duplicate_tone's repeat + its unrecognized fill");
        assert_eq!(report.edits_skipped_existing, 0);
    }

    // ── Albums: album section parsing ────────────────────────────────────────

    #[test]
    fn album_section_parses_token_name_date_tolerant_of_junk() {
        let ini = PicasaIni::parse(
            b"[.album:abc123]\r\nname=Summer Trip\r\ndate=2019-07-04T10:00:00-07:00\r\n\
              bogus line\r\ntoken=ignored\r\n",
        );
        let section = ini.album_section("abc123").unwrap();
        assert_eq!(section.name.as_deref(), Some("Summer Trip"));
        assert_eq!(section.date.as_deref(), Some("2019-07-04T10:00:00-07:00"));
    }

    #[test]
    fn album_section_with_no_name_or_date_is_still_kept() {
        let ini = PicasaIni::parse(b"[.album:deadbeef]\r\n");
        let section = ini.album_section("deadbeef").unwrap();
        assert_eq!(section.name, None);
        assert_eq!(section.date, None);
    }

    #[test]
    fn album_section_for_unknown_token_is_none() {
        let ini = PicasaIni::parse(b"[.album:abc123]\r\nname=Trip\r\n");
        assert!(ini.album_section("nope").is_none());
    }

    // ── Albums: import ──────────────────────────────────────────────────────

    #[test]
    fn album_token_dedupe_same_token_two_folders_makes_one_album() {
        let work = TempDir::new().unwrap();
        let (db, root_id, f1, f2, albums_dir) = two_folder_fixture(&work, &["a.jpg"], &["b.jpg"]);

        std::fs::write(
            f1.join(".picasa.ini"),
            "[.album:tok1]\r\nname=Trip\r\n[a.jpg]\r\nalbums=tok1\r\n",
        )
        .unwrap();
        std::fs::write(
            f2.join(".picasa.ini"),
            "[.album:tok1]\r\nname=Trip\r\n[b.jpg]\r\nalbums=tok1\r\n",
        )
        .unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.picasa_albums_created, 1, "same token across folders must not duplicate");
        assert_eq!(report.picasa_memberships_added, 2);

        let loaded = albums::load_all(&albums_dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Trip");
        assert_eq!(loaded[0].photos.len(), 2);
    }

    #[test]
    fn album_rename_survives_reimport() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[.album:tok1]\r\nname=Original Name\r\n[a.jpg]\r\nalbums=tok1\r\n",
        )
        .unwrap();

        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();

        let mut album = albums::load_all(&albums_dir).into_iter().next().unwrap();
        albums::rename(&mut album, "My Custom Name");
        albums::save(&albums_dir, &album).unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.picasa_albums_created, 0, "existing picasa_token must be reused, not recreated");

        let loaded = albums::load_all(&albums_dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "My Custom Name", "a user rename must survive re-import");
    }

    #[test]
    fn album_with_no_name_gets_generated_name_from_token() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[.album:0123456789abcdef]\r\n[a.jpg]\r\nalbums=0123456789abcdef\r\n",
        )
        .unwrap();

        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();

        let loaded = albums::load_all(&albums_dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Picasa album 01234567");
    }

    #[test]
    fn album_membership_appended_in_order_no_duplicates_on_reimport() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg", "b.jpg", "c.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[.album:tok1]\r\nname=Trip\r\n\
             [a.jpg]\r\nalbums=tok1\r\n\
             [b.jpg]\r\nalbums=tok1\r\n\
             [c.jpg]\r\nalbums=tok1\r\n",
        )
        .unwrap();

        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        let loaded = albums::load_all(&albums_dir);
        // Sections are read from a `BTreeMap`, so file order within one ini
        // is alphabetical -- a, b, c.
        let paths: Vec<&str> = loaded[0].photos.iter().map(|p| p.path.as_str()).collect();
        assert!(paths[0].ends_with("a.jpg"));
        assert!(paths[1].ends_with("b.jpg"));
        assert!(paths[2].ends_with("c.jpg"));

        let second = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(second.picasa_memberships_added, 0, "re-import must not duplicate members");
        let reloaded = albums::load_all(&albums_dir);
        assert_eq!(reloaded[0].photos.len(), 3);
    }

    #[test]
    fn album_membership_lands_even_when_section_is_in_a_different_folder() {
        let work = TempDir::new().unwrap();
        let (db, root_id, f1, f2, albums_dir) = two_folder_fixture(&work, &["a.jpg"], &["b.jpg"]);

        // The `[.album:]` section lives only in f1's ini; f2's file references
        // the same token with no local section at all -- the corpus's
        // cross-folder case.
        std::fs::write(
            f1.join(".picasa.ini"),
            "[.album:tok1]\r\nname=Trip\r\n[a.jpg]\r\nalbums=tok1\r\n",
        )
        .unwrap();
        std::fs::write(f2.join(".picasa.ini"), "[b.jpg]\r\nalbums=tok1\r\n").unwrap();

        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();

        let loaded = albums::load_all(&albums_dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Trip");
        assert_eq!(loaded[0].photos.len(), 2);
    }

    #[test]
    fn album_membership_with_no_section_anywhere_still_creates_album() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        // No `[.album:]` section anywhere -- the corpus's other defensive
        // case.
        std::fs::write(pics.join(".picasa.ini"), "[a.jpg]\r\nalbums=tok1\r\n").unwrap();

        let report = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(report.picasa_albums_created, 1);
        assert_eq!(report.picasa_memberships_added, 1);

        let loaded = albums::load_all(&albums_dir);
        assert_eq!(loaded[0].name, "Picasa album tok1");
        assert_eq!(loaded[0].photos.len(), 1);
    }

    #[test]
    fn album_import_idempotent_second_run_zero_counts_and_no_rewrite() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[.album:tok1]\r\nname=Trip\r\n[a.jpg]\r\nalbums=tok1\r\n",
        )
        .unwrap();

        let first = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(first.picasa_albums_created, 1);
        assert_eq!(first.picasa_memberships_added, 1);

        let album_path = albums::album_path(&albums_dir, &albums::load_all(&albums_dir)[0].id);
        let mtime_before = std::fs::metadata(&album_path).unwrap().modified().unwrap();

        // Filesystem mtime resolution can be coarser than the gap between
        // two calls in the same test; sleep past it so a wrongful rewrite on
        // the second run would actually move the mtime and get caught.
        std::thread::sleep(std::time::Duration::from_millis(20));

        let second = import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        assert_eq!(second.picasa_albums_created, 0);
        assert_eq!(second.picasa_memberships_added, 0);

        let mtime_after = std::fs::metadata(&album_path).unwrap().modified().unwrap();
        assert_eq!(mtime_before, mtime_after, "an unchanged album must not be rewritten");
    }

    #[test]
    fn album_date_from_section_becomes_created_timestamp() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[.album:tok1]\r\nname=Trip\r\ndate=2019-07-04T10:15:00-07:00\r\n[a.jpg]\r\nalbums=tok1\r\n",
        )
        .unwrap();

        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();

        let loaded = albums::load_all(&albums_dir).into_iter().next().unwrap();
        let created = time::OffsetDateTime::parse(
            &loaded.created,
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let expected = time::OffsetDateTime::parse(
            "2019-07-04T10:15:00-07:00",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        assert_eq!(created, expected, "created must be the same instant as the ini's date");
        assert_eq!(created.offset(), time::UtcOffset::UTC, "created must be normalised to UTC");
    }

    #[test]
    fn album_garbage_date_falls_back_to_now() {
        let work = TempDir::new().unwrap();
        let (db, root_id, pics, albums_dir) = fixture(&work, &["a.jpg"]);
        std::fs::write(
            pics.join(".picasa.ini"),
            "[.album:tok1]\r\nname=Trip\r\ndate=not-a-date\r\n[a.jpg]\r\nalbums=tok1\r\n",
        )
        .unwrap();

        let before = time::OffsetDateTime::now_utc();
        import_root(&db, &NoopEmitter, &albums_dir, root_id, None).unwrap();
        let after = time::OffsetDateTime::now_utc();

        let loaded = albums::load_all(&albums_dir).into_iter().next().unwrap();
        let created = time::OffsetDateTime::parse(
            &loaded.created,
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        assert!(
            created >= before && created <= after,
            "a garbage date must fall back to now, got {}",
            loaded.created
        );
    }
}
