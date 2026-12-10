//! Seattle FilmWorks / PhotoWorks `SFW98A` film scans.
//!
//! PhotoWorks shipped scans on disk as `.sfw` files, often renamed `.jpg`,
//! so the format is recognised by its magic, never by extension. [`to_jpeg`]
//! turns one into an ordinary upright baseline JPEG, which every decode site
//! then treats as the photo (`thumbnails::source_jpeg`), the same way a
//! RAW's embedded preview is.
//!
//! # Layout (after jonesrh.info's SFW notes)
//!
//! - `SFW98A`, then three little-endian u16s (field size 4, triplet slots,
//!   triplet count), then the triplets from `0x0C`: 12 bytes each, `(type,
//!   offset, length)` as u32. Type `0x7D0` is the main image.
//! - The main image block is a 16-byte prefix, a 16-byte `JPRS___` block,
//!   a JPEG stream, and a 16-byte suffix.
//! - The JPEG's marker second bytes are mangled: each is the standard byte
//!   XOR the JPRS block's last byte. The `APP0` says `SFWF` for `JFIF`.
//! - The frame is SOF9 (sequential, arithmetic coded), but PhotoWorks'
//!   probability table is not T.81's: see [`PHOTOWORKS_TABLE`].
//! - The picture is stored bottom-up, so it is flipped vertically (losslessly,
//!   in the DCT domain; a partial bottom MCU row would be trimmed).
//!
//! `SFW94A` (baseline JPEG, mangled markers, no Huffman tables) is not read
//! yet: no sample.
//!
//! The file is only ever read, never written.

use crate::sfw_arith::{arith_to_baseline, QeEntry};

const MAGIC_98: &[u8] = b"SFW98A";
const MAIN_IMAGE: u32 = 0x7D0;
const JPRS: &[u8] = b"JPRS___";

/// True when `bytes` start with an SFW98A header.
pub fn is_sfw(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC_98)
}

/// PhotoWorks' arithmetic-coder table. jonesrh.info describes it as
/// "essentially" the MQ-coder's (T.800 Table C.2, also T.851's Q15 table),
/// with entry 46 and 47..=112 zero and a unique entry 113. That fits the MQ
/// table in slots 0..=45 with its fixed 0.5 state (MQ entry 46, Qe 0x5601)
/// moved to 113, where libjpeg keeps the fixed estimate the sign and
/// magnitude bits use; it is what decodes the real sample cleanly (T.81's
/// own fixed value, 0x5A1D, yields garbage).
pub const PHOTOWORKS_TABLE: [QeEntry; 114] = photoworks_table();

const fn photoworks_table() -> [QeEntry; 114] {
    // T.800 Table C.2 rows 0..=45: (Qe, NMPS, NLPS, SWITCH).
    const MQ: [(u16, u8, u8, bool); 46] = [
        (0x5601, 1, 1, true), (0x3401, 2, 6, false), (0x1801, 3, 9, false), (0x0AC1, 4, 12, false),
        (0x0521, 5, 29, false), (0x0221, 38, 33, false), (0x5601, 7, 6, true), (0x5401, 8, 14, false),
        (0x4801, 9, 14, false), (0x3801, 10, 14, false), (0x3001, 11, 17, false), (0x2401, 12, 18, false),
        (0x1C01, 13, 20, false), (0x1601, 29, 21, false), (0x5601, 15, 14, true), (0x5401, 16, 14, false),
        (0x5101, 17, 15, false), (0x4801, 18, 16, false), (0x3801, 19, 17, false), (0x3401, 20, 18, false),
        (0x3001, 21, 19, false), (0x2801, 22, 19, false), (0x2401, 23, 20, false), (0x2201, 24, 21, false),
        (0x1C01, 25, 22, false), (0x1801, 26, 23, false), (0x1601, 27, 24, false), (0x1401, 28, 25, false),
        (0x1201, 29, 26, false), (0x1101, 30, 27, false), (0x0AC1, 31, 28, false), (0x09C1, 32, 29, false),
        (0x08A1, 33, 30, false), (0x0521, 34, 31, false), (0x0441, 35, 32, false), (0x02A1, 36, 33, false),
        (0x0221, 37, 34, false), (0x0141, 38, 35, false), (0x0111, 39, 36, false), (0x0085, 40, 37, false),
        (0x0049, 41, 38, false), (0x0025, 42, 39, false), (0x0015, 43, 40, false), (0x0009, 44, 41, false),
        (0x0005, 45, 42, false), (0x0001, 45, 43, false),
    ];
    let zero = QeEntry { qe: 0, next_lps: 0, next_mps: 0, switch_mps: false };
    let mut t = [zero; 114];
    let mut i = 0;
    while i < MQ.len() {
        let (qe, next_mps, next_lps, switch_mps) = MQ[i];
        t[i] = QeEntry { qe, next_lps, next_mps, switch_mps };
        i += 1;
    }
    t[113] = QeEntry { qe: 0x5601, next_lps: 113, next_mps: 113, switch_mps: false };
    t
}

fn le32(d: &[u8], p: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(p..p + 4)?.try_into().ok()?))
}

/// The main image block named by the triplet table.
fn main_block(bytes: &[u8]) -> Result<&[u8], String> {
    let count = u16::from_le_bytes([bytes[10], bytes[11]]) as usize;
    for i in 0..count.min(64) {
        let at = 12 + 12 * i;
        let (Some(kind), Some(off), Some(len)) = (le32(bytes, at), le32(bytes, at + 4), le32(bytes, at + 8)) else {
            break;
        };
        if kind == MAIN_IMAGE {
            let start = off as usize;
            // A short file still yields what it has: the scan decoder pads.
            let end = start.saturating_add(len as usize).min(bytes.len());
            return bytes.get(start..end).ok_or_else(|| "SFW main image offset past end of file".into());
        }
    }
    Err("SFW file has no main image".into())
}

/// Restore the standard marker codes of a mangled stream: every marker's
/// second byte is XORed with `key`, `SFWF` becomes `JFIF`, and the entropy-
/// coded data (stuffed `FF 00`) is copied as is. A missing EOI is added.
fn restore_markers(js: &[u8], key: u8) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(js.len() + 2);
    if js.len() < 2 || js[0] != 0xFF || js[1] ^ key != 0xD8 {
        return Err("SFW stream does not start with a mangled SOI".into());
    }
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut p = 2;
    while p + 1 < js.len() {
        if js[p] != 0xFF {
            return Err(format!("SFW stream: expected a marker at {p:#x}"));
        }
        let m = js[p + 1] ^ key;
        if m == 0xFF {
            p += 1; // fill byte
            continue;
        }
        if m == 0xD9 {
            break;
        }
        let len = js.get(p + 2..p + 4).map(|b| u16::from_be_bytes([b[0], b[1]]) as usize).unwrap_or(0);
        let seg = js.get(p + 2..p + 2 + len).filter(|_| len >= 2).ok_or("SFW stream: truncated segment")?;
        out.extend_from_slice(&[0xFF, m]);
        let at = out.len();
        out.extend_from_slice(seg);
        if m == 0xE0 && seg.get(2..6) == Some(b"SFWF") {
            out[at + 2..at + 6].copy_from_slice(b"JFIF");
        }
        p += 2 + len;
        if m == 0xDA {
            // Entropy-coded data runs to the next marker other than a
            // stuffed zero or a restart (mangled or not).
            while p < js.len() {
                if js[p] == 0xFF && p + 1 < js.len() {
                    let b = js[p + 1];
                    if b == 0x00 {
                        out.extend_from_slice(&[0xFF, 0x00]);
                        p += 2;
                        continue;
                    }
                    if (0xD0..=0xD7).contains(&(b ^ key)) {
                        out.extend_from_slice(&[0xFF, b ^ key]);
                        p += 2;
                        continue;
                    }
                    if (0xD0..=0xD7).contains(&b) {
                        out.extend_from_slice(&[0xFF, b]);
                        p += 2;
                        continue;
                    }
                    break;
                }
                out.push(js[p]);
                p += 1;
            }
        }
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(out)
}

/// An SFW98A file as an upright baseline JPEG (see the module doc).
pub fn to_jpeg(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if !is_sfw(bytes) || bytes.len() < 12 {
        return Err("not an SFW98A file".into());
    }
    let block = main_block(bytes)?;
    let at = block.windows(JPRS.len()).position(|w| w == JPRS).ok_or("SFW main image has no JPRS block")?;
    let key = *block.get(at + 15).ok_or("SFW JPRS block truncated")?;
    let js = block.get(at + 16..).ok_or("SFW JPRS block truncated")?;
    let jpeg = restore_markers(js, key)?;
    arith_to_baseline(&jpeg, &PHOTOWORKS_TABLE, true)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A synthetic SFW98A wrapper around `stream` (already mangled with `key`).
    fn wrap(stream: &[u8], key: u8) -> Vec<u8> {
        let mut main = vec![0u8; 16];
        main.extend_from_slice(b"JPRS___");
        main.extend_from_slice(&[0; 8]);
        main.push(key);
        main.extend_from_slice(stream);
        main.extend_from_slice(&[0; 16]);
        let main_off = 0x110u32;
        let mut f = b"SFW98A".to_vec();
        f.extend_from_slice(&[4, 0, 16, 0, 1, 0]);
        for v in [MAIN_IMAGE, main_off, main.len() as u32] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.resize(main_off as usize, 0);
        f.extend_from_slice(&main);
        f
    }

    /// XOR every marker's second byte in `jpeg` with `key` (inverse of
    /// `restore_markers`), and write `SFWF` for `JFIF`.
    fn mangle(jpeg: &[u8], key: u8) -> Vec<u8> {
        let mut out = jpeg.to_vec();
        let mut p = 0;
        let mut in_scan = false;
        while p + 1 < out.len() {
            if out[p] == 0xFF && out[p + 1] != 0x00 && out[p + 1] != 0xFF {
                let m = out[p + 1];
                if in_scan && (0xD0..=0xD7).contains(&m) {
                    out[p + 1] ^= key;
                    p += 2;
                    continue;
                }
                out[p + 1] ^= key;
                if m == 0xD8 || m == 0xD9 {
                    p += 2;
                    in_scan = false;
                    continue;
                }
                let len = u16::from_be_bytes([out[p + 2], out[p + 3]]) as usize;
                if m == 0xE0 && &out[p + 6..p + 10] == b"JFIF" {
                    out[p + 6..p + 10].copy_from_slice(b"SFWF");
                }
                in_scan = m == 0xDA;
                p += 2 + len;
                continue;
            }
            p += 1;
        }
        out
    }

    /// A valid SFW98A file in memory: one main image whose SOF9 frame is `w`
    /// x `h` (multiples of 16), 3 components 2x2/1x1/1x1, all-ones DQT, and a
    /// zero-byte entropy blob. Arithmetic decoding of arbitrary bytes never
    /// fails structurally, so `to_jpeg` yields a `w` x `h` JPEG (a grey-ish
    /// picture; the content is not the point).
    pub(crate) fn tiny_sfw(w: u16, h: u16) -> Vec<u8> {
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        j.extend_from_slice(b"JFIF\0");
        j.extend_from_slice(&[1, 1, 0, 0, 1, 0, 1, 0, 0]);
        j.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
        j.extend_from_slice(&[1; 64]);
        j.extend_from_slice(&[0xFF, 0xC9, 0x00, 0x11, 8]);
        j.extend_from_slice(&h.to_be_bytes());
        j.extend_from_slice(&w.to_be_bytes());
        j.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 0, 3, 0x11, 0]);
        j.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x0C, 3, 1, 0x00, 2, 0x00, 3, 0x00, 0, 63, 0]);
        j.extend_from_slice(&[0u8; 400]);
        j.extend_from_slice(&[0xFF, 0xD9]);
        wrap(&mangle(&j, 0x8F), 0x8F)
    }

    #[test]
    fn tiny_sfw_converts_to_a_decodable_jpeg_of_the_same_size() {
        let file = tiny_sfw(32, 32);
        assert!(is_sfw(&file));
        let jpeg = to_jpeg(&file).unwrap();
        assert_eq!(crate::raw_preview::jpeg_dims(&jpeg), Some((32, 32)));
        let img = image::load_from_memory(&jpeg).unwrap();
        assert_eq!((img.width(), img.height()), (32, 32));
        let wide = to_jpeg(&tiny_sfw(48, 32)).unwrap();
        assert_eq!(crate::raw_preview::jpeg_dims(&wide), Some((48, 32)));
    }

    #[test]
    fn photoworks_table_shape() {
        let t = &PHOTOWORKS_TABLE;
        assert_eq!((t[0].qe, t[0].next_mps, t[0].next_lps, t[0].switch_mps), (0x5601, 1, 1, true));
        assert_eq!((t[45].qe, t[45].next_mps, t[45].next_lps), (0x0001, 45, 43));
        assert!(t[46..113].iter().all(|e| e.qe == 0));
        assert_eq!((t[113].qe, t[113].next_mps, t[113].next_lps), (0x5601, 113, 113));
    }

    #[test]
    fn sniffs_magic_not_extension() {
        assert!(is_sfw(b"SFW98A\x04\x00"));
        assert!(!is_sfw(b"\xFF\xD8\xFF\xE0"));
        assert!(!is_sfw(b"SFW9"));
    }

    #[test]
    fn restores_markers_for_any_key() {
        // A tiny hand-made stream: SOI, APP0, a fake segment, SOS with
        // stuffed and restart bytes in the scan, EOI.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x07];
        jpeg.extend_from_slice(b"JFIF\0");
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x03, 0x01]);
        jpeg.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56, 0xFF, 0xD9]);
        for key in [0x00, 0x8F, 0x24, 0xDB] {
            assert_eq!(restore_markers(&mangle(&jpeg, key), key).unwrap(), jpeg, "key {key:#x}");
        }
    }

    #[test]
    fn missing_eoi_is_added() {
        let jpeg = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x03, 0x01, 0x12, 0x34];
        let out = restore_markers(&mangle(&jpeg, 0x8F), 0x8F).unwrap();
        assert_eq!(out, [&jpeg[..], &[0xFF, 0xD9]].concat());
    }

    #[test]
    fn malformed_files_err_without_panicking() {
        assert!(to_jpeg(b"").is_err());
        assert!(to_jpeg(b"SFW98A").is_err());
        assert!(to_jpeg(&wrap(&[], 0x8F)).is_err());
        assert!(to_jpeg(&wrap(&[0xFF, 0x57, 0xFF], 0x8F)).is_err());
        let mut f = wrap(&[0xFF, 0x57], 0x8F);
        f[0x10..0x14].copy_from_slice(&u32::MAX.to_le_bytes()); // offset past EOF
        assert!(to_jpeg(&f).is_err());
        for cut in 0..40 {
            let _ = to_jpeg(&wrap(&[0xFF, 0x57, 0xFF, 0x6F, 0x00], 0x8F)[..cut.min(0x110 + 40)]);
        }
    }

    /// End to end through a real arithmetic JPEG: `cjpeg -arithmetic` then
    /// mangled and wrapped. The arithmetic coder here uses T.81's table, not
    /// PhotoWorks', so this checks the container and marker path up to the
    /// decoder (it must fail cleanly or decode, never panic); the table
    /// itself is checked against a real file outside the repo.
    #[cfg(unix)]
    #[test]
    fn container_path_on_a_cjpeg_stream() {
        let cjpeg = std::path::Path::new("/usr/bin/cjpeg");
        if !cjpeg.exists() {
            eprintln!("skipping: no cjpeg");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let ppm = dir.path().join("in.ppm");
        let (w, h) = (64usize, 48usize);
        let mut data = format!("P6\n{w} {h}\n255\n").into_bytes();
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&[(x * 4) as u8, (y * 5) as u8, 128]);
            }
        }
        std::fs::write(&ppm, data).unwrap();
        let out = std::process::Command::new(cjpeg).arg("-arithmetic").arg(&ppm).output().unwrap();
        assert!(out.status.success());
        let file = wrap(&mangle(&out.stdout, 0x8F), 0x8F);
        let block = main_block(&file).unwrap();
        let restored = restore_markers(&block[32..], 0x8F).unwrap();
        assert_eq!(restored, out.stdout);
        let _ = to_jpeg(&file);
    }
}
