//! Lossless transcoder from arithmetic-coded sequential JPEG (SOF9) to
//! baseline Huffman JPEG (SOF0), with a caller-supplied probability table.
//!
//! The coefficients are entropy-decoded, optionally flipped vertically in the
//! DCT domain, and re-encoded with the standard Annex K Huffman tables, so
//! the result goes through the usual turbojpeg / `image` decode paths with
//! pixel-identical output.
//!
//! The arithmetic decoder is a port of `jdarith.c` from the Independent JPEG
//! Group's software as shipped in libjpeg-turbo (IJG licence), sequential
//! mode only.

/// One row of the probability table, libjpeg `jaricom.c` layout.
#[derive(Clone, Copy, Debug)]
pub struct QeEntry {
    pub qe: u16,
    pub next_lps: u8,
    pub next_mps: u8,
    pub switch_mps: bool,
}

const fn e(qe: u16, next_lps: u8, next_mps: u8, switch_mps: bool) -> QeEntry {
    QeEntry { qe, next_lps, next_mps, switch_mps }
}

/// T.81 Table D.2 plus entry 113 (fixed 0.5 estimate, 0x5a1d), i.e. exactly
/// libjpeg's `jpeg_aritab`.
pub const T81_TABLE: [QeEntry; 114] = [
    e(0x5a1d, 1, 1, true),
    e(0x2586, 14, 2, false),
    e(0x1114, 16, 3, false),
    e(0x080b, 18, 4, false),
    e(0x03d8, 20, 5, false),
    e(0x01da, 23, 6, false),
    e(0x00e5, 25, 7, false),
    e(0x006f, 28, 8, false),
    e(0x0036, 30, 9, false),
    e(0x001a, 33, 10, false),
    e(0x000d, 35, 11, false),
    e(0x0006, 9, 12, false),
    e(0x0003, 10, 13, false),
    e(0x0001, 12, 13, false),
    e(0x5a7f, 15, 15, true),
    e(0x3f25, 36, 16, false),
    e(0x2cf2, 38, 17, false),
    e(0x207c, 39, 18, false),
    e(0x17b9, 40, 19, false),
    e(0x1182, 42, 20, false),
    e(0x0cef, 43, 21, false),
    e(0x09a1, 45, 22, false),
    e(0x072f, 46, 23, false),
    e(0x055c, 48, 24, false),
    e(0x0406, 49, 25, false),
    e(0x0303, 51, 26, false),
    e(0x0240, 52, 27, false),
    e(0x01b1, 54, 28, false),
    e(0x0144, 56, 29, false),
    e(0x00f5, 57, 30, false),
    e(0x00b7, 59, 31, false),
    e(0x008a, 60, 32, false),
    e(0x0068, 62, 33, false),
    e(0x004e, 63, 34, false),
    e(0x003b, 32, 35, false),
    e(0x002c, 33, 9, false),
    e(0x5ae1, 37, 37, true),
    e(0x484c, 64, 38, false),
    e(0x3a0d, 65, 39, false),
    e(0x2ef1, 67, 40, false),
    e(0x261f, 68, 41, false),
    e(0x1f33, 69, 42, false),
    e(0x19a8, 70, 43, false),
    e(0x1518, 72, 44, false),
    e(0x1177, 73, 45, false),
    e(0x0e74, 74, 46, false),
    e(0x0bfb, 75, 47, false),
    e(0x09f8, 77, 48, false),
    e(0x0861, 78, 49, false),
    e(0x0706, 79, 50, false),
    e(0x05cd, 48, 51, false),
    e(0x04de, 50, 52, false),
    e(0x040f, 50, 53, false),
    e(0x0363, 51, 54, false),
    e(0x02d4, 52, 55, false),
    e(0x025c, 53, 56, false),
    e(0x01f8, 54, 57, false),
    e(0x01a4, 55, 58, false),
    e(0x0160, 56, 59, false),
    e(0x0125, 57, 60, false),
    e(0x00f6, 58, 61, false),
    e(0x00cb, 59, 62, false),
    e(0x00ab, 61, 63, false),
    e(0x008f, 61, 32, false),
    e(0x5b12, 65, 65, true),
    e(0x4d04, 80, 66, false),
    e(0x412c, 81, 67, false),
    e(0x37d8, 82, 68, false),
    e(0x2fe8, 83, 69, false),
    e(0x293c, 84, 70, false),
    e(0x2379, 86, 71, false),
    e(0x1edf, 87, 72, false),
    e(0x1aa9, 87, 73, false),
    e(0x174e, 72, 74, false),
    e(0x1424, 72, 75, false),
    e(0x119c, 74, 76, false),
    e(0x0f6b, 74, 77, false),
    e(0x0d51, 75, 78, false),
    e(0x0bb6, 77, 79, false),
    e(0x0a40, 77, 48, false),
    e(0x5832, 80, 81, true),
    e(0x4d1c, 88, 82, false),
    e(0x438e, 89, 83, false),
    e(0x3bdd, 90, 84, false),
    e(0x34ee, 91, 85, false),
    e(0x2eae, 92, 86, false),
    e(0x299a, 93, 87, false),
    e(0x2516, 86, 71, false),
    e(0x5570, 88, 89, true),
    e(0x4ca9, 95, 90, false),
    e(0x44d9, 96, 91, false),
    e(0x3e22, 97, 92, false),
    e(0x3824, 99, 93, false),
    e(0x32b4, 99, 94, false),
    e(0x2e17, 93, 86, false),
    e(0x56a8, 95, 96, true),
    e(0x4f46, 101, 97, false),
    e(0x47e5, 102, 98, false),
    e(0x41cf, 103, 99, false),
    e(0x3c3d, 104, 100, false),
    e(0x375e, 99, 93, false),
    e(0x5231, 105, 102, false),
    e(0x4c0f, 106, 103, false),
    e(0x4639, 107, 104, false),
    e(0x415e, 103, 99, false),
    e(0x5627, 105, 106, true),
    e(0x50e7, 108, 107, false),
    e(0x4b85, 109, 103, false),
    e(0x5597, 110, 109, false),
    e(0x504f, 111, 107, false),
    e(0x5a10, 110, 111, true),
    e(0x5522, 112, 109, false),
    e(0x59eb, 112, 111, true),
    e(0x5a1d, 113, 113, false),
];

const MAX_DIM: usize = 65535;
const MAX_PIXELS: usize = 128 * 1024 * 1024;
const NUM_ARITH_TBLS: usize = 16;
const DC_STAT_BINS: usize = 64;
const AC_STAT_BINS: usize = 256;

/// Zigzag position -> natural (row-major) index.
const NATURAL_ORDER: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27,
    20, 13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58,
    59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

// Annex K.3 to K.6 standard Huffman tables (bits[1..=16], then values).
const BITS_DC_LUM: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const BITS_DC_CHR: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const VAL_DC: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const BITS_AC_LUM: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const VAL_AC_LUM: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];
const BITS_AC_CHR: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const VAL_AC_CHR: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

// ── Input reader and arithmetic decoder ──────────────────────────────────────

/// Table row packed for the decoder: Qe, then Next_Index_LPS with the
/// Switch_MPS flag in bit 7, then Next_Index_MPS (as libjpeg packs it).
#[derive(Clone, Copy)]
struct Packed {
    qe: i64,
    nl: u8,
    nm: u8,
}

fn pack_table(table: &[QeEntry; 114]) -> Result<[Packed; 114], String> {
    let mut out = [Packed { qe: 0, nl: 0, nm: 0 }; 114];
    for (o, t) in out.iter_mut().zip(table) {
        if t.next_lps > 113 || t.next_mps > 113 {
            return Err("probability table index out of range".into());
        }
        *o = Packed {
            qe: i64::from(t.qe),
            nl: t.next_lps | (u8::from(t.switch_mps) << 7),
            nm: t.next_mps,
        };
    }
    Ok(out)
}

struct ArithDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    /// Marker found inside entropy data (or end of input, as EOI); while
    /// non-zero the decoder is fed zero bytes.
    unread_marker: u8,
    c: i64,
    a: i64,
    ct: i32,
    tab: [Packed; 114],
}

impl<'a> ArithDecoder<'a> {
    fn new(data: &'a [u8], pos: usize, tab: [Packed; 114]) -> Self {
        ArithDecoder { data, pos, unread_marker: 0, c: 0, a: 0, ct: -16, tab }
    }

    fn byte(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    /// Next data byte for the C register (jdarith.c `arith_decode` input
    /// part). End of input behaves like an EOI marker.
    fn next_data(&mut self) -> i64 {
        if self.unread_marker != 0 {
            return 0;
        }
        let Some(mut b) = self.byte() else {
            self.unread_marker = 0xD9;
            return 0;
        };
        if b != 0xFF {
            return i64::from(b);
        }
        loop {
            match self.byte() {
                None => {
                    self.unread_marker = 0xD9;
                    return 0;
                }
                Some(x) => {
                    b = x;
                    if x != 0xFF {
                        break;
                    }
                }
            }
        }
        if b == 0 {
            0xFF
        } else {
            // A marker inside the segment is legal; zeros follow until the
            // scan is done.
            self.unread_marker = b;
            0
        }
    }

    /// Decode one binary decision with the statistics bin `st`.
    fn decode(&mut self, st: &mut u8) -> u32 {
        while self.a < 0x8000 {
            self.ct -= 1;
            if self.ct < 0 {
                let data = self.next_data();
                self.c = (self.c << 8) | data;
                self.ct += 8;
                if self.ct < 0 {
                    // Still filling the initial two bytes.
                    self.ct += 1;
                    if self.ct == 0 {
                        self.a = 0x8000;
                    }
                }
            }
            self.a <<= 1;
        }

        let mut sv = *st;
        let p = self.tab[usize::from(sv & 0x7F)];
        let (qe, nl, nm) = (p.qe, p.nl, p.nm);

        let mut temp = self.a - qe;
        self.a = temp;
        temp <<= self.ct;
        if self.c >= temp {
            self.c -= temp;
            if self.a < qe {
                self.a = qe;
                *st = (sv & 0x80) ^ nm;
            } else {
                self.a = qe;
                *st = (sv & 0x80) ^ nl;
                sv ^= 0x80;
            }
        } else if self.a < 0x8000 {
            if self.a < qe {
                *st = (sv & 0x80) ^ nl;
                sv ^= 0x80;
            } else {
                *st = (sv & 0x80) ^ nm;
            }
        }
        u32::from(sv >> 7)
    }

    /// Skip to the next marker in the data (`next_marker`), leaving it in
    /// `unread_marker`. End of input counts as EOI.
    fn find_marker(&mut self) {
        loop {
            match self.byte() {
                None => {
                    self.unread_marker = 0xD9;
                    return;
                }
                Some(0xFF) => loop {
                    match self.byte() {
                        None => {
                            self.unread_marker = 0xD9;
                            return;
                        }
                        Some(0xFF) => continue,
                        Some(0) => break,
                        Some(m) => {
                            self.unread_marker = m;
                            return;
                        }
                    }
                },
                Some(_) => {}
            }
        }
    }
}

// ── Frame and scan parsing ───────────────────────────────────────────────────

struct Comp {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
}

struct Frame {
    width: usize,
    height: usize,
    comps: Vec<Comp>,
    hmax: usize,
    vmax: usize,
    mcus_x: usize,
    mcus_y: usize,
    /// Allocated block grid per component (padded to whole MCUs).
    grid_w: Vec<usize>,
    grid_h: Vec<usize>,
    coefs: Vec<Vec<i16>>,
}

fn ceil_div(a: usize, b: usize) -> usize {
    a.div_ceil(b)
}

fn be16(d: &[u8], p: usize) -> Result<usize, String> {
    match d.get(p..p + 2) {
        Some(s) => Ok(usize::from(s[0]) << 8 | usize::from(s[1])),
        None => Err("truncated JPEG header".into()),
    }
}

/// Payload of the length-prefixed segment at `pos` (after the marker).
fn segment(d: &[u8], pos: usize) -> Result<&[u8], String> {
    let len = be16(d, pos)?;
    if len < 2 {
        return Err("bad marker length".into());
    }
    d.get(pos + 2..pos + len).ok_or_else(|| "truncated JPEG segment".to_string())
}

fn parse_sof(seg: &[u8]) -> Result<Frame, String> {
    if seg.len() < 6 {
        return Err("short SOF".into());
    }
    if seg[0] != 8 {
        return Err("only 8-bit precision supported".into());
    }
    let height = usize::from(seg[1]) << 8 | usize::from(seg[2]);
    let width = usize::from(seg[3]) << 8 | usize::from(seg[4]);
    let nf = usize::from(seg[5]);
    if width == 0 || height == 0 || width > MAX_DIM || height > MAX_DIM {
        return Err("bad image dimensions".into());
    }
    if width * height > MAX_PIXELS {
        return Err("image too large".into());
    }
    if !(1..=4).contains(&nf) || seg.len() < 6 + 3 * nf {
        return Err("bad component count".into());
    }
    let mut comps = Vec::new();
    for i in 0..nf {
        let s = &seg[6 + 3 * i..9 + 3 * i];
        let (mut h, mut v) = (usize::from(s[1] >> 4), usize::from(s[1] & 15));
        if !(1..=4).contains(&h) || !(1..=4).contains(&v) {
            return Err("bad sampling factors".into());
        }
        if nf == 1 {
            // A lone component is never subsampled.
            h = 1;
            v = 1;
        }
        if s[2] > 3 {
            return Err("bad quantization table selector".into());
        }
        if comps.iter().any(|c: &Comp| c.id == s[0]) {
            return Err("duplicate component id".into());
        }
        comps.push(Comp { id: s[0], h, v, tq: usize::from(s[2]) });
    }
    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
    let (mcus_x, mcus_y) = if nf == 1 {
        (ceil_div(width, 8), ceil_div(height, 8))
    } else {
        (ceil_div(width, 8 * hmax), ceil_div(height, 8 * vmax))
    };
    let grid_w: Vec<usize> = comps.iter().map(|c| mcus_x * c.h).collect();
    let grid_h: Vec<usize> = comps.iter().map(|c| mcus_y * c.v).collect();
    let mut coefs = Vec::new();
    for i in 0..nf {
        coefs.push(vec![0i16; grid_w[i] * grid_h[i] * 64]);
    }
    Ok(Frame { width, height, comps, hmax, vmax, mcus_x, mcus_y, grid_w, grid_h, coefs })
}

struct Conditioning {
    dc_l: [u8; NUM_ARITH_TBLS],
    dc_u: [u8; NUM_ARITH_TBLS],
    ac_k: [u8; NUM_ARITH_TBLS],
}

struct ScanComp {
    /// Index into `Frame::comps`.
    idx: usize,
    dc_tbl: usize,
    ac_tbl: usize,
}

/// Entropy-decode one scan into `frame.coefs`. Returns the position where
/// marker parsing resumes and any marker already consumed.
fn decode_scan(
    frame: &mut Frame,
    sc: &[ScanComp],
    cond: &Conditioning,
    restart_interval: usize,
    data: &[u8],
    pos: usize,
    tab: [Packed; 114],
) -> (usize, u8) {
    let mut dec = ArithDecoder::new(data, pos, tab);
    let mut dc_stats = [[0u8; DC_STAT_BINS]; NUM_ARITH_TBLS];
    let mut ac_stats = [[0u8; AC_STAT_BINS]; NUM_ARITH_TBLS];
    let mut fixed_bin = 113u8;
    let mut last_dc = [0i32; 4];
    let mut dc_ctx = [0usize; 4];

    // MCU geometry: (blocks across, blocks down) of the MCU grid.
    let interleaved = sc.len() > 1;
    let (mcu_cols, mcu_rows) = if interleaved {
        (frame.mcus_x, frame.mcus_y)
    } else {
        let c = &frame.comps[sc[0].idx];
        (
            ceil_div(ceil_div(frame.width * c.h, frame.hmax), 8),
            ceil_div(ceil_div(frame.height * c.v, frame.vmax), 8),
        )
    };
    let total = mcu_cols * mcu_rows;
    let mut restarts_to_go = restart_interval;

    for mcu in 0..total {
        if restart_interval != 0 {
            if restarts_to_go == 0 {
                // process_restart
                if dec.unread_marker == 0 {
                    dec.find_marker();
                }
                if (0xD0..=0xD7).contains(&dec.unread_marker) {
                    dec.unread_marker = 0;
                }
                dc_stats = [[0; DC_STAT_BINS]; NUM_ARITH_TBLS];
                ac_stats = [[0; AC_STAT_BINS]; NUM_ARITH_TBLS];
                last_dc = [0; 4];
                dc_ctx = [0; 4];
                dec.c = 0;
                dec.a = 0;
                dec.ct = -16;
                restarts_to_go = restart_interval;
            }
            restarts_to_go -= 1;
        }
        if dec.ct == -1 {
            continue; // error state: do nothing until the next restart
        }
        let (mx, my) = (mcu % mcu_cols, mcu / mcu_cols);

        'blocks: for (ci, s) in sc.iter().enumerate() {
            let comp = &frame.comps[s.idx];
            let (bh, bv) = if interleaved { (comp.h, comp.v) } else { (1, 1) };
            for by in 0..bv {
                for bx in 0..bh {
                    let (col, row) = if interleaved {
                        (mx * comp.h + bx, my * comp.v + by)
                    } else {
                        (mx, my)
                    };
                    let off = (row * frame.grid_w[s.idx] + col) * 64;
                    let block = &mut frame.coefs[s.idx][off..off + 64];
                    if !decode_block(
                        &mut dec,
                        block,
                        &mut dc_stats[s.dc_tbl],
                        &mut ac_stats[s.ac_tbl],
                        &mut fixed_bin,
                        &mut last_dc[ci],
                        &mut dc_ctx[ci],
                        (cond.dc_l[s.dc_tbl], cond.dc_u[s.dc_tbl], cond.ac_k[s.ac_tbl]),
                    ) {
                        break 'blocks;
                    }
                }
            }
        }
    }
    (dec.pos, dec.unread_marker)
}

/// One block of `decode_mcu` (sequential). Returns false when the stream
/// is bad and the decoder entered the error state.
#[allow(clippy::too_many_arguments)]
fn decode_block(
    dec: &mut ArithDecoder,
    block: &mut [i16],
    dc_stats: &mut [u8; DC_STAT_BINS],
    ac_stats: &mut [u8; AC_STAT_BINS],
    fixed_bin: &mut u8,
    last_dc: &mut i32,
    dc_ctx: &mut usize,
    (dc_l, dc_u, ac_k): (u8, u8, u8),
) -> bool {
    // DC coefficient (F.2.4.1).
    let mut st = *dc_ctx;
    if dec.decode(&mut dc_stats[st]) == 0 {
        *dc_ctx = 0;
    } else {
        let sign = dec.decode(&mut dc_stats[st + 1]) as usize;
        st += 2 + sign;
        let mut m: i32 = dec.decode(&mut dc_stats[st]) as i32;
        if m != 0 {
            st = 20;
            while dec.decode(&mut dc_stats[st]) != 0 {
                m <<= 1;
                if m == 0x8000 {
                    dec.ct = -1;
                    return false;
                }
                st += 1;
            }
        }
        *dc_ctx = if m < ((1i32 << dc_l) >> 1) {
            0
        } else if m > ((1i32 << dc_u) >> 1) {
            12 + sign * 4
        } else {
            4 + sign * 4
        };
        let mut v = m;
        st += 14;
        loop {
            m >>= 1;
            if m == 0 {
                break;
            }
            if dec.decode(&mut dc_stats[st]) != 0 {
                v |= m;
            }
        }
        v += 1;
        if sign != 0 {
            v = -v;
        }
        *last_dc = (*last_dc + v) & 0xffff;
    }
    block[0] = *last_dc as i16;

    // AC coefficients (F.2.4.2).
    let mut k = 1usize;
    while k <= 63 {
        let mut st = 3 * (k - 1);
        if dec.decode(&mut ac_stats[st]) != 0 {
            break; // EOB
        }
        while dec.decode(&mut ac_stats[st + 1]) == 0 {
            st += 3;
            k += 1;
            if k > 63 {
                dec.ct = -1;
                return false;
            }
        }
        let sign = dec.decode(fixed_bin);
        st += 2;
        let mut m: i32 = dec.decode(&mut ac_stats[st]) as i32;
        if m != 0 && dec.decode(&mut ac_stats[st]) != 0 {
            m <<= 1;
            st = if k <= usize::from(ac_k) { 189 } else { 217 };
            while dec.decode(&mut ac_stats[st]) != 0 {
                m <<= 1;
                if m == 0x8000 {
                    dec.ct = -1;
                    return false;
                }
                st += 1;
            }
        }
        let mut v = m;
        st += 14;
        loop {
            m >>= 1;
            if m == 0 {
                break;
            }
            if dec.decode(&mut ac_stats[st]) != 0 {
                v |= m;
            }
        }
        v += 1;
        if sign != 0 {
            v = -v;
        }
        block[NATURAL_ORDER[k]] = v as i16;
        k += 1;
    }
    true
}

type QuantTables = [Option<[u16; 64]>; 4];

/// Parse the whole stream into coefficients and quantization tables.
fn parse(jpeg: &[u8], table: &[QeEntry; 114]) -> Result<(Frame, QuantTables), String> {
    let tab = pack_table(table)?;
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return Err("not a JPEG".into());
    }
    let mut pos = 2usize;
    let mut pending: u8 = 0; // marker already consumed by a scan
    let mut frame: Option<Frame> = None;
    let mut qt: QuantTables = [None; 4];
    let mut cond = Conditioning {
        dc_l: [0; NUM_ARITH_TBLS],
        dc_u: [1; NUM_ARITH_TBLS],
        ac_k: [5; NUM_ARITH_TBLS],
    };
    let mut restart_interval = 0usize;
    let mut scans = 0usize;

    loop {
        let marker = if pending != 0 {
            std::mem::take(&mut pending)
        } else {
            // Find the next marker; end of data counts as EOI.
            let mut m = 0xD9;
            'find: while pos < jpeg.len() {
                if jpeg[pos] == 0xFF {
                    while pos < jpeg.len() && jpeg[pos] == 0xFF {
                        pos += 1;
                    }
                    if pos < jpeg.len() {
                        let b = jpeg[pos];
                        pos += 1;
                        if b != 0 {
                            m = b;
                            break 'find;
                        }
                    }
                } else {
                    pos += 1;
                }
            }
            m
        };
        match marker {
            0xD9 => break,
            0x01 | 0xD0..=0xD8 => {}
            0xC9 => {
                if frame.is_some() {
                    return Err("multiple frames".into());
                }
                let seg = segment(jpeg, pos)?;
                frame = Some(parse_sof(seg)?);
                pos += seg.len() + 2;
            }
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xCA..=0xCB | 0xCD..=0xCF => {
                return Err(format!("unsupported frame type SOF{}", marker - 0xC0));
            }
            0xCC => {
                let seg = segment(jpeg, pos)?;
                for pair in seg.as_chunks::<2>().0 {
                    let (tc, tb) = (pair[0] >> 4, usize::from(pair[0] & 15));
                    match tc {
                        0 => {
                            cond.dc_l[tb] = pair[1] & 15;
                            cond.dc_u[tb] = pair[1] >> 4;
                            if cond.dc_l[tb] > cond.dc_u[tb] {
                                return Err("bad DAC conditioning".into());
                            }
                        }
                        1 => {
                            if !(1..=63).contains(&pair[1]) {
                                return Err("bad DAC conditioning".into());
                            }
                            cond.ac_k[tb] = pair[1];
                        }
                        _ => return Err("bad DAC class".into()),
                    }
                }
                pos += seg.len() + 2;
            }
            0xDB => {
                let seg = segment(jpeg, pos)?;
                let mut p = 0;
                while p < seg.len() {
                    let (pq, tq) = (seg[p] >> 4, usize::from(seg[p] & 15));
                    p += 1;
                    if tq > 3 || pq > 1 {
                        return Err("bad DQT".into());
                    }
                    let n = if pq == 0 { 64 } else { 128 };
                    let body = seg.get(p..p + n).ok_or("truncated DQT")?;
                    let mut t = [0u16; 64];
                    for (i, v) in t.iter_mut().enumerate() {
                        *v = if pq == 0 {
                            u16::from(body[i])
                        } else {
                            u16::from(body[2 * i]) << 8 | u16::from(body[2 * i + 1])
                        };
                    }
                    qt[tq] = Some(t);
                    p += n;
                }
                pos += seg.len() + 2;
            }
            0xDD => {
                let seg = segment(jpeg, pos)?;
                if seg.len() < 2 {
                    return Err("bad DRI".into());
                }
                restart_interval = usize::from(seg[0]) << 8 | usize::from(seg[1]);
                pos += seg.len() + 2;
            }
            0xDA => {
                let seg = segment(jpeg, pos)?;
                let f = frame.as_mut().ok_or("SOS before SOF")?;
                let ns = usize::from(*seg.first().ok_or("short SOS")?);
                if !(1..=4).contains(&ns) || ns > f.comps.len() || seg.len() < 1 + 2 * ns + 3 {
                    return Err("bad SOS".into());
                }
                let mut sc: Vec<ScanComp> = Vec::new();
                for i in 0..ns {
                    let id = seg[1 + 2 * i];
                    let idx =
                        f.comps.iter().position(|c| c.id == id).ok_or("unknown scan component")?;
                    if sc.iter().any(|s| s.idx == idx) {
                        return Err("duplicate scan component".into());
                    }
                    let t = seg[2 + 2 * i];
                    sc.push(ScanComp {
                        idx,
                        dc_tbl: usize::from(t >> 4),
                        ac_tbl: usize::from(t & 15),
                    });
                }
                if ns > 1 {
                    let blocks: usize = sc.iter().map(|s| f.comps[s.idx].h * f.comps[s.idx].v).sum();
                    if blocks > 10 {
                        return Err("too many blocks per MCU".into());
                    }
                }
                pos += seg.len() + 2;
                let (np, pm) = decode_scan(f, &sc, &cond, restart_interval, jpeg, pos, tab);
                pos = np;
                pending = pm;
                scans += 1;
            }
            _ => {
                // APPn, COM, DHT, and anything else length-prefixed.
                let seg = segment(jpeg, pos)?;
                pos += seg.len() + 2;
            }
        }
    }
    let frame = frame.ok_or("no frame found")?;
    if scans == 0 {
        return Err("no scan found".into());
    }
    Ok((frame, qt))
}

// ── Huffman encoder ──────────────────────────────────────────────────────────

struct HuffTable {
    code: [u16; 256],
    size: [u8; 256],
}

impl HuffTable {
    fn build(bits: &[u8; 16], vals: &[u8]) -> Self {
        let mut t = HuffTable { code: [0; 256], size: [0; 256] };
        let (mut code, mut k) = (0u32, 0usize);
        for (len, &n) in bits.iter().enumerate() {
            for _ in 0..n {
                let sym = usize::from(vals[k]);
                t.code[sym] = code as u16;
                t.size[sym] = (len + 1) as u8;
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        t
    }
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    nbits: u32,
}

impl BitWriter {
    fn put(&mut self, value: u32, len: u32) {
        if len == 0 {
            return;
        }
        self.acc = (self.acc << len) | (value & ((1 << len) - 1));
        self.nbits += len;
        while self.nbits >= 8 {
            let b = (self.acc >> (self.nbits - 8)) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0);
            }
            self.nbits -= 8;
        }
        self.acc &= (1 << self.nbits) - 1;
    }

    fn finish(&mut self) {
        if self.nbits > 0 {
            let pad = 8 - self.nbits;
            self.put((1 << pad) - 1, pad);
        }
    }
}

fn category(v: i32) -> u32 {
    32 - v.unsigned_abs().leading_zeros()
}

fn put_sym(w: &mut BitWriter, t: &HuffTable, sym: usize) {
    w.put(u32::from(t.code[sym]), u32::from(t.size[sym]));
}

fn put_value(w: &mut BitWriter, v: i32, cat: u32) {
    let bits = if v < 0 { v - 1 } else { v };
    w.put(bits as u32, cat);
}

fn encode_block(
    w: &mut BitWriter,
    blk: &[i32; 64],
    pred: &mut i32,
    dc: &HuffTable,
    ac: &HuffTable,
) -> Result<(), String> {
    let diff = blk[0] - *pred;
    *pred = blk[0];
    let cat = category(diff);
    if cat > 11 {
        return Err("DC difference too large for baseline".into());
    }
    put_sym(w, dc, cat as usize);
    put_value(w, diff, cat);

    let mut run = 0usize;
    for &nat in &NATURAL_ORDER[1..] {
        let v = blk[nat];
        if v == 0 {
            run += 1;
            continue;
        }
        while run > 15 {
            put_sym(w, ac, 0xF0);
            run -= 16;
        }
        let cat = category(v);
        if cat > 10 {
            return Err("AC coefficient too large for baseline".into());
        }
        put_sym(w, ac, (run << 4) | cat as usize);
        put_value(w, v, cat);
        run = 0;
    }
    if run > 0 {
        put_sym(w, ac, 0x00);
    }
    Ok(())
}

fn push_segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(payload);
}

fn push_dht(out: &mut Vec<u8>, class_id: u8, bits: &[u8; 16], vals: &[u8]) {
    let mut p = vec![class_id];
    p.extend_from_slice(bits);
    p.extend_from_slice(vals);
    push_segment(out, 0xC4, &p);
}

/// Transcode `jpeg` (SOI..EOI, standard marker codes) to a baseline JPEG.
///
/// `table` is the arithmetic coder's probability-estimation table;
/// [`T81_TABLE`] for ordinary files. With `flip_vertical` the picture is
/// mirrored top to bottom in the DCT domain, as `jpegtran -flip vertical
/// -trim` does: a partial iMCU row at the bottom is dropped first.
pub fn arith_to_baseline(
    jpeg: &[u8],
    table: &[QeEntry; 114],
    flip_vertical: bool,
) -> Result<Vec<u8>, String> {
    let (frame, qt) = parse(jpeg, table)?;
    let nf = frame.comps.len();

    // Output geometry: block rows per component and the (possibly trimmed)
    // image height.
    let (out_height, mcu_rows) = if flip_vertical {
        let imcu_h = if nf == 1 { 8 } else { 8 * frame.vmax };
        let rows = frame.height / imcu_h;
        if rows == 0 {
            return Err("image shorter than one iMCU row".into());
        }
        (rows * imcu_h, rows)
    } else {
        (frame.height, frame.mcus_y)
    };

    let mut out = Vec::new();
    out.extend_from_slice(&[0xFF, 0xD8]);
    push_segment(&mut out, 0xE0, &[b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0]);

    let mut written = [false; 4];
    for c in &frame.comps {
        if written[c.tq] {
            continue;
        }
        written[c.tq] = true;
        let t = qt[c.tq].as_ref().ok_or("missing quantization table")?;
        if t.iter().any(|&v| v > 255) {
            return Err("16-bit quantization values not representable in baseline".into());
        }
        let mut p = vec![c.tq as u8];
        p.extend(t.iter().map(|&v| v as u8));
        push_segment(&mut out, 0xDB, &p);
    }

    let mut sof = vec![8u8];
    sof.extend_from_slice(&(out_height as u16).to_be_bytes());
    sof.extend_from_slice(&(frame.width as u16).to_be_bytes());
    sof.push(nf as u8);
    for c in &frame.comps {
        sof.extend_from_slice(&[c.id, (c.h << 4 | c.v) as u8, c.tq as u8]);
    }
    push_segment(&mut out, 0xC0, &sof);

    push_dht(&mut out, 0x00, &BITS_DC_LUM, &VAL_DC);
    push_dht(&mut out, 0x10, &BITS_AC_LUM, &VAL_AC_LUM);
    if nf > 1 {
        push_dht(&mut out, 0x01, &BITS_DC_CHR, &VAL_DC);
        push_dht(&mut out, 0x11, &BITS_AC_CHR, &VAL_AC_CHR);
    }

    let mut sos = vec![nf as u8];
    for (i, c) in frame.comps.iter().enumerate() {
        let t = u8::from(i > 0);
        sos.extend_from_slice(&[c.id, t << 4 | t]);
    }
    sos.extend_from_slice(&[0, 63, 0]);
    push_segment(&mut out, 0xDA, &sos);

    let dc_t = [
        HuffTable::build(&BITS_DC_LUM, &VAL_DC),
        HuffTable::build(&BITS_DC_CHR, &VAL_DC),
    ];
    let ac_t = [
        HuffTable::build(&BITS_AC_LUM, &VAL_AC_LUM),
        HuffTable::build(&BITS_AC_CHR, &VAL_AC_CHR),
    ];

    // Fetch output block (col, row) of component `ci` as i32, flipping if asked.
    let fetch = |ci: usize, col: usize, row: usize| -> [i32; 64] {
        let rows = mcu_rows * frame.comps[ci].v;
        let (src_row, flip) = if flip_vertical { (rows - 1 - row, true) } else { (row, false) };
        let off = (src_row * frame.grid_w[ci] + col) * 64;
        let src = &frame.coefs[ci][off..off + 64];
        let mut b = [0i32; 64];
        for (i, &v) in src.iter().enumerate() {
            b[i] = if flip && (i / 8) % 2 == 1 { -i32::from(v) } else { i32::from(v) };
        }
        b
    };

    let mut w = BitWriter { out, acc: 0, nbits: 0 };
    let mut pred = [0i32; 4];
    if nf == 1 {
        let (cols, rows) = (frame.grid_w[0], if flip_vertical { mcu_rows } else { frame.grid_h[0] });
        for row in 0..rows {
            for col in 0..cols {
                encode_block(&mut w, &fetch(0, col, row), &mut pred[0], &dc_t[0], &ac_t[0])?;
            }
        }
    } else {
        for my in 0..mcu_rows {
            for mx in 0..frame.mcus_x {
                for (ci, c) in frame.comps.iter().enumerate() {
                    let t = usize::from(ci > 0);
                    for by in 0..c.v {
                        for bx in 0..c.h {
                            let blk = fetch(ci, mx * c.h + bx, my * c.v + by);
                            encode_block(&mut w, &blk, &mut pred[ci], &dc_t[t], &ac_t[t])?;
                        }
                    }
                }
            }
        }
    }
    w.finish();
    let mut out = w.out;
    out.extend_from_slice(&[0xFF, 0xD9]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::path::Path;
    #[cfg(unix)]
    use std::process::Command;

    #[cfg(unix)]
    fn have_tools() -> bool {
        let ok = Path::new("/usr/bin/cjpeg").exists() && Path::new("/usr/bin/djpeg").exists();
        if !ok {
            eprintln!("sfw_arith test skipped: /usr/bin/cjpeg or djpeg missing");
        }
        ok
    }

    /// Gradient plus LCG noise, binary PPM.
    #[cfg(unix)]
    fn synth_ppm(w: usize, h: usize) -> Vec<u8> {
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        let mut s: u32 = 12345;
        for y in 0..h {
            for x in 0..w {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                let n = (s >> 24) as usize % 24;
                out.push(((x * 255 / w) + n).min(255) as u8);
                out.push(((y * 255 / h) + n / 2).min(255) as u8);
                out.push((((x + y) * 255 / (w + h)) + n).min(255) as u8);
            }
        }
        out
    }

    #[cfg(unix)]
    fn run(cmd: &str, args: &[&str]) -> bool {
        Command::new(cmd).args(args).status().map(|s| s.success()).unwrap_or(false)
    }

    /// Decode with djpeg to a PNM file's bytes.
    #[cfg(unix)]
    fn djpeg(dir: &Path, jpeg: &[u8], name: &str) -> Vec<u8> {
        let src = dir.join(format!("{name}.jpg"));
        let dst = dir.join(format!("{name}.pnm"));
        std::fs::write(&src, jpeg).unwrap();
        assert!(run("/usr/bin/djpeg", &["-outfile", dst.to_str().unwrap(), src.to_str().unwrap()]));
        std::fs::read(dst).unwrap()
    }

    /// Make an arithmetic JPEG with cjpeg; None if cjpeg refused the options.
    #[cfg(unix)]
    fn make_arith(dir: &Path, w: usize, h: usize, extra: &[&str]) -> Option<Vec<u8>> {
        let ppm = dir.join("in.ppm");
        let jpg = dir.join("arith.jpg");
        std::fs::write(&ppm, synth_ppm(w, h)).unwrap();
        let mut args = vec!["-arithmetic", "-quality", "85"];
        args.extend_from_slice(extra);
        args.extend_from_slice(&["-outfile", jpg.to_str().unwrap(), ppm.to_str().unwrap()]);
        if !run("/usr/bin/cjpeg", &args) {
            return None;
        }
        Some(std::fs::read(jpg).unwrap())
    }

    #[cfg(unix)]
    fn check_roundtrip(w: usize, h: usize, extra: &[&str]) {
        if !have_tools() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let arith = make_arith(dir.path(), w, h, extra).expect("cjpeg failed");
        let base = arith_to_baseline(&arith, &T81_TABLE, false).unwrap();
        assert_eq!(&base[..2], &[0xFF, 0xD8]);
        let a = djpeg(dir.path(), &arith, "a");
        let b = djpeg(dir.path(), &base, "b");
        let first = a.iter().zip(&b).position(|(x, y)| x != y);
        assert!(a == b, "pixels differ for {w}x{h} {extra:?}: first at {first:?}");
    }

    #[test]
    fn t81_table_shape() {
        assert_eq!(T81_TABLE[0].qe, 0x5a1d);
        assert!(T81_TABLE[0].switch_mps);
        assert_eq!(T81_TABLE[1].qe, 0x2586);
        assert_eq!(T81_TABLE[1].next_lps, 14);
        assert_eq!(T81_TABLE[113].qe, 0x5a1d);
        assert_eq!(T81_TABLE[113].next_mps, 113);
    }

    #[cfg(unix)]
    #[test]
    fn roundtrip_420() {
        check_roundtrip(100, 75, &[]);
    }

    #[cfg(unix)]
    #[test]
    fn roundtrip_444() {
        check_roundtrip(100, 75, &["-sample", "1x1"]);
    }

    #[cfg(unix)]
    #[test]
    fn roundtrip_other_sampling() {
        check_roundtrip(67, 45, &["-sample", "2x1"]);
        check_roundtrip(67, 45, &["-sample", "1x2"]);
    }

    #[cfg(unix)]
    #[test]
    fn roundtrip_gray() {
        check_roundtrip(100, 75, &["-grayscale"]);
    }

    #[cfg(unix)]
    #[test]
    fn roundtrip_restart() {
        check_roundtrip(100, 75, &["-restart", "1"]);
        check_roundtrip(100, 75, &["-restart", "3B"]);
    }

    #[cfg(unix)]
    #[test]
    fn roundtrip_large() {
        check_roundtrip(512, 768, &[]);
    }

    #[cfg(unix)]
    #[test]
    fn roundtrip_non_interleaved() {
        if !have_tools() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let scans = dir.path().join("scans.txt");
        std::fs::write(&scans, "0: 0 63 0 0;\n1: 0 63 0 0;\n2: 0 63 0 0;\n").unwrap();
        let Some(arith) =
            make_arith(dir.path(), 100, 75, &["-scans", scans.to_str().unwrap()])
        else {
            eprintln!("sfw_arith non-interleaved test skipped: cjpeg rejected the scan script");
            return;
        };
        // Confirm it really is three scans.
        let sos = arith.windows(2).filter(|w| w == &[0xFF, 0xDA]).count();
        assert!(sos >= 3, "expected multiple scans, got {sos}");
        let base = arith_to_baseline(&arith, &T81_TABLE, false).unwrap();
        assert!(djpeg(dir.path(), &arith, "a") == djpeg(dir.path(), &base, "b"));
    }

    /// (width, height, pixel bytes) of a P5/P6 file.
    #[cfg(unix)]
    fn parse_pnm(d: &[u8]) -> (usize, usize, &[u8]) {
        let mut tok = Vec::new();
        let mut pos = 0;
        while tok.len() < 4 {
            while d[pos].is_ascii_whitespace() {
                pos += 1;
            }
            let s = pos;
            while !d[pos].is_ascii_whitespace() {
                pos += 1;
            }
            tok.push(String::from_utf8_lossy(&d[s..pos]).to_string());
        }
        (tok[1].parse().unwrap(), tok[2].parse().unwrap(), &d[pos + 1..])
    }

    #[cfg(unix)]
    #[test]
    fn flip_vertical_matches_flipped_pixels() {
        if !have_tools() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for extra in [&[][..], &["-sample", "1x1"][..], &["-grayscale"][..]] {
            let arith = make_arith(dir.path(), 512, 768, extra).unwrap();
            let flipped = arith_to_baseline(&arith, &T81_TABLE, true).unwrap();
            let a = djpeg(dir.path(), &arith, "a");
            let b = djpeg(dir.path(), &flipped, "b");
            let (w, h, pa) = parse_pnm(&a);
            let (w2, h2, pb) = parse_pnm(&b);
            assert_eq!((w, h), (w2, h2));
            let row = pa.len() / h;
            for y in 0..h {
                assert!(
                    pa[y * row..(y + 1) * row] == pb[(h - 1 - y) * row..(h - y) * row],
                    "row {y} differs {extra:?}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn flip_trims_partial_imcu_row() {
        if !have_tools() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let arith = make_arith(dir.path(), 100, 75, &[]).unwrap();
        let flipped = arith_to_baseline(&arith, &T81_TABLE, true).unwrap();
        let b = djpeg(dir.path(), &flipped, "b");
        let (w, h, _) = parse_pnm(&b);
        assert_eq!((w, h), (100, 64));
    }

    #[test]
    fn malformed_input_never_panics() {
        // Garbage and trivial inputs.
        for d in [&b""[..], &b"\xFF\xD8"[..], &b"\xFF\xD8\xFF\xD9"[..], &b"not a jpeg at all"[..]] {
            assert!(arith_to_baseline(d, &T81_TABLE, false).is_err());
        }
        let mut s: u32 = 99;
        for len in [64usize, 500, 4000] {
            let mut d = vec![0xFF, 0xD8];
            for _ in 0..len {
                s = s.wrapping_mul(1664525).wrapping_add(1013904223);
                d.push((s >> 24) as u8);
            }
            let _ = arith_to_baseline(&d, &T81_TABLE, false);
            let _ = arith_to_baseline(&d, &T81_TABLE, true);
        }
    }

    #[cfg(unix)]
    #[test]
    fn damaged_real_streams_never_panic() {
        if !have_tools() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let arith = make_arith(dir.path(), 100, 75, &[]).unwrap();
        // Every truncation point either errors or produces output.
        for cut in (2..arith.len()).step_by(7) {
            let _ = arith_to_baseline(&arith[..cut], &T81_TABLE, false);
        }
        // A truncated scan still yields an image.
        let half = arith_to_baseline(&arith[..arith.len() * 3 / 4], &T81_TABLE, false);
        assert!(half.is_ok());
        // Bit flips in the entropy data.
        for i in (arith.len() / 2..arith.len()).step_by(11) {
            let mut d = arith.clone();
            d[i] ^= 0x5A;
            let _ = arith_to_baseline(&d, &T81_TABLE, false);
        }
        // SOF2 (progressive) is rejected.
        let mut d = arith.clone();
        let p = d.windows(2).position(|w| w == [0xFF, 0xC9]).unwrap();
        d[p + 1] = 0xC2;
        assert!(arith_to_baseline(&d, &T81_TABLE, false).is_err());
    }
}
