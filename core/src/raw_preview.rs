//! Camera RAW through the camera's own embedded JPEG.
//!
//! Every RAW format carries at least one finished JPEG next to the sensor
//! data -- usually a full-size (or near full-size) preview, which is what
//! Picasa showed too. This module finds the largest such stream without
//! decoding any sensor data and without a RAW crate: the thumbnail,
//! viewer and edit pipelines then treat that JPEG as the photo.
//!
//! Three finders feed one choice (largest SOF pixel area wins):
//!
//! 1. TIFF containers (CR2, NEF, ARW, DNG, PEF, SR2, RW2, ORF, ...): walk
//!    IFD0 and its next-IFD chain, SubIFDs (0x14A) and the EXIF IFD
//!    (0x8769), taking single-strip `StripOffsets` and
//!    `JPEGInterchangeFormat` candidates that really start `FF D8 FF`.
//! 2. Fujifilm RAF: the JPEG's offset and length sit in the fixed header.
//! 3. A generic scan for `FF D8 FF` streams, for everything else (Canon
//!    CR3 is ISOBMFF; MRW, X3F, 3FR, IIQ, ... keep previews wherever they
//!    like). Formats supported only through this scan: `cr3`, `srw`,
//!    `3fr`, `iiq`, `rwl`, `nrw`, `mrw`, `erf`, `kdc`, `dcr`, `mos`,
//!    `x3f` (no real samples yet).
//!
//! The file is only ever read, never written.

/// Extensions whose files are shown through an embedded JPEG.
pub const RAW_EXTS: &[&str] = &[
    "raw", "cr2", "nef", "arw", "dng", "orf", "sr2", "rw2", "pef", "cr3", "raf", "srw", "3fr",
    "iiq", "rwl", "nrw", "mrw", "erf", "kdc", "dcr", "mos", "x3f",
];

/// True for a (case-insensitive) RAW extension, without the dot.
pub fn is_raw_ext(ext: &str) -> bool {
    RAW_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext))
}

/// The largest embedded JPEG stream in a RAW file, or `None` when the file
/// carries none we can read.
pub fn embedded_jpeg(bytes: &[u8]) -> Option<&[u8]> {
    let mut best: Option<(u64, &[u8])> = None;
    let mut consider = |data: &'_ [u8]| {
        let Some((w, h)) = jpeg_dims(data) else { return };
        let area = w as u64 * h as u64;
        if best.is_none_or(|(a, _)| area > a) {
            // Re-slice from `bytes` so the lifetime is the caller's.
            let off = data.as_ptr() as usize - bytes.as_ptr() as usize;
            best = Some((area, &bytes[off..off + data.len()]));
        }
    };

    if let Some(c) = raf_candidate(bytes) {
        consider(c);
    }
    for c in tiff_candidates(bytes) {
        consider(c);
    }
    for c in scan_candidates(bytes) {
        consider(c);
    }
    best.map(|(_, d)| d)
}

/// Pixel size from the first baseline/extended/progressive SOF of a JPEG
/// stream; `None` for anything else (lossless-JPEG sensor data is SOF3, and
/// deliberately not a preview).
pub fn jpeg_dims(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 4 || data[..3] != [0xFF, 0xD8, 0xFF] {
        return None;
    }
    let mut p = 2;
    while p + 4 <= data.len() {
        if data[p] != 0xFF {
            return None;
        }
        let marker = data[p + 1];
        match marker {
            0xFF => {
                p += 1; // fill byte
                continue;
            }
            0x01 | 0xD0..=0xD7 => {
                p += 2;
                continue;
            }
            0xD8..=0xDA => return None, // no SOF before the scan
            _ => {}
        }
        let len = u16::from_be_bytes([data[p + 2], data[p + 3]]) as usize;
        if matches!(marker, 0xC0..=0xC2) {
            let s = data.get(p + 4..p + 9)?;
            let h = u16::from_be_bytes([s[1], s[2]]) as u32;
            let w = u16::from_be_bytes([s[3], s[4]]) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
        if len < 2 {
            return None;
        }
        p += 2 + len;
    }
    None
}

// ── TIFF containers ──────────────────────────────────────────────────────────

/// `Some(true)` little-endian, `Some(false)` big-endian. Accepts the plain
/// TIFF magic 42 and the variants that are TIFF underneath: Olympus
/// `IIRO`/`IIRS`/`MMOR` and Panasonic `IIU\0`.
fn tiff_endian(b: &[u8]) -> Option<bool> {
    if b.len() < 8 {
        return None;
    }
    let le = match &b[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let magic = if le { u16::from_le_bytes([b[2], b[3]]) } else { u16::from_be_bytes([b[2], b[3]]) };
    // Olympus writes the magic as the ASCII pair "RO"/"RS" in file order.
    let magic = if matches!(&b[2..4], b"RO" | b"RS") { 42 } else { magic };
    matches!(magic, 42 | 0x55).then_some(le)
}

struct Tiff<'a> {
    b: &'a [u8],
    le: bool,
}

impl Tiff<'_> {
    fn u16(&self, o: usize) -> Option<u16> {
        let s = self.b.get(o..o.checked_add(2)?)?;
        Some(if self.le { u16::from_le_bytes([s[0], s[1]]) } else { u16::from_be_bytes([s[0], s[1]]) })
    }
    fn u32(&self, o: usize) -> Option<u32> {
        let s = self.b.get(o..o.checked_add(4)?)?;
        let a = [s[0], s[1], s[2], s[3]];
        Some(if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    }
    /// The values of one IFD entry as u32s (SHORT, LONG), at most 16.
    fn values(&self, entry: usize) -> Vec<u32> {
        let (Some(ty), Some(count)) = (self.u16(entry + 2), self.u32(entry + 4)) else {
            return vec![];
        };
        let size = match ty {
            3 => 2,
            4 => 4,
            _ => return vec![],
        };
        let count = (count as usize).min(16);
        let base = if size * count <= 4 { entry + 8 } else { self.u32(entry + 8).unwrap_or(u32::MAX) as usize };
        (0..count)
            .filter_map(|i| if size == 2 { self.u16(base + i * 2).map(u32::from) } else { self.u32(base + i * 4) })
            .collect()
    }
}

/// Every JPEG-looking range the IFD graph points at.
fn tiff_candidates(b: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let Some(le) = tiff_endian(b) else { return out };
    let t = Tiff { b, le };
    let mut seen: Vec<usize> = Vec::new();
    let mut todo: Vec<(usize, u8)> = match t.u32(4) {
        Some(o) => vec![(o as usize, 0)],
        None => return out,
    };
    while let Some((ifd, depth)) = todo.pop() {
        // Bounded: a hostile or corrupt file cannot make this loop forever.
        if seen.len() >= 64 || depth > 4 || seen.contains(&ifd) {
            continue;
        }
        seen.push(ifd);
        let Some(n) = t.u16(ifd) else { continue };
        let (mut offs, mut lens, mut jif, mut jif_len) = (vec![], vec![], None, None);
        for i in 0..n as usize {
            let e = ifd + 2 + i * 12;
            match t.u16(e) {
                Some(0x111) => offs = t.values(e),
                Some(0x117) => lens = t.values(e),
                Some(0x201) => jif = t.values(e).first().copied(),
                Some(0x202) => jif_len = t.values(e).first().copied(),
                // SubIFDs may be an array of offsets; the EXIF IFD is one.
                Some(0x14A) | Some(0x8769) => {
                    for o in t.values(e) {
                        todo.push((o as usize, depth + 1));
                    }
                }
                _ => {}
            }
        }
        if let (&[o], &[l]) = (offs.as_slice(), lens.as_slice()) {
            out.extend(range(b, o, l));
        }
        if let (Some(o), Some(l)) = (jif, jif_len) {
            out.extend(range(b, o, l));
        }
        if let Some(next) = t.u32(ifd + 2 + n as usize * 12) {
            if next != 0 {
                todo.push((next as usize, depth));
            }
        }
    }
    out
}

/// `b[off..off+len]` when it lies inside the file and starts `FF D8 FF`.
fn range(b: &[u8], off: u32, len: u32) -> Option<&[u8]> {
    let s = b.get(off as usize..(off as usize).checked_add(len as usize)?)?;
    s.starts_with(&[0xFF, 0xD8, 0xFF]).then_some(s)
}

// ── Fujifilm RAF ─────────────────────────────────────────────────────────────

fn raf_candidate(b: &[u8]) -> Option<&[u8]> {
    if !b.starts_with(b"FUJIFILMCCD-RAW") || b.len() < 92 {
        return None;
    }
    let off = u32::from_be_bytes(b[84..88].try_into().ok()?);
    let len = u32::from_be_bytes(b[88..92].try_into().ok()?);
    range(b, off, len)
}

// ── Generic scan ─────────────────────────────────────────────────────────────

/// Every complete JPEG stream with a readable SOF, found by looking for
/// `FF D8 FF`. Each is cut at its own EOI; scanning resumes after it, so a
/// preview's own embedded EXIF thumbnail is not reported separately.
fn scan_candidates(b: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut p = 0;
    while let Some(rel) = b[p..].windows(3).position(|w| w == [0xFF, 0xD8, 0xFF]) {
        let start = p + rel;
        match jpeg_end(&b[start..]) {
            Some(end) => {
                out.push(&b[start..start + end]);
                p = start + end;
            }
            None => p = start + 3,
        }
    }
    out
}

/// Length of the JPEG at the start of `data` including its EOI, when its
/// SOF is a baseline/extended/progressive one and an EOI exists.
fn jpeg_end(data: &[u8]) -> Option<usize> {
    jpeg_dims(data)?;
    // Walk segments to the start of scan, then look for the EOI:
    // entropy-coded data stuffs every FF as FF 00, so FF D9 is unambiguous.
    let mut p = 2;
    while p + 4 <= data.len() {
        if data[p] != 0xFF {
            return None;
        }
        match data[p + 1] {
            0xFF => p += 1,
            0x01 | 0xD0..=0xD7 => p += 2,
            0xDA => {
                let eoi = data[p..].windows(2).position(|w| w == [0xFF, 0xD9])?;
                return Some(p + eoi + 2);
            }
            _ => {
                let len = u16::from_be_bytes([data[p + 2], data[p + 3]]) as usize;
                if len < 2 {
                    return None;
                }
                p += 2 + len;
            }
        }
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn jpeg(w: u32, h: u32) -> Vec<u8> {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(w, h, image::Rgb([90, 120, 200])));
        let mut buf = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Jpeg).unwrap();
        buf
    }

    fn le16(v: &mut Vec<u8>, x: u16) {
        v.extend_from_slice(&x.to_le_bytes());
    }
    fn le32(v: &mut Vec<u8>, x: u32) {
        v.extend_from_slice(&x.to_le_bytes());
    }
    fn entry(v: &mut Vec<u8>, tag: u16, ty: u16, count: u32, val: u32) {
        le16(v, tag);
        le16(v, ty);
        le32(v, count);
        le32(v, val);
    }

    /// A little-endian TIFF whose IFD0 holds one strip (the JPEG) and EXIF
    /// orientation 6, as a portrait-shot CR2 would.
    pub(crate) fn tiff_with_strip(jpeg: &[u8], magic: &[u8; 2]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"II");
        v.extend_from_slice(magic);
        le32(&mut v, 8);
        v.truncate(8);
        // IFD0 at 8: 3 entries -> 2 + 36 + 4 = 42 bytes; strip at 50.
        le16(&mut v, 3);
        entry(&mut v, 0x111, 4, 1, 50);
        entry(&mut v, 0x112, 3, 1, 6);
        entry(&mut v, 0x117, 4, 1, jpeg.len() as u32);
        le32(&mut v, 0);
        assert_eq!(v.len(), 50);
        v.extend_from_slice(jpeg);
        v
    }

    #[test]
    fn tiff_strip_preview_is_found() {
        let j = jpeg(40, 30);
        let file = tiff_with_strip(&j, &[42, 0]);
        assert_eq!(embedded_jpeg(&file), Some(&j[..]));
    }

    #[test]
    fn variant_tiff_magics_are_accepted() {
        let j = jpeg(40, 30);
        // Olympus "IIRO" and Panasonic "IIU\0" are TIFF with another magic.
        // (The generic scan would find these too; check the header logic.)
        assert_eq!(tiff_endian(&tiff_with_strip(&j, b"RO")), Some(true));
        assert_eq!(tiff_endian(&tiff_with_strip(&j, &[0x55, 0])), Some(true));
        assert_eq!(tiff_endian(&tiff_with_strip(&j, b"XX")), None);
        assert_eq!(tiff_candidates(&tiff_with_strip(&j, b"RO")).len(), 1);
    }

    #[test]
    fn subifd_preview_is_found_and_the_larger_wins() {
        let small = jpeg(20, 10);
        let big = jpeg(64, 48);
        // IFD0: SubIFDs (0x14A) -> sub IFD at 26; 2 + 12 + 4 = 18 -> ends at 26.
        let mut v = Vec::new();
        v.extend_from_slice(b"II*\0");
        le32(&mut v, 8);
        le16(&mut v, 1);
        entry(&mut v, 0x14A, 4, 1, 26);
        le32(&mut v, 0);
        // Sub-IFD at 26: JPEGInterchangeFormat/Length -> data at 26 + 30 = 56.
        le16(&mut v, 2);
        entry(&mut v, 0x201, 4, 1, 56);
        entry(&mut v, 0x202, 4, 1, big.len() as u32);
        le32(&mut v, 0);
        assert_eq!(v.len(), 56);
        v.extend_from_slice(&big);
        // A smaller loose JPEG elsewhere in the file must lose.
        v.extend_from_slice(&small);
        assert_eq!(embedded_jpeg(&v), Some(&big[..]));
        // The IFD walk alone reaches the SubIFD's JPEG.
        assert_eq!(tiff_candidates(&v), vec![&big[..]]);
    }

    #[test]
    fn raf_header_points_at_the_jpeg() {
        let j = jpeg(32, 24);
        let mut v = vec![0u8; 100];
        v[..15].copy_from_slice(b"FUJIFILMCCD-RAW");
        v[84..88].copy_from_slice(&100u32.to_be_bytes());
        v[88..92].copy_from_slice(&(j.len() as u32).to_be_bytes());
        v.extend_from_slice(&j);
        v.extend_from_slice(&[0u8; 50]);
        assert_eq!(raf_candidate(&v), Some(&j[..]));
        assert_eq!(embedded_jpeg(&v), Some(&j[..]));
    }

    #[test]
    fn generic_scan_keeps_the_larger_of_two() {
        let small = jpeg(16, 16);
        let big = jpeg(80, 60);
        let mut v = b"not a known container".to_vec();
        v.extend_from_slice(&small);
        v.extend_from_slice(&[1, 2, 3, 4]);
        v.extend_from_slice(&big);
        v.extend_from_slice(&[9; 20]);
        assert_eq!(embedded_jpeg(&v), Some(&big[..]));
        assert_eq!(jpeg_dims(&big), Some((80, 60)));
    }

    #[test]
    fn non_raw_and_truncated_input_yield_none() {
        assert_eq!(embedded_jpeg(b"hello world, nothing here"), None);
        assert_eq!(embedded_jpeg(&[]), None);
        let j = jpeg(40, 30);
        // A JPEG cut before its EOI is not a usable preview.
        assert_eq!(embedded_jpeg(&j[..j.len() / 2]), None);
        // A TIFF header with a wild IFD offset must not panic.
        let mut t = b"II*\0".to_vec();
        t.extend_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
        assert_eq!(embedded_jpeg(&t), None);
    }

    /// A real Canon CR2: set `QICASA_TEST_RAW_FILE` to its path and run `cargo
    /// test real_cr2_has_a_full_size_preview -- --ignored`.
    #[test]
    #[ignore]
    fn real_cr2_has_a_full_size_preview() {
        let Ok(path) = std::env::var("QICASA_TEST_RAW_FILE") else {
            eprintln!("skipping: set QICASA_TEST_RAW_FILE to run");
            return;
        };
        let bytes = std::fs::read(&path).expect("sample CR2");
        let preview = embedded_jpeg(&bytes).expect("preview");
        assert!(jpeg_dims(preview).is_some());
        assert!(image::load_from_memory(preview).is_ok());
    }

    #[test]
    fn every_raw_ext_is_a_supported_ext() {
        for e in RAW_EXTS {
            assert_eq!(
                crate::scanner::classify_extension(&format!("a.{e}")),
                Some(crate::types::FileKind::SupportedImage),
                "{e}"
            );
        }
    }
}
