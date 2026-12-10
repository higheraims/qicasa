//! Reads names out of Picasa's own database, `Picasa2`/`Picasa3`: the `.pmp`
//! column files under `db3/`, and `contacts/contacts.xml` (already parsed by
//! `picasa::parse_contacts_xml`).
//!
//! The scanned `.picasa.ini`/`Picasa.ini` corpus leaves most Picasa contact ids
//! unnamed -- neither `[Contacts2]` nor the old contacts-file setting covered them.
//! `db3` is Picasa's live store, not a lazy sync copy, and names far more of those
//! ids. This module is read-only: it never writes into the Picasa folder.
//!
//! - [`read_pmp`] / [`PmpColumn`]: the `.pmp` column-file format, one column per
//!   file, rows addressed by index (the header layout and type table are
//!   documented below).
//! - [`person_names`]: the `db3` "People" category table -> contact id -> name.
//! - [`picasa_names`]: `person_names` plus `contacts.xml`, merged into one map for
//!   `picasa::import_root`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Every `.pmp` file starts with these four bytes (verified on 22 files).
const MAGIC: [u8; 4] = [0xCD, 0xCC, 0xCC, 0x3F];
/// The constant `u16` that follows each of the two field-type words.
const TYPE_MARKER: u16 = 0x1332;
/// The constant `u32` between the two (type, marker) pairs in the header.
const HEADER_CONST: u32 = 2;
/// Header length in bytes: magic, type, marker, const, type, marker, count.
const HEADER_LEN: usize = 4 + 2 + 2 + 4 + 2 + 2 + 4;

/// One `.pmp` column, decoded to its Rust type by the field-type byte in the
/// header: `0x0`/`0x6` -> `Str`, `0x1`/`0x7` -> `U32`, `0x2` -> `F64`, `0x3` ->
/// `U8`, `0x4` -> `U64`, `0x5` -> `U16`.
#[derive(Debug, Clone, PartialEq)]
pub enum PmpColumn {
    Str(Vec<String>),
    U8(Vec<u8>),
    U16(Vec<u16>),
    U32(Vec<u32>),
    U64(Vec<u64>),
    F64(Vec<f64>),
}

impl PmpColumn {
    pub fn len(&self) -> usize {
        match self {
            PmpColumn::Str(v) => v.len(),
            PmpColumn::U8(v) => v.len(),
            PmpColumn::U16(v) => v.len(),
            PmpColumn::U32(v) => v.len(),
            PmpColumn::U64(v) => v.len(),
            PmpColumn::F64(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get_str(&self, row: usize) -> Option<&String> {
        match self {
            PmpColumn::Str(v) => v.get(row),
            _ => None,
        }
    }

    pub fn get_u8(&self, row: usize) -> Option<&u8> {
        match self {
            PmpColumn::U8(v) => v.get(row),
            _ => None,
        }
    }

    pub fn get_u16(&self, row: usize) -> Option<&u16> {
        match self {
            PmpColumn::U16(v) => v.get(row),
            _ => None,
        }
    }

    pub fn get_u32(&self, row: usize) -> Option<&u32> {
        match self {
            PmpColumn::U32(v) => v.get(row),
            _ => None,
        }
    }

    pub fn get_u64(&self, row: usize) -> Option<&u64> {
        match self {
            PmpColumn::U64(v) => v.get(row),
            _ => None,
        }
    }

    pub fn get_f64(&self, row: usize) -> Option<&f64> {
        match self {
            PmpColumn::F64(v) => v.get(row),
            _ => None,
        }
    }
}

/// Read and decode one `.pmp` column file.
///
/// The header is validated strictly (magic, both field-type words agreeing,
/// both `0x1332` markers, the constant `2`); any mismatch is an error naming
/// the file and what did not match, since a wrong read here would silently
/// mis-decode every row after it.
///
/// A truncated string column (a null terminator missing before EOF) returns
/// whatever whole entries were read before the cutoff, matching the ini
/// parser's tolerance elsewhere in this crate. A truncated fixed-width column
/// has no such partial-entry option -- decoding one more byte than exists
/// would read past the buffer -- so that case is an error instead.
pub fn read_pmp(path: &Path) -> Result<PmpColumn, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let name = path.display().to_string();

    if bytes.len() < HEADER_LEN {
        return Err(format!("{name}: {} bytes, shorter than the {HEADER_LEN}-byte header", bytes.len()));
    }
    if bytes[0..4] != MAGIC[..] {
        return Err(format!("{name}: bad magic bytes {:02x?}, expected {MAGIC:02x?}", &bytes[0..4]));
    }

    let field_type = u16::from_le_bytes([bytes[4], bytes[5]]);
    let marker1 = u16::from_le_bytes([bytes[6], bytes[7]]);
    let header_const = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let field_type2 = u16::from_le_bytes([bytes[12], bytes[13]]);
    let marker2 = u16::from_le_bytes([bytes[14], bytes[15]]);
    let count = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]) as usize;

    if marker1 != TYPE_MARKER || marker2 != TYPE_MARKER {
        return Err(format!(
            "{name}: expected {TYPE_MARKER:#06x} marker twice, got {marker1:#06x} and {marker2:#06x}"
        ));
    }
    if header_const != HEADER_CONST {
        return Err(format!("{name}: expected constant {HEADER_CONST} in the header, got {header_const}"));
    }
    if field_type != field_type2 {
        return Err(format!("{name}: field type disagrees between the two header words ({field_type:#06x} vs {field_type2:#06x})"));
    }

    let data = &bytes[HEADER_LEN..];
    match field_type {
        0x0 | 0x6 => {
            let mut strings = Vec::with_capacity(count);
            let mut start = 0;
            for _ in 0..count {
                let Some(nul_at) = data[start..].iter().position(|&b| b == 0) else {
                    break; // truncated: keep what was read, same tolerance as the ini parser
                };
                strings.push(String::from_utf8_lossy(&data[start..start + nul_at]).into_owned());
                start += nul_at + 1;
            }
            Ok(PmpColumn::Str(strings))
        }
        0x3 => read_fixed_width(&name, data, count, 1, |b| b[0]).map(PmpColumn::U8),
        0x5 => read_fixed_width(&name, data, count, 2, |b| u16::from_le_bytes([b[0], b[1]])).map(PmpColumn::U16),
        0x1 | 0x7 => {
            read_fixed_width(&name, data, count, 4, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .map(PmpColumn::U32)
        }
        0x4 => read_fixed_width(&name, data, count, 8, |b| u64::from_le_bytes(b.try_into().unwrap()))
            .map(PmpColumn::U64),
        0x2 => read_fixed_width(&name, data, count, 8, |b| f64::from_le_bytes(b.try_into().unwrap()))
            .map(PmpColumn::F64),
        other => Err(format!("{name}: unrecognized field type {other:#06x}")),
    }
}

/// Decode `count` fixed-width entries of `width` bytes each out of `data`,
/// erroring (naming `path_display`) rather than returning a partial column if
/// the buffer is short -- unlike the string case, there is no whole-entry
/// place to stop early.
fn read_fixed_width<T>(
    path_display: &str,
    data: &[u8],
    count: usize,
    width: usize,
    decode: impl Fn(&[u8]) -> T,
) -> Result<Vec<T>, String> {
    let needed = count * width;
    if data.len() < needed {
        return Err(format!(
            "{path_display}: truncated column, needed {needed} bytes for {count} entries of {width}, found {}",
            data.len()
        ));
    }
    Ok((0..count).map(|i| decode(&data[i * width..i * width + width])).collect())
}

/// Writes a `.pmp` file in the shape [`read_pmp`] expects. Test-only: real
/// `.pmp` files are Picasa's own output, never written by this crate.
#[cfg(test)]
pub(crate) fn write_pmp(path: &Path, column: &PmpColumn) {
    let (field_type, body): (u16, Vec<u8>) = match column {
        PmpColumn::Str(v) => {
            let mut body = Vec::new();
            for s in v {
                body.extend_from_slice(s.as_bytes());
                body.push(0);
            }
            (0x0, body)
        }
        PmpColumn::U8(v) => (0x3, v.clone()),
        PmpColumn::U16(v) => (0x5, v.iter().flat_map(|x| x.to_le_bytes()).collect()),
        PmpColumn::U32(v) => (0x1, v.iter().flat_map(|x| x.to_le_bytes()).collect()),
        PmpColumn::U64(v) => (0x4, v.iter().flat_map(|x| x.to_le_bytes()).collect()),
        PmpColumn::F64(v) => (0x2, v.iter().flat_map(|x| x.to_le_bytes()).collect()),
    };
    let count = column.len() as u32;
    let mut bytes = Vec::with_capacity(HEADER_LEN + body.len());
    bytes.extend_from_slice(&MAGIC);
    bytes.extend_from_slice(&field_type.to_le_bytes());
    bytes.extend_from_slice(&TYPE_MARKER.to_le_bytes());
    bytes.extend_from_slice(&HEADER_CONST.to_le_bytes());
    bytes.extend_from_slice(&field_type.to_le_bytes());
    bytes.extend_from_slice(&TYPE_MARKER.to_le_bytes());
    bytes.extend_from_slice(&count.to_le_bytes());
    bytes.extend_from_slice(&body);
    std::fs::write(path, bytes).unwrap();
}

/// Writes a synthetic face-bearing `db3` (test-only): `thumbindex.db`,
/// `imagedata_facerect.pmp`, `imagedata_personalbumid.pmp` and
/// `albumdata_albumcontactids.pmp`, with the layout [`read_thumbindex`] and
/// [`face_tags`] document. `folder` is the writer machine's folder path;
/// each `files` entry is a file name with its face rows as
/// `(rect64 word, personalbumid)`. Row order: folder, then each file followed
/// by its face rows. `album_contacts[i]` is the contact id of album row `i`.
#[cfg(test)]
pub(crate) fn write_synthetic_face_db3(
    db3_dir: &Path,
    folder: &str,
    files: &[(&str, Vec<(u64, u32)>)],
    album_contacts: &[u64],
) {
    std::fs::create_dir_all(db3_dir).unwrap();
    let mut thumb: Vec<u8> = Vec::new();
    thumb.extend_from_slice(&3.1f32.to_le_bytes());
    let mut rows: Vec<(String, u32, u32, i32)> = vec![(folder.to_owned(), 0, 1, -1)];
    let mut rects = vec![0u64];
    let mut pids = vec![0u32];
    for (name, faces) in files {
        let file_row = rows.len() as i32;
        rows.push(((*name).to_owned(), 1000, 2, 0));
        rects.push(0);
        pids.push(0);
        for &(word, pid) in faces {
            rows.push((String::new(), 1, THUMB_KIND_FACE, file_row));
            rects.push(word);
            pids.push(pid);
        }
    }
    thumb.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for (name, size, kind, parent) in &rows {
        thumb.extend_from_slice(name.as_bytes());
        thumb.push(0);
        thumb.extend_from_slice(&[0u8; 16]); // two FILETIMEs
        thumb.extend_from_slice(&size.to_le_bytes());
        thumb.extend_from_slice(&kind.to_le_bytes());
        thumb.extend_from_slice(&[0, 1]);
        thumb.extend_from_slice(&parent.to_le_bytes());
    }
    std::fs::write(db3_dir.join("thumbindex.db"), thumb).unwrap();
    write_pmp(&db3_dir.join("imagedata_facerect.pmp"), &PmpColumn::U64(rects));
    write_pmp(&db3_dir.join("imagedata_personalbumid.pmp"), &PmpColumn::U32(pids));
    write_pmp(&db3_dir.join("albumdata_albumcontactids.pmp"), &PmpColumn::U64(album_contacts.to_vec()));
}

/// Names read from `db3`'s People table: `rows` is how many rows qualified as a
/// person row (People category, nonzero contact id) whether or not that row's
/// name turned out to be usable; `names` may hold fewer entries than `rows` when
/// a person row's name is empty.
pub struct PersonNames {
    pub names: HashMap<String, String>,
    pub rows: u32,
}

/// Read `db3`'s People category table: find "People" in `catdata_name.pmp` by
/// name, then take every `albumdata_*` row whose category matches and whose
/// contact id is nonzero, keyed by the id as `format!("{:016x}", id)`.
///
/// Columns are parallel arrays that can differ slightly in length (some
/// trailing rows missing in one column but not another, per the real store);
/// a row past the end of any column it needs is simply absent from the
/// result, not an error.
pub fn person_names(db3_dir: &Path) -> Result<PersonNames, String> {
    let category_names = match read_pmp(&db3_dir.join("catdata_name.pmp"))? {
        PmpColumn::Str(v) => v,
        other => return Err(format!("{}: expected a string column, got {other:?}", db3_dir.join("catdata_name.pmp").display())),
    };
    let people_index = category_names
        .iter()
        .position(|name| name == "People")
        .ok_or_else(|| format!("{}: no \"People\" category", db3_dir.join("catdata_name.pmp").display()))?
        as u32;

    let categories = read_pmp(&db3_dir.join("albumdata_category.pmp"))?;
    let contact_ids = read_pmp(&db3_dir.join("albumdata_albumcontactids.pmp"))?;
    let album_names = read_pmp(&db3_dir.join("albumdata_name.pmp"))?;

    let row_count = categories.len().max(contact_ids.len()).max(album_names.len());
    let mut names = HashMap::new();
    let mut rows = 0u32;
    for row in 0..row_count {
        let Some(&category) = categories.get_u32(row) else { continue };
        if category != people_index {
            continue;
        }
        let Some(&contact_id) = contact_ids.get_u64(row) else { continue };
        if contact_id == 0 {
            continue;
        }
        rows += 1;
        let Some(name) = album_names.get_str(row) else { continue };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        names.insert(format!("{contact_id:016x}"), name.to_owned());
    }
    Ok(PersonNames { names, rows })
}

/// Both Picasa name sources merged, plus per-source counts and errors. Neither
/// source failing fails the whole call -- a Picasa data folder copied without
/// its `db3` (or without `contacts/contacts.xml`) still gives whatever the other
/// source has.
pub struct PicasaNames {
    pub names: HashMap<String, String>,
    pub from_db3: u32,
    pub from_contacts_xml: u32,
    pub db3_error: Option<String>,
    pub contacts_error: Option<String>,
}

/// `picasa_dir` is normally the `Picasa2`/`Picasa3` folder itself
/// (`contacts/contacts.xml` and `db3/` both live under it), but if it already
/// looks like the `db3` folder (it directly contains `albumdata_name.pmp`),
/// its parent is treated as the Picasa folder instead -- so pointing the
/// setting straight at `db3` still finds `contacts.xml` next to it. Shared by
/// [`picasa_names`] and the settings UI's `picasa_data_probe` command
/// (lib.rs), so the two agree on what a given folder means.
pub fn resolve_dirs(picasa_dir: &Path) -> (PathBuf, PathBuf) {
    if picasa_dir.join("albumdata_name.pmp").is_file() {
        let base = picasa_dir.parent().map(Path::to_path_buf).unwrap_or_else(|| picasa_dir.to_path_buf());
        (base, picasa_dir.to_path_buf())
    } else {
        (picasa_dir.to_path_buf(), picasa_dir.join("db3"))
    }
}

/// Read both name sources under `picasa_dir` and merge them, `contacts.xml`
/// winning on a shared id since it is written after `db3` (it carries a
/// `modified_time`; the same rule applied to the standalone contacts-file
/// setting this replaces).
pub fn picasa_names(picasa_dir: &Path) -> PicasaNames {
    let (base_dir, db3_dir) = resolve_dirs(picasa_dir);

    let mut names = HashMap::new();
    let (from_db3, db3_error) = match person_names(&db3_dir) {
        Ok(pn) => {
            let count = pn.names.len() as u32;
            names.extend(pn.names);
            (count, None)
        }
        Err(e) => (0, Some(e)),
    };

    let contacts_path = base_dir.join("contacts").join("contacts.xml");
    let (from_contacts_xml, contacts_error) = match std::fs::read_to_string(&contacts_path) {
        Ok(xml) => {
            let from_xml = crate::picasa::parse_contacts_xml(&xml);
            let count = from_xml.len() as u32;
            names.extend(from_xml); // contacts.xml postdates db3: it wins on a shared id
            (count, None)
        }
        Err(e) => (0, Some(format!("{}: {e}", contacts_path.display()))),
    };

    PicasaNames { names, from_db3, from_contacts_xml, db3_error, contacts_error }
}

/// One row of `thumbindex.db`: Picasa's file/folder index. Row `i` here is row
/// `i` of every `imagedata_*.pmp` column, so this is how a db3 row finds its
/// file. Folder rows carry the writer machine's full Windows path in `name`;
/// file rows carry just the file name and point at their folder row through
/// `parent`.
#[derive(Debug, Clone, PartialEq)]
pub struct ThumbEntry {
    pub name: String,
    /// File size in bytes (0 for folder rows).
    pub size: u32,
    /// Same value as `imagedata_filetype.pmp` (1 = folder, 2 = JPEG, 5 =
    /// drive root, ...).
    pub kind: u32,
    /// Row index of the containing folder row; `None` for folder rows.
    pub parent: Option<u32>,
}

/// [`ThumbEntry::kind`] of a per-face row: empty name, size 1, `parent` = the
/// file row the face was found in. Its `imagedata_facerect` word is that face's
/// rect, `imagedata_personalbumid` its person.
pub const THUMB_KIND_FACE: u32 = 1001;

/// Fixed bytes after each entry's null-terminated name: two FILETIMEs (8+8),
/// size `u32`, kind `u32`, two flag bytes, parent `i32` (-1 = none).
const THUMB_TAIL_LEN: usize = 8 + 8 + 4 + 4 + 2 + 4;

/// Read `db3/thumbindex.db`: a 4-byte version float, a `u32` entry count, then
/// `count` entries of `name\0` + [`THUMB_TAIL_LEN`] fixed bytes (parses a
/// Picasa-written store to exactly its last byte). Errors name the file; a
/// truncated entry list is an error since every row after it would be mispaired.
pub fn read_thumbindex(db3_dir: &Path) -> Result<Vec<ThumbEntry>, String> {
    let path = db3_dir.join("thumbindex.db");
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let name = path.display().to_string();
    if bytes.len() < 8 {
        return Err(format!("{name}: {} bytes, shorter than the 8-byte header", bytes.len()));
    }
    let count = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
    let mut pos = 8usize;
    let mut out = Vec::with_capacity(count.min(1 << 20));
    for i in 0..count {
        let nul = bytes
            .get(pos..)
            .and_then(|rest| rest.iter().position(|&b| b == 0))
            .ok_or_else(|| format!("{name}: entry {i} of {count}: name not terminated"))?;
        let entry_name = String::from_utf8_lossy(&bytes[pos..pos + nul]).into_owned();
        pos += nul + 1;
        let tail = bytes
            .get(pos..pos + THUMB_TAIL_LEN)
            .ok_or_else(|| format!("{name}: entry {i} of {count}: truncated"))?;
        pos += THUMB_TAIL_LEN;
        let u32_at = |o: usize| u32::from_le_bytes([tail[o], tail[o + 1], tail[o + 2], tail[o + 3]]);
        let parent = u32_at(26) as i32;
        out.push(ThumbEntry {
            name: entry_name,
            size: u32_at(16),
            kind: u32_at(20),
            parent: if parent < 0 { None } else { Some(parent as u32) },
        });
    }
    Ok(out)
}

/// Windows path of row `row`: its folder row's path plus the file name
/// (folder rows are returned as-is). `None` if `row` or a parent link is out
/// of range, or the parent is not itself a folder row.
pub fn thumb_path(entries: &[ThumbEntry], row: usize) -> Option<String> {
    let e = entries.get(row)?;
    let Some(parent) = e.parent else { return Some(e.name.clone()) };
    let dir = entries.get(parent as usize).filter(|d| d.parent.is_none())?;
    let sep = if dir.name.ends_with('\\') || dir.name.ends_with('/') { "" } else { "\\" };
    Some(format!("{}{sep}{}", dir.name, e.name))
}

/// Apply the first `(windows_prefix, local_dir)` pair whose prefix matches `win`
/// (case-insensitive, `\` and `/` alike, on a path-component boundary), keeping
/// the original case of the remainder. `thumbindex.db` carries the writer
/// machine's paths, so this is the whole path-mapping step.
pub fn map_windows_path(win: &str, path_map: &[(String, PathBuf)]) -> Option<PathBuf> {
    let slashed = win.replace('\\', "/");
    let lower = slashed.to_ascii_lowercase();
    for (from, to) in path_map {
        let from = from.replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
        if from.is_empty() {
            continue;
        }
        if lower == from {
            return Some(to.clone());
        }
        if lower.starts_with(&from) && lower.as_bytes().get(from.len()) == Some(&b'/') {
            return Some(to.join(&slashed[from.len() + 1..]));
        }
    }
    None
}

/// One person-linked face Picasa's `db3` holds for a file: the rect in raw-JPEG
/// space exactly as the ini's `rect64` is (rotate with
/// `faces::rotate_rect_raw_to_oriented` before use), and the contact id in the
/// same `{:016x}` shape `[Contacts2]`/`faces=` use. The name is not resolved
/// here: `picasa::import_root` resolves ids against one map that also holds the
/// inis' names.
#[derive(Debug, Clone, PartialEq)]
pub struct Db3Face {
    pub rect: [f32; 4],
    pub contact_id: String,
}

/// Every person-linked face in `db3`, grouped by file and mapped to a local path
/// through `path_map`: face rows are `thumbindex.db` rows of kind
/// [`THUMB_KIND_FACE`]; the rect is that row's `imagedata_facerect` word (the
/// `rect64` packing), the person is `imagedata_personalbumid` as a 0-based row
/// into `albumdata_albumcontactids` (0 = no person). Unnamed detections (no
/// person link) are skipped: qicasa has its own detector, and an id-less rect
/// has nothing to import. Files whose Windows path matches no `path_map` entry
/// are omitted; existence on disk is not checked here.
///
/// On a Picasa-written store, all 36 person-linked rows matched the ini's
/// `faces=` rect for the same photo at IoU 1.0 and the same contact id; the
/// other 254 face rows were unnamed detections.
pub fn face_tags(db3_dir: &Path, path_map: &[(String, PathBuf)]) -> Result<Vec<(PathBuf, Vec<Db3Face>)>, String> {
    let entries = read_thumbindex(db3_dir)?;
    let facerect = read_pmp(&db3_dir.join("imagedata_facerect.pmp"))?;
    let personalbumid = read_pmp(&db3_dir.join("imagedata_personalbumid.pmp"))?;
    let album_contacts = read_pmp(&db3_dir.join("albumdata_albumcontactids.pmp"))?;

    let mut out: Vec<(PathBuf, Vec<Db3Face>)> = Vec::new();
    let mut index_of: HashMap<usize, usize> = HashMap::new(); // file row -> index in `out`
    for (row, entry) in entries.iter().enumerate() {
        let (THUMB_KIND_FACE, Some(file_row)) = (entry.kind, entry.parent) else { continue };
        let Some(&word) = facerect.get_u64(row) else { continue };
        let pid = personalbumid.get_u32(row).copied().unwrap_or(0);
        if word == 0 || pid == 0 {
            continue;
        }
        let Some(&contact) = album_contacts.get_u64(pid as usize) else { continue };
        if contact == 0 {
            continue;
        }
        let [l, t, r, b] = [48, 32, 16, 0].map(|shift| ((word >> shift) & 0xffff) as f32 / 65536.0);
        if r <= l || b <= t {
            continue;
        }
        let file_row = file_row as usize;
        let slot = match index_of.get(&file_row) {
            Some(&i) => i,
            None => {
                let Some(local) = thumb_path(&entries, file_row).and_then(|w| map_windows_path(&w, path_map)) else {
                    continue;
                };
                out.push((local, Vec::new()));
                index_of.insert(file_row, out.len() - 1);
                out.len() - 1
            }
        };
        out[slot].1.push(Db3Face { rect: [l, t, r, b], contact_id: format!("{contact:016x}") });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // ── read_pmp / write_pmp round trip ────────────────────────────────────

    #[test]
    fn round_trips_every_column_type() {
        let dir = TempDir::new().unwrap();

        let cases = vec![
            PmpColumn::Str(vec!["Labels".to_owned(), "".to_owned(), "People".to_owned()]),
            PmpColumn::U8(vec![0, 1, 255]),
            PmpColumn::U16(vec![0, 4660, 65535]),
            PmpColumn::U32(vec![0, 305419896, u32::MAX]),
            PmpColumn::U64(vec![0, 0xaaaa1111aaaa1111, u64::MAX]),
            PmpColumn::F64(vec![0.0, -1.5, 3.5]),
        ];
        for (i, column) in cases.into_iter().enumerate() {
            let path = dir.path().join(format!("col{i}.pmp"));
            write_pmp(&path, &column);
            let read_back = read_pmp(&path).unwrap();
            assert_eq!(read_back, column);
        }
    }

    #[test]
    fn wrong_magic_errors_with_the_file_name() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bogus.pmp");
        std::fs::write(&path, [0u8; 20]).unwrap();

        let err = read_pmp(&path).unwrap_err();
        assert!(err.contains("bogus.pmp"), "{err}");
    }

    // ── person_names ────────────────────────────────────────────
    // Every id and name below is synthetic, never copied from a real store.

    fn write_synthetic_db3(dir: &Path, people_index_padding: &[&str]) {
        std::fs::create_dir_all(dir).unwrap();
        let mut categories: Vec<String> = people_index_padding.iter().map(|s| s.to_string()).collect();
        categories.push("People".to_owned());
        write_pmp(&dir.join("catdata_name.pmp"), &PmpColumn::Str(categories));

        let people_index = people_index_padding.len() as u32;
        write_pmp(
            &dir.join("albumdata_category.pmp"),
            &PmpColumn::U32(vec![people_index, people_index, people_index + 1]),
        );
        write_pmp(
            &dir.join("albumdata_albumcontactids.pmp"),
            &PmpColumn::U64(vec![0xaaaa1111aaaa1111, 0, 0x2222222222222222]),
        );
        write_pmp(
            &dir.join("albumdata_name.pmp"),
            &PmpColumn::Str(vec!["Person_A".to_owned(), "No Contact".to_owned(), "Some Album".to_owned()]),
        );
    }

    #[test]
    fn person_names_takes_only_people_rows_with_a_nonzero_contact_id() {
        let dir = TempDir::new().unwrap();
        let db3_dir = dir.path().join("db3");
        // "People" lands at index 2, matching the layout seen in a
        // Picasa-written store that motivated looking it up by name instead of
        // hard-coding it.
        write_synthetic_db3(&db3_dir, &["Folders", "Places"]);

        let result = person_names(&db3_dir).unwrap();
        assert_eq!(result.rows, 1, "People+zero-id and the other-category row are not person rows");
        assert_eq!(result.names.len(), 1);
        assert_eq!(result.names.get("aaaa1111aaaa1111").map(String::as_str), Some("Person_A"));
    }

    // ── picasa_names ─────────────────────────────────────────

    #[test]
    fn picasa_names_merges_db3_and_contacts_xml_with_xml_winning_on_a_shared_id() {
        let dir = TempDir::new().unwrap();
        let picasa_dir = dir.path().join("Picasa2");
        write_synthetic_db3(&picasa_dir.join("db3"), &["Folders"]);

        std::fs::create_dir_all(picasa_dir.join("contacts")).unwrap();
        std::fs::write(
            picasa_dir.join("contacts/contacts.xml"),
            r#"<contacts>
                 <contact id="aaaa1111aaaa1111" name="Person_A_Renamed"/>
                 <contact id="bbbb3333bbbb3333" name="Person_B"/>
               </contacts>"#,
        )
        .unwrap();

        let result = picasa_names(&picasa_dir);
        assert!(result.db3_error.is_none(), "{:?}", result.db3_error);
        assert!(result.contacts_error.is_none(), "{:?}", result.contacts_error);
        assert_eq!(result.from_db3, 1);
        assert_eq!(result.from_contacts_xml, 2);
        assert_eq!(result.names.len(), 2, "the shared id merges into one entry");
        assert_eq!(result.names.get("aaaa1111aaaa1111").map(String::as_str), Some("Person_A_Renamed"));
        assert_eq!(result.names.get("bbbb3333bbbb3333").map(String::as_str), Some("Person_B"));
    }

    #[test]
    fn picasa_names_reports_a_missing_db3_but_still_returns_contacts_xml_names() {
        let dir = TempDir::new().unwrap();
        let picasa_dir = dir.path().join("Picasa2");
        std::fs::create_dir_all(picasa_dir.join("contacts")).unwrap();
        std::fs::write(
            picasa_dir.join("contacts/contacts.xml"),
            r#"<contacts><contact id="bbbb3333bbbb3333" name="Person_B"/></contacts>"#,
        )
        .unwrap();

        let result = picasa_names(&picasa_dir);
        assert!(result.db3_error.is_some(), "no db3 directory exists under picasa_dir");
        assert!(result.contacts_error.is_none());
        assert_eq!(result.from_db3, 0);
        assert_eq!(result.from_contacts_xml, 1);
        assert_eq!(result.names.len(), 1);
    }

    // ── thumbindex.db and face_tags ──────────────────
    // Every path, id and rect below is synthetic.

    /// l=0.125, t=0.125, r=0.375, b=0.375 as a `rect64` word.
    const RECT_A: u64 = 0x2000_2000_6000_6000;
    /// l=0.5, t=0.25, r=0.75, b=0.5.
    const RECT_B: u64 = 0x8000_4000_c000_8000;

    fn path_map() -> Vec<(String, PathBuf)> {
        vec![("C:\\Photos".to_owned(), PathBuf::from("/lib"))]
    }

    #[test]
    fn thumbindex_round_trips_and_builds_paths() {
        let dir = TempDir::new().unwrap();
        write_synthetic_face_db3(dir.path(), "C:\\Photos\\Trip\\", &[("a.jpg", vec![(RECT_A, 1)])], &[0, 0x1111]);

        let entries = read_thumbindex(dir.path()).unwrap();
        assert_eq!(entries.len(), 3, "folder, file, face");
        assert_eq!(entries[0].parent, None);
        assert_eq!(entries[1].kind, 2);
        assert_eq!(entries[2].kind, THUMB_KIND_FACE);
        assert_eq!(entries[2].parent, Some(1));
        assert_eq!(thumb_path(&entries, 1).as_deref(), Some("C:\\Photos\\Trip\\a.jpg"));
        assert_eq!(thumb_path(&entries, 2), None, "a face row's parent is a file row, not a folder");
    }

    #[test]
    fn truncated_thumbindex_is_an_error() {
        let dir = TempDir::new().unwrap();
        write_synthetic_face_db3(dir.path(), "C:\\Photos\\", &[("a.jpg", vec![])], &[0]);
        let path = dir.path().join("thumbindex.db");
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 5]).unwrap();
        let err = read_thumbindex(dir.path()).unwrap_err();
        assert!(err.contains("thumbindex.db"), "{err}");
    }

    #[test]
    fn map_windows_path_is_case_insensitive_on_the_prefix_and_component_exact() {
        let map = vec![("c:\\users\\x\\Pictures\\".to_owned(), PathBuf::from("/lib"))];
        assert_eq!(map_windows_path("C:\\Users\\X\\pictures\\Sub\\A.jpg", &map), Some(PathBuf::from("/lib/Sub/A.jpg")));
        assert_eq!(map_windows_path("C:\\Users\\X\\PicturesExtra\\A.jpg", &map), None);
        assert_eq!(map_windows_path("C:\\Users\\X\\Pictures", &map), Some(PathBuf::from("/lib")));
        assert_eq!(map_windows_path("C:\\x", &[(String::new(), PathBuf::from("/lib"))]), None, "empty prefix never matches");
    }

    #[test]
    fn face_tags_returns_only_person_linked_faces_on_mapped_files() {
        let dir = TempDir::new().unwrap();
        write_synthetic_face_db3(
            dir.path(),
            "C:\\Photos\\Trip\\",
            &[
                // two faces: one linked to album row 1, one unnamed detection
                ("a.jpg", vec![(RECT_A, 1), (RECT_B, 0)]),
                // linked to album row 2, whose contact id is 0: not a person row
                ("b.jpg", vec![(RECT_B, 2)]),
                // linked to album row 9, past the end of the column
                ("c.jpg", vec![(RECT_B, 9)]),
                ("d.jpg", vec![(RECT_B, 3)]),
            ],
            &[0, 0xaaaa1111aaaa1111, 0, 0x2222222222222222],
        );

        let out = face_tags(dir.path(), &path_map()).unwrap();
        assert_eq!(out.len(), 2, "b.jpg and c.jpg carry no usable person link: {out:?}");
        assert_eq!(out[0].0, PathBuf::from("/lib/Trip/a.jpg"));
        assert_eq!(
            out[0].1,
            vec![Db3Face { rect: [0.125, 0.125, 0.375, 0.375], contact_id: "aaaa1111aaaa1111".to_owned() }]
        );
        assert_eq!(out[1].0, PathBuf::from("/lib/Trip/d.jpg"));
        assert_eq!(out[1].1[0].rect, [0.5, 0.25, 0.75, 0.5]);
        assert_eq!(out[1].1[0].contact_id, "2222222222222222");
    }

    #[test]
    fn face_tags_omits_files_outside_the_path_map() {
        let dir = TempDir::new().unwrap();
        write_synthetic_face_db3(dir.path(), "D:\\Elsewhere\\", &[("a.jpg", vec![(RECT_A, 1)])], &[0, 0x1111]);
        assert!(face_tags(dir.path(), &path_map()).unwrap().is_empty());
    }
}
