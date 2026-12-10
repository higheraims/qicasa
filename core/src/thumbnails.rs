//! Thumbnail generation helpers used by the ingest pipeline.
//!
//! Responsibilities:
//!   - Derive the on-disk cache path for a given hash + size class.
//!   - Derive the quick-cache path for a given file id.
//!   - Generate a 256-px (longest edge) JPEG thumbnail from decoded image data,
//!     baking in EXIF orientation.
//!   - Attempt to extract the embedded EXIF thumbnail from raw JPEG bytes.
//!   - Bake orientation into small embedded-EXIF thumbnail bytes.
//!   - DCT-scaled JPEG decode via turbojpeg for the quality pass.

use std::path::{Path, PathBuf};

use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, ImageFormat};

// ── Cache path layout ────────────────────────────────────────────────────

/// Returns the cache file path for a given hash and size class.
///
/// Layout: `<cache_dir>/thumbs/<size>/<first 2 hash chars>/<hash>.jpg`
pub fn cache_path(cache_dir: &Path, hash: &str, size: u32) -> PathBuf {
    let prefix = &hash[..2.min(hash.len())];
    cache_dir
        .join("thumbs")
        .join(size.to_string())
        .join(prefix)
        .join(format!("{hash}.jpg"))
}

/// Returns the cache file path for an edited render.
///
/// Layout: `<cache_dir>/thumbs/<size>/<first 2 hash chars>/<hash>-<edit_digest>.jpg`,
/// the same directory as the unedited thumbnail, distinguished by the digest
/// suffix, so an edit never invalidates the plain hash-addressed entry.
pub fn edited_cache_path(cache_dir: &Path, hash: &str, size: u32, edit_digest: &str) -> PathBuf {
    let prefix = &hash[..2.min(hash.len())];
    cache_dir
        .join("thumbs")
        .join(size.to_string())
        .join(prefix)
        .join(format!("{hash}-{edit_digest}.jpg"))
}

// ── Quick cache path ─────────────────────────────────────────────────────────

/// Returns the quick-cache path for a file id.
///
/// Layout: `<cache_dir>/thumbs/q/<file_id>.jpg`
pub fn quick_cache_path(cache_dir: &Path, file_id: i64) -> PathBuf {
    cache_dir
        .join("thumbs")
        .join("q")
        .join(format!("{file_id}.jpg"))
}

// ── Face thumbnail path ─────────────────────────────────────

/// Returns the cache path for one face's 96px thumbnail, written by
/// `faces::pass` and served through `thumb://localhost/face/<face_id>`.
///
/// Layout: `<cache_dir>/faces/<face_id>.jpg`
pub fn face_thumb_path(cache_dir: &Path, face_id: i64) -> PathBuf {
    cache_dir.join("faces").join(format!("{face_id}.jpg"))
}

// ── Orientation baking ────────────────────────────────────────────────────────

/// Bake EXIF orientation into a `DynamicImage` so the stored thumbnail is
/// always upright.  Orientation values follow EXIF spec (1–8).
/// Orientations 1 and unknown are a no-op.
pub fn apply_orientation(img: DynamicImage, orientation: Option<i64>) -> DynamicImage {
    match orientation {
        Some(2) => img.fliph(),
        Some(3) => img.rotate180(),
        Some(4) => img.flipv(),
        Some(5) => img.rotate90().fliph(),
        Some(6) => img.rotate90(),
        Some(7) => img.rotate270().fliph(),
        Some(8) => img.rotate270(),
        _ => img, // 1 or unknown
    }
}

// ── Resize + JPEG encode ──────────────────────────────────────────────────────

/// Resize `img` so the longest edge is at most `max_px`, returning an Rgb8
/// `DynamicImage`. Uses `fast_image_resize` for high-quality Lanczos3
/// downscaling; a no-op resize (already at or under `max_px`) still converts
/// to Rgb8 so callers get a consistent pixel format.
///
/// Shared by `encode_thumbnail` (256/1280 thumbnail generation) and
/// `edits::render_edited` (edited-render cache), so there is exactly one resize
/// implementation.
pub fn resize_rgb(img: &DynamicImage, max_px: u32) -> Result<DynamicImage, ThumbnailError> {
    let (orig_w, orig_h) = (img.width(), img.height());
    let (new_w, new_h) = scale_dims(orig_w, orig_h, max_px);

    let src_rgb = DynamicImage::ImageRgb8(img.to_rgb8());
    if new_w == orig_w && new_h == orig_h {
        return Ok(src_rgb);
    }

    let mut dst_rgb = DynamicImage::ImageRgb8(image::RgbImage::new(new_w, new_h));

    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    let mut resizer = Resizer::new();
    resizer
        .resize(&src_rgb, &mut dst_rgb, &options)
        .map_err(|e| ThumbnailError::Resize(e.to_string()))?;

    Ok(dst_rgb)
}

/// Encode `img` as JPEG at quality 80 and return the bytes.
pub fn encode_jpeg(img: &DynamicImage) -> Result<Vec<u8>, ThumbnailError> {
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg)
        .map_err(ThumbnailError::Encode)?;
    Ok(buf)
}

/// Resize `img` so the longest edge is at most `max_px`, then encode as JPEG
/// at quality 80 and return the bytes.
pub fn encode_thumbnail(img: &DynamicImage, max_px: u32) -> Result<Vec<u8>, ThumbnailError> {
    let resized = resize_rgb(img, max_px)?;
    encode_jpeg(&resized)
}

/// Write thumbnail bytes to the cache path, creating parent directories as needed.
pub fn write_cache(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, bytes)
}

/// Delete every cached thumbnail for `hash` across each size in `sizes`: the plain
/// `<hash>.jpg` and its edited-render variants, `<hash>-<digest>.jpg` in the same
/// shard directory.
///
/// Called by `remove_root` only for a hash with no remaining file row anywhere in
/// the library -- a hash shared with a file under a different root keeps its
/// cache, since thumbnails are content-addressed.
///
/// Best-effort: a missing file is not an error, and one failed delete does
/// not stop the rest.
pub fn sweep_hash(cache_dir: &Path, hash: &str, sizes: &[u32]) {
    for &size in sizes {
        let plain = cache_path(cache_dir, hash, size);
        let _ = std::fs::remove_file(&plain);

        let Some(dir) = plain.parent() else { continue };
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let edited_prefix = format!("{hash}-");
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&edited_prefix) && name.ends_with(".jpg") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// Compute scaled dimensions preserving aspect ratio so the longest edge ≤ `max_px`.
pub fn scale_dims(w: u32, h: u32, max_px: u32) -> (u32, u32) {
    if w == 0 || h == 0 || (w <= max_px && h <= max_px) {
        return (w.max(1), h.max(1));
    }
    if w >= h {
        let new_w = max_px;
        let new_h = (h as f64 * max_px as f64 / w as f64).round() as u32;
        (new_w, new_h.max(1))
    } else {
        let new_h = max_px;
        let new_w = (w as f64 * max_px as f64 / h as f64).round() as u32;
        (new_w.max(1), new_h)
    }
}

// ── Embedded EXIF thumbnail extraction ───────────────────────────────────────

/// Try to extract the embedded EXIF thumbnail from raw JPEG bytes.
///
/// Returns `Some(jpeg_bytes)` if an embedded thumbnail is present and readable,
/// `None` otherwise.  The thumb:// protocol serves this for first-paint before
/// the ingest pass generates a full thumbnail.
///
/// `kamadak-exif` does not expose thumbnail bytes directly; instead it exposes
/// the IFD1 offset/length via `Exif::buf()` and the thumbnail offset tags.
/// We read `ThumbnailOffset` + `ThumbnailLength` from IFD1 and slice the raw
/// EXIF buffer.  If those tags are absent we return `None`.
pub fn extract_exif_thumbnail(jpeg_bytes: &[u8]) -> Option<Vec<u8>> {
    use exif::{In, Tag};

    let mut cursor = std::io::Cursor::new(jpeg_bytes);
    let exif_reader = exif::Reader::new();
    let exif = exif_reader.read_from_container(&mut cursor).ok()?;

    // IFD1 thumbnail offset and length (relative to the start of the EXIF data
    // inside the JPEG, not the full file).  kamadak-exif uses `In::THUMBNAIL`
    // (IFD index 1) for these tags.
    let offset = exif
        .get_field(Tag::JPEGInterchangeFormat, In::THUMBNAIL)
        .and_then(|f| f.value.get_uint(0))?;
    let length = exif
        .get_field(Tag::JPEGInterchangeFormatLength, In::THUMBNAIL)
        .and_then(|f| f.value.get_uint(0))?;

    // `exif.buf()` is the raw EXIF payload (starting after the "Exif\0\0" header).
    let buf = exif.buf();
    let start = offset as usize;
    let end = start + length as usize;
    if end > buf.len() {
        return None;
    }

    let thumb_bytes = buf[start..end].to_vec();
    if thumb_bytes.is_empty() {
        None
    } else {
        Some(thumb_bytes)
    }
}

// ── Orientation baking for small JPEG bytes ───────────────────────────────────

/// Bake EXIF orientation into already-encoded JPEG bytes (e.g. embedded thumb).
///
/// Decodes the JPEG with the image crate, rotates/flips, re-encodes as JPEG 80.
/// If `orientation` is `None`, `Some(1)`, or outside 2..=8, returns `bytes` unchanged.
/// On any decode/encode error, returns `bytes` unchanged (best-effort).
pub fn bake_orientation_jpeg(bytes: &[u8], orientation: Option<i64>) -> Vec<u8> {
    let orient = match orientation {
        Some(o) if (2..=8).contains(&o) => o,
        _ => return bytes.to_vec(),
    };

    let img = match image::load_from_memory(bytes) {
        Ok(i) => i,
        Err(_) => return bytes.to_vec(),
    };

    let rotated = apply_orientation(img, Some(orient));

    let mut buf = Vec::new();
    if rotated
        .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg)
        .is_ok()
    {
        buf
    } else {
        bytes.to_vec()
    }
}

// ── Camera RAW source selection ──────────────────────────────────

/// The extension of a file name, without the dot ("" when there is none).
pub fn ext_of(name: &str) -> &str {
    Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("")
}

/// The bytes every decode site should decode: for a Camera RAW extension, the
/// camera's own embedded JPEG preview (`raw_preview`); for a Seattle FilmWorks
/// SFW98A file (sniffed by content, whatever its extension: they are often named
/// `.jpg`), the upright baseline JPEG `sfw::to_jpeg` makes; for anything else,
/// `bytes` unchanged.
///
/// A RAW file with no readable preview yields an EMPTY slice, never the raw
/// bytes: handing a RAW to the `image` crate would decode IFD0 as a TIFF
/// (a thumbnail-sized or garbage image), so the empty slice makes every
/// decoder fail and the grid shows the placeholder. EXIF (orientation, date,
/// GPS) is not read through this: it comes from the original bytes, since
/// the preview is stored unrotated and RAW previews often carry no EXIF.
/// An SFW that fails to convert likewise yields an empty vec, never the
/// unreadable original.
pub fn source_jpeg<'a>(bytes: &'a [u8], ext: &str) -> std::borrow::Cow<'a, [u8]> {
    if crate::sfw::is_sfw(bytes) {
        std::borrow::Cow::Owned(crate::sfw::to_jpeg(bytes).unwrap_or_default())
    } else if crate::raw_preview::is_raw_ext(ext) {
        std::borrow::Cow::Borrowed(crate::raw_preview::embedded_jpeg(bytes).unwrap_or(&[]))
    } else {
        std::borrow::Cow::Borrowed(bytes)
    }
}

/// Decode the picture every site shows for a file of extension `ext`: the one
/// place that knows the formats. HEIC/HEIF goes through the pure-Rust decoder
/// (always full size, container rotation already applied, so callers must not add
/// the EXIF orientation: see `heic::display_orientation`). Everything else is
/// `source_jpeg` (a RAW's embedded preview, an SFW's converted JPEG) decoded by
/// turbojpeg's DCT-scaled path -- for a JPEG, when `min_edge` is `Some` -- then
/// the `image` crate for whatever turbojpeg rejects.
pub fn decode_source(bytes: &[u8], ext: &str, min_edge: Option<u32>) -> Result<DynamicImage, String> {
    if crate::heic::is_heic_ext(ext) {
        return crate::heic::heic_decode(bytes);
    }
    let source = source_jpeg(bytes, ext);
    min_edge
        .and_then(|edge| decode_jpeg_scaled(&source, edge))
        .or_else(|| image::load_from_memory(&source).ok())
        .ok_or_else(|| "image decode failed".to_string())
}

// ── turbojpeg DCT-scaled decode ──────────────────────────────────────────────

/// Decode a JPEG using turbojpeg with DCT scaling so the longest edge is
/// at least `min_edge` pixels.  Returns a `DynamicImage` (Rgb8) on success,
/// or `None` if the input is not a JPEG, turbojpeg fails, or the bytes are too small.
///
/// The M/8 DCT scale factor is chosen as the smallest factor (largest denominator)
/// whose decoded longest edge is still ≥ `min_edge`.  This gives the fastest decode
/// that produces enough pixels for the subsequent Lanczos3 resize.
///
/// On non-JPEG input (e.g. PNG) the caller should use the image-crate path.
pub fn decode_jpeg_scaled(bytes: &[u8], min_edge: u32) -> Option<DynamicImage> {
    // Quick JPEG magic check.
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }

    // Read header to get original dimensions.
    let mut decompressor = turbojpeg::Decompressor::new().ok()?;
    let header = decompressor.read_header(bytes).ok()?;
    let orig_w = header.width as u32;
    let orig_h = header.height as u32;
    if orig_w == 0 || orig_h == 0 {
        return None;
    }

    // Pick the DCT scale with the largest denominator (= smallest image) that
    // still keeps the longest edge ≥ min_edge.
    // turbojpeg supports M/8 for M ∈ {1, 2, 3, 4, 5, 6, 7, 8}.
    let orig_longest = orig_w.max(orig_h) as usize;
    let mut chosen_num = 8usize; // default: full resolution
    for num in (1usize..=8).rev() {
        // Scaled longest edge = ceil(orig_longest * num / 8)
        let scaled = (orig_longest * num).div_ceil(8);
        if scaled >= min_edge as usize {
            chosen_num = num;
        } else {
            break; // smaller nums only shrink further
        }
    }

    let scale = turbojpeg::ScalingFactor::new(chosen_num, 8);
    decompressor.set_scaling_factor(scale).ok()?;

    // Compute scaled dimensions.
    let scaled_header = header.scaled(scale);
    let w = scaled_header.width;
    let h = scaled_header.height;
    if w == 0 || h == 0 {
        return None;
    }

    // Allocate output buffer (RGB, tight pitch).
    let pitch = w * 3;
    let mut pixels = vec![0u8; pitch * h];
    let output = turbojpeg::Image {
        pixels: pixels.as_mut_slice(),
        width: w,
        pitch,
        height: h,
        format: turbojpeg::PixelFormat::RGB,
    };

    decompressor.decompress(bytes, output).ok()?;

    let rgb = image::RgbImage::from_vec(w as u32, h as u32, pixels)?;
    Some(DynamicImage::ImageRgb8(rgb))
}

// ── Error type ────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum ThumbnailError {
    Resize(String),
    Encode(image::ImageError),
}

impl std::fmt::Display for ThumbnailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ThumbnailError::Resize(s) => write!(f, "resize error: {s}"),
            ThumbnailError::Encode(e) => write!(f, "encode error: {e}"),
        }
    }
}

impl std::error::Error for ThumbnailError {}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Create a tiny solid-colour JPEG in memory (4×3 px).
    fn tiny_jpeg() -> Vec<u8> {
        let img = image::RgbImage::from_pixel(4, 3, image::Rgb([200u8, 100, 50]));
        let dyn_img = DynamicImage::ImageRgb8(img);
        let mut buf = Vec::new();
        dyn_img
            .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        buf
    }

    #[test]
    fn cache_path_layout() {
        let base = PathBuf::from("/cache");
        let hash = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        let p = cache_path(&base, hash, 256);
        assert_eq!(
            p,
            PathBuf::from(
                "/cache/thumbs/256/3c/3c8ec4874488f6090a157b014ce3397ca8e06d4f.jpg"
            )
        );
    }

    #[test]
    fn edited_cache_path_distinct_from_unedited() {
        let base = PathBuf::from("/cache");
        let hash = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        let plain = cache_path(&base, hash, 256);
        let edited = edited_cache_path(&base, hash, 256, "abc123def456");
        assert_ne!(plain, edited);
        assert_eq!(
            edited,
            PathBuf::from(
                "/cache/thumbs/256/3c/3c8ec4874488f6090a157b014ce3397ca8e06d4f-abc123def456.jpg"
            )
        );
    }

    #[test]
    fn scale_dims_landscape() {
        let (w, h) = scale_dims(800, 400, 256);
        assert_eq!(w, 256);
        assert_eq!(h, 128);
    }

    #[test]
    fn scale_dims_portrait() {
        let (w, h) = scale_dims(400, 800, 256);
        assert_eq!(w, 128);
        assert_eq!(h, 256);
    }

    #[test]
    fn scale_dims_small_image_unchanged() {
        let (w, h) = scale_dims(100, 80, 256);
        assert_eq!(w, 100);
        assert_eq!(h, 80);
    }

    #[test]
    fn encode_thumbnail_produces_jpeg() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            300,
            200,
            image::Rgb([100u8, 150, 200]),
        ));
        let bytes = encode_thumbnail(&img, 256).unwrap();
        // JPEG magic bytes: FF D8
        assert!(bytes.starts_with(&[0xFF, 0xD8]));
    }

    #[test]
    fn write_cache_creates_dirs() {
        let dir = TempDir::new().unwrap();
        let hash = "aabbccddeeff00112233445566778899aabbccdd";
        let path = cache_path(dir.path(), hash, 256);
        let bytes = tiny_jpeg();
        write_cache(&path, &bytes).unwrap();
        assert!(path.exists());
    }

    #[test]
    fn apply_orientation_no_op_for_1() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            3,
            image::Rgb([0u8, 0, 0]),
        ));
        let out = apply_orientation(img, Some(1));
        assert_eq!(out.width(), 4);
        assert_eq!(out.height(), 3);
    }

    #[test]
    fn apply_orientation_rotates_90() {
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            4,
            3,
            image::Rgb([0u8, 0, 0]),
        ));
        let out = apply_orientation(img, Some(6)); // 90° CW
        assert_eq!(out.width(), 3);
        assert_eq!(out.height(), 4);
    }

    #[test]
    fn sweep_hash_removes_plain_and_edited_variants() {
        let dir = TempDir::new().unwrap();
        let hash = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        let plain = cache_path(dir.path(), hash, 256);
        let edited = edited_cache_path(dir.path(), hash, 256, "abc123def456");
        write_cache(&plain, b"plain").unwrap();
        write_cache(&edited, b"edited").unwrap();

        sweep_hash(dir.path(), hash, &[256]);

        assert!(!plain.exists());
        assert!(!edited.exists());
    }

    #[test]
    fn sweep_hash_leaves_other_hashes_in_the_same_shard_alone() {
        let dir = TempDir::new().unwrap();
        let dead = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        // Same two-char shard prefix ("3c"), different hash -- still referenced
        // by a file under another root, so its cache must survive the sweep.
        let alive = "3caaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let dead_path = cache_path(dir.path(), dead, 256);
        let alive_path = cache_path(dir.path(), alive, 256);
        write_cache(&dead_path, b"dead").unwrap();
        write_cache(&alive_path, b"alive").unwrap();

        sweep_hash(dir.path(), dead, &[256]);

        assert!(!dead_path.exists());
        assert!(alive_path.exists(), "a hash still referenced elsewhere must keep its cached thumb");
    }

    #[test]
    fn sweep_hash_covers_every_size_class() {
        let dir = TempDir::new().unwrap();
        let hash = "3c8ec4874488f6090a157b014ce3397ca8e06d4f";
        let small = cache_path(dir.path(), hash, 256);
        let large = cache_path(dir.path(), hash, 1280);
        write_cache(&small, b"small").unwrap();
        write_cache(&large, b"large").unwrap();

        sweep_hash(dir.path(), hash, &[256, 1280]);

        assert!(!small.exists());
        assert!(!large.exists());
    }

    #[test]
    fn sweep_hash_on_nothing_cached_is_a_no_op() {
        let dir = TempDir::new().unwrap();
        // No files ever written for this hash -- must not error.
        sweep_hash(dir.path(), "0000000000000000000000000000000000dead", &[256, 1280]);
    }

    #[test]
    fn quick_cache_path_layout() {
        let base = PathBuf::from("/cache");
        let p = quick_cache_path(&base, 42);
        assert_eq!(p, PathBuf::from("/cache/thumbs/q/42.jpg"));
    }

    #[test]
    fn quick_cache_path_large_id() {
        let base = PathBuf::from("/cache");
        let p = quick_cache_path(&base, 9_999_999);
        assert_eq!(p, PathBuf::from("/cache/thumbs/q/9999999.jpg"));
    }

    #[test]
    fn bake_orientation_jpeg_noop_for_none() {
        let bytes = tiny_jpeg();
        let result = bake_orientation_jpeg(&bytes, None);
        // Should be unchanged (returned as-is).
        assert_eq!(result, bytes);
    }

    #[test]
    fn bake_orientation_jpeg_noop_for_orientation_1() {
        let bytes = tiny_jpeg();
        let result = bake_orientation_jpeg(&bytes, Some(1));
        assert_eq!(result, bytes);
    }

    #[test]
    fn bake_orientation_jpeg_rotates_90() {
        // 4×3 JPEG rotated 90° CW (orientation=6) → 3×4.
        let bytes = tiny_jpeg(); // 4×3
        let result = bake_orientation_jpeg(&bytes, Some(6));
        // Verify output is a valid JPEG.
        assert!(result.starts_with(&[0xFF, 0xD8]));
        // Verify dimensions are swapped.
        let img = image::load_from_memory(&result).unwrap();
        assert_eq!(img.width(), 3);
        assert_eq!(img.height(), 4);
    }

    #[test]
    fn decode_jpeg_scaled_returns_image_for_jpeg_bytes() {
        // Create a 100×80 JPEG.
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            100, 80, image::Rgb([200u8, 100, 50]),
        ));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg).unwrap();

        // Decode with min_edge=64 (should not upscale, just decode).
        let decoded = decode_jpeg_scaled(&buf, 64).expect("decode failed");
        // Decoded image should have longest edge ≥ 64.
        let longest = decoded.width().max(decoded.height());
        assert!(longest >= 64, "longest edge {longest} < 64");
        // Should not be upscaled beyond original.
        assert!(decoded.width() <= 100);
        assert!(decoded.height() <= 80);
    }

    #[test]
    fn decode_jpeg_scaled_returns_none_for_non_jpeg() {
        // Pass PNG bytes — should return None.
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            10, 10, image::Rgb([0u8, 0, 0]),
        ));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png).unwrap();
        let result = decode_jpeg_scaled(&buf, 64);
        assert!(result.is_none());
    }

    #[test]
    fn decode_jpeg_scaled_large_image_stays_above_min_edge() {
        // Create a 512×384 JPEG; request min_edge=256.
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            512, 384, image::Rgb([128u8, 64, 32]),
        ));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg).unwrap();

        let decoded = decode_jpeg_scaled(&buf, 256).expect("decode failed");
        let longest = decoded.width().max(decoded.height());
        assert!(
            longest >= 256,
            "decoded longest edge {longest} below min_edge 256"
        );
    }

    /// An SFW named `.jpg` (or anything) decodes through its converted JPEG, by
    /// content, at full size.
    #[test]
    fn decode_source_reads_sfw_by_content() {
        let sfw = crate::sfw::tests::tiny_sfw(32, 16);
        for ext in ["jpg", "sfw"] {
            let img = decode_source(&sfw, ext, None).unwrap();
            assert_eq!((img.width(), img.height()), (32, 16), "{ext}");
            // The DCT-scaled path may return a smaller image, same aspect.
            let img = decode_source(&sfw, ext, Some(8)).unwrap();
            assert_eq!(img.width(), img.height() * 2, "{ext} scaled");
        }
        assert!(source_jpeg(&sfw[..40], "jpg").is_empty(), "a broken SFW yields nothing, not its bytes");
    }
}
