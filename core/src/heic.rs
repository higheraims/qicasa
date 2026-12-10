//! HEIC / HEIF through the pure-Rust `heic` crate.
//!
//! iPhones, iPads and recent Samsungs write HEIC by default. The decoded
//! pixels become a `DynamicImage`, so the thumbnail, viewer, edit, face and
//! export pipelines treat them like any other photo
//! (`thumbnails::decode_source`). Metadata (date, GPS, keywords, size) comes
//! from the EXIF and XMP blobs the crate extracts from the container.
//!
//! # Orientation
//!
//! The decoder applies the primary item's own `clap`, `imir` and `irot`
//! transforms (heic 0.1.6 `decode.rs`; the output of a 90/270 `irot` has its
//! width and height swapped, and `ImageInfo` reports the post-transform
//! size). The container transform is the HEIF spec's rotation; an EXIF
//! Orientation tag in the same file must be ignored, because applying both
//! would rotate twice. So a decoded HEIC is already upright and
//! [`display_orientation`] is always `None`: the scanner stores no
//! orientation for it, and no site calls `apply_orientation` with one.
//! Checked on real files: an iPad file is `irot0` with no EXIF Orientation
//! and a Samsung file has no `irot` and EXIF Orientation 1, so they agree (a
//! second rotation would be a no-op there). No sample carried a 90/180/270
//! `irot` or a mirror, so the rotated case rests on the crate's source and
//! the spec, not on a sample.
//!
//! The file is only ever read, never written.

use ::heic::{DecoderConfig, ImageInfo, Limits, PixelLayout};
use image::DynamicImage;

/// Extensions whose files are decoded as HEIC/HEIF.
pub const HEIC_EXTS: &[&str] = &["heic", "heif", "hif"];

/// True for a (case-insensitive) HEIC/HEIF extension, without the dot.
pub fn is_heic_ext(ext: &str) -> bool {
    HEIC_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// Largest picture decoded: 128 MP covers 50 MP phone photos and 108 MP
/// Samsung sensors. The crate's estimate is about 6 bytes a pixel on top of
/// the output (4000x3000 took 69 MiB; 50 MP is about 290 MiB), so the 1 GiB
/// ceiling admits 128 MP (about 740 MiB) and refuses anything beyond, which
/// would risk the process on a small machine.
const MAX_PIXELS: u64 = 128_000_000;
const MAX_MEMORY_BYTES: u64 = 1 << 30;

fn limits() -> Limits {
    let mut l = Limits::default();
    l.max_pixels = Some(MAX_PIXELS);
    l.max_memory_bytes = Some(MAX_MEMORY_BYTES);
    l
}

/// Decode a HEIC/HEIF file to an upright RGB image (container rotation and
/// mirror applied; see the module doc). A file over the resource limits or
/// in an unsupported variant returns the decoder's message.
pub fn heic_decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    let limits = limits();
    // The decoder is `forbid(unsafe_code)` but a malformed file could still
    // trip an index panic; one bad photo must not take a scan worker down.
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        DecoderConfig::new()
            .decode_request(bytes)
            .with_output_layout(PixelLayout::Rgb8)
            .with_limits(&limits)
            .decode()
    }))
    .map_err(|_| "HEIC decoder panicked".to_string())?
    .map_err(|e| format!("HEIC decode failed: {e}"))?;
    image::RgbImage::from_raw(out.width, out.height, out.data)
        .map(DynamicImage::ImageRgb8)
        .ok_or_else(|| "HEIC decoder returned a short buffer".to_string())
}

/// Container-level metadata without decoding any pixels: post-transform
/// size, plus the raw EXIF (TIFF) and XMP blobs. `None` when the bytes are
/// not (yet) a parsable HEIF, which is also what a truncated prefix gives.
pub fn heic_info(bytes: &[u8]) -> Option<ImageInfo> {
    std::panic::catch_unwind(|| ImageInfo::from_bytes(bytes).ok()).ok().flatten()
}

/// The EXIF Orientation to apply to a decoded HEIC: always none, because
/// the decoder has already applied the container's `irot`/`imir` and the
/// EXIF tag must then be ignored (module doc).
pub fn display_orientation(_exif_orientation: Option<i64>) -> Option<i64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ext_matching_is_case_insensitive() {
        assert!(is_heic_ext("HEIC"));
        assert!(is_heic_ext("heif"));
        assert!(is_heic_ext("hif"));
        assert!(!is_heic_ext("jpg"));
        assert!(!is_heic_ext("avif"));
    }

    #[test]
    fn non_heic_bytes_are_a_clean_error() {
        assert!(heic_decode(b"definitely not a HEIC file, just text").unwrap_err().contains("HEIC"));
        assert!(heic_decode(&[]).is_err());
        // A real ftyp header with nothing behind it.
        let mut stub = vec![0, 0, 0, 12];
        stub.extend_from_slice(b"ftypheic");
        assert!(heic_decode(&stub).is_err());
        assert!(heic_info(b"nope").is_none());
    }

    #[test]
    fn exif_orientation_is_never_applied_on_top_of_the_decoder() {
        for o in [None, Some(1), Some(3), Some(6), Some(8)] {
            assert_eq!(display_orientation(o), None);
        }
    }

    /// Directory of real HEIC samples, from `QICASA_TEST_HEIC_DIR`.
    fn sample_dir() -> Option<std::path::PathBuf> {
        let dir = std::env::var_os("QICASA_TEST_HEIC_DIR").map(std::path::PathBuf::from);
        if dir.is_none() {
            eprintln!("skipping: set QICASA_TEST_HEIC_DIR to run");
        }
        dir
    }

    fn samples(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .expect("sample dir")
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()).is_some_and(is_heic_ext))
            .collect();
        v.sort();
        v
    }

    #[test]
    #[ignore = "reads real HEIC samples from QICASA_TEST_HEIC_DIR"]
    fn real_samples_all_decode_with_matching_dimensions() {
        let Some(dir) = sample_dir() else { return };
        let files = samples(&dir);
        assert!(!files.is_empty(), "no HEIC samples found");
        // Portrait files carry an `irot` and often an EXIF Orientation
        // describing the same turn. The decoder applies the irot, so the
        // output is already upright (the ispe's width and height swapped);
        // applying the EXIF tag on top would turn it sideways again, which is
        // why display_orientation is None. The decoded size must match what
        // `heic_info` reports for the post-transform picture.
        for p in &files {
            let bytes = std::fs::read(p).unwrap();
            let img = heic_decode(&bytes).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
            let info = heic_info(&bytes).expect("info");
            assert_eq!((info.width, info.height), (img.width(), img.height()), "{}", p.display());
        }
    }

    #[test]
    #[ignore = "reads real HEIC samples from QICASA_TEST_HEIC_DIR"]
    fn real_samples_metadata_and_prefix_probe() {
        let Some(dir) = sample_dir() else { return };
        let files = samples(&dir);
        assert!(!files.is_empty(), "no HEIC samples found");
        let bytes = std::fs::read(&files[0]).unwrap();
        let meta = crate::scanner::exif_meta_for(&bytes, "heic");
        assert!(meta.width.is_some() && meta.height.is_some(), "dimensions");
        assert_eq!(meta.orientation, None);
        // The quick pass sees only the first 128 KiB. Some files keep their
        // `meta` box beyond it, so those wait for the first ingest.
        let mut got = 0;
        for p in &files {
            let b = std::fs::read(p).unwrap();
            let pre = &b[..b.len().min(crate::scanner::QUICK_PREFIX_BYTES as usize)];
            got += crate::scanner::exif_meta_for(pre, "heic").width.is_some() as usize;
        }
        assert!(got * 10 >= files.len() * 9, "prefix dimensions for {got}/{}", files.len());
    }
}
