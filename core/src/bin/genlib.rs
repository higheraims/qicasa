//! Synthetic photo library generator.
//!
//! Usage:
//!   genlib <out_dir> [--count 5000] [--folders 100]
//!
//! Generates small distinct JPEGs (64–128 px, a few KB each) across a
//! realistic folder tree spanning ~10 years:
//!   <out>/<YYYY>/<YYYY-MM Description>/IMG_NNNN.jpg
//!
//! Each file's mtime is set to a plausible date within that folder's month.
//! A minimal EXIF APP1 block is embedded with DateTimeOriginal so the
//! scanner's taken_at field is populated from EXIF rather than mtime.
//!
//! Design for speed: we pre-encode a small set of JPEG "base" images (one per
//! distinct colour) and patch a counter into the comment APP block so every
//! file has a unique SHA-1 without re-encoding 50 000 images from scratch.

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

// ── CLI parsing ───────────────────────────────────────────────────────────────

struct Args {
    out_dir: PathBuf,
    count: usize,
    folders: usize,
}

fn parse_args() -> Args {
    let mut args = env::args().skip(1);
    let out_dir = PathBuf::from(args.next().unwrap_or_else(|| {
        eprintln!("usage: genlib <out_dir> [--count N] [--folders N]");
        std::process::exit(1);
    }));
    let mut count = 5_000usize;
    let mut folders = 100usize;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--count" => {
                count = args.next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(count);
            }
            "--folders" => {
                folders = args.next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(folders);
            }
            other => {
                eprintln!("unknown flag: {other}");
                std::process::exit(1);
            }
        }
    }
    Args { out_dir, count, folders }
}

// ── Folder tree generation ────────────────────────────────────────────────────

/// Generate a list of (folder_path, year, month) tuples spread over 10 years.
/// We make `n_folders` unique month-buckets within 2015..=2024.
fn make_folder_list(n_folders: usize) -> Vec<(String, u16, u8)> {
    // Pool of album name suffixes to vary folder names.
    let suffixes = [
        "Vacation", "Family", "Birthday", "Wedding", "Trip", "Hiking",
        "Christmas", "Halloween", "Reunion", "Beach", "Mountains", "City",
        "Holiday", "Party", "Graduation", "Concert", "Road Trip", "Garden",
    ];

    let start_year: u16 = 2015;
    let end_year: u16 = 2024;
    let total_months = ((end_year - start_year + 1) * 12) as usize;

    let mut folders = Vec::with_capacity(n_folders);
    for i in 0..n_folders {
        let month_idx = (i * total_months / n_folders.max(1)) % total_months;
        let year = start_year + (month_idx / 12) as u16;
        let month = (month_idx % 12 + 1) as u8;
        let suffix = suffixes[i % suffixes.len()];
        let folder_name = format!("{year}-{month:02} {suffix}");
        let rel_path = format!("{year}/{folder_name}");
        folders.push((rel_path, year, month));
    }
    folders
}

// ── JPEG template generation ──────────────────────────────────────────────────

/// Number of base JPEG colour templates.
const N_TEMPLATES: usize = 16;

/// Encode a minimal JPEG for a solid-colour image (64×64 px).
/// Uses the `image` crate which is already a dependency of the main lib.
/// Returns raw JPEG bytes.
fn encode_base_jpeg(template_idx: usize) -> Vec<u8> {
    // 16 distinct colours across hue circle.
    let hue = (template_idx as f32 / N_TEMPLATES as f32) * 360.0;
    let (r, g, b) = hsv_to_rgb(hue, 0.7, 0.85);

    // Vary size slightly so files aren't all identical length.
    let w = 64u32 + (template_idx as u32 % 4) * 16;
    let h = 64u32 + ((template_idx as u32 / 4) % 4) * 16;

    let img = image::RgbImage::from_pixel(w, h, image::Rgb([r, g, b]));
    let dyn_img = image::DynamicImage::ImageRgb8(img);

    let mut buf = Vec::new();
    dyn_img
        .write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Jpeg)
        .expect("encode_base_jpeg failed");
    buf
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = if h < 60.0 {
        (c, x, 0.0)
    } else if h < 120.0 {
        (x, c, 0.0)
    } else if h < 180.0 {
        (0.0, c, x)
    } else if h < 240.0 {
        (0.0, x, c)
    } else if h < 300.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (
        ((r1 + m) * 255.0) as u8,
        ((g1 + m) * 255.0) as u8,
        ((b1 + m) * 255.0) as u8,
    )
}

/// Take base JPEG bytes and append a JPEG COM (comment) marker containing
/// `counter` bytes so every file gets a unique SHA-1.
///
/// Also inserts a minimal APP1/EXIF block with DateTimeOriginal.
///
/// JPEG structure: FFD8 [markers...] FFD9
/// We insert our markers right after FFD8 (the SOI marker).
fn patch_jpeg(base: &[u8], counter: u64, year: u16, month: u8, day: u8) -> Vec<u8> {
    // base is: FF D8 <rest...> FF D9
    assert!(base.len() >= 4, "base jpeg too short");
    assert_eq!(&base[0..2], &[0xFF, 0xD8], "not a jpeg");

    let mut out = Vec::with_capacity(base.len() + 256);

    // SOI
    out.extend_from_slice(&[0xFF, 0xD8]);

    // EXIF APP1 with DateTimeOriginal.
    let exif_block = make_minimal_exif(year, month, day);
    let app1_len = (exif_block.len() + 2) as u16; // +2 for the length field itself
    out.push(0xFF);
    out.push(0xE1);
    out.extend_from_slice(&app1_len.to_be_bytes());
    out.extend_from_slice(&exif_block);

    // COM marker: counter as 8 bytes so every file is unique.
    let com_payload = counter.to_le_bytes();
    let com_len = (com_payload.len() + 2) as u16;
    out.push(0xFF);
    out.push(0xFE);
    out.extend_from_slice(&com_len.to_be_bytes());
    out.extend_from_slice(&com_payload);

    // Rest of the original JPEG (skip the original SOI FF D8).
    out.extend_from_slice(&base[2..]);

    out
}

/// Build a minimal EXIF APP1 payload (without the APP1 FF E1 marker bytes).
///
/// Correct EXIF structure (all offsets relative to start of TIFF block):
///
///   TIFF header (8 bytes)
///   IFD0 at offset 8:
///     count = 1
///     entry: tag=0x8769 (ExifIFD pointer), type=LONG, count=1, value=<ExifIFD offset>
///     next IFD = 0
///   ExifIFD at <ExifIFD offset>:
///     count = 1
///     entry: tag=0x9003 (DateTimeOriginal), type=ASCII, count=20, offset=<data offset>
///     next IFD = 0
///   Data: 20-byte datetime string
///
/// Sizes:
///   TIFF header = 8
///   IFD0 = 2 + 1*12 + 4 = 18        ends at 26
///   ExifIFD offset = 26
///   ExifIFD = 2 + 1*12 + 4 = 18     ends at 44
///   Data offset = 44
fn make_minimal_exif(year: u16, month: u8, day: u8) -> Vec<u8> {
    let datetime = format!("{year}:{month:02}:{day:02} 12:00:00\0");
    let datetime_bytes = datetime.as_bytes();
    assert_eq!(datetime_bytes.len(), 20);

    let exif_ifd_offset: u32 = 26;   // right after IFD0
    let data_offset: u32 = 44;       // right after ExifIFD

    let mut tiff = Vec::new();

    // TIFF header
    tiff.extend_from_slice(b"II");            // little-endian
    tiff.extend_from_slice(&0x002Au16.to_le_bytes()); // magic
    tiff.extend_from_slice(&8u32.to_le_bytes());       // IFD0 at offset 8

    // IFD0: 1 entry — ExifIFD pointer (tag 0x8769)
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x8769u16.to_le_bytes()); // ExifIFD pointer
    tiff.extend_from_slice(&4u16.to_le_bytes());       // type = LONG
    tiff.extend_from_slice(&1u32.to_le_bytes());       // count = 1
    tiff.extend_from_slice(&exif_ifd_offset.to_le_bytes()); // value = ExifIFD offset
    tiff.extend_from_slice(&0u32.to_le_bytes());       // next IFD = 0

    // ExifIFD: 1 entry — DateTimeOriginal (tag 0x9003)
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x9003u16.to_le_bytes()); // DateTimeOriginal
    tiff.extend_from_slice(&2u16.to_le_bytes());       // type = ASCII
    tiff.extend_from_slice(&20u32.to_le_bytes());      // count = 20 chars
    tiff.extend_from_slice(&data_offset.to_le_bytes()); // offset to string
    tiff.extend_from_slice(&0u32.to_le_bytes());       // next IFD = 0

    // DateTimeOriginal string data
    tiff.extend_from_slice(datetime_bytes);

    // Wrap in "Exif\0\0" header
    let mut block = Vec::new();
    block.extend_from_slice(b"Exif\0\0");
    block.extend_from_slice(&tiff);
    block
}

// ── mtime setting ─────────────────────────────────────────────────────────────

/// Set a file's mtime to a Unix timestamp (seconds).
fn set_mtime(path: &Path, unix_secs: u64) {
    let ft = filetime::FileTime::from_unix_time(unix_secs as i64, 0);
    let _ = filetime::set_file_mtime(path, ft);
}

/// Convert (year, month, day) to a rough Unix timestamp in seconds.
fn ymd_to_unix(year: u16, month: u8, day: u8) -> u64 {
    // Approximate via days since 1970-01-01; good enough for mtime tagging.
    let y = year as i64;
    let m = month as i64;
    let d = day as i64;
    // Days from epoch using Gregorian formula.
    let era = (y - if m <= 2 { 1 } else { 0 }) / 400;
    let yoe = (y - if m <= 2 { 1 } else { 0 }) - era * 400;
    let doy: i64 = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe: i64 = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146097 + doe - 719468;
    (days_since_epoch * 86400).max(0) as u64
}

// ── Main ──────────────────────────────────────────────────────────────────────

fn main() {
    let args = parse_args();
    let t_start = std::time::Instant::now();

    eprintln!(
        "[genlib] generating {} files across {} folders in {}",
        args.count,
        args.folders,
        args.out_dir.display()
    );

    // Build folder list.
    let folders = make_folder_list(args.folders);

    // Pre-encode base JPEG templates.
    eprint!("[genlib] encoding {} JPEG templates...", N_TEMPLATES);
    let templates: Vec<Vec<u8>> = (0..N_TEMPLATES).map(encode_base_jpeg).collect();
    eprintln!(" done ({:.1}ms)", t_start.elapsed().as_secs_f32() * 1000.0);

    // Create all directories up front.
    for (rel_path, _, _) in &folders {
        let dir = args.out_dir.join(rel_path);
        fs::create_dir_all(&dir).expect("create_dir_all failed");
    }

    // Distribute files across folders roughly evenly.
    let files_per_folder = (args.count + folders.len() - 1) / folders.len();

    let mut total_written = 0usize;
    let mut total_bytes = 0u64;

    for (folder_idx, (rel_path, year, month)) in folders.iter().enumerate() {
        let folder_dir = args.out_dir.join(rel_path);
        let start_file = folder_idx * files_per_folder;
        if start_file >= args.count {
            break;
        }
        let end_file = (start_file + files_per_folder).min(args.count);

        for local_idx in 0..(end_file - start_file) {
            let global_idx = start_file + local_idx;
            let counter = global_idx as u64;

            // Pick a template based on the folder + local position.
            let tmpl = &templates[(folder_idx + local_idx) % N_TEMPLATES];

            // Day varies 1..28 by file index.
            let day = (local_idx % 28 + 1) as u8;

            // Patch the JPEG with a unique counter and the date.
            let jpeg_bytes = patch_jpeg(tmpl, counter, *year, *month, day);

            // Filename: IMG_NNNN.jpg with global index.
            let fname = format!("IMG_{global_idx:05}.jpg");
            let file_path = folder_dir.join(&fname);

            // Write file.
            let mut f = fs::File::create(&file_path).expect("create file failed");
            f.write_all(&jpeg_bytes).expect("write failed");
            drop(f);

            // Set mtime to a date within the folder's month.
            let mtime_secs = ymd_to_unix(*year, *month, day)
                + (local_idx as u64 % 86400); // vary by second within the day
            set_mtime(&file_path, mtime_secs);

            total_bytes += jpeg_bytes.len() as u64;
            total_written += 1;

            if total_written.is_multiple_of(1000) {
                eprintln!(
                    "[genlib] {}/{} files written ({:.1} MB so far, {:.1}s)",
                    total_written,
                    args.count,
                    total_bytes as f64 / 1_048_576.0,
                    t_start.elapsed().as_secs_f32()
                );
            }
        }
    }

    let elapsed = t_start.elapsed();
    eprintln!(
        "[genlib] done: {} files, {:.1} MB in {:.2}s ({:.0} files/sec)",
        total_written,
        total_bytes as f64 / 1_048_576.0,
        elapsed.as_secs_f32(),
        total_written as f32 / elapsed.as_secs_f32().max(0.001),
    );
}
