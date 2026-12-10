//! Albums, Picasa's two built-in albums and tags, as the app handles them: what the
//! sidebar lists (`sidebar`), the page that shows one of them (`surface`), and the
//! writes that change them. Every write runs on its own thread and ends in core's
//! `albums:changed`, which the library turns into a re-read of every view.

pub mod sidebar;
pub mod surface;

use qicasa_core::api;
use qicasa_core::db::{AlbumRow, SearchFilter};

use crate::library::Library;

/// An album's id as a `Copy` value, so a `Command` can name the album it acts on.
/// A hash of the id string (FNV-1a), looked up again when the command runs.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub struct AlbumKey(pub u64);

impl AlbumKey {
    pub fn of(id: &str) -> AlbumKey {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in id.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        AlbumKey(h)
    }
}

/// Picasa's two built-in albums.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Auto {
    Starred,
    Recent,
}

/// "Recently Updated" window: 30 days (`RECENTLY_UPDATED_DAYS`).
pub const RECENT_DAYS: i64 = 30;

impl Auto {
    pub fn label(self) -> &'static str {
        match self {
            Auto::Starred => "Starred Photos",
            Auto::Recent => "Recently Updated",
        }
    }

    /// The search that fills the album (`autoAlbumFilter`).
    pub fn filter(self) -> SearchFilter {
        match self {
            Auto::Starred => SearchFilter { min_rating: Some(1), ..SearchFilter::default() },
            Auto::Recent => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
                SearchFilter { updated_since: Some(now - RECENT_DAYS * 24 * 3600 * 1000), ..SearchFilter::default() }
            }
        }
    }
}

/// What the library page can show instead of a folder: one of these (an album, an auto
/// album or a tag, never more than one at once), or the matches of a search.
#[derive(Clone, Debug)]
pub enum Source {
    Album { id: String, name: String },
    Auto(Auto),
    Tag(String),
    /// A nearest-city group of the sidebar's Places collection.
    Place(String),
    /// The header search box's matches.
    Search(crate::search::Spec),
}

impl Source {
    /// The same page: an album by id (a rename keeps it), a tag without regard to case.
    pub fn is(&self, other: &Source) -> bool {
        match (self, other) {
            (Source::Album { id: a, .. }, Source::Album { id: b, .. }) => a == b,
            (Source::Auto(a), Source::Auto(b)) => a == b,
            (Source::Tag(a), Source::Tag(b)) => a.to_lowercase() == b.to_lowercase(),
            (Source::Place(a), Source::Place(b)) => a == b,
            (Source::Search(a), Source::Search(b)) => a == b,
            _ => false,
        }
    }

    /// The bar over an auto album or tag page; an album page has none.
    pub fn title(&self) -> Option<String> {
        match self {
            Source::Album { .. } | Source::Search(_) => None,
            Source::Auto(a) => Some(a.label().to_owned()),
            Source::Tag(t) => Some(format!("Tag: {t}")),
            Source::Place(p) => Some(format!("Place: {p}")),
        }
    }

    pub fn album_id(&self) -> Option<&str> {
        match self {
            Source::Album { id, .. } => Some(id),
            _ => None,
        }
    }

    /// For the smoke script's summary line.
    pub fn summary(&self) -> String {
        match self {
            Source::Album { name, .. } => format!("album:{name}"),
            Source::Auto(a) => format!("auto:{}", a.label()),
            Source::Tag(t) => format!("tag:{t}"),
            Source::Place(p) => format!("place:{p}"),
            Source::Search(s) => format!("search:text={:?},star={},loc={},from={:?},to={:?},scope={:?}", s.text, s.min_rating.is_some(), s.has_location, s.date_from, s.date_to, s.folder_prefix),
        }
    }
}

/// The albums by name, ignoring case, as the sidebar lists them.
pub fn sorted(albums: &[AlbumRow]) -> Vec<&AlbumRow> {
    let mut v: Vec<&AlbumRow> = albums.iter().collect();
    v.sort_by_key(|a| a.name.to_lowercase());
    v
}

/// The album a key names.
pub fn find(albums: &[AlbumRow], key: AlbumKey) -> Option<&AlbumRow> {
    albums.iter().find(|a| AlbumKey::of(&a.id) == key)
}

/// "New album", or "New album 2", "New album 3"... when that name is taken, for Add to Album > New Album.
pub fn default_name(existing: &[AlbumRow]) -> String {
    let taken: std::collections::HashSet<&str> = existing.iter().map(|a| a.name.as_str()).collect();
    let base = "New album";
    let mut name = base.to_owned();
    let mut n = 2;
    while taken.contains(name.as_str()) {
        name = format!("{base} {n}");
        n += 1;
    }
    name
}

/// File > New Album, Rename and Delete take the name as typed, trimmed; nothing for a blank one.
pub fn clean_name(typed: &str) -> Option<String> {
    let t = typed.trim();
    (!t.is_empty()).then(|| t.to_owned())
}

fn spawn<T: Send + 'static>(lib: &Library, what: &'static str, job: impl FnOnce(&qicasa_core::AppState, &crate::library::EguiEmitter) -> Result<T, String> + Send + 'static) {
    let (state, emitter) = (lib.state(), lib.emitter());
    std::thread::spawn(move || {
        if let Err(e) = job(&state, &emitter) {
            eprintln!("[egui] {what} failed: {e}");
        }
    });
}

pub fn create(lib: &Library, name: String) {
    spawn(lib, "create_album", move |s, e| api::albums::create_album(s, e, name).map(|_| ()));
}

pub fn rename(lib: &Library, id: String, name: String) {
    spawn(lib, "rename_album", move |s, e| api::albums::rename_album(s, e, id, name));
}

pub fn delete(lib: &Library, id: String) {
    spawn(lib, "delete_album", move |s, e| api::albums::delete_album(s, e, id));
}

pub fn add(lib: &Library, id: String, file_ids: Vec<i64>) {
    if file_ids.is_empty() {
        return;
    }
    spawn(lib, "add_to_album", move |s, e| api::albums::add_to_album(s, e, id, file_ids));
}

/// Add to Album > New Album: an album with a default name, then the photos into it
/// ; the user renames it from the sidebar.
pub fn create_and_add(lib: &Library, file_ids: Vec<i64>) {
    if file_ids.is_empty() {
        return;
    }
    let name = default_name(&lib.albums);
    spawn(lib, "create_album/add_to_album", move |s, e| {
        let album = api::albums::create_album(s, e, name)?;
        api::albums::add_to_album(s, e, album.id, file_ids)
    });
}

/// Remove from Album, by hash: a photo not yet hashed cannot be matched and is skipped.
pub fn remove(lib: &Library, id: String, hashes: Vec<String>) {
    if hashes.is_empty() {
        return;
    }
    spawn(lib, "remove_from_album", move |s, e| api::albums::remove_from_album(s, e, id, hashes));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(id: &str, name: &str) -> AlbumRow {
        AlbumRow { id: id.to_owned(), name: name.to_owned(), photo_count: 0, updated: 0 }
    }

    #[test]
    fn keys_are_stable_and_tell_ids_apart() {
        assert_eq!(AlbumKey::of("abc"), AlbumKey::of("abc"));
        assert_ne!(AlbumKey::of("abc"), AlbumKey::of("abd"));
        let list = [album("one", "A"), album("two", "B")];
        assert_eq!(find(&list, AlbumKey::of("two")).map(|a| a.name.as_str()), Some("B"));
        assert!(find(&list, AlbumKey::of("three")).is_none());
    }

    #[test]
    fn albums_sort_by_name_ignoring_case() {
        let list = [album("1", "zoo"), album("2", "Apple"), album("3", "banana")];
        let names: Vec<&str> = sorted(&list).iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Apple", "banana", "zoo"]);
    }

    #[test]
    fn the_default_name_skips_taken_ones() {
        assert_eq!(default_name(&[]), "New album");
        assert_eq!(default_name(&[album("1", "New album")]), "New album 2");
        assert_eq!(default_name(&[album("1", "New album"), album("2", "New album 2"), album("3", "Other")]), "New album 3");
        // A gap is filled: only taken names count.
        assert_eq!(default_name(&[album("1", "New album"), album("2", "New album 3")]), "New album 2");
    }

    #[test]
    fn typed_names_are_trimmed_and_blank_is_nothing() {
        assert_eq!(clean_name("  Trip \n").as_deref(), Some("Trip"));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name(""), None);
    }

    #[test]
    fn a_source_is_the_same_page_across_a_rename_or_a_case_change() {
        let a = Source::Album { id: "1".into(), name: "Old".into() };
        assert!(a.is(&Source::Album { id: "1".into(), name: "New".into() }));
        assert!(!a.is(&Source::Album { id: "2".into(), name: "Old".into() }));
        assert!(Source::Tag("Beach".into()).is(&Source::Tag("beach".into())));
        assert!(!Source::Auto(Auto::Starred).is(&Source::Auto(Auto::Recent)));
        assert!(!a.is(&Source::Tag("1".into())));
    }

    #[test]
    fn a_search_is_the_same_page_only_for_the_same_query() {
        let a = crate::search::Spec { text: Some("x".into()), ..Default::default() };
        let b = crate::search::Spec { text: Some("y".into()), ..Default::default() };
        assert!(Source::Search(a.clone()).is(&Source::Search(a.clone())));
        assert!(!Source::Search(a.clone()).is(&Source::Search(b)));
        assert!(!Source::Search(a.clone()).is(&Source::Tag("x".into())));
        assert_eq!(Source::Search(a).title(), None);
    }

    #[test]
    fn only_auto_albums_and_tags_have_a_title_bar() {
        assert_eq!(Source::Album { id: "1".into(), name: "x".into() }.title(), None);
        assert_eq!(Source::Auto(Auto::Recent).title().as_deref(), Some("Recently Updated"));
        assert_eq!(Source::Tag("beach".into()).title().as_deref(), Some("Tag: beach"));
    }

    #[test]
    fn the_auto_filters_match_their_definitions() {
        assert_eq!(Auto::Starred.filter().min_rating, Some(1));
        assert!(Auto::Starred.filter().updated_since.is_none());
        assert!(Auto::Recent.filter().updated_since.is_some_and(|t| t > 0));
    }
}
