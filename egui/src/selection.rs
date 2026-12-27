//! Grid selection: the selected ids in the order they were added, and the anchor a
//! shift-click extends from.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use eframe::egui::Modifiers;
use qicasa_core::types::FileRow;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClickMode {
    Replace,
    Toggle,
    Range,
}

/// Shift extends a range; Ctrl (or Cmd) toggles one photo.
pub fn click_mode(m: Modifiers) -> ClickMode {
    if m.shift {
        ClickMode::Range
    } else if m.ctrl || m.command || m.mac_cmd {
        ClickMode::Toggle
    } else {
        ClickMode::Replace
    }
}

/// The ids between the anchor and the clicked photo in `order`, both ends
/// included, with the clicked photo last. Falls back to just the clicked
/// photo when there is no anchor in `order`, and to nothing when the clicked
/// photo is not in `order` (so the caller ignores the click).
pub fn range_ids(order: &[i64], anchor: Option<i64>, clicked: i64) -> Vec<i64> {
    let Some(to) = order.iter().position(|&id| id == clicked) else { return Vec::new() };
    let Some(from) = anchor.and_then(|a| order.iter().position(|&id| id == a)) else { return vec![order[to]] };
    let (lo, hi) = if from <= to { (from, to) } else { (to, from) };
    let mut ids = order[lo..=hi].to_vec();
    // Clicked photo last: arrow navigation resumes from the most recently added id.
    if from > to {
        ids.reverse();
    }
    ids
}

/// What a drag that starts on a photo cell carries (`PHOTO_DRAG_MIME`): the ids, held photos
/// first. The Places map is the one drop target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhotoDrag(pub Vec<i64>);

/// The photos held in the selection tray: they stay selected across folders and
/// pages. One set is shared by every `Selection` (the folder grid's and the album, tag and
/// search page's), so a hold made on one page is simply there on the next. Besides the ids it
/// keeps the rows of the held photos, because the page showing cannot always resolve a photo
/// that was held somewhere else (`heldRowsRef`).
#[derive(Clone, Default)]
pub struct Held(Rc<RefCell<HeldSet>>);

#[derive(Default)]
struct HeldSet {
    /// Held ids in the order they were selected.
    ids: Vec<i64>,
    set: HashSet<i64>,
    rows: HashMap<i64, FileRow>,
    /// Bumped whenever the membership changes.
    generation: u64,
}

impl Held {
    pub fn contains(&self, id: i64) -> bool {
        self.0.borrow().set.contains(&id)
    }

    pub fn len(&self) -> usize {
        self.0.borrow().ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.borrow().ids.is_empty()
    }

    pub fn ids(&self) -> Vec<i64> {
        self.0.borrow().ids.clone()
    }

    pub fn generation(&self) -> u64 {
        self.0.borrow().generation
    }

    /// The remembered row of a held photo.
    pub fn row(&self, id: i64) -> Option<FileRow> {
        self.0.borrow().rows.get(&id).cloned()
    }

    /// Hold exactly `ids`.
    fn set(&self, ids: Vec<i64>) {
        let mut h = self.0.borrow_mut();
        let set: HashSet<i64> = ids.iter().copied().collect();
        h.rows.retain(|id, _| set.contains(id));
        h.set = set;
        h.ids = ids;
        h.generation += 1;
    }

    fn remove(&self, id: i64) {
        let mut h = self.0.borrow_mut();
        if h.set.remove(&id) {
            h.ids.retain(|&i| i != id);
            h.rows.remove(&id);
            h.generation += 1;
        }
    }

    fn clear(&self) {
        let mut h = self.0.borrow_mut();
        if !h.ids.is_empty() {
            h.ids.clear();
            h.set.clear();
            h.rows.clear();
            h.generation += 1;
        }
    }

    /// Keep these rows for the held photos among them (a fresher copy replaces an older one).
    pub fn remember(&self, rows: &[FileRow]) {
        let mut h = self.0.borrow_mut();
        for r in rows {
            if h.set.contains(&r.id) {
                h.rows.insert(r.id, r.clone());
            }
        }
    }
}

/// The selection of one page: what is selected there now (`cur`, oldest first) plus the shared
/// `Held` set. What an action covers, and what the cells show as selected, is the union, held
/// photos first.
pub struct Selection {
    /// Selected ids, oldest first; the last one is the focus arrow keys move from.
    cur: Vec<i64>,
    set: HashSet<i64>,
    /// The photo a shift-click extends from: the last one plainly clicked or added with Ctrl.
    anchor: Option<i64>,
    held: Held,
}

impl Default for Selection {
    fn default() -> Self {
        Selection::sharing(Held::default())
    }
}

impl Selection {
    /// A selection whose held photos are `held`'s.
    pub fn sharing(held: Held) -> Self {
        Selection { cur: Vec::new(), set: HashSet::new(), anchor: None, held }
    }

    #[cfg(test)]
    pub fn held(&self) -> &Held {
        &self.held
    }

    pub fn contains(&self, id: i64) -> bool {
        self.set.contains(&id) || self.held.contains(id)
    }

    pub fn is_empty(&self) -> bool {
        self.cur.is_empty() && self.held.is_empty()
    }

    /// How many photos are selected, held ones included.
    pub fn len(&self) -> usize {
        self.held.len() + self.cur.iter().filter(|&&id| !self.held.contains(id)).count()
    }

    /// Everything selected: the held photos, then this page's own.
    pub fn ids(&self) -> Vec<i64> {
        let mut ids = self.held.ids();
        ids.extend(self.cur.iter().copied().filter(|&id| !self.held.contains(id)));
        ids
    }

    /// The ids a drag starting on `id` carries (`dragIdsFor`): the whole selection, held photos
    /// included, when `id` is part of it, else just that photo.
    pub fn drag_ids(&self, id: i64) -> Vec<i64> {
        if self.contains(id) { self.ids() } else { vec![id] }
    }

    /// Only what was selected on this page, held or not.
    pub fn current(&self) -> &[i64] {
        &self.cur
    }

    pub fn anchor(&self) -> Option<i64> {
        self.anchor
    }

    /// The most recently selected photo of this page: where arrow keys and Enter start.
    pub fn focus(&self) -> Option<i64> {
        self.cur.last().copied()
    }

    /// Escape and a click on empty space: drop what is selected here, keep what is held.
    pub fn clear(&mut self) {
        self.cur.clear();
        self.set.clear();
        self.anchor = None;
    }

    /// The tray's Clear button: empty the tray too.
    pub fn clear_all(&mut self) {
        self.held.clear();
        self.clear();
    }

    pub fn replace(&mut self, id: i64) {
        self.cur.clear();
        self.set.clear();
        self.cur.push(id);
        self.set.insert(id);
        self.anchor = Some(id);
    }

    /// Ctrl-click: add or remove one photo. Removing a held photo lets it go from the tray.
    /// Removing moves the anchor only if it was the anchor.
    pub fn toggle(&mut self, id: i64) {
        if self.contains(id) {
            self.set.remove(&id);
            self.cur.retain(|&i| i != id);
            self.held.remove(id);
            if self.anchor == Some(id) {
                self.anchor = None;
            }
        } else {
            self.set.insert(id);
            self.cur.push(id);
            self.anchor = Some(id);
        }
    }

    /// Shift-click: install a range worked out in display order. The anchor stays,
    /// so a second shift-click extends from the same photo.
    pub fn set_range(&mut self, ids: Vec<i64>) {
        self.set = ids.iter().copied().collect();
        self.cur = ids;
    }

    /// Select All: replace the selection but keep the anchor while it is still in it.
    pub fn set_all(&mut self, ids: Vec<i64>) {
        self.set_range(ids);
        if self.anchor.is_some_and(|a| !self.contains(a)) {
            self.anchor = None;
        }
    }

    /// Drop ids of this page that no longer exist in it (a refresh removed the file). Held
    /// photos stay: they are mostly not on this page.
    pub fn retain(&mut self, mut keep: impl FnMut(i64) -> bool) {
        self.cur.retain(|&id| keep(id));
        self.set = self.cur.iter().copied().collect();
        if self.anchor.is_some_and(|a| !self.contains(a)) {
            self.anchor = None;
        }
    }

    /// The photo is gone for good (moved to the trash): nothing keeps it selected, held or not.
    pub fn forget(&mut self, id: i64) {
        self.held.remove(id);
        self.retain(|i| i != id);
    }

    /// Every selected photo is held.
    pub fn all_held(&self) -> bool {
        !self.is_empty() && self.cur.iter().all(|&id| self.held.contains(id))
    }

    /// The tray's pin button. Holding pins everything selected (`rows` are their rows, kept for
    /// pages that cannot resolve them); when everything is held already it lets the lot go and
    /// leaves them selected.
    pub fn toggle_hold(&mut self, rows: &[FileRow]) {
        if self.is_empty() {
            return;
        }
        let ids = self.ids();
        if self.all_held() {
            self.held.clear();
            self.set = ids.iter().copied().collect();
            self.cur = ids;
        } else {
            self.held.set(ids);
            self.held.remember(rows);
            self.cur.clear();
            self.set.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifiers_pick_the_mode() {
        assert_eq!(click_mode(Modifiers::NONE), ClickMode::Replace);
        assert_eq!(click_mode(Modifiers::SHIFT), ClickMode::Range);
        assert_eq!(click_mode(Modifiers::CTRL), ClickMode::Toggle);
        assert_eq!(click_mode(Modifiers::COMMAND), ClickMode::Toggle);
        assert_eq!(click_mode(Modifiers::SHIFT | Modifiers::CTRL), ClickMode::Range);
    }

    #[test]
    fn range_forward_and_backward() {
        let order = [10, 11, 12, 13, 14];
        assert_eq!(range_ids(&order, Some(11), 13), [11, 12, 13]);
        // Upward: clicked photo last.
        assert_eq!(range_ids(&order, Some(13), 11), [13, 12, 11]);
        assert_eq!(range_ids(&order, Some(12), 12), [12]);
    }

    #[test]
    fn range_without_a_usable_anchor_is_just_the_click() {
        let order = [1, 2, 3];
        assert_eq!(range_ids(&order, None, 2), [2]);
        assert_eq!(range_ids(&order, Some(99), 2), [2]);
        assert!(range_ids(&order, Some(1), 99).is_empty());
    }

    #[test]
    fn replace_and_toggle_track_the_anchor_and_focus() {
        let mut s = Selection::default();
        s.replace(1);
        s.toggle(2);
        s.toggle(3);
        assert_eq!((s.ids(), s.anchor(), s.focus()), (vec![1, 2, 3], Some(3), Some(3)));
        s.toggle(2);
        assert_eq!((s.ids(), s.anchor()), (vec![1, 3], Some(3)));
        s.toggle(3);
        assert_eq!((s.ids(), s.anchor(), s.focus()), (vec![1], None, Some(1)));
        s.replace(7);
        assert_eq!((s.ids(), s.anchor()), (vec![7], Some(7)));
    }

    #[test]
    fn range_keeps_the_anchor_so_a_second_shift_click_re_extends() {
        let order = [1, 2, 3, 4, 5];
        let mut s = Selection::default();
        s.replace(2);
        s.set_range(range_ids(&order, s.anchor(), 4));
        assert_eq!((s.ids(), s.anchor()), (vec![2, 3, 4], Some(2)));
        s.set_range(range_ids(&order, s.anchor(), 1));
        assert_eq!((s.ids(), s.focus()), (vec![2, 1], Some(1)));
    }

    #[test]
    fn select_all_keeps_the_anchor_only_while_it_is_selected() {
        let mut s = Selection::default();
        s.replace(5);
        s.set_all(vec![1, 2, 5]);
        assert_eq!(s.anchor(), Some(5));
        s.set_all(vec![1, 2]);
        assert_eq!(s.anchor(), None);
    }

    #[test]
    fn retain_drops_vanished_files() {
        let mut s = Selection::default();
        s.replace(1);
        s.toggle(2);
        s.retain(|id| id != 2);
        assert_eq!(s.ids(), [1]);
        assert!(!s.contains(2));
    }

    fn row(id: i64) -> FileRow {
        FileRow {
            duration_ms: None,
            id,
            name: format!("{id}.jpg"),
            mtime: 0,
            taken_at: None,
            rating: 0,
            caption: None,
            kind: qicasa_core::types::FileKind::SupportedImage,
            thumb_state: qicasa_core::types::ThumbState::Generated,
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

    /// Two pages' selections over one held set, and a hold of photos 1 and 2 made on the first.
    fn two_pages_holding_1_and_2() -> (Selection, Selection) {
        let held = Held::default();
        let (mut a, b) = (Selection::sharing(held.clone()), Selection::sharing(held));
        a.replace(1);
        a.toggle(2);
        a.toggle_hold(&[row(1), row(2)]);
        (a, b)
    }

    #[test]
    fn holding_pins_everything_selected_and_releasing_keeps_it_selected() {
        let mut s = Selection::default();
        s.replace(1);
        s.toggle(2);
        assert!(!s.all_held());
        s.toggle_hold(&[row(1), row(2)]);
        assert!(s.all_held());
        assert_eq!((s.ids(), s.held().ids()), (vec![1, 2], vec![1, 2]));
        // The same button lets the lot go; the photos stay selected.
        s.toggle_hold(&[]);
        assert!(s.held().is_empty());
        assert_eq!(s.ids(), [1, 2]);
        // Nothing selected: the button does nothing.
        let mut empty = Selection::default();
        empty.toggle_hold(&[]);
        assert!(empty.held().is_empty());
    }

    #[test]
    fn a_plain_click_adds_to_the_held_photos_instead_of_replacing_them() {
        let (mut a, _) = two_pages_holding_1_and_2();
        a.replace(9);
        assert_eq!(a.ids(), [1, 2, 9]);
        assert_eq!(a.len(), 3);
        // Clicking a held photo again adds nothing new.
        a.replace(2);
        assert_eq!(a.ids(), [1, 2]);
        assert_eq!(a.len(), 2);
    }

    #[test]
    fn escape_and_an_empty_click_keep_what_is_held() {
        let (mut a, _) = two_pages_holding_1_and_2();
        a.replace(9);
        a.clear();
        assert_eq!(a.ids(), [1, 2]);
        assert!(a.contains(1) && !a.contains(9));
        assert_eq!(a.focus(), None);
    }

    #[test]
    fn the_tray_clear_button_empties_the_tray_too() {
        let (mut a, b) = two_pages_holding_1_and_2();
        a.replace(9);
        a.clear_all();
        assert!(a.is_empty() && b.is_empty());
        assert_eq!(b.held().len(), 0);
    }

    #[test]
    fn a_vanished_photo_leaves_the_selection_but_a_held_one_stays() {
        let (mut a, _) = two_pages_holding_1_and_2();
        a.replace(9);
        a.toggle(8);
        // The page re-read its list: it has none of these any more.
        a.retain(|_| false);
        assert_eq!(a.ids(), [1, 2]);
        assert_eq!(a.anchor(), None);
        // Trashed for good is different: the hold goes too.
        a.forget(1);
        assert_eq!(a.ids(), [2]);
        assert!(!a.held().contains(1));
    }

    #[test]
    fn held_photos_cross_pages() {
        let (a, mut b) = two_pages_holding_1_and_2();
        // The other page never selected anything and still sees both.
        assert_eq!(b.ids(), [1, 2]);
        assert!(b.contains(1) && b.contains(2));
        b.replace(5);
        assert_eq!(b.ids(), [1, 2, 5]);
        // The first page's own selection was not touched.
        assert!(a.current().is_empty());
        // Holding again on the second page pins all three, in that order.
        b.toggle_hold(&[row(5)]);
        assert_eq!(a.held().ids(), [1, 2, 5]);
        assert_eq!(a.held().row(5).map(|r| r.id), Some(5));
    }

    #[test]
    fn ctrl_clicking_a_held_photo_lets_it_go() {
        let (mut a, _) = two_pages_holding_1_and_2();
        a.toggle(1);
        assert_eq!(a.ids(), [2]);
        assert!(!a.held().contains(1) && !a.contains(1));
        // Ctrl-clicking an unselected one adds it, unheld.
        a.toggle(7);
        assert_eq!(a.ids(), [2, 7]);
        assert_eq!(a.held().ids(), [2]);
    }

    #[test]
    fn select_all_and_invert_work_on_top_of_the_held_photos() {
        let (mut a, _) = two_pages_holding_1_and_2();
        a.set_all(vec![3, 4]);
        assert_eq!(a.ids(), [1, 2, 3, 4]);
        // Invert, as the grid does it: the photos of the page that are not selected now.
        let page = [3, 4, 5, 6];
        let inverted: Vec<i64> = page.iter().copied().filter(|id| !a.contains(*id)).collect();
        a.set_all(inverted);
        assert_eq!(a.ids(), [1, 2, 5, 6]);
    }

    #[test]
    fn a_hold_remembers_rows_only_for_held_photos() {
        let held = Held::default();
        let mut a = Selection::sharing(held.clone());
        a.replace(1);
        a.toggle_hold(&[row(1), row(2)]);
        assert!(held.row(1).is_some() && held.row(2).is_none());
        let mut fresher = row(1);
        fresher.rating = 5;
        held.remember(&[fresher, row(3)]);
        assert_eq!(held.row(1).map(|r| r.rating), Some(5));
        assert!(held.row(3).is_none());
    }

    #[test]
    fn a_drag_carries_the_selection_with_hold_or_just_the_dragged_photo() {
        let (mut a, _) = two_pages_holding_1_and_2();
        a.replace(7);
        // Dragging a selected photo carries the held photos and the page's own.
        assert_eq!(a.drag_ids(7), [1, 2, 7]);
        assert_eq!(a.drag_ids(2), [1, 2, 7]);
        // Dragging one that is not selected carries only that one.
        assert_eq!(a.drag_ids(9), [9]);
    }
}
