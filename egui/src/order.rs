//! Section ordering shared by the sidebar and the grid. The same rules order both, so
//! the two surfaces never disagree about which folder comes next.

use std::cmp::Ordering;

use qicasa_core::db::SectionRow;

/// Seconds east of UTC that the machine's time zone is at `ms` (a Unix-ms timestamp); 0 if the
/// zone cannot be read. `time`'s own local-offset call refuses once other threads exist on Unix,
/// so `localtime_r` is used there; on Windows `time` is sound and is used instead.
#[cfg(windows)]
pub fn local_offset_secs(ms: i64) -> i32 {
    let Ok(at) = time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)) else { return 0 };
    time::UtcOffset::local_offset_at(at).map_or(0, |o| o.whole_seconds())
}

#[cfg(unix)]
pub fn local_offset_secs(ms: i64) -> i32 {
    let t = ms.div_euclid(1000) as libc::time_t;
    // SAFETY: `localtime_r` writes only into the zeroed `tm` it is given.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            0
        } else {
            tm.tm_gmtoff as i32
        }
    }
}

/// `ms` as a date and time at a fixed offset east of UTC.
pub fn datetime_at(ms: i64, offset_secs: i32) -> Option<time::OffsetDateTime> {
    let offset = time::UtcOffset::from_whole_seconds(offset_secs).ok()?;
    Some(time::OffsetDateTime::from_unix_timestamp(ms.div_euclid(1000)).ok()?.to_offset(offset))
}

/// `ms` in the machine's time zone, as a local clock shows it.
pub fn local_datetime(ms: i64) -> Option<time::OffsetDateTime> {
    datetime_at(ms, local_offset_secs(ms))
}

/// Calendar year of `ms` at an offset east of UTC.
pub fn year_at(ms: i64, offset_secs: i32) -> Option<i32> {
    datetime_at(ms, offset_secs).map(|d| d.year())
}

/// Calendar year of `ms` in the machine's time zone.
pub fn local_year(ms: i64) -> Option<i32> {
    year_at(ms, local_offset_secs(ms))
}

/// Tree or flat folder list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FolderView {
    Tree,
    Flat,
}

/// The flat list's sort choices (`FlatSort`), in the order the dropdown shows them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FlatSort {
    Date,
    Name,
    Recent,
    Size,
}

impl FlatSort {
    pub const ALL: [FlatSort; 4] = [FlatSort::Date, FlatSort::Name, FlatSort::Recent, FlatSort::Size];

    pub fn label(self) -> &'static str {
        match self {
            FlatSort::Date => "Date",
            FlatSort::Name => "Name",
            FlatSort::Recent => "Recent changes",
            FlatSort::Size => "Size",
        }
    }
}

/// `SectionOrder`: what `sort_sections` can do. The tree view uses `Path`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SectionOrder {
    Path,
    Date,
    Name,
    Recent,
    Size,
}

impl From<FlatSort> for SectionOrder {
    fn from(s: FlatSort) -> Self {
        match s {
            FlatSort::Date => SectionOrder::Date,
            FlatSort::Name => SectionOrder::Name,
            FlatSort::Recent => SectionOrder::Recent,
            FlatSort::Size => SectionOrder::Size,
        }
    }
}

/// The order and direction the grid and sidebar use for a view setting. The
/// tree has no sort to reverse, so reverse only applies to the flat list.
pub fn effective(view: FolderView, flat: FlatSort, reverse: bool) -> (SectionOrder, bool) {
    match view {
        FolderView::Tree => (SectionOrder::Path, false),
        FolderView::Flat => (flat.into(), reverse),
    }
}

/// A locale-style comparison: case-insensitive
/// code point order, so it differs from ICU on punctuation and accents.
pub fn locale_cmp(a: &str, b: &str) -> Ordering {
    a.chars().flat_map(char::to_lowercase).cmp(b.chars().flat_map(char::to_lowercase))
}

/// How sibling folders are ordered in the sidebar tree (`compareSegments`).
pub fn compare_segments(a: &str, b: &str) -> Ordering {
    locale_cmp(a, b)
}

/// Index of the root holding `path` (longest match), or `roots.len()` if none.
pub fn root_index(path: &str, roots: &[String]) -> usize {
    let mut best = roots.len();
    let mut best_len: Option<usize> = None;
    for (i, root) in roots.iter().enumerate() {
        let r = qicasa_core::pathkey::trim_key(root);
        let inside = qicasa_core::pathkey::strip_root(path, r).is_some();
        if inside && best_len.is_none_or(|l| r.len() > l) {
            best = i;
            best_len = Some(r.len());
        }
    }
    best
}

/// Depth-first tree order: siblings by `compare_segments`, and a parent before its children.
pub fn compare_tree_order(a: &str, b: &str) -> Ordering {
    let mut sa = a.split('/');
    let mut sb = b.split('/');
    loop {
        match (sa.next(), sb.next()) {
            (Some(x), Some(y)) => {
                if x != y {
                    // A case-only difference ("Foo" vs "foo") is two separate sidebar
                    // nodes; byte order keeps each one's children together.
                    return compare_segments(x, y).then_with(|| x.cmp(y));
                }
            }
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

/// Last non-empty path segment.
pub fn basename(path: &str) -> &str {
    qicasa_core::pathkey::key_name(path)
}

/// What a section is called: the folder name override, else the basename.
pub fn section_label(s: &SectionRow) -> &str {
    s.display_name.as_deref().unwrap_or_else(|| basename(&s.path))
}

/// Newest first, nulls last, ties by path (`date` and `recent` orders).
fn newest_first(a: Option<i64>, b: Option<i64>, pa: &str, pb: &str) -> Ordering {
    match (a, b) {
        (None, None) => locale_cmp(pa, pb),
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => y.cmp(&x).then_with(|| locale_cmp(pa, pb)),
    }
}

/// Indices into `sections` in display order. `roots` is the sidebar's root
/// order and only matters for `Path`. The sort is stable.
pub fn sorted_indices(sections: &[&SectionRow], order: SectionOrder, reverse: bool, roots: &[String]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..sections.len()).collect();
    match order {
        // Sections carry no byte size; photo count stands in for it.
        SectionOrder::Size => idx.sort_by(|&a, &b| sections[b].count.cmp(&sections[a].count).then_with(|| locale_cmp(&sections[a].path, &sections[b].path))),
        SectionOrder::Path => {
            let roots_of: Vec<usize> = sections.iter().map(|s| root_index(&s.path, roots)).collect();
            idx.sort_by(|&a, &b| roots_of[a].cmp(&roots_of[b]).then_with(|| compare_tree_order(&sections[a].path, &sections[b].path)));
        }
        SectionOrder::Date => idx.sort_by(|&a, &b| newest_first(sections[a].date, sections[b].date, &sections[a].path, &sections[b].path)),
        SectionOrder::Name => idx.sort_by(|&a, &b| locale_cmp(section_label(sections[a]), section_label(sections[b]))),
        SectionOrder::Recent => idx.sort_by(|&a, &b| newest_first(sections[a].recent, sections[b].recent, &sections[a].path, &sections[b].path)),
    }
    if reverse {
        idx.reverse();
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2025-12-31 23:30:00 UTC and 2026-01-01 00:30:00 UTC, in Unix ms.
    const BEFORE_NEW_YEAR: i64 = 1_767_223_800_000;
    const AFTER_NEW_YEAR: i64 = 1_767_227_400_000;

    #[test]
    fn the_year_follows_the_offset_not_utc() {
        assert_eq!(year_at(BEFORE_NEW_YEAR, 0), Some(2025));
        assert_eq!(year_at(AFTER_NEW_YEAR, 0), Some(2026));
        // UTC+1: the first is already 2026.
        assert_eq!(year_at(BEFORE_NEW_YEAR, 3600), Some(2026));
        // UTC-1: the second is still 2025.
        assert_eq!(year_at(AFTER_NEW_YEAR, -3600), Some(2025));
        assert_eq!(year_at(BEFORE_NEW_YEAR, 1_000_000), None);
    }

    fn row(path: &str, count: i64, date: Option<i64>, recent: Option<i64>) -> SectionRow {
        SectionRow { folder_id: 0, path: path.to_owned(), count, display_name: None, date, recent, description: None, hidden: false }
    }

    fn paths(rows: &[SectionRow], order: SectionOrder, reverse: bool, roots: &[&str]) -> Vec<String> {
        let refs: Vec<&SectionRow> = rows.iter().collect();
        let roots: Vec<String> = roots.iter().map(|r| (*r).to_owned()).collect();
        sorted_indices(&refs, order, reverse, &roots).into_iter().map(|i| rows[i].path.clone()).collect()
    }

    #[test]
    fn segments_ignore_case() {
        assert_eq!(compare_segments("Apple", "apple"), Ordering::Equal);
        assert_eq!(compare_segments("apple", "Banana"), Ordering::Less);
        assert_eq!(compare_segments("Zed", "alpha"), Ordering::Greater);
    }

    #[test]
    fn case_only_difference_keeps_children_together() {
        let rows = [row("/r/foo/b", 1, None, None), row("/r/Foo/z", 1, None, None), row("/r/foo", 1, None, None), row("/r/Foo", 1, None, None)];
        // "Foo" and "foo" are separate nodes; byte order puts "Foo" first, each before its children.
        assert_eq!(paths(&rows, SectionOrder::Path, false, &["/r"]), ["/r/Foo", "/r/Foo/z", "/r/foo", "/r/foo/b"]);
    }

    #[test]
    fn parent_before_child_and_space_name_after_plain_name() {
        // Byte order would put "a b" before "a/b" (space < slash). Tree order compares
        // segments, so "a" and its child come first.
        let rows = [row("/r/a b", 1, None, None), row("/r/a/b", 1, None, None), row("/r/a", 1, None, None)];
        assert_eq!(paths(&rows, SectionOrder::Path, false, &["/r"]), ["/r/a", "/r/a/b", "/r/a b"]);
    }

    #[test]
    fn roots_group_in_root_order() {
        let rows = [row("/y/a", 1, None, None), row("/x/z", 1, None, None), row("/x/a", 1, None, None), row("/elsewhere/q", 1, None, None)];
        assert_eq!(paths(&rows, SectionOrder::Path, false, &["/x", "/y"]), ["/x/a", "/x/z", "/y/a", "/elsewhere/q"]);
    }

    #[test]
    fn drive_and_share_roots() {
        let roots = vec!["C:/".to_owned(), "D:/photos/".to_owned(), "//srv/share".to_owned()];
        assert_eq!(root_index("C:/a/b", &roots), 0);
        assert_eq!(root_index("C:/", &roots), 0);
        assert_eq!(root_index("D:/photos/x", &roots), 1);
        assert_eq!(root_index("D:/photosx", &roots), roots.len());
        assert_eq!(root_index("//srv/share/a", &roots), 2);
        assert_eq!(basename("C:/"), "C:");
        assert_eq!(basename("C:/photos/"), "photos");
        assert_eq!(basename("/"), "/");
    }

    #[test]
    fn root_index_takes_the_longest_match() {
        let roots = vec!["/a".to_owned(), "/a/b".to_owned()];
        assert_eq!(root_index("/a/b/c", &roots), 1);
        assert_eq!(root_index("/a/c", &roots), 0);
        assert_eq!(root_index("/ab", &roots), 2);
        assert_eq!(root_index("/a", &roots), 0);
    }

    #[test]
    fn date_order_is_newest_first_with_nulls_last_and_path_ties() {
        let rows = [row("/r/b", 1, Some(10), None), row("/r/none2", 1, None, None), row("/r/new", 1, Some(30), None), row("/r/a", 1, Some(10), None), row("/r/none1", 1, None, None)];
        assert_eq!(paths(&rows, SectionOrder::Date, false, &[]), ["/r/new", "/r/a", "/r/b", "/r/none1", "/r/none2"]);
    }

    #[test]
    fn reverse_flips_everything_including_nulls() {
        let rows = [row("/r/a", 1, Some(10), None), row("/r/n", 1, None, None), row("/r/b", 1, Some(20), None)];
        assert_eq!(paths(&rows, SectionOrder::Date, true, &[]), ["/r/n", "/r/a", "/r/b"]);
    }

    #[test]
    fn recent_order_is_newest_first_with_nulls_last() {
        let rows = [row("/r/a", 1, None, Some(5)), row("/r/b", 1, None, None), row("/r/c", 1, None, Some(9))];
        assert_eq!(paths(&rows, SectionOrder::Recent, false, &[]), ["/r/c", "/r/a", "/r/b"]);
    }

    #[test]
    fn size_order_is_count_descending_then_path() {
        let rows = [row("/r/b", 3, None, None), row("/r/a", 3, None, None), row("/r/c", 9, None, None)];
        assert_eq!(paths(&rows, SectionOrder::Size, false, &[]), ["/r/c", "/r/a", "/r/b"]);
    }

    #[test]
    fn name_order_uses_the_display_name_and_is_stable() {
        let mut named = row("/r/zzz", 1, None, None);
        named.display_name = Some("Alpha".to_owned());
        let rows = [row("/r/beta", 1, None, None), named, row("/q/BETA", 1, None, None)];
        // "beta" and "BETA" compare equal, so they keep their input order.
        assert_eq!(paths(&rows, SectionOrder::Name, false, &[]), ["/r/zzz", "/r/beta", "/q/BETA"]);
    }

    #[test]
    fn view_setting_picks_the_order() {
        assert_eq!(effective(FolderView::Tree, FlatSort::Size, true), (SectionOrder::Path, false));
        assert_eq!(effective(FolderView::Flat, FlatSort::Size, true), (SectionOrder::Size, true));
    }
}
