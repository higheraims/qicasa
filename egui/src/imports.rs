//! Tools > Import Picasa Metadata and Import XMP Face Tags: run core's per-root
//! import over one root or all online ones, add the reports up and word the
//! result.

use qicasa_core::api::faces::XmpImportReport;
use qicasa_core::picasa::ImportReport;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Picasa,
    XmpFaces,
}

impl Kind {
    /// The dialog title, and the status bar label's stem.
    pub fn title(self) -> &'static str {
        match self {
            Kind::Picasa => "Picasa import",
            Kind::XmpFaces => "XMP face import",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Picasa => "Importing Picasa metadata for",
            Kind::XmpFaces => "Importing XMP face tags for",
        }
    }
}

/// Which roots a menu entry covers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Root(i64),
    All,
}

/// "1 file", "2 files".
fn plural(n: u32, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The Picasa import report (one folder, or summed over all).
pub fn format_picasa(r: &ImportReport) -> String {
    let mut out = format!(
        "Matched {}.\nApplied {} and {}.\nImported edits for {} ({} rotate, {} crop, {}); {} kept its own edits; {} and {} skipped.\nCreated {} and added {}.\n{} imported",
        plural(r.files_matched, "file", "files"),
        plural(r.stars_applied, "star rating", "star ratings"),
        plural(r.captions_applied, "caption", "captions"),
        plural(r.edits_files, "file", "files"),
        r.rotates,
        r.crops,
        plural(r.tone_ops, "tone op", "tone ops"),
        plural(r.edits_skipped_existing, "file", "files"),
        plural(r.tilt_chains_skipped, "tilt chain", "tilt chains"),
        plural(r.filters_tokens_skipped, "filter token", "filter tokens"),
        plural(r.picasa_albums_created, "album", "albums"),
        plural(r.picasa_memberships_added, "membership", "memberships"),
        plural(r.geotags_applied, "location", "locations"),
    );
    if r.geotag_skipped_has_exif > 0 {
        out.push_str(&format!(", {} kept their EXIF location", r.geotag_skipped_has_exif));
    }
    out.push_str(&format!(".\n{} imported", plural(r.faces_imported, "face name", "face names")));
    if r.faces_unresolved > 0 {
        out.push_str(&format!(", {} unresolved", r.faces_unresolved));
    }
    if r.faces_renamed > 0 {
        out.push_str(&format!(" ({} renamed)", r.faces_renamed));
    }
    out.push_str(&format!(".\nSkipped {}", plural(r.sections_skipped, "unmatched entry", "unmatched entries")));
    if r.ini_files_unparseable > 0 {
        out.push_str(&format!(", {} unreadable.", plural(r.ini_files_unparseable, "ini file", "ini files")));
    } else {
        out.push('.');
    }
    if r.picasa_names_loaded > 0 {
        out.push_str(&format!("\nLoaded {} from the Picasa data folder.", plural(r.picasa_names_loaded, "name", "names")));
    }
    if r.db3_faces_imported > 0 || r.db3_faces_unresolved > 0 {
        out.push_str(&format!("\n{} from the Picasa database", plural(r.db3_faces_imported, "more face", "more faces")));
        out.push_str(&if r.db3_faces_unresolved > 0 { format!(", {} unresolved.", r.db3_faces_unresolved) } else { ".".to_owned() });
    }
    if let Some(note) = &r.db3_faces_note {
        out.push_str(&format!("\nPicasa db3 faces: {note}"));
    }
    if let Some(e) = &r.picasa_db3_error {
        out.push_str(&format!("\nPicasa db3: {e}"));
    }
    if let Some(e) = &r.picasa_contacts_error {
        out.push_str(&format!("\nPicasa contacts.xml: {e}"));
    }
    out
}

/// The XMP face import report (one folder, or summed over all).
pub fn format_xmp(r: &XmpImportReport) -> String {
    let mut out = format!(
        "{} read, {} with face tags; added {}, renamed {}, seeded {} faces.",
        plural(r.files_scanned, "photo", "photos"),
        r.files_with_regions,
        r.tags_added,
        r.tags_renamed,
        r.faces_seeded
    );
    if r.errors > 0 {
        out.push_str(&format!("\n{}.", plural(r.errors, "error", "errors")));
    }
    out
}

/// Add up per-folder Picasa reports field by field: numbers are summed, the text
/// notes keep the first one set (`sumReports`).
pub fn sum_picasa(reports: &[ImportReport]) -> ImportReport {
    let mut t = ImportReport::default();
    macro_rules! add {
        ($($f:ident),*) => { for r in reports { $( t.$f += r.$f; )* } };
    }
    add!(
        files_matched, stars_applied, captions_applied, sections_skipped, ini_files_unparseable, folder_meta_applied, edits_files, rotates, crops, tone_ops,
        tilt_chains_skipped, filters_tokens_skipped, edits_skipped_existing, picasa_albums_created, picasa_memberships_added, geotags_applied,
        geotag_skipped_has_exif, faces_imported, faces_unresolved, faces_renamed, picasa_names_loaded, db3_faces_imported, db3_faces_unresolved
    );
    let first = |f: fn(&ImportReport) -> &Option<String>| reports.iter().find_map(|r| f(r).clone().filter(|s| !s.is_empty()));
    t.picasa_db3_error = first(|r| &r.picasa_db3_error);
    t.picasa_contacts_error = first(|r| &r.picasa_contacts_error);
    t.db3_faces_note = first(|r| &r.db3_faces_note);
    t
}

pub fn sum_xmp(reports: &[XmpImportReport]) -> XmpImportReport {
    let mut t = XmpImportReport::default();
    for r in reports {
        t.files_scanned += r.files_scanned;
        t.files_with_regions += r.files_with_regions;
        t.tags_added += r.tags_added;
        t.tags_renamed += r.tags_renamed;
        t.faces_seeded += r.faces_seeded;
        t.errors += r.errors;
    }
    t
}

/// The dialog text for a finished run: the folder count, the summed report, and any failures.
/// A single root with no failure gets the bare report.
pub fn outcome_text(single: bool, folders: usize, report: Option<&str>, failures: &[String]) -> String {
    let mut out = String::new();
    if !single {
        out.push_str(&format!("{folders} folder{}.", if folders == 1 { "" } else { "s" }));
        if let Some(r) = report {
            out.push('\n');
            out.push_str(r);
        }
    } else if let Some(r) = report {
        out.push_str(r);
    }
    if !failures.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&if single { failures.join("\n") } else { format!("Failed:\n{}", failures.join("\n")) });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sums_numbers_and_keeps_the_first_note() {
        let a = ImportReport { files_matched: 2, stars_applied: 1, picasa_db3_error: Some("first".into()), ..Default::default() };
        let b = ImportReport { files_matched: 3, picasa_db3_error: Some("second".into()), db3_faces_note: Some("note".into()), ..Default::default() };
        let s = sum_picasa(&[a, b]);
        assert_eq!((s.files_matched, s.stars_applied), (5, 1));
        assert_eq!(s.picasa_db3_error.as_deref(), Some("first"));
        assert_eq!(s.db3_faces_note.as_deref(), Some("note"));
        assert_eq!(sum_picasa(&[]).files_matched, 0);
    }

    #[test]
    fn picasa_report_wording_and_singulars() {
        let r = ImportReport { files_matched: 1, stars_applied: 1, captions_applied: 2, faces_imported: 1, faces_unresolved: 2, sections_skipped: 1, ..Default::default() };
        let text = format_picasa(&r);
        assert!(text.starts_with("Matched 1 file.\nApplied 1 star rating and 2 captions.\n"));
        assert!(text.contains("\n1 face name imported, 2 unresolved.\nSkipped 1 unmatched entry."));
        assert!(!text.contains("Loaded"));
    }

    #[test]
    fn picasa_report_lists_the_extras_only_when_present() {
        let r = ImportReport { geotags_applied: 2, geotag_skipped_has_exif: 1, ini_files_unparseable: 2, picasa_names_loaded: 3, db3_faces_imported: 1, picasa_db3_error: Some("bad".into()), ..Default::default() };
        let text = format_picasa(&r);
        assert!(text.contains("2 locations imported, 1 kept their EXIF location.\n"));
        assert!(text.contains("Skipped 0 unmatched entries, 2 ini files unreadable."));
        assert!(text.contains("\nLoaded 3 names from the Picasa data folder."));
        assert!(text.contains("\n1 more face from the Picasa database."));
        assert!(text.ends_with("\nPicasa db3: bad"));
    }

    #[test]
    fn xmp_report_wording() {
        let r = XmpImportReport { files_scanned: 1, files_with_regions: 1, tags_added: 2, tags_renamed: 0, faces_seeded: 2, errors: 1 };
        assert_eq!(format_xmp(&r), "1 photo read, 1 with face tags; added 2, renamed 0, seeded 2 faces.\n1 error.");
    }

    #[test]
    fn outcome_text_matches_the_one_and_all_forms() {
        assert_eq!(outcome_text(true, 1, Some("rep"), &[]), "rep");
        assert_eq!(outcome_text(false, 2, Some("rep"), &[]), "2 folders.\nrep");
        assert_eq!(outcome_text(false, 1, Some("rep"), &["a: boom".into()]), "1 folder.\nrep\n\nFailed:\na: boom");
        assert_eq!(outcome_text(false, 1, None, &["a: boom".into()]), "1 folder.\n\nFailed:\na: boom");
        assert_eq!(outcome_text(true, 1, None, &["boom".into()]), "boom");
    }
}
