//! Reopening the last page on start.
//!
//! The write side lives in the app: it mirrors the page being shown into
//! `UiState::last_selection`. The read side is here: given what the library has loaded so
//! far, decide whether the saved page can be opened now, must wait for a list that has not
//! arrived, or is gone and the app should stay where it starts. Everything is advisory: a
//! deleted folder, a renamed-away album, a merged person each resolve to nothing.

use qicasa_core::pathkey::trim_key;
use std::time::Duration;

use crate::albums::Auto;
use crate::people::Selection as PersonSel;
use crate::uistate::LastSelection;

/// Give up waiting for a list that never arrives (a failed read) and open on the default page.
pub const GIVE_UP: Duration = Duration::from_secs(10);

/// What the library has loaded, as far as the restore needs it.
#[derive(Default)]
pub struct Facts {
    /// The folder listing is complete, so a path can be judged present or absent.
    pub folders_listed: bool,
    /// Paths of every root and every listed folder, without a trailing slash.
    pub folder_paths: Vec<String>,
    pub albums_loaded: bool,
    pub albums: Vec<(String, String)>,
    pub tags_loaded: bool,
    pub tags: Vec<String>,
    pub auto_loaded: bool,
    pub auto_starred: usize,
    pub auto_recent: usize,
    pub people_loaded: bool,
    pub people: Vec<i64>,
    pub unnamed_faces: i64,
    pub suggestions: i64,
    pub manual_faces: i64,
    /// The Immich album list has answered (or no server is set up).
    pub immich_loaded: bool,
    /// The server's albums as (id, name).
    pub immich_albums: Vec<(String, String)>,
}

/// What to open: the saved page with whatever its list resolved it to.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    /// A folder path (a folder with photos, a root, or a path that holds some).
    Folder(String),
    /// A month of the Date view, or its photos with no date.
    Date(Option<(i32, u8)>),
    Album { id: String, name: String },
    Auto(Auto),
    /// The tag as the list spells it.
    Tag(String),
    Person(PersonSel),
    /// A remote Immich album.
    Immich { id: String, name: String },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A list the saved page depends on has not loaded yet; ask again next frame.
    Wait,
    Open(Target),
    /// Nothing saved, or what was saved is gone: stay on the page the app starts on.
    Default,
}

fn norm(path: &str) -> &str {
    trim_key(path)
}

/// True if `path` is a listed folder or root, or a place with listed folders under it (a
/// root whose own directory holds no photos, a path segment between two folders).
pub fn folder_exists(paths: &[String], path: &str) -> bool {
    let want = norm(path);
    if want.is_empty() || want == "/" {
        return false;
    }
    paths.iter().any(|p| qicasa_core::pathkey::strip_root(p, want).is_some())
}

pub fn resolve(saved: Option<&LastSelection>, f: &Facts) -> Outcome {
    let Some(saved) = saved else { return Outcome::Default };
    let found = |t: Target| Outcome::Open(t);
    match saved {
        LastSelection::Tag(tag) => {
            if !f.tags_loaded {
                return Outcome::Wait;
            }
            match f.tags.iter().find(|t| t.to_lowercase() == tag.to_lowercase()) {
                Some(t) => found(Target::Tag(t.clone())),
                None => Outcome::Default,
            }
        }
        LastSelection::Auto(a) => {
            if !f.auto_loaded {
                return Outcome::Wait;
            }
            let count = if *a == Auto::Starred { f.auto_starred } else { f.auto_recent };
            if count > 0 {
                found(Target::Auto(*a))
            } else {
                Outcome::Default
            }
        }
        LastSelection::Album(id) => {
            if !f.albums_loaded {
                return Outcome::Wait;
            }
            match f.albums.iter().find(|(i, _)| i == id) {
                Some((id, name)) => found(Target::Album { id: id.clone(), name: name.clone() }),
                None => Outcome::Default,
            }
        }
        LastSelection::Person(sel) => {
            if !f.people_loaded {
                return Outcome::Wait;
            }
            let there = match sel {
                PersonSel::Person(id) => f.people.contains(id),
                PersonSel::Unnamed => f.unnamed_faces > 0,
                PersonSel::Suggestions => f.suggestions > 0,
                PersonSel::Manual => f.manual_faces > 0,
            };
            if there {
                found(Target::Person(*sel))
            } else {
                Outcome::Default
            }
        }
        LastSelection::Immich(id) => {
            if !f.immich_loaded {
                return Outcome::Wait;
            }
            // A server that is down or has dropped the album leaves no list to find it in.
            match f.immich_albums.iter().find(|(i, _)| i == id) {
                Some((id, name)) => found(Target::Immich { id: id.clone(), name: name.clone() }),
                None => Outcome::Default,
            }
        }
        // A month that has since emptied leaves the grid at the top, so there is nothing to check.
        LastSelection::Date(month) => {
            if f.folders_listed {
                found(Target::Date(*month))
            } else {
                Outcome::Wait
            }
        }
        LastSelection::Folder(path) => {
            if !f.folders_listed {
                return Outcome::Wait;
            }
            if folder_exists(&f.folder_paths, path) {
                found(Target::Folder(norm(path).to_owned()))
            } else {
                Outcome::Default
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded() -> Facts {
        Facts {
            folders_listed: true,
            folder_paths: vec!["/p/2020".into(), "/p/2020/trip".into(), "/q/".into()],
            albums_loaded: true,
            albums: vec![("a1".into(), "Family".into())],
            tags_loaded: true,
            tags: vec!["Beach".into()],
            auto_loaded: true,
            auto_starred: 3,
            auto_recent: 0,
            people_loaded: true,
            people: vec![7],
            unnamed_faces: 5,
            suggestions: 0,
            manual_faces: 0,
            immich_loaded: true,
            immich_albums: vec![("r1".into(), "Holiday".into())],
        }
    }

    #[test]
    fn nothing_saved_stays_on_the_default_page() {
        assert_eq!(resolve(None, &loaded()), Outcome::Default);
        assert_eq!(resolve(None, &Facts::default()), Outcome::Default);
    }

    #[test]
    fn a_present_target_opens() {
        let f = loaded();
        assert_eq!(resolve(Some(&LastSelection::Album("a1".into())), &f), Outcome::Open(Target::Album { id: "a1".into(), name: "Family".into() }));
        assert_eq!(resolve(Some(&LastSelection::Auto(Auto::Starred)), &f), Outcome::Open(Target::Auto(Auto::Starred)));
        assert_eq!(resolve(Some(&LastSelection::Person(PersonSel::Person(7))), &f), Outcome::Open(Target::Person(PersonSel::Person(7))));
        assert_eq!(resolve(Some(&LastSelection::Person(PersonSel::Unnamed)), &f), Outcome::Open(Target::Person(PersonSel::Unnamed)));
        assert_eq!(resolve(Some(&LastSelection::Folder("/p/2020/trip".into())), &f), Outcome::Open(Target::Folder("/p/2020/trip".into())));
    }

    #[test]
    fn a_tag_matches_without_regard_to_case_and_opens_as_the_list_spells_it() {
        assert_eq!(resolve(Some(&LastSelection::Tag("beach".into())), &loaded()), Outcome::Open(Target::Tag("Beach".into())));
    }

    #[test]
    fn a_target_that_is_gone_falls_back() {
        let f = loaded();
        for gone in [
            LastSelection::Album("deleted".into()),
            LastSelection::Tag("nothing".into()),
            LastSelection::Auto(Auto::Recent),
            LastSelection::Person(PersonSel::Person(99)),
            LastSelection::Person(PersonSel::Suggestions),
            LastSelection::Person(PersonSel::Manual),
            LastSelection::Folder("/p/removed".into()),
            LastSelection::Folder("/p/20".into()),
            LastSelection::Folder("".into()),
        ] {
            assert_eq!(resolve(Some(&gone), &f), Outcome::Default, "{gone:?}");
        }
    }

    #[test]
    fn a_list_still_loading_means_wait_for_that_kind_only() {
        let mut f = loaded();
        f.albums_loaded = false;
        assert_eq!(resolve(Some(&LastSelection::Album("a1".into())), &f), Outcome::Wait);
        // Another kind is not held up by it.
        assert!(matches!(resolve(Some(&LastSelection::Tag("beach".into())), &f), Outcome::Open(_)));
        let nothing = Facts::default();
        for sel in [
            LastSelection::Folder("/p".into()),
            LastSelection::Tag("t".into()),
            LastSelection::Auto(Auto::Starred),
            LastSelection::Person(PersonSel::Person(1)),
        ] {
            assert_eq!(resolve(Some(&sel), &nothing), Outcome::Wait, "{sel:?}");
        }
    }

    #[test]
    fn a_folder_is_there_if_it_is_listed_a_root_or_holds_listed_folders() {
        let paths = vec!["/p/2020/trip".to_owned(), "/q/".to_owned()];
        // A path segment with listed folders beneath it, and a root with a trailing slash.
        assert!(folder_exists(&paths, "/p/2020"));
        assert!(folder_exists(&paths, "/p/2020/"));
        assert!(folder_exists(&paths, "/q"));
        // A prefix that is not a whole segment is a different folder.
        assert!(!folder_exists(&paths, "/p/20"));
        assert!(!folder_exists(&paths, "/"));
    }

    #[test]
    fn a_folder_is_there_with_drive_and_share_roots() {
        let paths = vec!["C:/".to_owned(), "D:/photos/a".to_owned(), "//srv/share".to_owned()];
        assert!(folder_exists(&paths, "C:/"));
        assert!(!folder_exists(&paths, "C:/x"));
        assert!(folder_exists(&paths, "D:/photos"));
        assert!(folder_exists(&paths, "D:/"));
        assert!(!folder_exists(&paths, "E:/"));
        assert!(folder_exists(&paths, "//srv/share/"));
        assert!(!folder_exists(&paths, "//srv/sh"));
    }

    #[test]
    fn a_remote_album_opens_once_the_list_has_it_and_waits_for_the_list() {
        let saved = LastSelection::Immich("r1".into());
        assert_eq!(resolve(Some(&saved), &loaded()), Outcome::Open(Target::Immich { id: "r1".into(), name: "Holiday".into() }));
        assert_eq!(resolve(Some(&saved), &Facts::default()), Outcome::Wait);
        // The list came back without it (an album removed, or the server down): the default page.
        let mut gone = loaded();
        gone.immich_albums.clear();
        assert_eq!(resolve(Some(&saved), &gone), Outcome::Default);
    }
}
