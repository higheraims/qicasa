//! The view settings that outlive a run, kept in one JSON file in the data directory,
//! `egui-ui.json`, a name core never writes.
//!
//! Every field is advisory: a missing file, a garbled one, or a value of the wrong type
//! falls back to that field's default, field by field, so
//! one bad value does not cost the rest. The file is replaced through a temp file and
//! a rename, and writes are debounced so a slider drag does not write on every frame.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::albums::Auto;
use crate::dates::DateOrder;
use crate::order::{FlatSort, FolderView};
use crate::people::Selection as PersonSel;

/// How long a change waits for more before it is written.
const SAVE_DELAY: Duration = Duration::from_millis(400);

pub const FILE_NAME: &str = "egui-ui.json";
/// `PLACES_WIDTH_DEFAULT`.
pub const PLACES_WIDTH_DEFAULT: f32 = 360.0;

/// View > Small / Normal Thumbnails (`ThumbSize`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThumbSize {
    Small,
    Normal,
}

impl ThumbSize {
    /// The thumbnail edge: the cell size minus 16 (cells are 128 and 192).
    pub fn px(self) -> u32 {
        match self {
            ThumbSize::Small => 112,
            ThumbSize::Normal => 176,
        }
    }
}

/// View > Thumbnail Caption (`ThumbCaption`): the label line under each grid cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ThumbCaption {
    None,
    Filename,
    Caption,
    Tags,
    Resolution,
}

impl ThumbCaption {
    fn key(self) -> &'static str {
        match self {
            ThumbCaption::None => "none",
            ThumbCaption::Filename => "filename",
            ThumbCaption::Caption => "caption",
            ThumbCaption::Tags => "tags",
            ThumbCaption::Resolution => "resolution",
        }
    }

    fn from_key(key: Option<&str>) -> ThumbCaption {
        match key {
            Some("filename") => ThumbCaption::Filename,
            Some("caption") => ThumbCaption::Caption,
            Some("tags") => ThumbCaption::Tags,
            Some("resolution") => ThumbCaption::Resolution,
            _ => ThumbCaption::None,
        }
    }
}

/// The page the last session ended on, so a restart
/// lands back there. Stored under `lastSelection` in this shape:
/// `{"kind":"folder","path":...}`, `{"kind":"date","year":2009,"month":3}` (no year: no date), `{"kind":"album","id":...}`, `{"kind":"auto","id":"starred"}`,
/// `{"kind":"tag","tag":...}`, `{"kind":"person","id":7}` (or "unnamed", "suggestions", "manual").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LastSelection {
    Folder(String),
    /// The Date view at this year and month, or at the photos with no date.
    Date(Option<(i32, u8)>),
    Album(String),
    Auto(Auto),
    Tag(String),
    Person(PersonSel),
    /// Kept so a file that names one reads back as it was; this build has no Immich page to reopen.
    Immich(String),
}

impl LastSelection {
    /// Read one, as `readLastSelection` does: a value of the wrong shape is no selection.
    pub fn from_json(v: &Value) -> Option<LastSelection> {
        let kind = v.get("kind")?.as_str()?;
        let id = v.get("id");
        let id_str = || id.and_then(Value::as_str).map(str::to_owned);
        match kind {
            "folder" => Some(LastSelection::Folder(v.get("path")?.as_str()?.to_owned())),
            "date" => match (v.get("year").and_then(Value::as_i64), v.get("month").and_then(Value::as_u64)) {
                (None, None) => Some(LastSelection::Date(None)),
                (Some(y), Some(m @ 1..=12)) => Some(LastSelection::Date(Some((i32::try_from(y).ok()?, m as u8)))),
                _ => None,
            },
            "album" => id_str().map(LastSelection::Album),
            "immich" => id_str().map(LastSelection::Immich),
            "tag" => v.get("tag")?.as_str().filter(|t| !t.is_empty()).map(|t| LastSelection::Tag(t.to_owned())),
            "auto" => match id_str().as_deref() {
                Some("starred") => Some(LastSelection::Auto(Auto::Starred)),
                Some("recent") => Some(LastSelection::Auto(Auto::Recent)),
                _ => None,
            },
            "person" => match id {
                Some(Value::String(s)) => match s.as_str() {
                    "unnamed" => Some(LastSelection::Person(PersonSel::Unnamed)),
                    "suggestions" => Some(LastSelection::Person(PersonSel::Suggestions)),
                    "manual" => Some(LastSelection::Person(PersonSel::Manual)),
                    _ => None,
                },
                Some(n) => n.as_i64().map(|n| LastSelection::Person(PersonSel::Person(n))),
                None => None,
            },
            _ => None,
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            LastSelection::Folder(p) => json!({"kind": "folder", "path": p}),
            LastSelection::Date(Some((y, m))) => json!({"kind": "date", "year": y, "month": m}),
            LastSelection::Date(None) => json!({"kind": "date"}),
            LastSelection::Album(id) => json!({"kind": "album", "id": id}),
            LastSelection::Immich(id) => json!({"kind": "immich", "id": id}),
            LastSelection::Tag(t) => json!({"kind": "tag", "tag": t}),
            LastSelection::Auto(a) => json!({"kind": "auto", "id": if *a == Auto::Starred { "starred" } else { "recent" }}),
            LastSelection::Person(PersonSel::Person(n)) => json!({"kind": "person", "id": n}),
            LastSelection::Person(PersonSel::Unnamed) => json!({"kind": "person", "id": "unnamed"}),
            LastSelection::Person(PersonSel::Suggestions) => json!({"kind": "person", "id": "suggestions"}),
            LastSelection::Person(PersonSel::Manual) => json!({"kind": "person", "id": "manual"}),
        }
    }
}

/// Which part of a name the People list sorts on (`PeopleSort`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PeopleSort {
    First,
    Last,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiState {
    pub folder_view: FolderView,
    pub flat_sort: FlatSort,
    pub flat_sort_reverse: bool,
    pub date_order: DateOrder,
    pub thumb_size: ThumbSize,
    pub thumb_caption: ThumbCaption,
    /// View > Hidden Pictures (`showHidden`).
    pub show_hidden: bool,
    /// View > Tags: the right-hand Tags panel is open (`tagsPanel`).
    pub tags_panel: bool,
    pub crop_preset: String,
    /// The slideshow's display time in seconds, 1 to 60 (`slideshow.interval`).
    pub slideshow_interval: u32,
    /// The slideshow shows captions (`slideshow.captions`).
    pub slideshow_captions: bool,
    pub people_sort: PeopleSort,
    pub places_width: f32,
    /// View > Places: the map pane beside the page is open (`placesPane`).
    pub places_pane: bool,
    /// Sidebar collections the user shut: "folders", "people", "places".
    pub collapsed_sections: BTreeSet<String>,
    /// Tree nodes the user opened or shut (`expandedNodes`).
    pub expanded_nodes: BTreeSet<String>,
    pub collapsed_roots: BTreeSet<i64>,
    /// Where the last session ended (`lastSelection`); `None` until a page has been shown.
    pub last_selection: Option<LastSelection>,
}

impl Default for UiState {
    fn default() -> Self {
        UiState {
            folder_view: FolderView::Tree,
            flat_sort: FlatSort::Date,
            flat_sort_reverse: false,
            date_order: DateOrder::default(),
            thumb_size: ThumbSize::Normal,
            thumb_caption: ThumbCaption::None,
            show_hidden: false,
            tags_panel: false,
            crop_preset: "manual".to_owned(),
            slideshow_interval: crate::viewer::SLIDESHOW_INTERVAL_DEFAULT,
            slideshow_captions: true,
            people_sort: PeopleSort::First,
            places_width: PLACES_WIDTH_DEFAULT,
            places_pane: false,
            collapsed_sections: BTreeSet::new(),
            expanded_nodes: BTreeSet::new(),
            collapsed_roots: BTreeSet::new(),
            last_selection: None,
        }
    }
}

fn strings(v: Option<&Value>) -> Option<BTreeSet<String>> {
    Some(v?.as_array()?.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect())
}

impl UiState {
    /// Read `text`, taking each field that is valid and defaulting the rest.
    pub fn parse(text: &str) -> UiState {
        let mut s = UiState::default();
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else { return s };
        let str_of = |key: &str| map.get(key).and_then(Value::as_str);
        s.folder_view = match str_of("folderView") {
            Some("flat") => FolderView::Flat,
            Some("date") => FolderView::Date,
            _ => FolderView::Tree,
        };
        s.flat_sort = match str_of("flatSort") {
            Some("name") => FlatSort::Name,
            Some("recent") => FlatSort::Recent,
            Some("size") => FlatSort::Size,
            _ => FlatSort::Date,
        };
        s.flat_sort_reverse = map.get("flatSortReverse").and_then(Value::as_bool).unwrap_or(false);
        let date = DateOrder::default();
        let flag = |key: &str, default: bool| map.get(key).and_then(Value::as_bool).unwrap_or(default);
        s.date_order = DateOrder { by_day: flag("dateByDay", date.by_day), oldest_first: flag("dateOldestFirst", date.oldest_first), reverse: flag("dateReverse", date.reverse) };
        s.thumb_size = if str_of("thumbSize") == Some("small") { ThumbSize::Small } else { ThumbSize::Normal };
        s.thumb_caption = ThumbCaption::from_key(str_of("thumbCaption"));
        s.show_hidden = map.get("showHidden").and_then(Value::as_bool).unwrap_or(false);
        s.tags_panel = map.get("tagsPanel").and_then(Value::as_bool).unwrap_or(false);
        if let Some(id) = str_of("cropPreset") {
            s.crop_preset = id.to_owned();
        }
        if let Some(n) = map.get("slideshowInterval").and_then(Value::as_f64).filter(|n| n.is_finite()) {
            s.slideshow_interval = crate::viewer::clamp_slideshow_interval(n.round() as i64);
        }
        if let Some(on) = map.get("slideshowCaptions").and_then(Value::as_bool) {
            s.slideshow_captions = on;
        }
        s.people_sort = if str_of("peopleSort") == Some("last") { PeopleSort::Last } else { PeopleSort::First };
        if let Some(w) = map.get("placesWidth").and_then(Value::as_f64).filter(|w| w.is_finite() && *w > 0.0) {
            s.places_width = w as f32;
        }
        s.places_pane = map.get("placesPane").and_then(Value::as_bool).unwrap_or(false);
        s.collapsed_sections = strings(map.get("collapsedSections")).unwrap_or_default();
        s.expanded_nodes = strings(map.get("expandedNodes")).unwrap_or_default();
        s.collapsed_roots = map
            .get("collapsedRoots")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        s.last_selection = map.get("lastSelection").and_then(LastSelection::from_json);
        s
    }

    pub fn to_json(&self) -> String {
        let mut map = Map::new();
        map.insert("folderView".into(), json!(match self.folder_view {
            FolderView::Tree => "tree",
            FolderView::Flat => "flat",
            FolderView::Date => "date",
        }));
        map.insert(
            "flatSort".into(),
            json!(match self.flat_sort {
                FlatSort::Date => "date",
                FlatSort::Name => "name",
                FlatSort::Recent => "recent",
                FlatSort::Size => "size",
            }),
        );
        map.insert("flatSortReverse".into(), json!(self.flat_sort_reverse));
        map.insert("dateByDay".into(), json!(self.date_order.by_day));
        map.insert("dateOldestFirst".into(), json!(self.date_order.oldest_first));
        map.insert("dateReverse".into(), json!(self.date_order.reverse));
        map.insert("thumbSize".into(), json!(if self.thumb_size == ThumbSize::Small { "small" } else { "normal" }));
        map.insert("thumbCaption".into(), json!(self.thumb_caption.key()));
        map.insert("showHidden".into(), json!(self.show_hidden));
        map.insert("tagsPanel".into(), json!(self.tags_panel));
        map.insert("cropPreset".into(), json!(self.crop_preset));
        map.insert("slideshowInterval".into(), json!(self.slideshow_interval));
        map.insert("slideshowCaptions".into(), json!(self.slideshow_captions));
        map.insert("peopleSort".into(), json!(if self.people_sort == PeopleSort::Last { "last" } else { "first" }));
        map.insert("placesWidth".into(), json!(self.places_width.round()));
        map.insert("placesPane".into(), json!(self.places_pane));
        map.insert("collapsedSections".into(), json!(self.collapsed_sections));
        map.insert("expandedNodes".into(), json!(self.expanded_nodes));
        map.insert("collapsedRoots".into(), json!(self.collapsed_roots));
        if let Some(last) = &self.last_selection {
            map.insert("lastSelection".into(), last.to_json());
        }
        serde_json::to_string_pretty(&Value::Object(map)).unwrap_or_default()
    }
}

/// The state, the file it lives in, and the debounce that writes it.
pub struct Store {
    pub state: UiState,
    path: PathBuf,
    saved: UiState,
    dirty_since: Option<Instant>,
}

impl Store {
    /// Load `egui-ui.json` from `data_dir`; a missing or unreadable file gives the defaults.
    pub fn load(data_dir: &Path) -> Store {
        let path = data_dir.join(FILE_NAME);
        let state = std::fs::read_to_string(&path).map(|t| UiState::parse(&t)).unwrap_or_default();
        Store { saved: state.clone(), state, path, dirty_since: None }
    }

    /// Note a change, if the state differs from what is on disk, and write it once it has
    /// been quiet for `SAVE_DELAY`. Returns how long to wait before the next call matters.
    pub fn tick(&mut self) -> Option<Duration> {
        if self.state == self.saved {
            self.dirty_since = None;
            return None;
        }
        let since = *self.dirty_since.get_or_insert_with(Instant::now);
        let waited = since.elapsed();
        if waited >= SAVE_DELAY {
            self.flush();
            None
        } else {
            Some(SAVE_DELAY - waited)
        }
    }

    /// Write now (also used on exit, so the last change is not lost to the debounce).
    pub fn flush(&mut self) {
        if self.state == self.saved {
            return;
        }
        match write_atomic(&self.path, &self.state.to_json()) {
            Ok(()) => self.saved = self.state.clone(),
            Err(e) => eprintln!("[egui] could not save {}: {e}", FILE_NAME),
        }
        self.dirty_since = None;
    }
}

/// Write `text` to a temp file beside `path`, then rename it over `path`.
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_uistate_ts() {
        let d = UiState::default();
        assert_eq!(d.folder_view, FolderView::Tree);
        assert_eq!(d.flat_sort, FlatSort::Date);
        assert!(!d.flat_sort_reverse);
        assert_eq!(d.date_order, DateOrder { by_day: true, oldest_first: false, reverse: false });
        assert_eq!(d.thumb_size, ThumbSize::Normal);
        assert_eq!(d.thumb_caption, ThumbCaption::None);
        assert!(!d.show_hidden);
        assert!(!d.tags_panel);
        assert_eq!(d.crop_preset, "manual");
        assert_eq!(d.people_sort, PeopleSort::First);
        assert_eq!(d.places_width, 360.0);
        assert!(!d.places_pane);
    }

    #[test]
    fn round_trips() {
        let s = UiState {
            folder_view: FolderView::Flat,
            flat_sort: FlatSort::Size,
            flat_sort_reverse: true,
            date_order: DateOrder { by_day: false, oldest_first: true, reverse: true },
            thumb_size: ThumbSize::Small,
            thumb_caption: ThumbCaption::Tags,
            show_hidden: true,
            tags_panel: true,
            crop_preset: "4x6".to_owned(),
            slideshow_interval: 9,
            slideshow_captions: false,
            people_sort: PeopleSort::Last,
            places_width: 412.0,
            places_pane: true,
            collapsed_sections: ["people".to_owned(), "albums".to_owned(), "tags".to_owned()].into(),
            expanded_nodes: ["1:/a".to_owned(), "1:/a/b".to_owned()].into(),
            collapsed_roots: [3, 5].into(),
            last_selection: Some(LastSelection::Folder("/a/b".to_owned())),
        };
        assert_eq!(UiState::parse(&s.to_json()), s);
    }

    #[test]
    fn the_slideshow_prefs_default_to_four_seconds_with_captions_and_clamp() {
        let d = UiState::default();
        assert_eq!((d.slideshow_interval, d.slideshow_captions), (4, true));
        let s = UiState::parse(r#"{"slideshowInterval":500,"slideshowCaptions":false}"#);
        assert_eq!((s.slideshow_interval, s.slideshow_captions), (60, false));
        assert_eq!(UiState::parse(r#"{"slideshowInterval":0}"#).slideshow_interval, 1);
        assert_eq!(UiState::parse(r#"{"slideshowInterval":"x","slideshowCaptions":"no"}"#).slideshow_interval, 4);
        assert!(UiState::parse(r#"{"slideshowCaptions":"no"}"#).slideshow_captions);
    }

    #[test]
    fn every_kind_of_last_selection_round_trips() {
        let all = [
            LastSelection::Folder("/p/x".into()),
            LastSelection::Date(Some((2009, 3))),
            LastSelection::Date(None),
            LastSelection::Album("abc".into()),
            LastSelection::Auto(Auto::Starred),
            LastSelection::Auto(Auto::Recent),
            LastSelection::Tag("beach".into()),
            LastSelection::Person(PersonSel::Person(7)),
            LastSelection::Person(PersonSel::Unnamed),
            LastSelection::Person(PersonSel::Suggestions),
            LastSelection::Person(PersonSel::Manual),
            LastSelection::Immich("srv".into()),
        ];
        for sel in all {
            assert_eq!(LastSelection::from_json(&sel.to_json()), Some(sel.clone()), "{sel:?}");
        }
        assert_eq!(LastSelection::Person(PersonSel::Person(7)).to_json().to_string(), r#"{"id":7,"kind":"person"}"#);
        assert_eq!(LastSelection::Auto(Auto::Recent).to_json().to_string(), r#"{"id":"recent","kind":"auto"}"#);
    }

    #[test]
    fn a_malformed_last_selection_is_none_and_costs_nothing_else() {
        for bad in [
            r#"{"kind":"folder"}"#,
            r#"{"kind":"folder","path":3}"#,
            r#"{"kind":"album","id":4}"#,
            r#"{"kind":"tag","tag":""}"#,
            r#"{"kind":"auto","id":"other"}"#,
            r#"{"kind":"person","id":"nobody"}"#,
            r#"{"kind":"person"}"#,
            r#"{"kind":"place","id":"x"}"#,
            r#"[1]"#,
            r#""folder""#,
        ] {
            let text = format!(r#"{{"thumbSize":"small","lastSelection":{bad}}}"#);
            let s = UiState::parse(&text);
            assert_eq!(s.last_selection, None, "{bad}");
            assert_eq!(s.thumb_size, ThumbSize::Small);
        }
        assert_eq!(UiState::parse("{}").last_selection, None);
    }

    #[test]
    fn missing_or_corrupt_input_gives_defaults() {
        assert_eq!(UiState::parse(""), UiState::default());
        assert_eq!(UiState::parse("not json"), UiState::default());
        assert_eq!(UiState::parse("[1, 2]"), UiState::default());
        assert_eq!(UiState::parse("{"), UiState::default());
    }

    #[test]
    fn the_places_pane_is_off_unless_the_file_says_true() {
        let on = UiState::parse(r#"{"placesPane":true,"placesWidth":420}"#);
        assert!(on.places_pane);
        assert_eq!(on.places_width, 420.0);
        assert!(!UiState::parse(r#"{"placesPane":"true"}"#).places_pane);
        assert!(!UiState::parse("{}").places_pane);
        let json = on.to_json();
        assert!(json.contains("\"placesPane\": true") && json.contains("\"placesWidth\": 420"), "{json}");
    }

    #[test]
    fn the_tags_panel_is_off_unless_the_file_says_true() {
        assert!(UiState::parse(r#"{"tagsPanel":true}"#).tags_panel);
        assert!(!UiState::parse(r#"{"tagsPanel":"true"}"#).tags_panel);
        assert!(!UiState::parse(r#"{"tagsPanel":false}"#).tags_panel);
        assert!(!UiState::parse("{}").tags_panel);
    }

    #[test]
    fn a_bad_field_costs_only_itself() {
        let s = UiState::parse(r#"{"folderView":"flat","flatSort":7,"thumbSize":"small","placesWidth":-4,"collapsedRoots":["x",2]}"#);
        assert_eq!(s.folder_view, FolderView::Flat);
        assert_eq!(s.flat_sort, FlatSort::Date);
        assert_eq!(s.thumb_size, ThumbSize::Small);
        assert_eq!(s.places_width, 360.0);
        assert_eq!(s.collapsed_roots, [2].into());
    }

    #[test]
    fn saves_through_a_rename_and_loads_back() {
        let dir = std::env::temp_dir().join(format!("qicasa-uistate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = Store::load(&dir);
        assert_eq!(store.state, UiState::default());
        store.state.thumb_size = ThumbSize::Small;
        store.flush();
        assert!(!dir.join("egui-ui.json.tmp").exists());
        assert_eq!(Store::load(&dir).state.thumb_size, ThumbSize::Small);
        std::fs::write(dir.join(FILE_NAME), "garbage").unwrap();
        assert_eq!(Store::load(&dir).state, UiState::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
