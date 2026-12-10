//! Keyboard access to the menu bar.
//!
//! F10, or Alt pressed and released on its own, focuses the bar: Left and
//! Right move between titles, Down, Enter and Space open one, Escape leaves.
//! Alt+letter opens the menu whose underlined letter that is. While a menu is
//! open, Left and Right step to the neighbouring menu (unless that key belongs
//! to a submenu). The letters are underlined while Alt is held or the bar has
//! focus.
//!
//! A lone Alt only counts when nothing happened between its press and its
//! release: a key, a click, a wheel turn or the window losing focus disarms it.
//! egui has no Alt key event, so Alt is read from the modifier state.
//!
//! `update` runs early in the frame and takes the keys it uses out of the
//! event list, so the grid and the viewer do not also act on them.

use eframe::egui::{self, Event, Id, Key, Popup};

const SUB_FOCUS: &str = "menu_keys_sub_focus";

#[derive(Default)]
pub struct MenuKeys {
    /// The title the bar's keyboard focus is on, when no menu is open.
    focus: Option<usize>,
    alt_down: bool,
    /// Alt went down alone and nothing has happened since.
    armed: bool,
    /// Alt+letter opened a menu during this Alt hold: the letters stay plain.
    alt_used: bool,
    /// Popup ids of the titles, as drawn last frame.
    ids: Vec<Id>,
    /// The title button that should take egui focus, so Down enters its menu.
    want_focus: Option<usize>,
}

impl MenuKeys {
    /// Underline the mnemonic letters.
    pub fn marks(&self) -> bool {
        (self.alt_down && !self.alt_used) || self.focus.is_some()
    }

    pub fn focused(&self) -> Option<usize> {
        self.focus
    }

    /// Called by the bar as it draws title `i`: remember its popup id, and give it egui focus if asked.
    pub fn title_drawn(&mut self, i: usize, resp: &egui::Response) {
        if i == 0 {
            self.ids.clear();
        }
        self.ids.push(Popup::default_response_id(resp));
        if self.want_focus == Some(i) {
            resp.request_focus();
            self.want_focus = None;
        }
    }

    /// Called by menu rows that open a submenu, while they hold focus.
    pub fn note_sub_focus(ui: &egui::Ui) {
        ui.data_mut(|d| d.insert_temp(Id::NULL.with(SUB_FOCUS), true));
    }

    fn open_index(&self, ctx: &egui::Context) -> Option<usize> {
        self.ids.iter().position(|id| Popup::is_id_open(ctx, *id))
    }

    fn open(&mut self, ctx: &egui::Context, i: usize) {
        if let Some(id) = self.ids.get(i) {
            Popup::open_id(ctx, *id);
            self.want_focus = Some(i);
            self.focus = None;
        }
    }

    /// F10 and a lone Alt: close an open menu, else leave the bar, else focus it.
    fn toggle(&mut self, ctx: &egui::Context) {
        if self.open_index(ctx).is_some() {
            Popup::close_all(ctx);
        } else if self.focus.is_some() {
            self.focus = None;
        } else {
            self.focus = Some(0);
            // Keys go to the bar, not to a text box that had them.
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
    }

    /// Read this frame's keys. `blocked` is true while a dialog owns the keyboard.
    pub fn update(&mut self, ctx: &egui::Context, mnemonics: &[char], blocked: bool) {
        let sub_focused = ctx.data_mut(|d| d.remove_temp::<bool>(Id::NULL.with(SUB_FOCUS))).unwrap_or(false);
        let (alt, ctrl, other_mods) = ctx.input(|i| {
            let m = &i.modifiers;
            (m.alt, m.ctrl || m.command || m.mac_cmd, m.ctrl || m.shift || m.command || m.mac_cmd)
        });
        if blocked || mnemonics.is_empty() {
            self.armed = false;
            self.focus = None;
            self.alt_down = alt;
            return;
        }
        let n = mnemonics.len();
        let (disarming, clicked) = ctx.input(|i| {
            let any = |f: fn(&Event) -> bool| i.events.iter().any(f);
            (
                any(|e| matches!(e, Event::Key { pressed: true, .. } | Event::Text(_) | Event::MouseWheel { .. } | Event::WindowFocused(false))),
                any(|e| matches!(e, Event::PointerButton { pressed: true, .. })),
            )
        });
        if alt && !self.alt_down {
            self.armed = !other_mods;
        }
        if disarming || clicked {
            self.armed = false;
        }
        if clicked {
            self.focus = None;
        }
        if !alt && self.alt_down {
            if std::mem::take(&mut self.armed) {
                self.toggle(ctx);
            }
            self.alt_used = false;
        }
        self.alt_down = alt;

        if take_key(ctx, Key::F10, |m| !m.alt && !m.ctrl && !m.command && !m.shift) {
            self.toggle(ctx);
        }
        if alt && !ctrl {
            for (i, c) in mnemonics.iter().enumerate() {
                let Some(key) = Key::from_name(&c.to_ascii_uppercase().to_string()) else { continue };
                if take_key(ctx, key, |m| m.alt && !m.ctrl && !m.command) {
                    // Alt+F also delivers an "f"; it must not land in a text box.
                    ctx.input_mut(|inp| inp.events.retain(|e| !matches!(e, Event::Text(_))));
                    self.alt_used = true;
                    self.open(ctx, i);
                    return;
                }
            }
        }
        let plain = |m: &egui::Modifiers| !m.alt && !m.ctrl && !m.command && !m.shift;
        match (self.open_index(ctx), self.focus) {
            (None, Some(i)) => {
                if take_key(ctx, Key::ArrowRight, plain) {
                    self.focus = Some((i + 1) % n);
                } else if take_key(ctx, Key::ArrowLeft, plain) {
                    self.focus = Some((i + n - 1) % n);
                } else if take_key(ctx, Key::ArrowDown, plain) || take_key(ctx, Key::Enter, plain) || take_key(ctx, Key::Space, plain) {
                    self.open(ctx, i);
                } else if take_key(ctx, Key::Escape, plain) {
                    self.focus = None;
                }
            }
            (Some(i), _) => {
                let sub_open = self.ids.get(i).is_some_and(|id| egui::containers::menu::MenuState::from_id(ctx, *id, |s| s.open_item.is_some()));
                if !sub_focused && !sub_open && take_key(ctx, Key::ArrowRight, plain) {
                    self.open(ctx, (i + 1) % n);
                } else if !sub_open && take_key(ctx, Key::ArrowLeft, plain) {
                    self.open(ctx, (i + n - 1) % n);
                }
            }
            _ => {}
        }
    }
}

/// Remove the first press of `key` whose modifiers pass `mods`; true if there was one.
fn take_key(ctx: &egui::Context, key: Key, mods: impl Fn(&egui::Modifiers) -> bool) -> bool {
    ctx.input_mut(|i| {
        let at = i.events.iter().position(|e| matches!(e, Event::Key { key: k, pressed: true, modifiers, .. } if *k == key && mods(modifiers)));
        at.map(|at| i.events.remove(at)).is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Modifiers, RawInput};

    /// One frame with the given modifier state and events.
    fn frame(keys: &mut MenuKeys, ctx: &egui::Context, modifiers: Modifiers, events: Vec<Event>) {
        let mut all = vec![Event::ModifiersChanged(modifiers)];
        all.extend(events);
        let raw = RawInput { events: all, ..Default::default() };
        let mut out = ctx.run_ui(raw, |ui| keys.update(ui.ctx(), &['f', 'e'], false));
        out.textures_delta.clear();
    }

    fn key(key: Key, modifiers: Modifiers) -> Event {
        Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers }
    }

    #[test]
    fn a_lone_alt_focuses_the_bar_on_release() {
        let (mut keys, ctx) = (MenuKeys::default(), egui::Context::default());
        frame(&mut keys, &ctx, Modifiers::ALT, vec![]);
        assert_eq!(keys.focused(), None);
        assert!(keys.marks());
        frame(&mut keys, &ctx, Modifiers::NONE, vec![]);
        assert_eq!(keys.focused(), Some(0));
    }

    #[test]
    fn alt_used_with_a_key_or_a_click_does_not_focus_the_bar() {
        for event in [key(Key::Q, Modifiers::ALT), Event::PointerButton { pos: egui::Pos2::ZERO, button: egui::PointerButton::Primary, pressed: true, modifiers: Modifiers::ALT }] {
            let (mut keys, ctx) = (MenuKeys::default(), egui::Context::default());
            frame(&mut keys, &ctx, Modifiers::ALT, vec![]);
            frame(&mut keys, &ctx, Modifiers::ALT, vec![event]);
            frame(&mut keys, &ctx, Modifiers::NONE, vec![]);
            assert_eq!(keys.focused(), None);
        }
    }

    #[test]
    fn alt_with_ctrl_or_shift_down_does_not_arm() {
        let (mut keys, ctx) = (MenuKeys::default(), egui::Context::default());
        frame(&mut keys, &ctx, Modifiers::ALT | Modifiers::SHIFT, vec![]);
        frame(&mut keys, &ctx, Modifiers::NONE, vec![]);
        assert_eq!(keys.focused(), None);
    }

    #[test]
    fn losing_the_window_while_alt_is_down_does_not_focus_the_bar() {
        let (mut keys, ctx) = (MenuKeys::default(), egui::Context::default());
        frame(&mut keys, &ctx, Modifiers::ALT, vec![]);
        frame(&mut keys, &ctx, Modifiers::NONE, vec![Event::WindowFocused(false)]);
        assert_eq!(keys.focused(), None);
    }

    #[test]
    fn arrows_walk_the_bar_and_escape_leaves() {
        let (mut keys, ctx) = (MenuKeys::default(), egui::Context::default());
        keys.focus = Some(0);
        frame(&mut keys, &ctx, Modifiers::NONE, vec![key(Key::ArrowLeft, Modifiers::NONE)]);
        assert_eq!(keys.focused(), Some(1));
        frame(&mut keys, &ctx, Modifiers::NONE, vec![key(Key::ArrowRight, Modifiers::NONE)]);
        assert_eq!(keys.focused(), Some(0));
        frame(&mut keys, &ctx, Modifiers::NONE, vec![key(Key::Escape, Modifiers::NONE)]);
        assert_eq!(keys.focused(), None);
    }

    #[test]
    fn a_blocked_bar_ignores_keys() {
        let (mut keys, ctx) = (MenuKeys::default(), egui::Context::default());
        let raw = RawInput { events: vec![key(Key::F10, Modifiers::NONE)], ..Default::default() };
        let mut out = ctx.run_ui(raw, |ui| keys.update(ui.ctx(), &['f'], true));
        out.textures_delta.clear();
        assert_eq!(keys.focused(), None);
    }
}
