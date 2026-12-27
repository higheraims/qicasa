//! The Date view's groups: every loaded photo under the month it was taken in, then the photos
//! with no date under the folder each is in. Each month also knows where its days start.
//!
//! A group holds positions into the library's sections, not copies of the rows, so a star or a
//! caption written to a row shows here at once. Positions go stale when a section's file list or
//! the section order changes; the library rebuilds the groups when that happens.

use crate::library::Section;
use crate::order::taken_datetime;

/// One heading of the grid. The folder views have only `Folder`, the Date view the other two.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum GroupKey {
    Folder(i64),
    /// Year and month (1 to 12).
    Month(i32, u8),
    /// The photos with no date in one folder.
    Undated(i64),
}

/// Where a photo is: (section, index in that section's files).
type Place = (u32, u32);

/// How the Date view is laid out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DateOrder {
    /// Head each day inside its month, instead of the month alone.
    pub by_day: bool,
    /// Start with the oldest month.
    pub oldest_first: bool,
    /// Run each month's photos newest to oldest.
    pub reverse: bool,
}

impl Default for DateOrder {
    fn default() -> Self {
        DateOrder { by_day: true, oldest_first: false, reverse: false }
    }
}

/// One day of a month: its photos run from `start` to the next day's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Day {
    pub day: u8,
    pub start: usize,
}

pub struct DateGroup {
    pub key: GroupKey,
    /// In display order.
    pub photos: Vec<Place>,
    /// The month's days in display order; empty for photos with no date.
    pub days: Vec<Day>,
}

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// "March", for 3.
pub fn month_name(month: u8) -> &'static str {
    MONTHS.get(usize::from(month).wrapping_sub(1)).copied().unwrap_or("")
}

/// "March 2009".
pub fn month_title(year: i32, month: u8) -> String {
    format!("{} {year}", month_name(month))
}

/// "Sat, Mar 14".
pub fn day_title(year: i32, month: u8, day: u8) -> String {
    let short = |s: &str| s.chars().take(3).collect::<String>();
    let date = time::Month::try_from(month).ok().and_then(|m| time::Date::from_calendar_date(year, m, day).ok());
    let weekday = date.map(|d| format!("{}, ", short(&d.weekday().to_string()))).unwrap_or_default();
    format!("{weekday}{} {day}", short(month_name(month)))
}

/// Where each run of photos with the same day starts.
fn day_runs(days: impl Iterator<Item = u8>) -> Vec<Day> {
    let mut runs: Vec<Day> = Vec::new();
    for (start, day) in days.enumerate() {
        if runs.last().is_none_or(|d| d.day != day) {
            runs.push(Day { day, start });
        }
    }
    runs
}

/// Group the loaded photos. Within a month they run oldest to newest, as they do in a folder,
/// with ties by name so the order is stable; `reverse` flips the whole month, ties included.
/// The undated groups come last in the order of `sections`, whichever way the months run.
pub fn group(sections: &[Section], order: DateOrder) -> Vec<DateGroup> {
    struct Dated {
        ms: i64,
        key: GroupKey,
        day: u8,
        at: Place,
    }
    let mut dated: Vec<Dated> = Vec::new();
    let mut undated: Vec<DateGroup> = Vec::new();
    for (si, s) in sections.iter().enumerate() {
        let mut rest = Vec::new();
        for (fi, f) in s.files.iter().flatten().enumerate() {
            let at = (si as u32, fi as u32);
            // A date too far out for the calendar counts as none.
            match f.taken_at.and_then(|ms| Some((ms, taken_datetime(ms)?))) {
                Some((ms, d)) => dated.push(Dated { ms, key: GroupKey::Month(d.year(), u8::from(d.month())), day: d.day(), at }),
                None => rest.push(at),
            }
        }
        if !rest.is_empty() {
            undated.push(DateGroup { key: GroupKey::Undated(s.row.folder_id), photos: rest, days: Vec::new() });
        }
    }
    let name = |(si, fi): Place| sections[si as usize].files.as_ref().map_or("", |f| f[fi as usize].name.as_str());
    dated.sort_by(|a, b| a.ms.cmp(&b.ms).then_with(|| name(a.at).cmp(name(b.at))));
    let mut groups: Vec<DateGroup> = dated
        .chunk_by_mut(|a, b| a.key == b.key)
        .map(|run| {
            if order.reverse {
                run.reverse();
            }
            DateGroup { key: run[0].key, photos: run.iter().map(|p| p.at).collect(), days: day_runs(run.iter().map(|p| p.day)) }
        })
        .collect();
    if !order.oldest_first {
        groups.reverse();
    }
    groups.append(&mut undated);
    groups
}

/// A file left its section: drop it here and close the gap, which is cheaper than grouping
/// again for each photo of a large delete. True when a group emptied and was dropped with it.
pub fn remove(groups: &mut Vec<DateGroup>, section: usize, file: usize) -> bool {
    let (si, fi) = (section as u32, file as u32);
    for g in groups.iter_mut() {
        if let Some(gone) = g.photos.iter().position(|p| *p == (si, fi)) {
            g.photos.remove(gone);
            for d in &mut g.days {
                if d.start > gone {
                    d.start -= 1;
                }
            }
            // A day that lost its only photo now starts where the next one does.
            let (days, len) = (std::mem::take(&mut g.days), g.photos.len());
            g.days = days.iter().enumerate().filter(|(i, d)| d.start < days.get(i + 1).map_or(len, |n| n.start)).map(|(_, d)| *d).collect();
        }
        for p in &mut g.photos {
            if p.0 == si && p.1 > fi {
                p.1 -= 1;
            }
        }
    }
    let before = groups.len();
    groups.retain(|g| !g.photos.is_empty());
    groups.len() != before
}

#[cfg(test)]
mod tests {
    use super::*;
    use qicasa_core::db::SectionRow;
    use qicasa_core::types::{FileKind, FileRow, ThumbState};

    const DAY: i64 = 86_400_000;
    /// Midnight on 1 January 2020, as a camera clock stored the way core stores it.
    const NEW_YEAR: i64 = 1_577_836_800_000;

    fn file(name: &str, taken_at: Option<i64>) -> FileRow {
        FileRow {
            duration_ms: None,
            id: 1,
            name: name.into(),
            mtime: NEW_YEAR,
            taken_at,
            rating: 0,
            caption: None,
            kind: FileKind::SupportedImage,
            thumb_state: ThumbState::None,
            hash: None,
            width: None,
            height: None,
            orientation: None,
            edit_digest: None,
            lat: None,
            lon: None,
            hidden: false,
            date_override: None,
            tags: vec![],
            file_tags: vec![],
            location_source: None,
        }
    }

    fn section(id: i64, files: Option<Vec<FileRow>>) -> Section {
        let count = files.as_ref().map_or(0, Vec::len) as i64;
        Section { row: SectionRow { folder_id: id, path: format!("/r/{id}"), count, display_name: None, date: None, recent: None, description: None, hidden: false, videos: 0 }, files, parent: None }
    }

    fn names(sections: &[Section], g: &DateGroup) -> Vec<String> {
        g.photos.iter().map(|&(s, f)| sections[s as usize].files.as_ref().unwrap()[f as usize].name.clone()).collect()
    }

    #[test]
    fn months_run_newest_first_and_photos_oldest_first_across_folders() {
        let s = [
            section(1, Some(vec![file("b", Some(NEW_YEAR + DAY)), file("feb", Some(NEW_YEAR + 40 * DAY))])),
            section(2, Some(vec![file("a", Some(NEW_YEAR)), file("c", Some(NEW_YEAR + 2 * DAY))])),
        ];
        let g = group(&s, DateOrder::default());
        assert_eq!(g.iter().map(|g| g.key).collect::<Vec<_>>(), [GroupKey::Month(2020, 2), GroupKey::Month(2020, 1)]);
        assert_eq!(names(&s, &g[1]), ["a", "b", "c"]);
    }

    #[test]
    fn a_photo_stays_in_the_month_on_the_camera_clock() {
        let s = [section(1, Some(vec![file("before", Some(NEW_YEAR - 1000)), file("after", Some(NEW_YEAR))]))];
        let keys: Vec<GroupKey> = group(&s, DateOrder::default()).iter().map(|g| g.key).collect();
        assert_eq!(keys, [GroupKey::Month(2020, 1), GroupKey::Month(2019, 12)]);
    }

    #[test]
    fn undated_photos_come_last_by_folder_and_never_use_the_file_time() {
        let s = [section(7, Some(vec![file("x", None), file("dated", Some(NEW_YEAR)), file("far", Some(i64::MAX))])), section(8, None), section(9, Some(vec![file("y", None)]))];
        let g = group(&s, DateOrder { oldest_first: true, ..DateOrder::default() });
        assert_eq!(g.iter().map(|g| g.key).collect::<Vec<_>>(), [GroupKey::Month(2020, 1), GroupKey::Undated(7), GroupKey::Undated(9)]);
        assert_eq!(names(&s, &g[1]), ["x", "far"]);
    }

    #[test]
    fn same_moment_ties_go_by_name() {
        let s = [section(1, Some(vec![file("b", Some(NEW_YEAR))])), section(2, Some(vec![file("a", Some(NEW_YEAR))]))];
        assert_eq!(names(&s, &group(&s, DateOrder::default())[0]), ["a", "b"]);
        let reverse = DateOrder { reverse: true, ..DateOrder::default() };
        assert_eq!(names(&s, &group(&s, reverse)[0]), ["b", "a"]);
    }

    #[test]
    fn removing_a_file_matches_grouping_again() {
        let mut s = [section(1, Some(vec![file("a", Some(NEW_YEAR)), file("solo", Some(NEW_YEAR + 40 * DAY)), file("c", Some(NEW_YEAR + DAY)), file("u", None)]))];
        let mut g = group(&s, DateOrder::default());
        for (at, emptied) in [(1, true), (0, false)] {
            s[0].files.as_mut().unwrap().remove(at);
            assert_eq!(remove(&mut g, 0, at), emptied);
            let flat = |g: &[DateGroup]| g.iter().map(|g| (g.key, g.photos.clone(), g.days.clone())).collect::<Vec<_>>();
            assert_eq!(flat(&g), flat(&group(&s, DateOrder::default())));
        }
    }

    #[test]
    fn days_and_photos_turn_round_together_and_months_on_their_own() {
        let s = [section(1, Some(vec![file("a", Some(NEW_YEAR)), file("b", Some(NEW_YEAR + 1000)), file("c", Some(NEW_YEAR + DAY)), file("feb", Some(NEW_YEAR + 40 * DAY))]))];
        let january = |order| {
            let g = group(&s, order);
            let at = g.iter().position(|g| g.key == GroupKey::Month(2020, 1)).unwrap();
            (at, names(&s, &g[at]), g[at].days.iter().map(|d| (d.day, d.start)).collect::<Vec<_>>())
        };
        let owned = |n: [&str; 3]| n.map(str::to_owned).to_vec();
        let base = DateOrder::default();
        assert_eq!(january(base), (1, owned(["a", "b", "c"]), vec![(1, 0), (2, 2)]));
        assert_eq!(january(DateOrder { reverse: true, ..base }), (1, owned(["c", "b", "a"]), vec![(2, 0), (1, 1)]));
        assert_eq!(january(DateOrder { oldest_first: true, ..base }), (0, owned(["a", "b", "c"]), vec![(1, 0), (2, 2)]));
    }

    #[test]
    fn day_titles() {
        assert_eq!(day_title(2020, 1, 1), "Wed, Jan 1");
        assert_eq!(day_title(2020, 2, 29), "Sat, Feb 29");
    }

    #[test]
    fn month_titles() {
        assert_eq!(month_title(2009, 3), "March 2009");
        assert_eq!(month_name(12), "December");
        assert_eq!(month_name(0), "");
    }
}
