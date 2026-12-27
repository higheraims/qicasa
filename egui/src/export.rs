//! File > Export to Folder and Export Album, and the result text of both it and the
//! contact sheet.
//!
//! What is exported is either a list of photo ids or a whole album, which core
//! resolves itself (members with no indexed file count as skipped). The folder
//! comes from the picker; the work runs on the job worker and reports progress
//! through core's `export:progress` event.

use qicasa_core::contact_sheet::SheetReport;
use qicasa_core::export::ExportReport;

/// What a request covers: photos by id, or an album by id.
#[derive(Clone, Debug, PartialEq)]
pub struct Source {
    pub ids: Vec<i64>,
    pub album_id: Option<String>,
    /// How many photos, for the progress bar until core reports its own total.
    pub count: usize,
}

impl Source {
    pub fn photos(ids: Vec<i64>) -> Source {
        let count = ids.len();
        Source { ids, album_id: None, count }
    }

    pub fn album(id: String, count: usize) -> Source {
        Source { ids: Vec::new(), album_id: Some(id), count }
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The summary after an export, line by line.
pub fn export_text(r: &ExportReport) -> String {
    let exported = r.copied + r.rendered;
    let mut lines = vec![format!("Exported {}.", plural(exported, "photo", "photos"))];
    if r.metadata_fallbacks > 0 {
        lines.push(format!("{} exported without embedded metadata.", plural(r.metadata_fallbacks, "photo", "photos")));
    }
    if r.trimmed > 0 {
        lines.push(format!(
            "{} cut to {} trim without re-encoding. A cut can only start on a keyframe, so each may start a little before its trim, usually by less than 2 seconds.",
            plural(r.trimmed, "trimmed video", "trimmed videos"),
            if r.trimmed == 1 { "its" } else { "their" }
        ));
    }
    if r.untrimmed > 0 {
        lines.push(format!("{} could not be cut and {} exported whole.", plural(r.untrimmed, "trimmed video", "trimmed videos"), if r.untrimmed == 1 { "was" } else { "were" }));
    }
    if r.skipped_missing > 0 {
        lines.push(format!("{} skipped -- not found in the library.", r.skipped_missing));
    }
    if r.failed > 0 {
        lines.push(format!("{} failed.", r.failed));
    }
    lines.join("\n")
}

/// The summary after a contact sheet run, naming the folder the sheets went to.
pub fn sheet_text(r: &SheetReport, dest: &str) -> String {
    let mut lines = vec![format!("{} written to {dest} ({}).", plural(r.sheets, "sheet", "sheets"), plural(r.cells, "photo", "photos"))];
    if r.skipped_missing > 0 {
        lines.push(format!("{} skipped -- not found in the library.", r.skipped_missing));
    }
    if r.failed > 0 {
        lines.push(format!("{} could not be rendered and were left blank.", r.failed));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(copied: usize, rendered: usize, fallbacks: usize, failed: usize, missing: usize) -> ExportReport {
        ExportReport { copied, rendered, metadata_fallbacks: fallbacks, failed, skipped_missing: missing, ..ExportReport::default() }
    }

    #[test]
    fn trimmed_videos_carry_the_keyframe_notice() {
        let one = ExportReport { copied: 1, trimmed: 1, ..ExportReport::default() };
        assert_eq!(
            export_text(&one),
            "Exported 1 photo.\n1 trimmed video cut to its trim without re-encoding. A cut can only start on a keyframe, so each may start a little before its trim, usually by less than 2 seconds."
        );
        let mixed = ExportReport { copied: 3, trimmed: 2, untrimmed: 1, ..ExportReport::default() };
        assert!(export_text(&mixed).contains("2 trimmed videos cut to their trim"));
        assert!(export_text(&mixed).ends_with("1 trimmed video could not be cut and was exported whole."));
    }

    #[test]
    fn a_clean_export_is_one_line() {
        assert_eq!(export_text(&report(2, 1, 0, 0, 0)), "Exported 3 photos.");
        assert_eq!(export_text(&report(1, 0, 0, 0, 0)), "Exported 1 photo.");
        assert_eq!(export_text(&report(0, 0, 0, 0, 0)), "Exported 0 photos.");
    }

    #[test]
    fn problems_each_get_their_own_line() {
        let text = export_text(&report(1, 1, 1, 2, 3));
        assert_eq!(text, "Exported 2 photos.\n1 photo exported without embedded metadata.\n3 skipped -- not found in the library.\n2 failed.");
        assert_eq!(export_text(&report(4, 0, 2, 0, 0)), "Exported 4 photos.\n2 photos exported without embedded metadata.");
    }

    #[test]
    fn a_sheet_report_names_the_folder() {
        let r = SheetReport { sheets: 1, cells: 1, failed: 0, skipped_missing: 0 };
        assert_eq!(sheet_text(&r, "/tmp/out"), "1 sheet written to /tmp/out (1 photo).");
        let r = SheetReport { sheets: 3, cells: 40, failed: 2, skipped_missing: 1 };
        assert_eq!(sheet_text(&r, "/tmp/out"), "3 sheets written to /tmp/out (40 photos).\n1 skipped -- not found in the library.\n2 could not be rendered and were left blank.");
    }

    #[test]
    fn a_source_counts_its_photos_or_takes_the_albums() {
        assert_eq!(Source::photos(vec![4, 5]).count, 2);
        let a = Source::album("x".into(), 9);
        assert!(a.ids.is_empty());
        assert_eq!((a.album_id.as_deref(), a.count), (Some("x"), 9));
    }
}
