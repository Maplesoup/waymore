//! Menus as data (decision 26) for viewers that draw them themselves (the
//! web page, and any desktop without menus of its own): which submenus are
//! open, which item is highlighted, and what keys and the pointer do,
//! as WAI-ARIA's menu and menubar patterns have them. Pure: the presenter
//! draws [`Menus::levels`] and passes it keys (W3C `KeyboardEvent.key`) and
//! pointer events, and sends what [`Outcome`] says.
//!
//! - A menu bar ([`Menus::bar`]) is a row; nothing is open until it's
//!   entered (F10 or Alt by the presenter, or a click). On the row, Left
//!   and Right move along it and Down, Enter or Space open the item's menu;
//!   in a menu, Left and Right move to the row's neighbours' menus, as
//!   desktops' menu bars do.
//! - A menu shown by the app ([`Menus::popup`]) is open from the start; a
//!   choice or Escape at its top ends it.
//! - Up and Down move through a menu, wrapping; Home and End go to its
//!   ends; a character goes to the next item starting with it; Right or
//!   Enter opens a submenu, Left or Escape closes it. Separators and
//!   disabled items are never highlighted; a disabled submenu never opens.
//!
//! State is the open path: an index per level, at most [`MAX_DEPTH`].

use pw_proto::common::{Menu, MenuItem, MenuItemKind};

/// The most levels open at once (a bar or a menu, and its submenus);
/// deeper submenus don't open.
pub const MAX_DEPTH: usize = 16;

/// What a key or the pointer did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Not a key menus take: the presenter passes it on.
    Ignored,
    /// What's open or highlighted changed (draw again).
    Changed,
    /// An item was chosen (its id); the menus closed.
    Chosen(u32),
    /// The menus closed with nothing chosen (Escape at the top, or the
    /// presenter's [`Menus::close`]). A bar is left; a popup is dismissed.
    Closed,
}

/// A menu bar or a popup menu, and what of it is open.
#[derive(Debug, Clone, PartialEq)]
pub struct Menus {
    menu: Menu,
    bar: bool,
    /// The highlighted item at each open level, from the top. For a bar,
    /// `path[0]` is the row's (empty: not entered); each later entry is an
    /// open menu's.
    /// Bound: MAX_DEPTH; deeper submenus don't open.
    path: Vec<usize>,
}

fn kind(item: &MenuItem) -> MenuItemKind {
    MenuItemKind::try_from(item.kind).unwrap_or(MenuItemKind::Normal)
}

/// The item's submenu, if it has one that can open (enabled, not empty).
fn submenu(item: &MenuItem) -> Option<&Menu> {
    item.submenu.as_ref().filter(|s| !item.disabled && !s.items.is_empty() && kind(item) != MenuItemKind::Separator)
}

/// Whether the item can be highlighted: not a separator, not disabled.
fn selectable(item: &MenuItem) -> bool {
    kind(item) != MenuItemKind::Separator && !item.disabled
}

/// The next selectable item from `from` in `step`'s direction, wrapping
/// (`from` None: from the end before the first, or after the last).
fn next(items: &[MenuItem], from: Option<usize>, step: isize) -> Option<usize> {
    let n = items.len() as isize;
    let start = from.map_or(if step > 0 { -1 } else { n }, |i| i as isize);
    (1..=n).map(|k| (start + k * step).rem_euclid(n) as usize).find(|&i| selectable(&items[i]))
}

impl Menus {
    /// A window's menu bar, not yet entered.
    pub fn bar(menu: Menu) -> Menus {
        Menus { menu, bar: true, path: Vec::new() }
    }

    /// A menu the app shows, open with nothing highlighted (as a pointer
    /// opens one; a key highlights an item).
    pub fn popup(menu: Menu) -> Menus {
        Menus { menu, bar: false, path: Vec::new() }
    }

    /// The menu (to compare with the app's next one).
    pub fn menu(&self) -> &Menu {
        &self.menu
    }

    /// Whether anything is open: a bar entered, or a popup (always).
    pub fn active(&self) -> bool {
        !self.bar || !self.path.is_empty()
    }

    /// Each level to draw, from the top: its items and the highlighted
    /// one. The top (a bar's row, or a popup's menu) always; then each
    /// submenu of an item highlighted above it, while the path goes on.
    pub fn levels(&self) -> Vec<(&[MenuItem], Option<usize>)> {
        let mut items: &[MenuItem] = &self.menu.items;
        let mut out = vec![(items, self.path.first().copied())];
        for k in 0..self.path.len().saturating_sub(1) {
            let Some(sub) = items.get(self.path[k]).and_then(submenu) else { break };
            items = &sub.items;
            out.push((items, Some(self.path[k + 1])));
        }
        out
    }

    /// The items at level `depth`, if it's shown.
    fn items_at(&self, depth: usize) -> Option<&[MenuItem]> {
        self.levels().get(depth).map(|(items, _)| *items)
    }

    /// The path's shortest within a menu: a bar's row and an item of its
    /// open menu, or a popup's item.
    fn base(&self) -> usize {
        if self.bar { 2 } else { 1 }
    }

    /// Enters a bar at its first item (F10, Alt), nothing open below it.
    pub fn enter(&mut self) -> Outcome {
        if !self.bar || !self.path.is_empty() {
            return Outcome::Ignored;
        }
        match next(&self.menu.items, None, 1) {
            Some(i) => {
                self.path.push(i);
                Outcome::Changed
            }
            None => Outcome::Ignored,
        }
    }

    /// Closes everything (focus left, a click elsewhere, Tab).
    pub fn close(&mut self) -> Outcome {
        if !self.active() {
            return Outcome::Ignored;
        }
        self.path.clear();
        Outcome::Closed
    }

    /// Opens the highlighted item's submenu at its first (or last) item.
    fn open(&mut self, last: bool) -> Outcome {
        if self.path.len() >= MAX_DEPTH {
            return Outcome::Ignored;
        }
        let Some(&i) = self.path.last() else { return Outcome::Ignored };
        let depth = self.path.len() - 1;
        let Some(sub) = self.items_at(depth).and_then(|items| items.get(i)).and_then(submenu) else { return Outcome::Ignored };
        match next(&sub.items, None, if last { -1 } else { 1 }) {
            Some(first) => {
                self.path.push(first);
                Outcome::Changed
            }
            None => Outcome::Ignored,
        }
    }

    /// The highlighted item, activated: its submenu opened, or it chosen.
    fn activate(&mut self) -> Outcome {
        let Some(&i) = self.path.last() else { return Outcome::Ignored };
        let Some(item) = self.items_at(self.path.len() - 1).and_then(|items| items.get(i)) else { return Outcome::Ignored };
        if submenu(item).is_some() {
            return self.open(false);
        }
        if !selectable(item) || kind(item) == MenuItemKind::Submenu || item.id == 0 {
            return Outcome::Ignored;
        }
        let id = item.id;
        self.path.clear();
        Outcome::Chosen(id)
    }

    /// Highlights item `i` at the deepest level shown (the top, if nothing is
    /// highlighted yet).
    fn highlight(&mut self, i: Option<usize>) -> Outcome {
        let Some(i) = i else { return Outcome::Ignored };
        match self.path.last_mut() {
            Some(last) => *last = i,
            None => self.path.push(i),
        }
        Outcome::Changed
    }

    /// Moves a bar's row by `step`, its menu kept open if one was.
    fn along_row(&mut self, step: isize) -> Outcome {
        let was_open = self.path.len() >= 2;
        let Some(i) = next(&self.menu.items, self.path.first().copied(), step) else { return Outcome::Ignored };
        self.path.clear();
        self.path.push(i);
        if was_open {
            self.open(false);
        }
        Outcome::Changed
    }

    /// A key (W3C `KeyboardEvent.key`) while the menus are active.
    pub fn key(&mut self, key: &str) -> Outcome {
        if !self.active() {
            return Outcome::Ignored;
        }
        if key == "Tab" {
            return self.close();
        }
        let depth = self.path.len().saturating_sub(1);
        let Some(items) = self.items_at(depth) else { return self.close() };
        let at = self.path.last().copied();
        let (first, last, down, up) = (next(items, None, 1), next(items, None, -1), next(items, at, 1), next(items, at, -1));
        if self.bar && self.path.len() == 1 {
            // On the row.
            return match key {
                "ArrowLeft" => self.along_row(-1),
                "ArrowRight" => self.along_row(1),
                "ArrowDown" | "Enter" | " " => match self.open(false) {
                    Outcome::Ignored if key != "ArrowDown" => self.activate(),
                    other => other,
                },
                "ArrowUp" => self.open(true),
                "Escape" => self.close(),
                "Home" => self.highlight(first),
                "End" => self.highlight(last),
                _ => self.type_ahead(key),
            };
        }
        match key {
            "ArrowDown" => self.highlight(down),
            "ArrowUp" => self.highlight(up),
            "Home" => self.highlight(first),
            "End" => self.highlight(last),
            "Enter" | " " => self.activate(),
            "ArrowRight" => match self.open(false) {
                Outcome::Ignored if self.bar => self.along_row(1),
                other => other,
            },
            "ArrowLeft" | "Escape" if self.path.len() > self.base() => {
                self.path.pop();
                Outcome::Changed
            }
            "ArrowLeft" if self.bar => self.along_row(-1),
            // A bar's menu closes back to its row.
            "Escape" if self.bar => {
                self.path.truncate(1);
                Outcome::Changed
            }
            "Escape" => self.close(),
            _ => self.type_ahead(key),
        }
    }

    /// A character: the next item at the deepest level starting with it.
    fn type_ahead(&mut self, key: &str) -> Outcome {
        let mut chars = key.chars();
        let (Some(c), None) = (chars.next(), chars.next()) else { return Outcome::Ignored };
        if c.is_whitespace() || c.is_control() {
            return Outcome::Ignored;
        }
        let Some(items) = self.items_at(self.path.len().saturating_sub(1)) else { return Outcome::Ignored };
        let wanted: String = c.to_lowercase().collect();
        let n = items.len();
        let start = self.path.last().map_or(0, |&i| i + 1);
        let found = (0..n)
            .map(|k| (start + k) % n)
            .find(|&i| selectable(&items[i]) && items[i].label.trim_start().to_lowercase().starts_with(&wanted));
        self.highlight(found)
    }

    /// The pointer is over item `index` of level `depth` (as
    /// [`Menus::levels`] lists them): it's highlighted and deeper levels
    /// close; a submenu opens, and a bar's row, while a menu of it is open,
    /// opens the item's menu instead.
    pub fn hover(&mut self, depth: usize, index: usize) -> Outcome {
        if !self.active() || depth >= self.levels().len() {
            return Outcome::Ignored;
        }
        let Some(item) = self.items_at(depth).and_then(|items| items.get(index)) else { return Outcome::Ignored };
        let (row, opens) = (self.bar && depth == 0, submenu(item).is_some());
        let here = self.path.get(depth) == Some(&index);
        if !selectable(item) || (row && (self.path.len() < 2 || here)) || (here && self.path.len() == depth + 1) {
            return Outcome::Ignored;
        }
        self.path.truncate(depth);
        self.path.push(index);
        if row || opens {
            self.open(false);
        }
        Outcome::Changed
    }

    /// A click on item `index` of level `depth`: chosen, or its submenu
    /// opened (on a bar's row: its menu opened, or closed if it was open).
    pub fn click(&mut self, depth: usize, index: usize) -> Outcome {
        if depth >= self.levels().len() {
            return Outcome::Ignored;
        }
        let Some(item) = self.items_at(depth).and_then(|items| items.get(index)) else { return Outcome::Ignored };
        if !selectable(item) {
            return Outcome::Ignored;
        }
        if self.bar && depth == 0 && self.path.first() == Some(&index) && self.path.len() >= 2 {
            return self.close();
        }
        self.path.truncate(depth);
        self.path.push(index);
        self.activate()
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn item(id: u32, label: &str) -> MenuItem {
        MenuItem { id, label: label.into(), ..Default::default() }
    }

    fn sub(id: u32, label: &str, items: Vec<MenuItem>) -> MenuItem {
        MenuItem { kind: MenuItemKind::Submenu as i32, submenu: Some(Menu { items }), ..item(id, label) }
    }

    fn separator() -> MenuItem {
        MenuItem { kind: MenuItemKind::Separator as i32, ..item(0, "") }
    }

    fn disabled(id: u32, label: &str) -> MenuItem {
        MenuItem { disabled: true, ..item(id, label) }
    }

    /// File (New 1, Open 2, -, Quit 3), Edit (Copy 10, Paste 11 disabled,
    /// -, Zoom: Small 20, Large 21), Help disabled (About 30).
    fn bar() -> Menus {
        let zoom = sub(102, "Zoom", vec![item(20, "Small"), item(21, "Large")]);
        Menus::bar(Menu {
            items: vec![
                sub(100, "File", vec![item(1, "New"), item(2, "Open"), separator(), item(3, "Quit")]),
                sub(101, "Edit", vec![item(10, "Copy"), disabled(11, "Paste"), separator(), zoom]),
                MenuItem { disabled: true, ..sub(103, "Help", vec![item(30, "About")]) },
            ],
        })
    }

    /// The highlighted labels, level by level.
    fn shown(m: &Menus) -> Vec<&str> {
        m.levels().iter().filter_map(|(items, at)| at.map(|i| items[i].label.as_str())).collect()
    }

    #[test]
    fn a_bar_is_entered_walked_and_left_as_desktops_menu_bars_are() {
        let mut m = bar();
        assert!(!m.active());
        assert_eq!(m.key("ArrowDown"), Outcome::Ignored, "not entered");
        assert_eq!(m.enter(), Outcome::Changed);
        assert_eq!(shown(&m), ["File"]);
        assert_eq!(m.levels().len(), 1, "nothing open on the row");
        m.key("ArrowDown");
        assert_eq!(shown(&m), ["File", "New"]);
        m.key("ArrowUp");
        assert_eq!(shown(&m), ["File", "Quit"], "wraps, past the separator");
        m.key("ArrowRight");
        assert_eq!(shown(&m), ["Edit", "Copy"], "Right on an item without a submenu: the next menu");
        m.key("ArrowDown");
        assert_eq!(shown(&m), ["Edit", "Zoom"], "past the disabled item and the separator");
        m.key("ArrowRight");
        assert_eq!(shown(&m), ["Edit", "Zoom", "Small"]);
        m.key("ArrowLeft");
        assert_eq!(shown(&m), ["Edit", "Zoom"], "Left closes the submenu");
        m.key("ArrowRight");
        m.key("Escape");
        m.key("Escape");
        assert_eq!(shown(&m), ["Edit"], "Escape closes a level at a time, back to the row");
        m.key("ArrowRight");
        assert_eq!(shown(&m), ["File"], "the disabled Help is skipped, wrapping");
        assert_eq!(m.key("Escape"), Outcome::Closed);
        assert!(!m.active());
        // Right on a leaf, even in a submenu, goes on to the row's next menu.
        m.enter();
        m.key("ArrowRight");
        m.key("ArrowDown");
        m.key("End");
        m.key("ArrowRight");
        assert_eq!(shown(&m), ["Edit", "Zoom", "Small"]);
        m.key("ArrowRight");
        assert_eq!(shown(&m), ["File", "New"], "past the disabled Help, wrapping");
    }

    #[test]
    fn enter_chooses_and_closes_and_type_ahead_finds_by_letter() {
        let mut m = bar();
        m.enter();
        m.key("Enter");
        assert_eq!(shown(&m), ["File", "New"]);
        m.key("q");
        assert_eq!(shown(&m), ["File", "Quit"]);
        assert_eq!(m.key("Enter"), Outcome::Chosen(3));
        assert!(!m.active());
        m.enter();
        m.key("e");
        assert_eq!(shown(&m), ["Edit"], "type-ahead on the row too");
        m.key("ArrowDown");
        assert_eq!(m.key("p"), Outcome::Ignored, "Paste is disabled");
        assert_eq!(m.key("Tab"), Outcome::Closed);
    }

    #[test]
    fn a_popup_starts_open_and_a_choice_or_escape_ends_it() {
        let mut m = Menus::popup(Menu { items: vec![disabled(1, "Cut"), item(2, "Copy"), sub(9, "More", vec![item(3, "Paste")])] });
        assert!(m.active());
        assert_eq!(shown(&m), Vec::<&str>::new(), "opened by the pointer: nothing highlighted");
        m.key("ArrowDown");
        assert_eq!(shown(&m), ["Copy"]);
        m.key("End");
        m.key("ArrowRight");
        assert_eq!(shown(&m), ["More", "Paste"]);
        m.key("Escape");
        assert_eq!(shown(&m), ["More"]);
        assert_eq!(m.key("ArrowLeft"), Outcome::Ignored, "the top has nowhere left to go");
        assert_eq!(m.key("Escape"), Outcome::Closed);
        let mut m = Menus::popup(Menu { items: vec![item(2, "Copy")] });
        assert_eq!(m.click(0, 0), Outcome::Chosen(2));
    }

    #[test]
    fn the_pointer_opens_menus_and_chooses_as_desktops_do() {
        let mut m = bar();
        assert_eq!(m.hover(0, 1), Outcome::Ignored, "hovering a bar that isn't open does nothing");
        assert_eq!(m.click(0, 0), Outcome::Changed);
        assert_eq!(shown(&m), ["File", "New"]);
        assert_eq!(m.hover(0, 1), Outcome::Changed, "the row, while a menu is open, opens the item's");
        assert_eq!(shown(&m), ["Edit", "Copy"]);
        assert_eq!(m.hover(0, 2), Outcome::Ignored, "Help is disabled");
        assert_eq!(m.hover(1, 1), Outcome::Ignored, "Paste is disabled");
        m.hover(1, 3);
        assert_eq!(shown(&m), ["Edit", "Zoom", "Small"], "a submenu opens on hover");
        assert_eq!(m.click(2, 1), Outcome::Chosen(21));
        m.click(0, 1);
        assert_eq!(m.click(0, 1), Outcome::Closed, "its own row item again closes it");
        assert_eq!(m.click(5, 0), Outcome::Ignored, "no such level");
    }

    #[test]
    fn submenus_deeper_than_the_limit_dont_open() {
        let mut deep = item(1, "leaf");
        for id in 2..=MAX_DEPTH as u32 + 4 {
            deep = sub(id, "Sub", vec![deep]);
        }
        let mut m = Menus::popup(Menu { items: vec![deep] });
        for _ in 0..MAX_DEPTH + 4 {
            m.key("ArrowRight");
            m.key("ArrowDown");
        }
        assert_eq!(m.levels().len(), MAX_DEPTH);
    }

    fn arbitrary_item(depth: u32) -> BoxedStrategy<MenuItem> {
        let leaf = (1u32..40, 0i32..5, any::<bool>(), "[a-c]{0,2}").prop_map(|(id, kind, disabled, label)| MenuItem {
            id,
            kind,
            disabled,
            label,
            ..Default::default()
        });
        if depth == 0 {
            return leaf.boxed();
        }
        (leaf, proptest::option::of(proptest::collection::vec(arbitrary_item(depth - 1), 0..4)))
            .prop_map(|(item, sub)| MenuItem { submenu: sub.map(|items| Menu { items }), ..item })
            .boxed()
    }

    #[derive(Debug, Clone)]
    enum Act {
        Key(&'static str),
        Hover(usize, usize),
        Click(usize, usize),
        Enter,
        Close,
    }

    fn act() -> impl Strategy<Value = Act> {
        const KEYS: [&str; 13] =
            ["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight", "Home", "End", "Enter", " ", "Escape", "Tab", "a", "b", "x"];
        prop_oneof![
            proptest::sample::select(&KEYS[..]).prop_map(Act::Key),
            (0usize..4, 0usize..5).prop_map(|(d, i)| Act::Hover(d, i)),
            (0usize..4, 0usize..5).prop_map(|(d, i)| Act::Click(d, i)),
            Just(Act::Enter),
            Just(Act::Close),
        ]
    }

    /// Whether `id` is an item `menu` can choose: a leaf, enabled all the
    /// way down (the host's rule for menu bars, `pw_session`).
    fn choosable(menu: &Menu, id: u32) -> bool {
        menu.items.iter().filter(|i| !i.disabled).any(|i| match submenu(i) {
            Some(sub) => choosable(sub, id),
            None => i.id == id && i.id != 0 && kind(i) != MenuItemKind::Separator && kind(i) != MenuItemKind::Submenu,
        })
    }

    proptest! {
        #[test]
        fn nothing_unchoosable_is_highlighted_or_chosen(
            items in proptest::collection::vec(arbitrary_item(3), 0..5),
            bar in any::<bool>(),
            acts in proptest::collection::vec(act(), 0..40),
        ) {
            let menu = Menu { items };
            let mut m = if bar { Menus::bar(menu.clone()) } else { Menus::popup(menu.clone()) };
            for a in acts {
                let outcome = match a {
                    Act::Key(k) => m.key(k),
                    Act::Hover(d, i) => m.hover(d, i),
                    Act::Click(d, i) => m.click(d, i),
                    Act::Enter => m.enter(),
                    Act::Close => m.close(),
                };
                if let Outcome::Chosen(id) = outcome {
                    prop_assert!(choosable(&menu, id), "chose {id}");
                    prop_assert!(!m.active() || !bar);
                }
                prop_assert!(m.path.len() <= MAX_DEPTH);
                let levels = m.levels();
                prop_assert!(levels.len() <= MAX_DEPTH);
                for (items, at) in &levels {
                    if let Some(i) = at {
                        prop_assert!(selectable(&items[*i]), "highlighted {:?}", items[*i]);
                    }
                }
                // Every step of the path is shown.
                prop_assert_eq!(levels.iter().filter(|(_, at)| at.is_some()).count(), m.path.len());
            }
        }
    }
}
