//! Contact-sheet export: a plain grid of thumbnails composited onto one or
//! more white sheets, with an optional filename or caption under each cell.
//! Photos are rendered with `render_edited` at cell size, so edits show and
//! no original is decoded at full resolution.

use std::path::Path;

use image::imageops::{self, FilterType};
use image::{DynamicImage, Rgb, RgbImage};
use imageproc::drawing::{draw_text_mut, text_size};
use serde::{Deserialize, Serialize};

use crate::edits::{self, render_edited};
use crate::export::{self, ExportSource};

/// JPEG quality for the sheets themselves.
const SHEET_JPEG_QUALITY: u8 = 90;
/// Smallest usable cell edge, px.
const MIN_CELL: u32 = 32;
const LABEL_COLOR: Rgb<u8> = Rgb([0x33, 0x33, 0x33]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LabelMode {
    None,
    Filename,
    Caption,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SheetOptions {
    pub width: u32,
    pub height: u32,
    pub columns: u32,
    pub margin: u32,
    pub label: LabelMode,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct SheetReport {
    pub sheets: usize,
    pub cells: usize,
    /// Sources that could not be read or rendered (their cell is left empty).
    pub failed: usize,
    /// Filled in by the caller for album members with no indexed file.
    pub skipped_missing: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SheetLayout {
    /// Edge of the square each photo is fitted into.
    pub cell: u32,
    /// Label text height in px (0 = no labels).
    pub label_px: u32,
    /// Vertical space under each cell reserved for the label.
    pub band: u32,
    pub rows: u32,
    pub per_sheet: u32,
}

/// Validate `opts` and compute the grid.
pub fn layout(opts: &SheetOptions) -> Result<SheetLayout, String> {
    if !(1..=12).contains(&opts.columns) {
        return Err("columns must be between 1 and 12".into());
    }
    if !(200..=10000).contains(&opts.width) || !(200..=10000).contains(&opts.height) {
        return Err("sheet width and height must be between 200 and 10000 px".into());
    }
    if opts.margin > opts.width / 4 {
        return Err("margin is too large for the sheet width".into());
    }
    let used = opts.margin as u64 * (opts.columns as u64 + 1);
    let avail = (opts.width as u64).saturating_sub(used);
    let cell = (avail / opts.columns as u64) as u32;
    if cell < MIN_CELL {
        return Err(format!("cells would be smaller than {MIN_CELL} px; use fewer columns or a smaller margin"));
    }
    let (label_px, band) = if opts.label == LabelMode::None {
        (0, 0)
    } else {
        let lp = (cell / 12).clamp(10, 24);
        (lp, lp * 8 / 5)
    };
    // One row must fit whole: a sheet that cannot hold it would clip the
    // first row rather than lay it out.
    let rows = opts.height.saturating_sub(opts.margin) / (cell + band + opts.margin);
    if rows == 0 {
        return Err("sheet is too short for one row at this width and column count".into());
    }
    Ok(SheetLayout { cell, label_px, band, rows, per_sheet: opts.columns * rows })
}

/// Shorten `text` with a trailing ellipsis until it is at most `max_w` wide.
fn fit_label(text: &str, scale: ab_glyph::PxScale, font: &ab_glyph::FontRef<'_>, max_w: u32) -> String {
    if text_size(scale, font, text).0 <= max_w {
        return text.to_owned();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let candidate: String = chars.iter().collect::<String>() + "…";
        if text_size(scale, font, &candidate).0 <= max_w {
            return candidate;
        }
    }
    String::new()
}

fn label_text(source: &ExportSource, mode: LabelMode) -> String {
    let name = || source.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match mode {
        LabelMode::None => String::new(),
        LabelMode::Filename => name(),
        LabelMode::Caption => match source.caption.as_deref().map(str::trim) {
            Some(c) if !c.is_empty() => c.to_owned(),
            _ => name(),
        },
    }
}

/// Render the cell picture for one source, fitted inside `cell` x `cell`.
fn render_cell(source: &ExportSource, cell: u32) -> Result<RgbImage, String> {
    let name = source.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = crate::thumbnails::ext_of(&name).to_owned();
    // A video's cell is its poster frame, the same one the grid shows.
    let image = if crate::video::is_video_ext(&ext) {
        let duration = crate::video::probe(&source.path).ok().and_then(|p| p.duration_ms);
        crate::video::poster(&source.path, crate::video::poster_time_ms(duration), cell).map_err(|e| e.to_string())?
    } else {
        let bytes = std::fs::read(&source.path).map_err(|e| e.to_string())?;
        render_edited(&bytes, &ext, &source.edits, Some(cell)).map_err(|e| format!("{e:?}"))?.image
    };
    let rgb = image.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w == 0 || h == 0 {
        return Err("empty image".into());
    }
    let scale = (cell as f32 / w as f32).min(cell as f32 / h as f32);
    let nw = ((w as f32 * scale).round() as u32).clamp(1, cell);
    let nh = ((h as f32 * scale).round() as u32).clamp(1, cell);
    if (nw, nh) == (w, h) {
        Ok(rgb)
    } else {
        Ok(imageops::resize(&rgb, nw, nh, FilterType::Triangle))
    }
}

fn write_sheet(sheet: &RgbImage, dest_dir: &Path, n: usize) -> Result<(), String> {
    let bytes = export::encode_jpeg(&DynamicImage::ImageRgb8(sheet.clone()), SHEET_JPEG_QUALITY)?;
    let dest = export::unique_dest_path(dest_dir, &format!("contact-sheet-{n}.jpg"));
    std::fs::write(&dest, bytes).map_err(|e| format!("cannot write {}: {e}", dest.display()))
}

/// Lay `sources` out on sheets and write them to `dest_dir`, calling
/// `on_progress(done, total)` once up front and once per source. A source
/// that fails leaves its cell empty (still labelled) and counts `failed`.
pub fn render_sheets(
    sources: &[ExportSource],
    opts: &SheetOptions,
    dest_dir: &Path,
    mut on_progress: impl FnMut(usize, usize),
) -> SheetReport {
    let mut report = SheetReport::default();
    let total = sources.len();
    on_progress(0, total);
    let lay = match layout(opts) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[contact_sheet] {e}");
            report.failed = total;
            return report;
        }
    };
    let _ = std::fs::create_dir_all(dest_dir);
    let font = if lay.label_px > 0 { edits::font(false) } else { None };
    let scale = ab_glyph::PxScale::from(lay.label_px as f32);
    let per_sheet = lay.per_sheet as usize;

    for (sheet_idx, chunk) in sources.chunks(per_sheet.max(1)).enumerate() {
        let mut sheet = RgbImage::from_pixel(opts.width, opts.height, Rgb([255, 255, 255]));
        for (i, source) in chunk.iter().enumerate() {
            let col = i as u32 % opts.columns;
            let row = i as u32 / opts.columns;
            let x0 = opts.margin + col * (lay.cell + opts.margin);
            let y0 = opts.margin + row * (lay.cell + lay.band + opts.margin);
            match render_cell(source, lay.cell) {
                Ok(img) => {
                    let (w, h) = img.dimensions();
                    let x = x0 + (lay.cell - w) / 2;
                    let y = y0 + (lay.cell - h) / 2;
                    imageops::overlay(&mut sheet, &img, x as i64, y as i64);
                }
                Err(e) => {
                    eprintln!("[contact_sheet] cannot render {}: {e}", source.path.display());
                    report.failed += 1;
                }
            }
            if let Some(font) = &font {
                let text = fit_label(&label_text(source, opts.label), scale, font, lay.cell);
                if !text.is_empty() {
                    let (tw, th) = text_size(scale, font, &text);
                    let x = x0 as i32 + (lay.cell as i32 - tw as i32) / 2;
                    let y = (y0 + lay.cell) as i32 + (lay.band as i32 - th as i32) / 2;
                    draw_text_mut(&mut sheet, LABEL_COLOR, x, y, scale, font, &text);
                }
            }
            report.cells += 1;
            on_progress(sheet_idx * per_sheet + i + 1, total);
        }
        match write_sheet(&sheet, dest_dir, sheet_idx + 1) {
            Ok(()) => report.sheets += 1,
            Err(e) => eprintln!("[contact_sheet] {e}"),
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn opts(width: u32, height: u32, columns: u32, margin: u32, label: LabelMode) -> SheetOptions {
        SheetOptions { width, height, columns, margin, label }
    }

    #[test]
    fn a4_four_columns_layout() {
        let l = layout(&opts(1240, 1754, 4, 24, LabelMode::Filename)).unwrap();
        assert_eq!(l.cell, (1240 - 24 * 5) / 4);
        assert_eq!(l.label_px, (l.cell / 12).clamp(10, 24));
        assert_eq!(l.band, l.label_px * 8 / 5);
        assert!(l.rows >= 1);
        assert_eq!(l.per_sheet, 4 * l.rows);
        let none = layout(&opts(1240, 1754, 4, 24, LabelMode::None)).unwrap();
        assert_eq!((none.label_px, none.band), (0, 0));
        assert!(none.rows >= l.rows);
    }

    #[test]
    fn layout_rejects_bad_options() {
        assert!(layout(&opts(1240, 1754, 0, 24, LabelMode::None)).is_err());
        assert!(layout(&opts(1240, 1754, 13, 24, LabelMode::None)).is_err());
        assert!(layout(&opts(199, 1754, 4, 0, LabelMode::None)).is_err());
        assert!(layout(&opts(1240, 10001, 4, 0, LabelMode::None)).is_err());
        assert!(layout(&opts(1240, 1754, 4, 400, LabelMode::None)).is_err());
        // 12 columns on a 200 px sheet leaves cells under the minimum.
        assert!(layout(&opts(200, 200, 12, 10, LabelMode::None)).is_err());
        // One wide column on a short sheet: the single row would not fit.
        assert!(layout(&opts(2000, 200, 1, 24, LabelMode::Filename)).is_err());
        assert_eq!(layout(&opts(2000, 2100, 1, 24, LabelMode::None)).unwrap().rows, 1);
    }

    fn jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
        let img = RgbImage::from_pixel(w, h, Rgb(rgb));
        let mut buf = Vec::new();
        DynamicImage::ImageRgb8(img).write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg).unwrap();
        buf
    }

    fn source(dir: &Path, name: &str, bytes: &[u8], caption: Option<&str>) -> ExportSource {
        let path: PathBuf = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        ExportSource { path, edits: vec![], caption: caption.map(str::to_owned), gps: None }
    }

    #[test]
    fn renders_sheets_of_requested_size() {
        let src = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        let sources = vec![
            source(src.path(), "a.jpg", &jpeg(60, 40, [200, 30, 30]), None),
            source(src.path(), "b.jpg", &jpeg(40, 60, [30, 200, 30]), Some("A caption")),
            source(src.path(), "c.jpg", &jpeg(50, 50, [30, 30, 200]), None),
        ];
        // 400x460, 1 column, margin 10: a 380 px cell plus its label band
        // fills the one row that fits, so one cell per sheet, three sheets.
        let o = opts(400, 460, 1, 10, LabelMode::Caption);
        let mut events = Vec::new();
        let report = render_sheets(&sources, &o, dest.path(), |d, t| events.push((d, t)));
        assert_eq!(report.sheets, 3);
        assert_eq!(report.cells, 3);
        assert_eq!(report.failed, 0);
        assert_eq!(events, vec![(0, 3), (1, 3), (2, 3), (3, 3)]);
        for n in 1..=3 {
            let p = dest.path().join(format!("contact-sheet-{n}.jpg"));
            assert!(p.exists());
            let img = image::open(&p).unwrap();
            assert_eq!((img.width(), img.height()), (400, 460));
        }
    }

    #[test]
    fn packs_per_sheet_and_survives_a_bad_source() {
        let src = TempDir::new().unwrap();
        let dest = TempDir::new().unwrap();
        let sources = vec![
            source(src.path(), "a.jpg", &jpeg(60, 40, [200, 30, 30]), None),
            source(src.path(), "broken.jpg", b"not an image", None),
            ExportSource { path: src.path().join("gone.jpg"), edits: vec![], caption: None, gps: None },
        ];
        let o = opts(600, 400, 3, 10, LabelMode::Filename);
        let l = layout(&o).unwrap();
        assert!(l.per_sheet >= 3);
        let report = render_sheets(&sources, &o, dest.path(), |_, _| {});
        assert_eq!((report.sheets, report.cells, report.failed), (1, 3, 2));
        assert!(dest.path().join("contact-sheet-1.jpg").exists());
    }

    #[test]
    fn long_labels_are_truncated_to_fit() {
        let font = edits::font(false).unwrap();
        let scale = ab_glyph::PxScale::from(12.0);
        let s = fit_label("a-very-long-file-name-indeed-for-a-small-cell.jpg", scale, &font, 80);
        assert!(s.ends_with('…'));
        assert!(text_size(scale, &font, &s).0 <= 80);
    }
}
