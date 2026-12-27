//! Every user action as one `Command`, the table of keys that fire them, and
//! the menus built from both. The menu bar, the right-click menus and the
//! keyboard all end in `App::dispatch`, and a menu item's shortcut text is
//! read from the key table, so what a menu says and what the keys do cannot
//! disagree.
//!
//! Actions whose dialog or feature is not built yet are still listed, in their
//! usual place, and shown disabled with `NOT_BUILT` as the hover note.
//! `Command::built` is the single switch: when one gets built, it flips there
//! and the menus, keys and dispatch follow.

use eframe::egui::{self, Key};

use crate::albums::AlbumKey;
use crate::imports::Target;
use crate::dates::DateOrder;
use crate::order::{FlatSort, FolderView};
pub use crate::uistate::ThumbCaption;
use crate::uistate::ThumbSize;

pub const NOT_BUILT: &str = "Not in this build yet";
pub const CLOSE_VIEWER: &str = "Close the viewer first";
const NEED_PHOTO: &str = "Select a photo first";
const NEED_FOLDER: &str = "Select a folder in the folder view";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Command {
    // File
    NewAlbum,
    AddFolder,
    MoveToNewFolder,
    Rename,
    Export,
    ContactSheet,
    ShowInFileManager,
    Trash,
    Exit,
    // Edit
    UndoRotate,
    RedoRotate,
    CopyEffects,
    PasteEffects,
    SelectAll,
    SelectStarred,
    InvertSelection,
    ClearSelection,
    // View
    OpenViewer,
    Slideshow,
    ToggleTags,
    ShowPlaces,
    HiddenPictures,
    Caption(ThumbCaption),
    FolderView(FolderView),
    FlatSort(FlatSort),
    /// The Date view's headings: days inside each month, or months alone.
    DateByDay(bool),
    /// The Date view's months from the oldest, or from the newest.
    DateOldestFirst(bool),
    ReverseSort,
    ThumbSize(ThumbSize),
    Fullscreen,
    // Folder
    EditDescription,
    FolderProperties,
    HideFolder,
    RescanFolder,
    ShowFolderInFileManager,
    RemoveFolder,
    // Picture
    ToggleStar,
    RotateCw,
    RotateCcw,
    SetCaption,
    /// Add to Album > an album, named by its key.
    AddToAlbum(AlbumKey),
    /// Add to Album > New Album...: an album with a default name, holding the photos.
    AddToNewAlbum,
    /// Remove from Album, on an album page.
    RemoveFromAlbum,
    AdjustDate,
    ShowOnMap,
    HidePhoto,
    UndoAllEdits,
    SplitFolder,
    // Tools
    FolderManager,
    RescanAll,
    ImportPicasa(Target),
    ImportXmpFaces(Target),
    Recluster,
    Settings,
    // Album (the Folder menu on an album page, and an album row's right-click menu)
    RenameAlbum(AlbumKey),
    DeleteAlbum(AlbumKey),
    ExportAlbum(AlbumKey),
    ContactSheetAlbum(AlbumKey),
    // Help
    Shortcuts,
    CheckForUpdates,
    About,
}

impl Command {
    /// False for the actions that wait on a dialog or feature this app
    /// does not have yet: their menu items are shown disabled.
    pub fn built(self) -> bool {
        use Command::*;
        match self {
            Exit | Trash | UndoRotate | RedoRotate | SelectAll | SelectStarred | InvertSelection | ClearSelection | OpenViewer | ShowPlaces
            | FolderView(_) | FlatSort(_) | DateByDay(_) | DateOldestFirst(_) | ReverseSort | ThumbSize(_) | Fullscreen | RescanFolder | ToggleStar | RotateCw | RotateCcw | ShowOnMap
            | UndoAllEdits | RescanAll | Recluster | Shortcuts | CheckForUpdates | About | MoveToNewFolder | Rename | ShowInFileManager | CopyEffects | PasteEffects
            | HiddenPictures | Caption(_) | EditDescription | FolderProperties | HideFolder | ShowFolderInFileManager | RemoveFolder | SetCaption
            | AdjustDate | HidePhoto | SplitFolder | AddFolder | FolderManager | ImportPicasa(_) | ImportXmpFaces(_) | Settings | NewAlbum | ToggleTags
            | AddToAlbum(_) | AddToNewAlbum | RemoveFromAlbum | RenameAlbum(_) | DeleteAlbum(_) | Export | ExportAlbum(_) | ContactSheet | ContactSheetAlbum(_) | Slideshow => true,
        }
    }

    /// Every command, once (the payload ones with each of their values), for the tests.
    #[cfg(test)]
    pub fn all() -> Vec<Command> {
        use Command::*;
        let mut v = vec![
            NewAlbum, AddFolder, MoveToNewFolder, Rename, Export, ContactSheet, ShowInFileManager, Trash, Exit, UndoRotate, RedoRotate, CopyEffects,
            PasteEffects, SelectAll, SelectStarred, InvertSelection, ClearSelection, OpenViewer, Slideshow, ToggleTags, ShowPlaces, HiddenPictures,
            ReverseSort, Fullscreen, EditDescription, FolderProperties, HideFolder, RescanFolder, ShowFolderInFileManager, RemoveFolder, ToggleStar,
            RotateCw, RotateCcw, SetCaption, AddToAlbum(AlbumKey(1)), AddToNewAlbum, RemoveFromAlbum, RenameAlbum(AlbumKey(1)), DeleteAlbum(AlbumKey(1)),
            ExportAlbum(AlbumKey(1)), ContactSheetAlbum(AlbumKey(1)), AdjustDate, ShowOnMap, HidePhoto, UndoAllEdits, SplitFolder, FolderManager, RescanAll,
            ImportPicasa(Target::All), ImportPicasa(Target::Root(1)), ImportXmpFaces(Target::All), ImportXmpFaces(Target::Root(1)), Recluster, Settings,
            Shortcuts, CheckForUpdates, About, ThumbSize(self::ThumbSize::Small), ThumbSize(self::ThumbSize::Normal),
        ];
        v.extend([ThumbCaption::None, ThumbCaption::Filename, ThumbCaption::Caption, ThumbCaption::Tags, ThumbCaption::Resolution].map(Caption));
        v.extend([crate::order::FolderView::Tree, crate::order::FolderView::Flat, crate::order::FolderView::Date].map(Command::FolderView));
        v.extend(crate::order::FlatSort::ALL.map(Command::FlatSort));
        v.extend([true, false].map(Command::DateByDay));
        v.extend([true, false].map(Command::DateOldestFirst));
        v
    }
}

/// A command named in a smoke script (`cmd:Name` or `cmd:Name,arg`), for runs that cannot click a menu.
pub fn parse_smoke(spec: &str) -> Option<Command> {
    let (name, arg) = spec.split_once(',').unwrap_or((spec, ""));
    let target = || if arg == "all" || arg.is_empty() { Some(Target::All) } else { arg.parse().ok().map(Target::Root) };
    Some(match name {
        "AddFolder" => Command::AddFolder,
        "NewAlbum" => Command::NewAlbum,
        "ToggleTags" => Command::ToggleTags,
        "AddToNewAlbum" => Command::AddToNewAlbum,
        "RemoveFromAlbum" => Command::RemoveFromAlbum,
        "SelectAll" => Command::SelectAll,
        "TreeView" => Command::FolderView(FolderView::Tree),
        "FlatView" => Command::FolderView(FolderView::Flat),
        "ReverseSort" => Command::ReverseSort,
        "GroupByDay" => Command::DateByDay(true),
        "GroupByMonth" => Command::DateByDay(false),
        "NewestMonths" => Command::DateOldestFirst(false),
        "OldestMonths" => Command::DateOldestFirst(true),
        "DateView" => Command::FolderView(FolderView::Date),
        "FolderManager" => Command::FolderManager,
        "Settings" => Command::Settings,
        "About" => Command::About,
        "CheckForUpdates" => Command::CheckForUpdates,
        "RescanAll" => Command::RescanAll,
        "Export" => Command::Export,
        "Slideshow" => Command::Slideshow,
        "ContactSheet" => Command::ContactSheet,
        "ShowPlaces" => Command::ShowPlaces,
        "ImportPicasa" => Command::ImportPicasa(target()?),
        "ImportXmpFaces" => Command::ImportXmpFaces(target()?),
        _ => return None,
    })
}

// ── Keys ────────────────────────────────────────────────────────────────────

/// Where a key works. The viewer keeps its own keys while it is open; they are
/// listed in the Shortcuts dialog but handled there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    /// The library page, with the viewer closed.
    Grid,
    /// Anywhere, whoever else has the keyboard (but not while a text box does).
    Global,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Binding {
    pub cmd: Command,
    pub ctrl: bool,
    pub shift: bool,
    pub key: Key,
    pub scope: Scope,
}

const fn bind(cmd: Command, ctrl: bool, shift: bool, key: Key, scope: Scope) -> Binding {
    Binding { cmd, ctrl, shift, key, scope }
}

/// The key each command's menu item quotes.
pub const PRIMARY: &[Binding] = &[
    bind(Command::ThumbSize(ThumbSize::Small), true, false, Key::Num1, Scope::Grid),
    bind(Command::ThumbSize(ThumbSize::Normal), true, false, Key::Num2, Scope::Grid),
    bind(Command::OpenViewer, true, false, Key::Num3, Scope::Grid),
    // Global: from an open photo, Ctrl+4 turns the viewer into a slideshow on that photo.
    bind(Command::Slideshow, true, false, Key::Num4, Scope::Global),
    bind(Command::ToggleStar, true, false, Key::Num8, Scope::Grid),
    bind(Command::Trash, false, false, Key::Delete, Scope::Grid),
    bind(Command::RotateCw, true, false, Key::R, Scope::Grid),
    bind(Command::RotateCcw, true, true, Key::R, Scope::Grid),
    bind(Command::UndoRotate, true, false, Key::Z, Scope::Grid),
    bind(Command::RedoRotate, true, true, Key::Z, Scope::Grid),
    // Copy and Paste Effects stay live with the viewer open (only the grid-level items grey).
    bind(Command::CopyEffects, true, true, Key::C, Scope::Global),
    bind(Command::PasteEffects, true, true, Key::V, Scope::Global),
    bind(Command::SelectAll, true, false, Key::A, Scope::Grid),
    bind(Command::ClearSelection, true, false, Key::D, Scope::Grid),
    bind(Command::InvertSelection, true, false, Key::I, Scope::Grid),
    bind(Command::ShowInFileManager, true, false, Key::Enter, Scope::Global),
    bind(Command::Rename, false, false, Key::F2, Scope::Grid),
    bind(Command::NewAlbum, true, false, Key::N, Scope::Grid),
    bind(Command::Export, true, true, Key::S, Scope::Grid),
    bind(Command::ContactSheet, true, true, Key::P, Scope::Grid),
    bind(Command::ToggleTags, true, false, Key::T, Scope::Grid),
    bind(Command::Exit, true, false, Key::Q, Scope::Global),
    bind(Command::Shortcuts, false, false, Key::F1, Scope::Global),
    bind(Command::Fullscreen, false, false, Key::F11, Scope::Global),
];

/// Further keys for a command that its menu item does not quote.
pub const ALIASES: &[Binding] = &[
    bind(Command::OpenViewer, false, false, Key::Enter, Scope::Grid),
    bind(Command::ToggleStar, false, false, Key::Space, Scope::Grid),
    bind(Command::RedoRotate, true, false, Key::Y, Scope::Grid),
    bind(Command::ClearSelection, false, false, Key::Escape, Scope::Grid),
];

fn key_name(key: Key) -> &'static str {
    match key {
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num8 => "8",
        Key::Delete => "Delete",
        Key::Enter => "Enter",
        Key::Space => "Space",
        Key::Escape => "Escape",
        Key::F1 => "F1",
        Key::F2 => "F2",
        Key::F11 => "F11",
        Key::A => "A",
        Key::C => "C",
        Key::D => "D",
        Key::I => "I",
        Key::N => "N",
        Key::P => "P",
        Key::Q => "Q",
        Key::R => "R",
        Key::S => "S",
        Key::T => "T",
        Key::V => "V",
        Key::Y => "Y",
        Key::Z => "Z",
        _ => "?",
    }
}

impl Binding {
    /// "Ctrl+Shift+R" style, as `KEY` spells them.
    pub fn text(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("Ctrl+");
        }
        if self.shift {
            s.push_str("Shift+");
        }
        s.push_str(key_name(self.key));
        s
    }
}

/// The shortcut a command's menu item shows.
pub fn shortcut(cmd: Command) -> Option<String> {
    PRIMARY.iter().find(|b| b.cmd == cmd).map(Binding::text)
}

/// Take the first binding pressed this frame, with exactly its modifiers (so
/// Ctrl+R and Ctrl+Shift+R are told apart whatever order they are tried in).
/// `in_scope` says which scopes are live now; a text box having the focus
/// blocks everything.
pub fn take_pressed(ctx: &egui::Context, grid_live: bool) -> Option<Command> {
    if ctx.egui_wants_keyboard_input() {
        return None;
    }
    ctx.input_mut(|i| {
        for b in PRIMARY.iter().chain(ALIASES) {
            if b.scope == Scope::Grid && !grid_live {
                continue;
            }
            let at = i.events.iter().position(|e| {
                matches!(e, egui::Event::Key { key, pressed: true, modifiers, .. }
                    if *key == b.key && modifiers.command == b.ctrl && modifiers.shift == b.shift && !modifiers.alt)
            });
            if let Some(at) = at {
                i.events.remove(at);
                return Some(b.cmd);
            }
        }
        None
    })
}

// ── What the menus need to know ─────────────────────────────────────────────

/// The app as the menus see it, read once per frame.
#[derive(Clone, Default)]
pub struct MenuCtx {
    pub viewer_open: bool,
    /// Photos the Picture and File items act on: the selection, or the viewer's photo.
    pub targets: usize,
    pub all_starred: bool,
    pub located: bool,
    /// How many of the targets have edits.
    pub edited: usize,
    /// How many of the targets are videos, which take no image edits.
    pub videos: usize,
    pub can_undo_rotate: bool,
    pub can_redo_rotate: bool,
    /// The library page is up (the grid's selection is what the selection items act on).
    pub library_page: bool,
    pub selection: usize,
    pub places_open: bool,
    /// The folder the Folder menu acts on, if one is highlighted.
    pub folder: Option<FolderCtx>,
    pub roots: usize,
    /// Every library root, for the import submenus.
    pub root_list: Vec<RootItem>,
    pub view: Option<FolderView>,
    pub flat_sort: Option<FlatSort>,
    /// Reverse Sort, for the view showing.
    pub reverse: bool,
    pub date_order: DateOrder,
    pub thumb: Option<ThumbSize>,
    pub caption: Option<ThumbCaption>,
    pub show_hidden: bool,
    /// The photo the menu is about (the clicked one, the viewer's, the focused one) is hidden.
    pub anchor_hidden: bool,
    /// Exactly one photo is a target and it has edits: Copy All Effects has a source.
    pub copy_source: bool,
    /// Copy All Effects has been used this session.
    pub copied: bool,
    /// A photo grid is up with a selection to act on: the library page, or an album, auto album or tag page.
    pub grid_page: bool,
    /// Every album by name, for Add to Album.
    pub albums: Vec<(AlbumKey, String)>,
    /// The album page showing, if one is: its key and name. The Folder menu becomes the Album menu.
    pub active_album: Option<(AlbumKey, String)>,
    /// The Tags panel is open.
    pub tags_open: bool,
    /// The page showing has photos a slideshow could play.
    pub can_slideshow: bool,
    /// The window is full screen (View > Full Screen, F11).
    pub fullscreen: bool,
}

/// A library root as the import submenus list it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootItem {
    pub id: i64,
    pub name: String,
    pub path: String,
    pub online: bool,
}

#[derive(Clone, Copy, Default)]
pub struct FolderCtx {
    /// Its library root is online, so Rescan Folder has something to rescan.
    pub rescannable: bool,
    pub hidden: bool,
}

/// Whether a command can run now, and if not, why.
pub enum Avail {
    Ok,
    Off(&'static str),
}

impl MenuCtx {
    pub fn avail(&self, cmd: Command) -> Avail {
        use Command::*;
        if !cmd.built() {
            return Avail::Off(NOT_BUILT);
        }
        // Grid-level items stay in place but grey while the viewer is open.
        let grid_level = matches!(
            cmd,
            UndoRotate | RedoRotate | SelectAll | SelectStarred | InvertSelection | ClearSelection | OpenViewer | ShowPlaces | FolderView(_) | FlatSort(_) | DateByDay(_) | DateOldestFirst(_)
                | ReverseSort | ThumbSize(_) | RescanFolder | MoveToNewFolder | SplitFolder | Rename | HiddenPictures | Caption(_) | EditDescription
                | FolderProperties | HideFolder | ShowFolderInFileManager | RemoveFolder | NewAlbum | RenameAlbum(_) | DeleteAlbum(_) | ToggleTags
        );
        if self.viewer_open && grid_level {
            return Avail::Off(CLOSE_VIEWER);
        }
        let need_photo = if self.targets == 0 { Avail::Off(NEED_PHOTO) } else { Avail::Ok };
        match cmd {
            UndoRotate if !self.can_undo_rotate => Avail::Off("Nothing to undo"),
            RedoRotate if !self.can_redo_rotate => Avail::Off("Nothing to redo"),
            UndoRotate | RedoRotate => Avail::Ok,
            SelectAll | SelectStarred | InvertSelection if !self.grid_page => Avail::Off("Open the library first"),
            ClearSelection if self.selection == 0 || !self.grid_page => Avail::Off(NEED_PHOTO),
            OpenViewer if self.selection == 0 || !self.grid_page => Avail::Off(NEED_PHOTO),
            RotateCw | RotateCcw | PasteEffects if self.videos > 0 => Avail::Off("Not available for videos"),
            // Moving photos to a new folder belongs to the folder view alone.
            MoveToNewFolder | SplitFolder if !self.library_page => Avail::Off("Only in the folder view"),
            DateByDay(_) | DateOldestFirst(_) if self.view != Some(crate::order::FolderView::Date) => Avail::Off("Only in the Date view"),
            FlatSort(_) if self.view != Some(crate::order::FolderView::Flat) => Avail::Off("Only in the flat folder view"),
            ReverseSort if self.view == Some(crate::order::FolderView::Tree) => Avail::Off("Not in the tree view"),
            // Splitting cuts a folder in its own order, and the description box is in a folder's header.
            SplitFolder | EditDescription if self.view == Some(crate::order::FolderView::Date) => Avail::Off("Not in the Date view"),
            Trash | ToggleStar | RotateCw | RotateCcw | SetCaption | AdjustDate | HidePhoto | ShowInFileManager | MoveToNewFolder | SplitFolder | AddToAlbum(_) | AddToNewAlbum | Export | ContactSheet => need_photo,
            Slideshow if !self.viewer_open && !self.can_slideshow => Avail::Off("No photos to show"),
            RemoveFromAlbum if self.active_album.is_none() => Avail::Off("Open an album first"),
            RemoveFromAlbum => need_photo,
            Rename if self.targets > 1 => Avail::Off("Select one photo"),
            Rename => need_photo,
            CopyEffects if !self.copy_source => Avail::Off("Select one photo that has edits"),
            PasteEffects if !self.copied => Avail::Off("Copy the effects of a photo first"),
            PasteEffects => need_photo,
            EditDescription | FolderProperties | HideFolder | ShowFolderInFileManager | RemoveFolder if self.folder.is_none() => Avail::Off(NEED_FOLDER),
            ShowOnMap if !self.located => Avail::Off("The selected photo has no location"),
            ShowOnMap => need_photo,
            UndoAllEdits if self.edited == 0 => Avail::Off("No edits to undo"),
            RescanFolder => match self.folder {
                None => Avail::Off(NEED_FOLDER),
                Some(f) if !f.rescannable => Avail::Off("Its library folder is offline"),
                Some(_) => Avail::Ok,
            },
            RescanAll if self.roots == 0 => Avail::Off("No folders yet"),
            ImportPicasa(t) | ImportXmpFaces(t) => match t {
                Target::All if !self.root_list.iter().any(|r| r.online) => Avail::Off(if self.roots == 0 { "No folders yet" } else { "Every library folder is offline" }),
                Target::Root(id) if !self.root_list.iter().any(|r| r.id == id && r.online) => Avail::Off("Its library folder is offline"),
                _ => Avail::Ok,
            },
            _ => Avail::Ok,
        }
    }

    fn checked(&self, cmd: Command) -> Option<bool> {
        use Command::*;
        Some(match cmd {
            ShowPlaces => self.places_open,
            Caption(c) => self.caption == Some(c),
            FolderView(v) => self.view == Some(v),
            FlatSort(s) => self.flat_sort == Some(s),
            ReverseSort => self.reverse,
            DateByDay(on) => self.date_order.by_day == on,
            DateOldestFirst(on) => self.date_order.oldest_first == on,
            ThumbSize(t) => self.thumb == Some(t),
            HiddenPictures => self.show_hidden,
            ToggleTags => self.tags_open,
            Fullscreen => self.fullscreen,
            _ => return None,
        })
    }
}

// ── Menu entries ────────────────────────────────────────────────────────────

pub struct Item {
    pub cmd: Command,
    pub label: String,
    pub shortcut: Option<String>,
    pub checked: Option<bool>,
    /// Why it is disabled, shown on hover; `None` when it works.
    pub off: Option<&'static str>,
    /// Hover text for an item that works (a root's full path).
    pub hint: Option<String>,
}

pub enum Entry {
    Item(Item),
    Sep,
    /// A submenu. `off` greys the whole entry with its note.
    Sub { label: String, items: Vec<Entry>, off: Option<&'static str> },
}

fn item(c: &MenuCtx, cmd: Command, label: impl Into<String>) -> Entry {
    Entry::Item(Item {
        cmd,
        label: label.into(),
        shortcut: shortcut(cmd),
        checked: c.checked(cmd),
        off: match c.avail(cmd) {
            Avail::Ok => None,
            Avail::Off(why) => Some(why),
        },
        hint: None,
    })
}

/// Drop separators that would lead, trail or double up, so groups can be written
/// without bookkeeping.
pub fn tidy(entries: Vec<Entry>) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for e in entries {
        if matches!(e, Entry::Sep) && matches!(out.last(), None | Some(Entry::Sep)) {
            continue;
        }
        out.push(e);
    }
    while matches!(out.last(), Some(Entry::Sep)) {
        out.pop();
    }
    out
}

fn count(n: usize) -> String {
    crate::people::widgets::thousands(n as i64)
}

/// " (N photos)" when an action covers more than one (`suffix`).
fn suffix(n: usize) -> String {
    if n > 1 { format!(" ({} photos)", count(n)) } else { String::new() }
}

/// The photo actions shared by the menu bar and the right-click menu, over `c.targets` photos.
fn caption_item(c: &MenuCtx) -> Entry {
    item(c, Command::SetCaption, if c.targets > 1 { format!("Caption {} Photos\u{2026}", count(c.targets)) } else { "Caption\u{2026}".to_owned() })
}

/// Hide, or Unhide when the photo the menu is about is hidden (the rest of the targets follow it).
fn hide_item(c: &MenuCtx) -> Entry {
    photo_item(c, Command::HidePhoto, format!("{}{}", if c.anchor_hidden { "Unhide" } else { "Hide" }, suffix(c.targets)))
}

/// Add to Album: a submenu of every album by name, then New Album (`addToAlbumItem`).
fn add_to_album_item(c: &MenuCtx) -> Entry {
    let mut items: Vec<Entry> = c.albums.iter().map(|(key, name)| item(c, Command::AddToAlbum(*key), name.clone())).collect();
    if !items.is_empty() {
        items.push(Entry::Sep);
    }
    items.push(item(c, Command::AddToNewAlbum, "New Album\u{2026}"));
    Entry::Sub { label: format!("Add to Album{}", suffix(c.targets)), items, off: if c.targets == 0 { Some(NEED_PHOTO) } else { None } }
}

/// The tray's add-to-album menu: one entry per album, then "New album..." (`trayAlbumMenu`).
pub fn tray_album_menu(c: &MenuCtx) -> Vec<Entry> {
    let mut items: Vec<Entry> = c.albums.iter().map(|(key, name)| item(c, Command::AddToAlbum(*key), name.clone())).collect();
    items.push(item(c, Command::AddToNewAlbum, "New album\u{2026}"));
    items
}

/// Remove from Album, only on an album page (`removeFromAlbumItem`).
fn remove_from_album_item(c: &MenuCtx) -> Option<Entry> {
    c.active_album.as_ref().map(|_| photo_item(c, Command::RemoveFromAlbum, format!("Remove from Album{}", suffix(c.targets))))
}

fn export_item(c: &MenuCtx) -> Entry {
    item(c, Command::Export, if c.targets > 1 { format!("Export {} Photos to Folder\u{2026}", count(c.targets)) } else { "Export to Folder\u{2026}".to_owned() })
}

fn trash_item(c: &MenuCtx) -> Entry {
    item(c, Command::Trash, if c.targets > 1 { format!("Move {} Photos to Trash\u{2026}", count(c.targets)) } else { "Move to Trash\u{2026}".to_owned() })
}

fn selection_items(c: &MenuCtx) -> Vec<Entry> {
    vec![item(c, Command::SelectAll, "Select All"), item(c, Command::InvertSelection, "Invert Selection"), item(c, Command::ClearSelection, "Clear Selection")]
}

/// A photo-only item is also unavailable until something is selected, whether
/// or not its feature exists yet, so the note is the honest one.
fn photo_item(c: &MenuCtx, cmd: Command, label: impl Into<String>) -> Entry {
    let mut e = item(c, cmd, label);
    if let Entry::Item(i) = &mut e {
        if i.off.is_none() && c.targets == 0 {
            i.off = Some(NEED_PHOTO);
        }
    }
    e
}

pub struct MenuDef {
    pub title: &'static str,
    pub entries: Vec<Entry>,
}

impl MenuDef {
    /// The letter Alt+letter opens this menu with, underlined in the title.
    pub fn mnemonic(&self) -> char {
        match self.title {
            "Album" => 'a',
            "Folder" => 'o',
            other => other.chars().next().map_or(' ', |c| c.to_ascii_lowercase()),
        }
    }
}

/// The seven menus.
pub fn menus(c: &MenuCtx) -> Vec<MenuDef> {
    let off_folder = c.folder.is_none();
    let folder_item = |cmd: Command, label: &str| {
        let mut e = item(c, cmd, label);
        if let Entry::Item(i) = &mut e {
            if i.off.is_none() && off_folder {
                i.off = Some(NEED_FOLDER);
            }
            if c.viewer_open {
                i.off = Some(CLOSE_VIEWER);
            }
        }
        e
    };
    let star_label = if c.all_starred { "Unstar" } else { "Star" };
    let edited_label = if c.edited > 1 { format!("Undo All Edits ({} photos)", count(c.edited)) } else { "Undo All Edits".to_owned() };
    let sort = |s: FlatSort, label: &str| item(c, Command::FlatSort(s), label);
    let cap = |v: ThumbCaption, label: &str| item(c, Command::Caption(v), label);
    // One entry per library root, then "All Folders".
    let import = |label: &str, make: fn(Target) -> Command| {
        let items = if c.root_list.is_empty() {
            vec![item(c, make(Target::All), "No folders yet")]
        } else {
            let mut v: Vec<Entry> = c
                .root_list
                .iter()
                .map(|r| match item(c, make(Target::Root(r.id)), r.name.clone()) {
                    Entry::Item(i) => Entry::Item(Item { hint: Some(r.path.clone()), ..i }),
                    other => other,
                })
                .collect();
            v.push(Entry::Sep);
            v.push(item(c, make(Target::All), "All Folders"));
            v
        };
        Entry::Sub { label: label.to_owned(), items, off: None }
    };
    let picture = {
        let mut v = vec![
            photo_item(c, Command::ToggleStar, star_label),
            photo_item(c, Command::RotateCw, "Rotate Clockwise"),
            photo_item(c, Command::RotateCcw, "Rotate Counter-clockwise"),
            Entry::Sep,
            caption_item(c),
            add_to_album_item(c),
        ];
        v.extend(remove_from_album_item(c));
        v.extend([
            photo_item(c, Command::AdjustDate, format!("Adjust Date and Time\u{2026}{}", suffix(c.targets))),
            item(c, Command::ShowOnMap, "Show on Map"),
            Entry::Sep,
            hide_item(c),
            item(c, Command::UndoAllEdits, edited_label),
        ]);
        tidy(v)
    };
    // Picasa's Folder menu becomes Album on an album page.
    let folder_menu = match &c.active_album {
        Some((key, _)) => MenuDef { title: "Album", entries: album_items(c, *key, true) },
        None => MenuDef {
            title: "Folder",
            entries: vec![
                folder_item(Command::EditDescription, "Edit Description\u{2026}"),
                folder_item(Command::FolderProperties, "Properties\u{2026}"),
                folder_item(Command::HideFolder, if c.folder.is_some_and(|f| f.hidden) { "Unhide Folder" } else { "Hide Folder" }),
                folder_item(Command::Slideshow, "View Slideshow"),
                folder_item(Command::RescanFolder, "Rescan Folder"),
                Entry::Sep,
                folder_item(Command::ShowFolderInFileManager, "Show in File Manager"),
                folder_item(Command::RemoveFolder, "Remove from qicasa\u{2026}"),
            ],
        },
    };
    vec![
        MenuDef {
            title: "File",
            entries: tidy(vec![
                item(c, Command::NewAlbum, "New Album\u{2026}"),
                item(c, Command::AddFolder, "Add Folder to qicasa\u{2026}"),
                Entry::Sep,
                photo_item(c, Command::MoveToNewFolder, format!("Move to New Folder\u{2026}{}", suffix(c.targets))),
                photo_item(c, Command::Rename, "Rename\u{2026}"),
                export_item(c),
                photo_item(c, Command::ContactSheet, "Print Contact Sheet\u{2026}"),
                photo_item(c, Command::ShowInFileManager, "Show in File Manager"),
                Entry::Sep,
                trash_item(c),
                Entry::Sep,
                item(c, Command::Exit, "Exit"),
            ]),
        },
        MenuDef {
            title: "Edit",
            entries: tidy(vec![
                item(c, Command::UndoRotate, "Undo Rotate"),
                item(c, Command::RedoRotate, "Redo Rotate"),
                Entry::Sep,
                photo_item(c, Command::CopyEffects, "Copy All Effects"),
                photo_item(c, Command::PasteEffects, format!("Paste All Effects{}", suffix(c.targets))),
                Entry::Sep,
                item(c, Command::SelectAll, "Select All"),
                item(c, Command::SelectStarred, "Select Starred"),
                item(c, Command::InvertSelection, "Invert Selection"),
                item(c, Command::ClearSelection, "Clear Selection"),
            ]),
        },
        MenuDef {
            title: "View",
            entries: tidy(vec![
                item(c, Command::OpenViewer, "View and Edit"),
                item(c, Command::Slideshow, "Slideshow"),
                Entry::Sep,
                item(c, Command::ToggleTags, "Tags"),
                item(c, Command::ShowPlaces, "Places"),
                Entry::Sep,
                item(c, Command::HiddenPictures, "Hidden Pictures"),
                Entry::Sub {
                    label: "Thumbnail Caption".to_owned(),
                    items: vec![
                        cap(ThumbCaption::None, "None"),
                        cap(ThumbCaption::Filename, "Filename"),
                        cap(ThumbCaption::Caption, "Caption"),
                        cap(ThumbCaption::Tags, "Tags"),
                        cap(ThumbCaption::Resolution, "Resolution"),
                    ],
                    off: None,
                },
                Entry::Sub {
                    label: "Folder View".to_owned(),
                    items: vec![
                        item(c, Command::FolderView(FolderView::Flat), "Flat Folder View"),
                        item(c, Command::FolderView(FolderView::Tree), "Tree View"),
                        item(c, Command::FolderView(FolderView::Date), "Date View"),
                        Entry::Sep,
                        sort(FlatSort::Date, "Sort by Creation Date"),
                        sort(FlatSort::Recent, "Sort by Recent Changes"),
                        sort(FlatSort::Size, "Sort by Size"),
                        sort(FlatSort::Name, "Sort by Name"),
                        Entry::Sep,
                        item(c, Command::DateByDay(true), "Group by Day"),
                        item(c, Command::DateByDay(false), "Group by Month"),
                        item(c, Command::DateOldestFirst(false), "Newest Months First"),
                        item(c, Command::DateOldestFirst(true), "Oldest Months First"),
                        Entry::Sep,
                        item(c, Command::ReverseSort, "Reverse Sort"),
                    ],
                    off: None,
                },
                Entry::Sep,
                item(c, Command::ThumbSize(ThumbSize::Small), "Small Thumbnails"),
                item(c, Command::ThumbSize(ThumbSize::Normal), "Normal Thumbnails"),
                Entry::Sep,
                item(c, Command::Fullscreen, "Full Screen"),
            ]),
        },
        folder_menu,
        MenuDef { title: "Picture", entries: picture },
        MenuDef {
            title: "Tools",
            entries: tidy(vec![
                item(c, Command::FolderManager, "Folder Manager\u{2026}"),
                item(c, Command::RescanAll, "Rescan All Folders"),
                Entry::Sep,
                import("Import Picasa Metadata", Command::ImportPicasa),
                import("Import XMP Face Tags", Command::ImportXmpFaces),
                item(c, Command::Recluster, "Re-cluster Unnamed Faces"),
                Entry::Sep,
                item(c, Command::Settings, "Settings\u{2026}"),
            ]),
        },
        MenuDef {
            title: "Help",
            entries: tidy(vec![
                item(c, Command::Shortcuts, "Keyboard Shortcuts"),
                Entry::Sep,
                item(c, Command::CheckForUpdates, "Check for Updates\u{2026}"),
                item(c, Command::About, "About qicasa"),
            ]),
        },
    ]
}

/// The album menu items: Rename, Delete, Export, Contact sheet and, in the menu bar, View Slideshow.
fn album_items(c: &MenuCtx, key: AlbumKey, with_slideshow: bool) -> Vec<Entry> {
    let mut v = vec![
        item(c, Command::RenameAlbum(key), "Rename\u{2026}"),
        item(c, Command::DeleteAlbum(key), "Delete Album\u{2026}"),
        item(c, Command::ExportAlbum(key), "Export Album to Folder\u{2026}"),
        item(c, Command::ContactSheetAlbum(key), "Print Contact Sheet of Album\u{2026}"),
    ];
    if with_slideshow {
        v.push(Entry::Sep);
        v.push(item(c, Command::Slideshow, "View Slideshow"));
    }
    v
}

/// The right-click menu on an album row in the sidebar.
pub fn album_context(c: &MenuCtx, key: AlbumKey) -> Vec<Entry> {
    album_items(c, key, false)
}

/// The right-click menu on a grid photo. The click has already made the photo part of the
/// selection, so everything acts on it.
pub fn photo_context(c: &MenuCtx) -> Vec<Entry> {
    let mut v = vec![photo_item(c, Command::ShowInFileManager, "Show in File Manager"), Entry::Sep, add_to_album_item(c)];
    v.extend(remove_from_album_item(c));
    v.extend([
        hide_item(c),
        Entry::Sep,
        photo_item(c, Command::CopyEffects, "Copy All Effects"),
        photo_item(c, Command::PasteEffects, format!("Paste All Effects{}", suffix(c.targets))),
        Entry::Sep,
    ]);
    // The folder moves are offered on the folder view alone (no folder, no entries).
    if c.library_page {
        v.push(photo_item(c, Command::MoveToNewFolder, format!("Move to New Folder\u{2026}{}", suffix(c.targets))));
        v.push(photo_item(c, Command::SplitFolder, "Split Folder Here\u{2026}"));
    }
    v.extend([
        photo_item(c, Command::Rename, "Rename\u{2026}"),
        photo_item(c, Command::AdjustDate, format!("Adjust Date and Time\u{2026}{}", suffix(c.targets))),
        caption_item(c),
        export_item(c),
        Entry::Sep,
        trash_item(c),
        Entry::Sep,
        selection_items(c).remove(0),
        item(c, Command::InvertSelection, "Invert Selection"),
        item(c, Command::ClearSelection, "Clear Selection"),
    ]);
    tidy(v)
}

/// The right-click menu on a folder row or a section header (`useFolderContextMenu`).
pub fn folder_context(c: &MenuCtx) -> Vec<Entry> {
    let folder = |cmd: Command, label: &str| {
        let mut e = item(c, cmd, label);
        if let Entry::Item(i) = &mut e {
            i.shortcut = None;
        }
        e
    };
    vec![
        folder(Command::FolderProperties, "Properties\u{2026}"),
        folder(Command::HideFolder, if c.folder.is_some_and(|f| f.hidden) { "Unhide Folder" } else { "Hide Folder" }),
        Entry::Sep,
        folder(Command::ShowFolderInFileManager, "Show in File Manager"),
        Entry::Sep,
        folder(Command::RescanFolder, "Rescan Folder"),
    ]
}

// ── The Shortcuts dialog's rows (`SHORTCUTS`) ───────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Library,
    Viewer,
    Everywhere,
}

/// Keys and what they do, as the F1 dialog lists them. Keys that are commands are
/// spelled from the table above; the viewer's own keys are text.
pub fn shortcut_rows() -> Vec<(Section, String, &'static str)> {
    let k = |cmd: Command| shortcut(cmd).unwrap_or_default();
    use Command::*;
    let (g, v, e) = (Section::Library, Section::Viewer, Section::Everywhere);
    vec![
        (g, "Left / Right".into(), "Select previous / next photo"),
        (g, "Home / End".into(), "Select first / last photo"),
        (g, format!("Enter / {}", k(OpenViewer)), "Open photo in viewer"),
        (g, format!("Space / {}", k(ToggleStar)), "Star / unstar selection"),
        (g, k(Trash), "Move selection to trash"),
        (g, k(RotateCw), "Rotate clockwise"),
        (g, k(RotateCcw), "Rotate counter-clockwise"),
        (g, k(UndoRotate), "Undo rotate"),
        (g, format!("{} / Ctrl+Y", k(RedoRotate)), "Redo rotate"),
        (g, k(CopyEffects), "Copy all effects from the selected photo"),
        (g, k(PasteEffects), "Paste all effects onto the selection"),
        (g, k(SelectAll), "Select all photos"),
        (g, k(ClearSelection), "Clear selection"),
        (g, k(InvertSelection), "Invert selection"),
        (g, k(ShowInFileManager), "Show selected photo in file manager"),
        (g, k(Rename), "Rename selected photo"),
        (g, k(NewAlbum), "New album (type its name in the sidebar)"),
        (g, k(Export), "Export selection to a folder"),
        (g, k(ContactSheet), "Print a contact sheet of the selection"),
        (g, k(Slideshow), "Start slideshow"),
        (g, k(ToggleTags), "Show / hide the Tags panel"),
        (g, k(ThumbSize(self::ThumbSize::Small)), "Small thumbnails"),
        (g, k(ThumbSize(self::ThumbSize::Normal)), "Normal thumbnails"),
        (g, "Escape".into(), "Clear selection"),
        (v, "Left / Right".into(), "Previous / next photo"),
        (v, "Up / Down / mouse wheel".into(), "Zoom in / out"),
        (v, format!("Space / {}", k(ToggleStar)), "Star / unstar photo"),
        (v, k(Trash), "Move photo to trash"),
        (v, k(RotateCw), "Rotate clockwise"),
        (v, k(RotateCcw), "Rotate counter-clockwise"),
        (v, k(UndoRotate), "Undo"),
        (v, format!("{} / Ctrl+Y", k(RedoRotate)), "Redo"),
        (v, k(ShowInFileManager), "Show photo in file manager"),
        (v, "Escape".into(), "Cancel edit, reset zoom, then close viewer"),
        (v, "Shift+Enter".into(), "Text tool: apply text"),
        (v, "Ctrl+Enter".into(), "Caption box: save caption"),
        // While a slideshow shows, these replace the plain bindings above.
        (v, "Space".into(), "Slideshow: play / pause"),
        (v, "Left / Right".into(), "Slideshow: step and pause"),
        (v, "Ctrl+8".into(), "Slideshow: star / unstar photo"),
        (v, "Escape".into(), "Slideshow: exit"),
        (e, k(Shortcuts), "Show this shortcut list"),
        (e, k(Fullscreen), "Toggle fullscreen"),
        (e, k(Exit), "Exit qicasa"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn videos_take_no_image_edits() {
        let ok = |a: Avail| matches!(a, Avail::Ok);
        let photos = MenuCtx { targets: 2, selection: 2, grid_page: true, library_page: true, copied: true, ..MenuCtx::default() };
        for cmd in [Command::RotateCw, Command::RotateCcw, Command::PasteEffects, Command::OpenViewer, Command::ToggleStar, Command::Export] {
            assert!(ok(photos.avail(cmd)), "{cmd:?} with photos only");
        }
        let mixed = MenuCtx { videos: 1, ..photos };
        for cmd in [Command::RotateCw, Command::RotateCcw, Command::PasteEffects] {
            assert!(!ok(mixed.avail(cmd)), "{cmd:?} with a video");
        }
        for cmd in [Command::ToggleStar, Command::Export, Command::ContactSheet, Command::Trash, Command::OpenViewer] {
            assert!(ok(mixed.avail(cmd)), "{cmd:?} with a video");
        }
    }

    fn all_bindings() -> Vec<&'static Binding> {
        PRIMARY.iter().chain(ALIASES).collect()
    }

    #[test]
    fn no_two_bindings_share_a_key_in_overlapping_scopes() {
        let all = all_bindings();
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                let same_key = (a.ctrl, a.shift, a.key) == (b.ctrl, b.shift, b.key);
                // Global keys work on the library page too, so they overlap everything.
                assert!(!same_key, "{:?} and {:?} are both bound to {}", a.cmd, b.cmd, a.text());
            }
        }
    }

    #[test]
    fn every_command_has_at_most_one_primary_binding() {
        for cmd in Command::all() {
            assert!(PRIMARY.iter().filter(|b| b.cmd == cmd).count() <= 1, "{cmd:?}");
        }
    }

    /// The text the key table spells for each command.
    #[test]
    fn menu_shortcut_text_is_the_binding() {
        let expected = [
            (Command::ThumbSize(ThumbSize::Small), "Ctrl+1"),
            (Command::ThumbSize(ThumbSize::Normal), "Ctrl+2"),
            (Command::OpenViewer, "Ctrl+3"),
            (Command::Slideshow, "Ctrl+4"),
            (Command::ToggleStar, "Ctrl+8"),
            (Command::Trash, "Delete"),
            (Command::RotateCw, "Ctrl+R"),
            (Command::RotateCcw, "Ctrl+Shift+R"),
            (Command::UndoRotate, "Ctrl+Z"),
            (Command::RedoRotate, "Ctrl+Shift+Z"),
            (Command::CopyEffects, "Ctrl+Shift+C"),
            (Command::PasteEffects, "Ctrl+Shift+V"),
            (Command::SelectAll, "Ctrl+A"),
            (Command::ClearSelection, "Ctrl+D"),
            (Command::InvertSelection, "Ctrl+I"),
            (Command::ShowInFileManager, "Ctrl+Enter"),
            (Command::Rename, "F2"),
            (Command::NewAlbum, "Ctrl+N"),
            (Command::Export, "Ctrl+Shift+S"),
            (Command::ContactSheet, "Ctrl+Shift+P"),
            (Command::Exit, "Ctrl+Q"),
            (Command::ToggleTags, "Ctrl+T"),
            (Command::Shortcuts, "F1"),
            (Command::Fullscreen, "F11"),
        ];
        assert_eq!(expected.len(), PRIMARY.len(), "a binding is missing from the table above");
        for (cmd, text) in expected {
            assert_eq!(shortcut(cmd).as_deref(), Some(text), "{cmd:?}");
        }
        // Every shortcut a menu item shows is the one the key table has for its command.
        let c = MenuCtx { library_page: true, grid_page: true, targets: 2, selection: 2, ..MenuCtx::default() };
        let mut entries: Vec<Entry> = menus(&c).into_iter().flat_map(|m| m.entries).collect();
        entries.extend(photo_context(&c));
        let mut stack = entries;
        while let Some(e) = stack.pop() {
            match e {
                Entry::Item(i) => assert_eq!(i.shortcut, shortcut(i.cmd), "{}", i.label),
                Entry::Sub { items, .. } => stack.extend(items),
                Entry::Sep => {}
            }
        }
    }

    #[test]
    fn unbuilt_commands_are_disabled_with_the_note() {
        let c = MenuCtx { library_page: true, grid_page: true, targets: 1, selection: 1, ..MenuCtx::default() };
        for cmd in Command::all() {
            if !cmd.built() {
                assert!(matches!(c.avail(cmd), Avail::Off(NOT_BUILT)), "{cmd:?}");
            }
        }
    }

    #[test]
    fn export_and_the_contact_sheet_need_photos_but_their_album_forms_do_not() {
        let none = MenuCtx::default();
        let one = MenuCtx { targets: 1, ..MenuCtx::default() };
        for cmd in [Command::Export, Command::ContactSheet] {
            assert!(matches!(none.avail(cmd), Avail::Off(NEED_PHOTO)), "{cmd:?}");
            assert!(matches!(one.avail(cmd), Avail::Ok), "{cmd:?}");
        }
        for cmd in [Command::ExportAlbum(AlbumKey(1)), Command::ContactSheetAlbum(AlbumKey(1))] {
            assert!(matches!(none.avail(cmd), Avail::Ok), "{cmd:?}");
        }
    }

    #[test]
    fn the_slideshow_needs_photos_on_the_page_or_an_open_viewer() {
        assert!(matches!(MenuCtx::default().avail(Command::Slideshow), Avail::Off(_)));
        assert!(matches!(MenuCtx { can_slideshow: true, ..MenuCtx::default() }.avail(Command::Slideshow), Avail::Ok));
        assert!(matches!(MenuCtx { viewer_open: true, ..MenuCtx::default() }.avail(Command::Slideshow), Avail::Ok));
    }

    #[test]
    fn no_command_is_left_unbuilt() {
        let left: Vec<Command> = Command::all().into_iter().filter(|c| !c.built()).collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn menus_have_the_expected_titles_and_no_stray_separators() {
        let c = MenuCtx::default();
        let defs = menus(&c);
        let titles: Vec<&str> = defs.iter().map(|m| m.title).collect();
        assert_eq!(titles, ["File", "Edit", "View", "Folder", "Picture", "Tools", "Help"]);
        // Every mnemonic is a letter of its title and no two menus share one.
        let keys: String = defs.iter().map(|m| m.mnemonic()).collect();
        assert_eq!(keys, "fevopth");
        for m in &defs {
            assert!(m.title.to_lowercase().contains(m.mnemonic()));
        }
        let album = MenuDef { title: "Album", entries: Vec::new() };
        assert_eq!(album.mnemonic(), 'a');
        for m in &defs {
            assert!(!matches!(m.entries.first(), Some(Entry::Sep)) && !matches!(m.entries.last(), Some(Entry::Sep)));
            assert!(!m.entries.windows(2).any(|w| matches!(w, [Entry::Sep, Entry::Sep])));
        }
    }

    #[test]
    fn the_viewer_greys_grid_level_items_and_keeps_picture_ones() {
        let c = MenuCtx { viewer_open: true, targets: 1, ..MenuCtx::default() };
        assert!(matches!(c.avail(Command::SelectAll), Avail::Off(CLOSE_VIEWER)));
        assert!(matches!(c.avail(Command::FolderView(FolderView::Flat)), Avail::Off(CLOSE_VIEWER)));
        assert!(matches!(c.avail(Command::RotateCw), Avail::Ok));
        assert!(matches!(c.avail(Command::Fullscreen), Avail::Ok));
        assert!(matches!(c.avail(Command::ToggleStar), Avail::Ok));
    }

    #[test]
    fn ctrl_4_starts_a_slideshow_with_the_viewer_open() {
        let ctx = egui::Context::default();
        let mods = egui::Modifiers::COMMAND;
        let press = egui::Event::Key { key: Key::Num4, physical_key: None, pressed: true, repeat: false, modifiers: mods };
        ctx.begin_pass(egui::RawInput { events: vec![egui::Event::ModifiersChanged(mods), press], ..Default::default() });
        // `grid_live` is false while the viewer is open.
        assert_eq!(take_pressed(&ctx, false), Some(Command::Slideshow));
        // The pass made the font atlas; nothing uploads it here.
        ctx.end_pass().textures_delta.clear();
    }

    #[test]
    fn full_screen_is_checked_while_the_window_is_full_screen() {
        assert_eq!(MenuCtx::default().checked(Command::Fullscreen), Some(false));
        assert_eq!(MenuCtx { fullscreen: true, ..MenuCtx::default() }.checked(Command::Fullscreen), Some(true));
    }

    #[test]
    fn photo_commands_follow_their_rules() {
        let one = MenuCtx { library_page: true, grid_page: true, targets: 1, selection: 1, ..MenuCtx::default() };
        let two = MenuCtx { targets: 2, selection: 2, ..one.clone() };
        let off = |c: &MenuCtx, cmd| matches!(c.avail(cmd), Avail::Off(_));
        // Rename is for one photo; the others take any number.
        assert!(!off(&one, Command::Rename) && off(&two, Command::Rename));
        for cmd in [Command::SetCaption, Command::AdjustDate, Command::HidePhoto, Command::MoveToNewFolder, Command::ShowInFileManager] {
            assert!(!off(&two, cmd), "{cmd:?}");
            assert!(off(&MenuCtx::default(), cmd), "{cmd:?}");
        }
        // Copy needs one edited photo, Paste something copied.
        assert!(off(&one, Command::CopyEffects) && !off(&MenuCtx { copy_source: true, ..one.clone() }, Command::CopyEffects));
        assert!(off(&one, Command::PasteEffects) && !off(&MenuCtx { copied: true, ..one.clone() }, Command::PasteEffects));
        assert!(off(&MenuCtx { copied: true, ..MenuCtx::default() }, Command::PasteEffects));
    }

    #[test]
    fn folder_commands_need_a_folder_and_the_viewer_greys_them() {
        let folder = [Command::EditDescription, Command::FolderProperties, Command::HideFolder, Command::ShowFolderInFileManager, Command::RemoveFolder];
        let none = MenuCtx::default();
        let some = MenuCtx { folder: Some(FolderCtx::default()), ..MenuCtx::default() };
        let viewing = MenuCtx { viewer_open: true, ..some.clone() };
        for cmd in folder {
            assert!(matches!(none.avail(cmd), Avail::Off(NEED_FOLDER)), "{cmd:?}");
            assert!(matches!(some.avail(cmd), Avail::Ok), "{cmd:?}");
            assert!(matches!(viewing.avail(cmd), Avail::Off(CLOSE_VIEWER)), "{cmd:?}");
        }
        // Rename and Move grey with the viewer open, Caption and Hide do not.
        let v = MenuCtx { viewer_open: true, targets: 1, ..MenuCtx::default() };
        assert!(matches!(v.avail(Command::Rename), Avail::Off(CLOSE_VIEWER)));
        assert!(matches!(v.avail(Command::MoveToNewFolder), Avail::Off(CLOSE_VIEWER)));
        assert!(matches!(v.avail(Command::HiddenPictures), Avail::Off(CLOSE_VIEWER)));
        assert!(matches!(v.avail(Command::SetCaption), Avail::Ok) && matches!(v.avail(Command::HidePhoto), Avail::Ok));
    }

    #[test]
    fn hide_and_unhide_labels_follow_the_state() {
        let label_of = |defs: Vec<MenuDef>, menu: &str, cmd: Command| {
            let m = defs.into_iter().find(|m| m.title == menu).unwrap();
            m.entries.into_iter().find_map(|e| match e {
                Entry::Item(i) if i.cmd == cmd => Some(i.label),
                _ => None,
            })
        };
        let shown = MenuCtx { library_page: true, grid_page: true, targets: 2, selection: 2, folder: Some(FolderCtx::default()), ..MenuCtx::default() };
        assert_eq!(label_of(menus(&shown), "Picture", Command::HidePhoto).as_deref(), Some("Hide (2 photos)"));
        assert_eq!(label_of(menus(&shown), "Folder", Command::HideFolder).as_deref(), Some("Hide Folder"));
        let hidden = MenuCtx { anchor_hidden: true, folder: Some(FolderCtx { hidden: true, ..FolderCtx::default() }), ..shown };
        assert_eq!(label_of(menus(&hidden), "Picture", Command::HidePhoto).as_deref(), Some("Unhide (2 photos)"));
        assert_eq!(label_of(menus(&hidden), "Folder", Command::HideFolder).as_deref(), Some("Unhide Folder"));
    }

    #[test]
    fn picture_items_need_a_photo() {
        let none = MenuCtx { library_page: true, grid_page: true, ..MenuCtx::default() };
        assert!(matches!(none.avail(Command::RotateCw), Avail::Off(_)));
        assert!(matches!(none.avail(Command::Trash), Avail::Off(_)));
        let one = MenuCtx { library_page: true, grid_page: true, targets: 1, selection: 1, ..MenuCtx::default() };
        assert!(matches!(one.avail(Command::RotateCw), Avail::Ok));
    }

    #[test]
    fn shortcut_rows_use_the_table() {
        let rows = shortcut_rows();
        assert!(rows.iter().any(|(_, k, a)| k == "Ctrl+Shift+R" && *a == "Rotate counter-clockwise"));
        assert!(rows.iter().all(|(_, k, _)| !k.contains('?') && !k.is_empty()));
    }

    fn root(id: i64, name: &str, online: bool) -> RootItem {
        RootItem { id, name: name.to_owned(), path: format!("/path/to/{name}"), online }
    }

    /// The items of the Tools > Import Picasa Metadata submenu.
    fn import_items(c: &MenuCtx) -> Vec<(String, Option<&'static str>, Option<String>)> {
        let tools = menus(c).into_iter().find(|m| m.title == "Tools").unwrap();
        let Some(Entry::Sub { items, off: None, .. }) = tools.entries.into_iter().find(|e| matches!(e, Entry::Sub { label, .. } if label == "Import Picasa Metadata")) else { panic!("no import submenu") };
        items.into_iter().filter_map(|e| if let Entry::Item(i) = e { Some((i.label, i.off, i.hint)) } else { None }).collect()
    }

    #[test]
    fn the_import_submenu_lists_each_root_then_all_folders() {
        let c = MenuCtx { roots: 2, root_list: vec![root(1, "alpha", true), root(2, "beta", false)], ..MenuCtx::default() };
        let items = import_items(&c);
        assert_eq!(items.iter().map(|i| i.0.as_str()).collect::<Vec<_>>(), ["alpha", "beta", "All Folders"]);
        // The root's path is its hover text; an offline root is off with a reason; All Folders needs one online root.
        assert_eq!(items[0], ("alpha".to_owned(), None, Some("/path/to/alpha".to_owned())));
        assert_eq!(items[1].1, Some("Its library folder is offline"));
        assert_eq!(items[2].1, None);
    }

    #[test]
    fn imports_with_no_online_root_say_why() {
        let none = MenuCtx::default();
        assert_eq!(import_items(&none), vec![("No folders yet".to_owned(), Some("No folders yet"), None)]);
        let offline = MenuCtx { roots: 1, root_list: vec![root(1, "alpha", false)], ..MenuCtx::default() };
        assert_eq!(import_items(&offline).last().unwrap().1, Some("Every library folder is offline"));
    }

    #[test]
    fn smoke_names_reach_the_new_commands() {
        assert_eq!(parse_smoke("FolderManager"), Some(Command::FolderManager));
        assert_eq!(parse_smoke("ImportPicasa,all"), Some(Command::ImportPicasa(Target::All)));
        assert_eq!(parse_smoke("ImportXmpFaces,7"), Some(Command::ImportXmpFaces(Target::Root(7))));
        assert_eq!(parse_smoke("ImportXmpFaces,x"), None);
        assert_eq!(parse_smoke("Nope"), None);
    }
}
