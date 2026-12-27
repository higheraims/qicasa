use serde::{Deserialize, Serialize};

/// File kind — matches the `kind` column in the `files` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i64)]
pub enum FileKind {
    SupportedImage = 0,
    Unsupported = 1,
    /// A video file, listed only while videos are turned on
    /// (`video::included`). Its thumbnail is a poster frame from ffmpeg.
    Video = 2,
}

impl FileKind {
    pub fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::Unsupported,
            2 => Self::Video,
            _ => Self::SupportedImage,
        }
    }
}

/// Thumbnail generation state — matches the `thumb_state` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
#[repr(i64)]
pub enum ThumbState {
    None = 0,
    EmbeddedShown = 1,
    Generated = 2,
    /// Quick pass ran but found no embedded thumbnail.  The file needs a quality
    /// pass before any thumbnail can be shown, but the quick pass must NOT
    /// process it again.
    NoEmbedded = 3,
}

impl ThumbState {
    pub fn from_i64(v: i64) -> Self {
        match v {
            1 => Self::EmbeddedShown,
            2 => Self::Generated,
            3 => Self::NoEmbedded,
            _ => Self::None,
        }
    }
}

/// Row returned by `list_files` — everything the grid needs.
#[derive(Debug, Clone, Serialize)]
pub struct FileRow {
    pub id: i64,
    pub name: String,
    pub mtime: i64,
    pub taken_at: Option<i64>,
    pub rating: i64,
    pub caption: Option<String>,
    pub kind: FileKind,
    pub thumb_state: ThumbState,
    pub hash: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub orientation: Option<i64>,
    /// Cached from the sidecar's edit log: `None` when unedited, otherwise the
    /// 12-hex digest the UI folds into the thumbnail URL so the edited render is
    /// fetched instead of the original.
    pub edit_digest: Option<String>,
    /// EXIF GPS as decimal degrees, filled by the scan's EXIF parse; both `None`
    /// when the file carries no GPS.
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// Picasa's Hide, mirrored from the sidecar. Rows only reach the UI with
    /// this set while "Hidden Pictures" is on.
    pub hidden: bool,
    /// Sidecar `taken` as Unix ms when set; `taken_at` above is already
    /// `COALESCE(date_override, taken_at)`, this just says which.
    pub date_override: Option<i64>,
    /// Sidecar tags: the user's, removable.
    pub tags: Vec<String>,
    /// Keywords embedded in the file (IPTC / XMP), read at scan time: shown,
    /// searchable, never removed (the file is not touched).
    pub file_tags: Vec<String>,
    /// Where `lat`/`lon` (already the effective location) came from: "user" or
    /// "picasa" (sidecar) or "exif" (the file); `None` when there is no
    /// location.
    pub location_source: Option<String>,
    /// A video's length; `None` for a photo, or a video not probed yet.
    pub duration_ms: Option<i64>,
}

/// Input to `upsert_files_stat`.
#[derive(Debug, Clone)]
pub struct FileStat {
    pub folder_id: i64,
    pub name: String,
    pub size: i64,
    pub mtime: i64,
    pub kind: FileKind,
}

/// Input to `update_file_ingest`.
#[derive(Debug, Clone)]
pub struct FileIngest {
    pub id: i64,
    pub hash: String,
    pub taken_at: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub orientation: Option<i64>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// Keywords embedded in the file (IPTC / XMP).
    pub keywords: Vec<String>,
    pub thumb_state: ThumbState,
    /// A video's length; `None` for a photo.
    pub duration_ms: Option<i64>,
}

/// Input to `update_file_quick` — EXIF fields from the prefix read.
/// Hash is NOT set here; it stays NULL until the quality pass.
#[derive(Debug, Clone)]
pub struct FileQuick {
    pub id: i64,
    pub taken_at: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub orientation: Option<i64>,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    /// Keywords embedded in the file (IPTC / XMP).
    pub keywords: Vec<String>,
    pub thumb_state: ThumbState,
}

/// Input to `apply_sidecar_meta`.
#[derive(Debug, Clone)]
pub struct SidecarMeta {
    pub name: String,
    pub rating: i64,
    pub caption: Option<String>,
    pub hidden: bool,
    /// Sidecar `taken`, Unix ms.
    pub date_override: Option<i64>,
    /// Sidecar `updated` stamp, Unix ms: "Recently Updated".
    pub updated_at: Option<i64>,
    /// Sidecar tags, normalised.
    pub tags: Vec<String>,
    /// Sidecar location `(lat, lon, source)`.
    pub location: Option<(f64, f64, String)>,
    pub has_edits: bool,
    pub edit_digest: Option<String>,
}
