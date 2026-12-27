//! Export engine: copy or render a set of files out to a destination folder,
//! with edits baked in for anything that has them.
//!
//! Two paths per file:
//!   - **No edits**: a byte-identical `std::fs::copy`. Lossless, keeps every
//!     original byte including whatever metadata the file already carried.
//!   - **Edits**: `render_edited` at full resolution (`target_long_edge:
//!     None`), encoded as a fresh JPEG, then the metadata contract: copy the
//!     source's EXIF via `little_exif`, override `Orientation` (the render
//!     already baked it), `ExifImageWidth`/`ExifImageHeight` (little_exif's
//!     names for the tags EXIF calls PixelXDimension/PixelYDimension) to the
//!     rendered size, and `ImageDescription` to the sidecar caption. A source
//!     whose metadata can't be READ (no EXIF, unrecognised container) degrades
//!     one notch: the overrides are written onto fresh, empty metadata, so the
//!     caption and the orientation reset still ship. The write is verified by
//!     re-reading the result with `kamadak-exif`; only a WRITE-side failure --
//!     write error, panic (little_exif has known reachable unwraps), or a
//!     verify that doesn't parse or doesn't read orientation as 1/absent --
//!     falls all the way back to the bare rendered JPEG with no embedded
//!     metadata. The pixels always ship; metadata is the part allowed to
//!     degrade.

use std::path::{Path, PathBuf};

use image::codecs::jpeg::JpegEncoder;
use image::DynamicImage;
use little_exif::exif_tag::ExifTag;
use little_exif::filetype::FileExtension;
use little_exif::metadata::Metadata;

use crate::edits::{render_edited, EditOp};

/// JPEG quality for edited (re-encoded) exports. Higher than the 80 used for
/// thumbnails/viewer renders -- this is the file the user takes away, not a
/// disposable cache entry.
const EXPORT_JPEG_QUALITY: u8 = 92;

/// One file to export: its current path on disk, its edit-op log (empty
/// means "no edits", the byte-copy path), and its sidecar caption, if any.
#[derive(Debug, Clone)]
pub struct ExportSource {
    pub path: PathBuf,
    pub edits: Vec<EditOp>,
    pub caption: Option<String>,
    /// A location the user (or a Picasa import) set in the sidecar: baked into
    /// the export as EXIF GPS. `None` when the photo has no location or when
    /// the file's own EXIF already carries it (a copy keeps that as it is).
    pub gps: Option<(f64, f64)>,
}

/// Tally of what `export_files` did across a batch. `copied` and `rendered`
/// together are "how many photos landed in the destination folder";
/// `metadata_fallbacks` is a subset of `rendered` (an edited file that
/// rendered fine but shipped without embedded EXIF); `failed` counts a
/// per-file error (unreadable source, unwritable dest) that the run
/// continued past; `skipped_missing` is filled in by the caller for album
/// exports whose hash didn't resolve to any indexed file -- `export_files`
/// itself never sees those entries.
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct ExportReport {
    pub copied: usize,
    pub rendered: usize,
    pub metadata_fallbacks: usize,
    pub failed: usize,
    pub skipped_missing: usize,
    /// Trimmed videos exported as just the part kept (counted in `copied`).
    pub trimmed: usize,
    /// Trimmed videos that could not be cut and were exported whole instead
    /// (also counted in `copied`).
    pub untrimmed: usize,
}

/// Export every source into `dest_dir`, calling `on_progress(done, total)`
/// once before the first file (`done = 0`) and once after each file
/// completes. A source-read failure or a dest-write failure counts as
/// `failed` and the batch continues -- one bad file never aborts the rest.
pub fn export_files(
    sources: &[ExportSource],
    dest_dir: &Path,
    mut on_progress: impl FnMut(usize, usize),
) -> ExportReport {
    let _ = std::fs::create_dir_all(dest_dir);

    let total = sources.len();
    let mut report = ExportReport::default();
    on_progress(0, total);

    for (i, source) in sources.iter().enumerate() {
        export_one(source, dest_dir, &mut report);
        on_progress(i + 1, total);
    }

    report
}

fn export_one(source: &ExportSource, dest_dir: &Path, report: &mut ExportReport) {
    let file_name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let Some(name) = file_name(&source.path) else {
        eprintln!("[export] source has no file name: {}", source.path.display());
        report.failed += 1;
        return;
    };

    // A Camera RAW exports as a JPEG of its embedded preview: the render path
    // below decodes it, bakes the RAW's EXIF orientation and writes
    // `<stem>.jpg`, even with no edits. RAW bytes are never copied under a
    // .jpg name, and the RAW itself is not exported (no demosaic yet). A
    // HEIC/HEIF takes the same road: rendered to `<stem>.jpg`, never HEIC
    // bytes under a .jpg name. So does a Seattle FilmWorks SFW, found by
    // content since it is often named .jpg.
    let ext = crate::thumbnails::ext_of(&name).to_owned();
    // A video is copied as it is, or just the part its trim keeps: there is
    // no render for it, and the GPS path below would read the whole file into
    // memory.
    if crate::video::is_video_ext(&ext) {
        let dest = unique_dest_path(dest_dir, &name);
        if let Some((in_ms, out_ms)) = crate::edits::trim_of(&source.edits) {
            match crate::video::trim_copy(&source.path, &dest, in_ms, out_ms) {
                Ok(()) => {
                    report.copied += 1;
                    report.trimmed += 1;
                    return;
                }
                Err(e) => {
                    eprintln!("[export] cannot trim {}, exporting it whole: {e}", source.path.display());
                    report.untrimmed += 1;
                }
            }
        }
        match std::fs::copy(&source.path, &dest) {
            Ok(_) => report.copied += 1,
            Err(e) => {
                eprintln!("[export] cannot copy {} -> {}: {e}", source.path.display(), dest.display());
                report.failed += 1;
            }
        }
        return;
    }
    if source.edits.is_empty()
        && !crate::raw_preview::is_raw_ext(&ext)
        && !crate::heic::is_heic_ext(&ext)
        && !file_is_sfw(&source.path)
    {
        let dest = unique_dest_path(dest_dir, &name);
        if let Some(gps) = source.gps {
            // Unedited, but the user placed it on the map: ship a copy with
            // the GPS IFD added and everything else untouched (orientation
            // included). The original is never written.
            if let Ok(bytes) = std::fs::read(&source.path) {
                if let Some(tagged) = add_gps_metadata(&source.path, &bytes, gps) {
                    match std::fs::write(&dest, &tagged) {
                        Ok(_) => report.copied += 1,
                        Err(e) => {
                            eprintln!("[export] cannot write {}: {e}", dest.display());
                            report.failed += 1;
                        }
                    }
                    return;
                }
                report.metadata_fallbacks += 1;
            }
        }
        match std::fs::copy(&source.path, &dest) {
            Ok(_) => report.copied += 1,
            Err(e) => {
                eprintln!("[export] cannot copy {} -> {}: {e}", source.path.display(), dest.display());
                report.failed += 1;
            }
        }
        return;
    }

    let bytes = match std::fs::read(&source.path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[export] cannot read {}: {e}", source.path.display());
            report.failed += 1;
            return;
        }
    };

    let rendered = match render_edited(&bytes, &ext, &source.edits, None) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[export] cannot render {}: {e}", source.path.display());
            report.failed += 1;
            return;
        }
    };
    let (width, height) = (rendered.image.width(), rendered.image.height());

    let jpeg = match encode_jpeg(&rendered.image, EXPORT_JPEG_QUALITY) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("[export] cannot encode {}: {e}", source.path.display());
            report.failed += 1;
            return;
        }
    };

    let out_name = edited_output_name(&name);
    let dest = unique_dest_path(dest_dir, &out_name);

    let (out_bytes, used_fallback) =
        match write_export_metadata(&source.path, &jpeg, width, height, source.caption.as_deref(), source.gps) {
            Some(tagged) => (tagged, false),
            None => (jpeg, true),
        };

    match std::fs::write(&dest, &out_bytes) {
        Ok(_) => {
            report.rendered += 1;
            if used_fallback {
                report.metadata_fallbacks += 1;
            }
        }
        Err(e) => {
            eprintln!("[export] cannot write {}: {e}", dest.display());
            report.failed += 1;
        }
    }
}

/// The GPS IFD for `(lat, lon)`: version 2.3.0.0, signed refs,
/// degrees/minutes/seconds as rationals (seconds to a thousandth), WGS-84
/// datum. No altitude: the sidecar carries none.
fn set_gps_tags(metadata: &mut Metadata, lat: f64, lon: f64) {
    use little_exif::rational::uR64;
    fn dms(v: f64) -> Vec<uR64> {
        let a = v.abs();
        let deg = a.floor();
        let min = ((a - deg) * 60.0).floor();
        let sec = ((a - deg) * 60.0 - min) * 60.0;
        vec![
            uR64 { nominator: deg as u32, denominator: 1 },
            uR64 { nominator: min as u32, denominator: 1 },
            uR64 { nominator: (sec * 1000.0).round() as u32, denominator: 1000 },
        ]
    }
    metadata.set_tag(ExifTag::GPSVersionID(vec![2u8, 3, 0, 0]));
    metadata.set_tag(ExifTag::GPSLatitudeRef(if lat < 0.0 { "S" } else { "N" }.to_owned()));
    metadata.set_tag(ExifTag::GPSLatitude(dms(lat)));
    metadata.set_tag(ExifTag::GPSLongitudeRef(if lon < 0.0 { "W" } else { "E" }.to_owned()));
    metadata.set_tag(ExifTag::GPSLongitude(dms(lon)));
    metadata.set_tag(ExifTag::GPSMapDatum("WGS-84".to_owned()));
}

/// An unedited original's bytes plus a GPS IFD, nothing else changed; the
/// same catch-unwind-and-verify guard as `write_export_metadata`. `None`
/// means "ship the plain copy instead".
fn add_gps_metadata(original_path: &Path, bytes: &[u8], gps: (f64, f64)) -> Option<Vec<u8>> {
    let bytes = bytes.to_vec();
    let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let mut metadata = Metadata::new_from_path(original_path).unwrap_or_else(|_| Metadata::new());
        set_gps_tags(&mut metadata, gps.0, gps.1);
        let mut out = bytes;
        metadata.write_to_vec(&mut out, FileExtension::JPEG).ok()?;
        Some(out)
    }));
    let tagged = attempt.ok()??;
    let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(&tagged)).ok()?;
    exif.get_field(exif::Tag::GPSLatitude, exif::In::PRIMARY)?;
    Some(tagged)
}

/// The exported basename for an edited file: unchanged when the source is
/// already a `.jpg`/`.jpeg` (case-insensitive), otherwise the stem with a
/// `.jpg` extension swapped in -- the render always produces a JPEG.
fn edited_output_name(source_name: &str) -> String {
    let path = Path::new(source_name);
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
        return source_name.to_owned();
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| source_name.to_owned());
    format!("{stem}.jpg")
}

/// `dest_dir/filename`, or `dest_dir/<stem> (2).<ext>`, `(3)`, ... on
/// collision, checking existence on disk at each step (no in-memory
/// tracking -- this is the only writer for a given destination folder
/// within one export run, called sequentially).
pub(crate) fn unique_dest_path(dest_dir: &Path, filename: &str) -> PathBuf {
    let candidate = dest_dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }

    let path = Path::new(filename);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| filename.to_owned());
    let ext = path.extension().and_then(|e| e.to_str());

    let mut n = 2;
    loop {
        let candidate_name = match ext {
            Some(ext) => format!("{stem} ({n}).{ext}"),
            None => format!("{stem} ({n})"),
        };
        let candidate = dest_dir.join(&candidate_name);
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Encode `img` as JPEG at `quality` and return the bytes.
pub(crate) fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut buf, quality);
    img.write_with_encoder(encoder).map_err(|e| e.to_string())?;
    Ok(buf)
}

/// True when the file at `path` starts with the SFW98A magic: reads only the
/// first few bytes.
fn file_is_sfw(path: &Path) -> bool {
    crate::scanner::read_file_prefix(path, 6).is_ok_and(|b| crate::sfw::is_sfw(&b))
}

/// The metadata contract for one edited export: copy `original_path`'s EXIF
/// onto `jpeg_bytes`, override orientation/dimensions/caption, and verify by
/// re-reading with `kamadak-exif`. Returns `None` on any failure along the way
/// -- little_exif returning `Err`, little_exif panicking (the crate has known
/// reachable unwraps, so a single bad source's EXIF must not take the whole
/// export down), or the verify read failing/finding a non-1 orientation -- so
/// the caller ships the bare rendered JPEG instead.
fn write_export_metadata(
    original_path: &Path,
    jpeg_bytes: &[u8],
    width: u32,
    height: u32,
    caption: Option<&str>,
    gps: Option<(f64, f64)>,
) -> Option<Vec<u8>> {
    let jpeg_bytes = jpeg_bytes.to_vec();
    let attempt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        // A source whose metadata can't be read (EXIF-less file, extension
        // little_exif doesn't recognise) is not a reason to ship a bare
        // export: start from fresh metadata so the orientation reset, the
        // real dimensions, and the caption still get written. Only the
        // write/verify side below triggers the bare-JPEG fallback.
        let mut metadata =
            Metadata::new_from_path(original_path).unwrap_or_else(|_| Metadata::new());
        metadata.set_tag(ExifTag::Orientation(vec![1u16]));
        metadata.set_tag(ExifTag::ExifImageWidth(vec![width]));
        metadata.set_tag(ExifTag::ExifImageHeight(vec![height]));
        if let Some(caption) = caption {
            metadata.set_tag(ExifTag::ImageDescription(caption.to_owned()));
        }
        if let Some((lat, lon)) = gps {
            set_gps_tags(&mut metadata, lat, lon);
        }
        let mut out = jpeg_bytes;
        if let Err(e) = metadata.write_to_vec(&mut out, FileExtension::JPEG) {
            eprintln!("[DEBUG] write_to_vec failed: {e:?}");
            return None;
        }
        Some(out)
    }));

    let tagged = match attempt {
        Ok(inner) => inner?,
        Err(_) => {
            eprintln!("[export] little_exif panicked writing metadata for {}", original_path.display());
            return None;
        }
    };

    if verify_orientation_one_or_absent(&tagged) {
        Some(tagged)
    } else {
        eprintln!("[DEBUG] verify failed; tagged bytes len={}", tagged.len());
        None
    }
}

/// True if `jpeg_bytes` parses as EXIF with `kamadak-exif` and its Orientation
/// tag is either absent or reads as `1` (the verify contract: an export must
/// never ship a file kamadak-exif can't read back, or one that still claims a
/// rotation the render already baked in).
fn verify_orientation_one_or_absent(jpeg_bytes: &[u8]) -> bool {
    let mut cursor = std::io::Cursor::new(jpeg_bytes);
    let exif = match exif::Reader::new().read_from_container(&mut cursor) {
        Ok(e) => e,
        Err(_) => return false,
    };
    match exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY) {
        None => true,
        Some(f) => f.value.get_uint(0) == Some(1),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edits::EditOp;
    use image::{ImageFormat, RgbImage};
    use tempfile::TempDir;

    fn small_jpeg_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 20) as u8, (y * 20) as u8, 128]));
        let mut buf = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        buf
    }

    fn small_png_bytes(w: u32, h: u32) -> Vec<u8> {
        let img = RgbImage::from_fn(w, h, |x, y| image::Rgb([(x * 20) as u8, (y * 20) as u8, 128]));
        let mut buf = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    fn write_source(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    // ── Unedited: byte-identical copy ──────────────────────────────────────

    #[test]
    fn unedited_source_copies_byte_identical() {
        let src_dir = TempDir::new().unwrap();
        let dest_dir = TempDir::new().unwrap();
        let bytes = small_jpeg_bytes(8, 6);
        let path = write_source(src_dir.path(), "photo.jpg", &bytes);

        let sources = vec![ExportSource { gps: None, path, edits: vec![], caption: None }];
        let report = export_files(&sources, dest_dir.path(), |_, _| {});

        assert_eq!(report.copied, 1);
        assert_eq!(report.rendered, 0);
        assert_eq!(report.failed, 0);

        let out_bytes = std::fs::read(dest_dir.path().join("photo.jpg")).unwrap();
        assert_eq!(out_bytes, bytes);
    }

    // ── Edited: dimensions, orientation, caption ───────────────────────────

    #[test]
    fn edited_source_produces_correctly_dimensioned_jpeg_with_caption() {
        let src_dir = TempDir::new().unwrap();
        let dest_dir = TempDir::new().unwrap();
        let bytes = small_jpeg_bytes(8, 6);
        let path = write_source(src_dir.path(), "photo.jpg", &bytes);

        let sources = vec![ExportSource {
            gps: None,
            path,
            edits: vec![EditOp::Rotate { turns: 1 }],
            caption: Some("A caption".to_owned()),
        }];
        let report = export_files(&sources, dest_dir.path(), |_, _| {});

        assert_eq!(report.rendered, 1);
        assert_eq!(report.copied, 0);
        assert_eq!(report.failed, 0);

        let out_bytes = std::fs::read(dest_dir.path().join("photo.jpg")).unwrap();
        let out_img = image::load_from_memory(&out_bytes).unwrap();
        // A 90-degree rotate of an 8x6 source lands at 6x8.
        assert_eq!((out_img.width(), out_img.height()), (6, 8));

        let mut cursor = std::io::Cursor::new(&out_bytes);
        let exif = exif::Reader::new().read_from_container(&mut cursor).unwrap();
        match exif.get_field(exif::Tag::Orientation, exif::In::PRIMARY) {
            None => {}
            Some(f) => assert_eq!(f.value.get_uint(0), Some(1)),
        }
        let desc = exif
            .get_field(exif::Tag::ImageDescription, exif::In::PRIMARY)
            .and_then(|f| match &f.value {
                exif::Value::Ascii(v) => v.first().and_then(|b| std::str::from_utf8(b).ok()),
                _ => None,
            });
        assert_eq!(desc, Some("A caption"));
    }

    // ── EXIF copy: a known source tag survives onto the edited export ─────

    #[test]
    fn exif_copy_preserves_a_known_tag_from_the_source() {
        let src_dir = TempDir::new().unwrap();
        let dest_dir = TempDir::new().unwrap();

        // Build a JPEG carrying a Make tag with little_exif itself, same as
        // the crate's own README example.
        let mut bytes = small_jpeg_bytes(8, 6);
        let mut metadata = Metadata::new();
        metadata.set_tag(ExifTag::Make("Testcam".to_owned()));
        metadata.write_to_vec(&mut bytes, FileExtension::JPEG).unwrap();

        let path = write_source(src_dir.path(), "photo.jpg", &bytes);
        let sources =
            vec![ExportSource { gps: None, path, edits: vec![EditOp::Rotate { turns: 1 }], caption: None }];
        let report = export_files(&sources, dest_dir.path(), |_, _| {});

        assert_eq!(report.rendered, 1);
        assert_eq!(report.metadata_fallbacks, 0, "EXIF copy should not have fallen back");

        let out_bytes = std::fs::read(dest_dir.path().join("photo.jpg")).unwrap();
        let mut cursor = std::io::Cursor::new(&out_bytes);
        let exif = exif::Reader::new().read_from_container(&mut cursor).unwrap();
        let make = exif.get_field(exif::Tag::Make, exif::In::PRIMARY).and_then(|f| match &f.value {
            exif::Value::Ascii(v) => v.first().and_then(|b| std::str::from_utf8(b).ok()),
            _ => None,
        });
        assert_eq!(make, Some("Testcam"));
    }

    // ── Collision naming ─────────────────────────────────────────────────

    /// A sidecar location lands in the export's GPS IFD, on both the rendered
    /// path and the unedited-copy path, and reads back as the same
    /// coordinates.
    #[test]
    fn export_bakes_gps_from_the_sidecar_location() {
        let dir = tempfile::TempDir::new().unwrap();
        let src = write_source(dir.path(), "a.jpg", &small_jpeg_bytes(40, 30));
        let gps = Some((-33.86882, 151.20929));
        let tagged = write_export_metadata(&src, &small_jpeg_bytes(40, 30), 40, 30, None, gps).expect("tagged");
        let read_back = |bytes: &[u8]| {
            let exif = exif::Reader::new().read_from_container(&mut std::io::Cursor::new(bytes)).unwrap();
            crate::scanner::parse_gps(&exif).expect("gps present")
        };
        let (lat, lon) = read_back(&tagged);
        assert!((lat + 33.86882).abs() < 1e-4 && (lon - 151.20929).abs() < 1e-4, "{lat} {lon}");

        let plain = add_gps_metadata(&src, &small_jpeg_bytes(40, 30), (51.5074, -0.1278)).expect("gps-only copy");
        let (lat, lon) = read_back(&plain);
        assert!((lat - 51.5074).abs() < 1e-4 && (lon + 0.1278).abs() < 1e-4, "{lat} {lon}");

        let out = tempfile::TempDir::new().unwrap();
        let report = export_files(
            &[ExportSource { path: src.clone(), edits: Vec::new(), caption: None, gps }],
            out.path(),
            |_, _| {},
        );
        assert_eq!((report.copied, report.failed), (1, 0));
        let written = std::fs::read(out.path().join("a.jpg")).unwrap();
        assert!(read_back(&written).0 < 0.0);
    }

    /// An unedited SFW (named .jpg) is rendered to a decodable JPEG, not
    /// byte-copied.
    #[test]
    fn sfw_exports_as_a_decodable_jpeg_not_a_copy() {
        let dir = tempfile::TempDir::new().unwrap();
        let sfw = crate::sfw::tests::tiny_sfw(32, 16);
        let src = write_source(dir.path(), "scan.jpg", &sfw);
        let out = tempfile::TempDir::new().unwrap();
        let report = export_files(
            &[ExportSource { path: src, edits: Vec::new(), caption: None, gps: None }],
            out.path(),
            |_, _| {},
        );
        assert_eq!((report.copied, report.failed), (0, 0));
        let written = std::fs::read(out.path().join("scan.jpg")).unwrap();
        assert_ne!(written, sfw);
        let img = image::load_from_memory(&written).unwrap();
        assert_eq!((img.width(), img.height()), (32, 16));
    }

    /// An unedited RAW exports as a real JPEG of its embedded preview,
    /// oriented upright, under a .jpg name -- never the RAW bytes.
    #[test]
    fn raw_exports_its_preview_as_jpeg() {
        let dir = tempfile::TempDir::new().unwrap();
        let raw = crate::raw_preview::tests::tiff_with_strip(&small_jpeg_bytes(40, 30), &[42, 0]);
        let src = write_source(dir.path(), "shot.CR2", &raw);
        let out = tempfile::TempDir::new().unwrap();
        let report = export_files(
            &[ExportSource { path: src, edits: Vec::new(), caption: None, gps: None }],
            out.path(),
            |_, _| {},
        );
        assert_eq!((report.rendered, report.failed), (1, 0));
        let written = std::fs::read(out.path().join("shot.jpg")).unwrap();
        let img = image::load_from_memory(&written).unwrap();
        // The fixture's EXIF orientation 6 is baked in: 40x30 becomes 30x40.
        assert_eq!((img.width(), img.height()), (30, 40));
    }

    #[test]
    fn collision_naming_appends_number() {
        let src_dir = TempDir::new().unwrap();
        let dest_dir = TempDir::new().unwrap();
        let bytes = small_jpeg_bytes(4, 4);

        // Two different source files that both export to "photo.jpg".
        let path_a = write_source(src_dir.path(), "photo.jpg", &bytes);
        std::fs::create_dir(src_dir.path().join("other")).unwrap();
        let path_b = write_source(&src_dir.path().join("other"), "photo.jpg", &bytes);

        let sources = vec![
            ExportSource { gps: None, path: path_a, edits: vec![], caption: None },
            ExportSource { gps: None, path: path_b, edits: vec![], caption: None },
        ];
        let report = export_files(&sources, dest_dir.path(), |_, _| {});

        assert_eq!(report.copied, 2);
        assert!(dest_dir.path().join("photo.jpg").exists());
        assert!(dest_dir.path().join("photo (2).jpg").exists());
    }

    // ── Extension swap ──────────────────────────────────────────────────

    #[test]
    fn extension_swap_png_source_exports_as_jpg() {
        let src_dir = TempDir::new().unwrap();
        let dest_dir = TempDir::new().unwrap();
        let bytes = small_png_bytes(8, 6);
        let path = write_source(src_dir.path(), "photo.png", &bytes);

        let sources =
            vec![ExportSource { gps: None, path, edits: vec![EditOp::Rotate { turns: 1 }], caption: None }];
        let report = export_files(&sources, dest_dir.path(), |_, _| {});

        assert_eq!(report.rendered, 1);
        assert!(dest_dir.path().join("photo.jpg").exists());
        assert!(!dest_dir.path().join("photo.png").exists());
    }

    // ── Metadata degradation tiers ────────────────────────────────────────
    //
    // Tier 1, read-side: a source little_exif can't READ metadata from --
    // `get_file_type` (little_exif/src/filetype.rs) resolves format from
    // the path's extension and returns `Err` for one it doesn't recognise,
    // and an undecodable EXIF block degrades to empty metadata inside its
    // decoders -- proceeds on FRESH metadata: the orientation reset, real
    // dimensions, and caption still ship. NOT a fallback.
    #[test]
    fn unreadable_source_metadata_still_writes_the_overrides() {
        let src_dir = TempDir::new().unwrap();
        let dest_dir = TempDir::new().unwrap();
        let bytes = small_jpeg_bytes(8, 6);
        // ".qraw" is valid JPEG content under an extension little_exif's
        // FileExtension::from_str does not recognise; qicasa's own render
        // pipeline decodes by content, so the file renders fine.
        let path = write_source(src_dir.path(), "photo.qraw", &bytes);

        let sources = vec![ExportSource {
            gps: None,
            path,
            edits: vec![EditOp::Rotate { turns: 1 }],
            caption: Some("kept caption".to_owned()),
        }];
        let report = export_files(&sources, dest_dir.path(), |_, _| {});

        assert_eq!(report.rendered, 1);
        assert_eq!(report.metadata_fallbacks, 0, "read-side failure is not a fallback");
        assert_eq!(report.failed, 0);

        let out_bytes = std::fs::read(dest_dir.path().join("photo.jpg")).unwrap();
        let out_img = image::load_from_memory(&out_bytes).unwrap();
        assert_eq!((out_img.width(), out_img.height()), (6, 8));
        // Fresh metadata carried the caption despite the unreadable source.
        let exif = exif::Reader::new()
            .read_from_container(&mut std::io::Cursor::new(&out_bytes))
            .unwrap();
        let desc = exif
            .get_field(exif::Tag::ImageDescription, exif::In::PRIMARY)
            .map(|f| f.display_value().to_string());
        assert_eq!(desc.as_deref(), Some("\"kept caption\""));
    }

    // Tier 2, write-side: little_exif failing to WRITE (or the kamadak
    // verify rejecting the result) is the bare-JPEG fallback. Not reachable
    // end-to-end with valid inputs (our own encoder feeds it), so exercised
    // directly on the helper with bytes that are not a JPEG at all.
    #[test]
    fn metadata_fallback_when_write_side_fails() {
        let src_dir = TempDir::new().unwrap();
        let bytes = small_jpeg_bytes(8, 6);
        let path = write_source(src_dir.path(), "photo.jpg", &bytes);

        let garbage = vec![0u8; 64]; // not a JPEG; write_to_vec must fail
        assert!(write_export_metadata(&path, &garbage, 8, 6, Some("cap"), None).is_none());
    }

    // ── Report tallies on a mixed batch ────────────────────────────────────

    #[test]
    fn report_tallies_on_mixed_batch() {
        let src_dir = TempDir::new().unwrap();
        let dest_dir = TempDir::new().unwrap();

        let unedited = write_source(src_dir.path(), "unedited.jpg", &small_jpeg_bytes(4, 4));
        let edited = write_source(src_dir.path(), "edited.jpg", &small_jpeg_bytes(4, 4));
        let missing = src_dir.path().join("does-not-exist.jpg");

        let sources = vec![
            ExportSource { gps: None, path: unedited, edits: vec![], caption: None },
            ExportSource { gps: None, path: edited, edits: vec![EditOp::Rotate { turns: 1 }], caption: None },
            ExportSource { gps: None, path: missing, edits: vec![], caption: None },
        ];
        let mut progress_calls = Vec::new();
        let report = export_files(&sources, dest_dir.path(), |done, total| {
            progress_calls.push((done, total));
        });

        assert_eq!(report.copied, 1);
        assert_eq!(report.rendered, 1);
        assert_eq!(report.failed, 1);
        assert_eq!(report.skipped_missing, 0); // caller's concern, not export_files'

        // One call before the batch (0, N) plus one after each file (i+1, N).
        assert_eq!(progress_calls, vec![(0, 3), (1, 3), (2, 3), (3, 3)]);
    }

    // ── Output naming helpers ───────────────────────────────────────────────

    #[test]
    fn edited_output_name_keeps_existing_jpeg_extension() {
        assert_eq!(edited_output_name("photo.JPEG"), "photo.JPEG");
        assert_eq!(edited_output_name("photo.jpg"), "photo.jpg");
    }

    #[test]
    fn edited_output_name_swaps_non_jpeg_extension() {
        assert_eq!(edited_output_name("photo.png"), "photo.jpg");
        assert_eq!(edited_output_name("photo.tiff"), "photo.jpg");
    }

    #[test]
    fn unique_dest_path_first_use_is_unqualified() {
        let dest_dir = TempDir::new().unwrap();
        let path = unique_dest_path(dest_dir.path(), "a.jpg");
        assert_eq!(path, dest_dir.path().join("a.jpg"));
    }

    #[test]
    fn unique_dest_path_increments_past_multiple_collisions() {
        let dest_dir = TempDir::new().unwrap();
        std::fs::write(dest_dir.path().join("a.jpg"), b"x").unwrap();
        std::fs::write(dest_dir.path().join("a (2).jpg"), b"x").unwrap();
        let path = unique_dest_path(dest_dir.path(), "a.jpg");
        assert_eq!(path, dest_dir.path().join("a (3).jpg"));
    }

    #[test]
    fn a_trimmed_video_exports_as_the_part_kept() {
        if crate::video::tools().ffmpeg.is_none() {
            return;
        }
        let dir = TempDir::new().unwrap();
        let make = |gop: &str, name: &str| {
            let path = dir.path().join(name);
            let made = crate::video::tool("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=size=64x64:rate=10:duration=4", "-c:v", "ffv1", "-g", gop])
                .arg(&path)
                .status()
                .unwrap();
            assert!(made.success());
            path
        };
        let out = dir.path().join("out");
        let trim = vec![EditOp::Trim { in_ms: 1000, out_ms: 2500 }];
        let length = |name: &str| crate::video::probe(&out.join(name)).unwrap().duration_ms.unwrap();

        // Every frame a keyframe: the cut lands where it was asked.
        let source = ExportSource { path: make("1", "every.mkv"), edits: trim.clone(), caption: None, gps: None };
        let report = export_files(&[source], &out, |_, _| {});
        assert_eq!((report.copied, report.trimmed, report.untrimmed, report.failed), (1, 1, 0, 0));
        assert!((1300..=1700).contains(&length("every.mkv")), "{} ms", length("every.mkv"));

        // One keyframe every 2 s: the copy starts at the keyframe at 0, 1 s early.
        let source = ExportSource { path: make("20", "sparse.mkv"), edits: trim, caption: None, gps: None };
        export_files(&[source], &out, |_, _| {});
        assert!((2300..=2700).contains(&length("sparse.mkv")), "{} ms", length("sparse.mkv"));
    }

    #[test]
    fn a_video_that_cannot_be_cut_exports_whole() {
        let dir = TempDir::new().unwrap();
        let clip = dir.path().join("clip.mp4");
        std::fs::write(&clip, b"not really a video").unwrap();
        let source = ExportSource { path: clip, edits: vec![EditOp::Trim { in_ms: 0, out_ms: 1000 }], caption: None, gps: None };
        let out = dir.path().join("out");
        let report = export_files(&[source], &out, |_, _| {});
        assert_eq!((report.copied, report.trimmed, report.untrimmed, report.failed), (1, 0, 1, 0));
        assert_eq!(std::fs::read(out.join("clip.mp4")).unwrap(), b"not really a video");
    }
}
