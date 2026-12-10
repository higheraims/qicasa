//! IPTC keywords out of a JPEG. Picasa wrote a photo's tags into the file
//! itself as IPTC `2:25 Keywords` (and XMP `dc:subject`, read by
//! `faces::xmp::subjects_from_jpeg`), never into `.picasa.ini`. qicasa reads
//! them at scan time as file-sourced tags and never writes them back: the
//! original is untouched and a file tag cannot be removed, the same rule as
//! EXIF GPS.
//!
//! The IPTC block lives in an APP13 segment headed `Photoshop 3.0\0`, as
//! an `8BIM` resource with id 0x0404; inside, datasets are
//! `0x1C record dataset len(u16) data`. Only record 2 / dataset 25 is read.
//! Text is taken as UTF-8 (Picasa writes `1:90` CodedCharacterSet UTF8);
//! anything else is lossily decoded rather than rejected.

/// Keywords in file order, trimmed, empties dropped, duplicates (case-
/// insensitive) removed. Empty for a non-JPEG or a JPEG without IPTC.
pub fn keywords_from_jpeg(bytes: &[u8]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for app13 in app13_segments(bytes) {
        for iptc in photoshop_resources(app13).filter(|(id, _)| *id == 0x0404).map(|(_, d)| d) {
            for kw in iptc_datasets(iptc).filter(|(rec, ds, _)| *rec == 2 && *ds == 25).map(|(_, _, d)| d) {
                let s = String::from_utf8_lossy(kw).trim().to_owned();
                if !s.is_empty() && !out.iter().any(|t| t.eq_ignore_ascii_case(&s)) {
                    out.push(s);
                }
            }
        }
    }
    out
}

/// Payloads of every APP13 segment before the scan data, each already past
/// the `Photoshop 3.0\0` header. Tolerates a truncated prefix (the quick
/// pass reads 128 KiB): whatever segments are complete are returned.
fn app13_segments(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut out = Vec::new();
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return out.into_iter();
    }
    let mut pos = 2;
    while pos + 4 <= bytes.len() {
        if bytes[pos] != 0xFF {
            break;
        }
        let marker = bytes[pos + 1];
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 || marker == 0xFF {
            pos += if marker == 0xFF { 1 } else { 2 };
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            break; // SOS / EOI: no more headers
        }
        let len = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]) as usize;
        if len < 2 || pos + 2 + len > bytes.len() {
            break; // truncated
        }
        let payload = &bytes[pos + 4..pos + 2 + len];
        if marker == 0xED {
            if let Some(rest) = payload.strip_prefix(b"Photoshop 3.0\0") {
                out.push(rest);
            }
        }
        pos += 2 + len;
    }
    out.into_iter()
}

/// `(resource id, data)` for each `8BIM` block in an APP13 payload.
fn photoshop_resources(mut data: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    let mut out = Vec::new();
    while data.len() >= 12 && &data[..4] == b"8BIM" {
        let id = u16::from_be_bytes([data[4], data[5]]);
        // Pascal name, padded to an even total length (including the
        // length byte).
        let name_len = data[6] as usize;
        let name_total = (name_len + 1 + 1) & !1;
        let after_name = 6 + name_total;
        if data.len() < after_name + 4 {
            break;
        }
        let size = u32::from_be_bytes([data[after_name], data[after_name + 1], data[after_name + 2], data[after_name + 3]]) as usize;
        let start = after_name + 4;
        if data.len() < start + size {
            break;
        }
        out.push((id, &data[start..start + size]));
        data = &data[start + ((size + 1) & !1)..];
    }
    out.into_iter()
}

/// `(record, dataset, data)` for each IPTC dataset. Extended-length
/// datasets (high bit set) are not read; no keyword needs one.
fn iptc_datasets(mut data: &[u8]) -> impl Iterator<Item = (u8, u8, &[u8])> {
    let mut out = Vec::new();
    while data.len() >= 5 && data[0] == 0x1C {
        let (record, dataset) = (data[1], data[2]);
        let len = u16::from_be_bytes([data[3], data[4]]) as usize;
        if len & 0x8000 != 0 || data.len() < 5 + len {
            break;
        }
        out.push((record, dataset, &data[5..5 + len]));
        data = &data[5 + len..];
    }
    out.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JPEG header with one APP13 carrying the given keywords.
    fn jpeg_with_keywords(keywords: &[&str]) -> Vec<u8> {
        let mut iptc = Vec::new();
        for k in keywords {
            iptc.extend([0x1C, 2, 25]);
            iptc.extend((k.len() as u16).to_be_bytes());
            iptc.extend(k.as_bytes());
        }
        let mut res = Vec::new();
        res.extend(b"8BIM");
        res.extend(0x0404u16.to_be_bytes());
        res.extend([0u8, 0u8]); // empty pascal name, padded
        res.extend((iptc.len() as u32).to_be_bytes());
        res.extend(&iptc);
        if iptc.len() % 2 == 1 {
            res.push(0);
        }
        let mut payload = b"Photoshop 3.0\0".to_vec();
        payload.extend(res);
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xED];
        jpeg.extend(((payload.len() + 2) as u16).to_be_bytes());
        jpeg.extend(payload);
        jpeg.extend([0xFF, 0xDA, 0, 2]); // SOS, then nothing
        jpeg
    }

    #[test]
    fn reads_keywords_in_order_and_dedupes() {
        let bytes = jpeg_with_keywords(&["harnesstag", "second tag", " Harnesstag ", ""]);
        assert_eq!(keywords_from_jpeg(&bytes), vec!["harnesstag", "second tag"]);
    }

    /// Real-data check against a JPEG that Picasa itself tagged
    /// ("harnesstag", "second tag" into IPTC Keywords and XMP dc:subject).
    /// Set `QICASA_TEST_TAGGED_JPEG` to its path and run with `cargo test
    /// real_picasa_tagged_jpeg -- --ignored`.
    #[test]
    #[ignore]
    fn real_picasa_tagged_jpeg() {
        let Ok(path) = std::env::var("QICASA_TEST_TAGGED_JPEG") else {
            eprintln!("skipping: set QICASA_TEST_TAGGED_JPEG to run");
            return;
        };
        let bytes = std::fs::read(&path).expect("sample jpeg");
        assert_eq!(keywords_from_jpeg(&bytes), vec!["harnesstag", "second tag"], "IPTC");
        assert_eq!(crate::faces::xmp::subjects_from_jpeg(&bytes), vec!["harnesstag", "second tag"], "XMP");
        // The quick pass only sees a 128 KiB prefix; both must survive it.
        let prefix = &bytes[..bytes.len().min(128 * 1024)];
        assert_eq!(keywords_from_jpeg(prefix), vec!["harnesstag", "second tag"]);
    }

    #[test]
    fn tolerates_no_iptc_and_truncation() {
        assert!(keywords_from_jpeg(b"not a jpeg").is_empty());
        assert!(keywords_from_jpeg(&[0xFF, 0xD8, 0xFF, 0xDA, 0, 2]).is_empty());
        let bytes = jpeg_with_keywords(&["one", "two"]);
        let cut = &bytes[..bytes.len() - 10];
        let _ = keywords_from_jpeg(cut); // must not panic
    }
}
