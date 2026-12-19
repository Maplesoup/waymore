//! Menus as data (decision 26) drawn by the page: a window's menu bar as an
//! ARIA menubar across its panel under the title, and menus the app shows
//! as ARIA menus at their anchors, run by the SDK's [`Menus`] (WAI-ARIA's
//! menu keys, the pointer as desktops have it). Each item is an element
//! with its role, checked and disabled states and whether it opens a
//! submenu, and the highlighted one has the DOM focus, so the browser's
//! screen reader says each as it's reached.
//!
//! - F10 on a window's canvas enters its menu bar (as on Windows and GTK);
//!   the bar is in the DOM, so a screen reader's browse mode reaches it too.
//! - A choice goes to the session (`MenuBarChoice`, `MenuChoice`) and the
//!   focus back to the window; a popup left by Escape, a click elsewhere or
//!   the focus leaving answers item 0, dismissed.
//! - Menus' lists are fixed to the page, so the panel's frame (which clips
//!   its picture) doesn't clip them.
//! - An app's actions (draft 49), opened by its window's Actions button,
//!   are a popup of the page's own: a choice is the app's action invoked
//!   (`InvokeAction`), as a jump list's task is on Windows.

use std::{cell::RefCell, rc::Rc};

use pw_proto::{
    common::{AppAction, Menu, MenuItem, MenuItemKind, Rect},
    vp::WindowId,
};
use pw_viewer_sdk::{
    UiEvent,
    menu::{Menus, Outcome},
};
use tokio::sync::mpsc;
use wasm_bindgen::JsCast;
use web_sys::{Document, Element, HtmlElement};

use crate::screen::Listener;

/// What a menu is: a window's bar, a menu the app showed (its id), or
/// its app's actions (item `n` the `n`th of [`Inner::actions`]).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Bar,
    Popup(u32),
    Actions,
}

/// A level drawn: its items as drawn, its list and the items' elements.
struct Level {
    items: Vec<MenuItem>,
    list: HtmlElement,
    /// Bound: the level's items (the menu's, which the host bounds).
    entries: Vec<HtmlElement>,
}

pub(crate) struct Inner {
    state: Menus,
    kind: Kind,
    window: WindowId,
    document: Document,
    container: HtmlElement,
    /// The levels drawn, from the top. Bound: the SDK's `menu::MAX_DEPTH`
    /// (the levels it gives).
    levels: Vec<Level>,
    ui: mpsc::UnboundedSender<UiEvent>,
    /// The window's canvas, given the focus back when the menus close.
    canvas: HtmlElement,
    /// A popup's place, in the page's pixels.
    at: (f64, f64),
    /// For [`Kind::Actions`]: the app's id and its actions' ids, in the
    /// menu's order. Bound: the protocol's `MAX_ACTIONS`.
    actions: (String, Vec<String>),
}

/// A window's menu bar or popup menu on the page: dropped, it leaves it.
pub(crate) struct MenuView {
    inner: Rc<RefCell<Inner>>,
    _listeners: Vec<Listener>,
}

/// The window a menu is for, as the page shows it.
pub(crate) struct Panel<'a> {
    pub document: &'a Document,
    pub ui: &'a mpsc::UnboundedSender<UiEvent>,
    pub window: WindowId,
    /// The window's panel, and the canvas in it showing its picture.
    pub frame: &'a HtmlElement,
    pub canvas: &'a HtmlElement,
}

impl Panel<'_> {
    fn inner(&self, container: HtmlElement, kind: Kind, state: Menus, at: (f64, f64)) -> Inner {
        Inner {
            state,
            kind,
            window: self.window,
            document: self.document.clone(),
            container,
            levels: Vec::new(),
            ui: self.ui.clone(),
            canvas: self.canvas.clone(),
            at,
            actions: Default::default(),
        }
    }
}

/// Where a popup at `anchor` (logical pixels in its window) goes on the
/// page: below it, its window shown at `place` (the page's pixels) and
/// drawn at `size` (logical pixels).
pub(crate) fn below(anchor: Rect, place: Rect, size: (f64, f64)) -> (f64, f64) {
    let (sx, sy) = (place.width / size.0.max(1.0), place.height / size.1.max(1.0));
    (place.x + anchor.x * sx, place.y + (anchor.y + anchor.height) * sy)
}

/// What the canvas's F10 enters: the window's bar, if it has one.
pub(crate) type BarSlot = Rc<RefCell<Option<Rc<RefCell<Inner>>>>>;

fn element(document: &Document, tag: &str) -> HtmlElement {
    document.create_element(tag).expect("an element").unchecked_into()
}

fn kind(item: &MenuItem) -> MenuItemKind {
    MenuItemKind::try_from(item.kind).unwrap_or(MenuItemKind::Normal)
}

/// An item's element: its role and states, its label, a check or radio
/// mark, its accelerator, and an arrow if it opens a submenu.
fn entry(document: &Document, item: &MenuItem, depth: usize, index: usize, row: bool) -> HtmlElement {
    let e = element(document, "div");
    let k = kind(item);
    if k == MenuItemKind::Separator {
        let _ = e.set_attribute("role", "separator");
        return e;
    }
    let role = match k {
        MenuItemKind::Check => "menuitemcheckbox",
        MenuItemKind::Radio => "menuitemradio",
        _ => "menuitem",
    };
    let _ = e.set_attribute("role", role);
    let _ = e.set_attribute("tabindex", "-1");
    let _ = e.set_attribute("data-depth", &depth.to_string());
    let _ = e.set_attribute("data-index", &index.to_string());
    if matches!(k, MenuItemKind::Check | MenuItemKind::Radio) {
        let _ = e.set_attribute("aria-checked", if item.checked { "true" } else { "false" });
        let mark = element(document, "span");
        mark.set_class_name("mark");
        let _ = mark.set_attribute("aria-hidden", "true");
        mark.set_text_content(Some(match (item.checked, k) {
            (false, _) => "",
            (true, MenuItemKind::Radio) => "•",
            (true, _) => "✓",
        }));
        let _ = e.append_child(&mark);
    }
    if item.disabled {
        let _ = e.set_attribute("aria-disabled", "true");
    }
    let opens = item.submenu.as_ref().is_some_and(|s| !s.items.is_empty());
    if opens {
        let _ = e.set_attribute("aria-haspopup", "menu");
        let _ = e.set_attribute("aria-expanded", "false");
    }
    let label = element(document, "span");
    label.set_text_content(Some(&item.label));
    let _ = e.append_child(&label);
    if !row && !item.accelerator.is_empty() {
        let accel = element(document, "span");
        accel.set_class_name("accel");
        accel.set_text_content(Some(&item.accelerator));
        let _ = e.append_child(&accel);
    }
    if !row && opens {
        let arrow = element(document, "span");
        arrow.set_class_name("arrow");
        let _ = arrow.set_attribute("aria-hidden", "true");
        arrow.set_text_content(Some("›"));
        let _ = e.append_child(&arrow);
    }
    e
}

impl Inner {
    /// Whether level `depth` is the bar's row.
    fn row(&self, depth: usize) -> bool {
        self.kind == Kind::Bar && depth == 0
    }

    /// A list for level `depth`: the bar's row in the panel, or a menu
    /// fixed to the page beside its parent item (or at a popup's place),
    /// kept inside the page.
    fn build(&mut self, depth: usize, items: Vec<MenuItem>, label: &str) {
        let list = element(&self.document, "div");
        let row = self.row(depth);
        list.set_class_name(if row { "menubar" } else { "menu" });
        let _ = list.set_attribute("role", if row { "menubar" } else { "menu" });
        let _ = list.set_attribute("aria-label", label);
        let _ = list.set_attribute("tabindex", "-1");
        let entries: Vec<HtmlElement> = items.iter().enumerate().map(|(i, item)| entry(&self.document, item, depth, i, row)).collect();
        for e in &entries {
            let _ = list.append_child(e);
        }
        let _ = self.container.append_child(&list);
        if !row {
            // Beside the item it opens from: below a bar's row item, right
            // of a menu's; a popup at its place.
            let parent = depth.checked_sub(1).and_then(|d| {
                let level = self.levels.get(d)?;
                let i = self.state.levels().get(d)?.1?;
                Some((level.entries.get(i)?.get_bounding_client_rect(), self.row(d)))
            });
            let (mut x, mut y) = match &parent {
                Some((r, true)) => (r.left(), r.bottom()),
                Some((r, false)) => (r.right(), r.top() - 4.0),
                None => self.at,
            };
            let page = web_sys::window().expect("a window");
            let width = page.inner_width().ok().and_then(|v| v.as_f64()).unwrap_or(f64::MAX);
            let height = page.inner_height().ok().and_then(|v| v.as_f64()).unwrap_or(f64::MAX);
            let (w, h) = (f64::from(list.offset_width()), f64::from(list.offset_height()));
            if x + w > width {
                // A submenu that won't fit to the right goes to the left.
                x = match &parent {
                    Some((r, false)) => r.left() - w,
                    _ => width - w,
                };
            }
            if y + h > height {
                y = height - h;
            }
            let style = list.style();
            let _ = style.set_property("left", &format!("{}px", x.max(0.0)));
            let _ = style.set_property("top", &format!("{}px", y.max(0.0)));
        }
        self.levels.push(Level { items, list, entries });
    }

    /// Draws what's open: levels kept while their items are, built where
    /// they changed, dropped where closed; the highlighted items marked,
    /// and the deepest one focused.
    fn render(&mut self) {
        let wanted: Vec<(Vec<MenuItem>, Option<usize>)> = self.state.levels().into_iter().map(|(items, at)| (items.to_vec(), at)).collect();
        let keep = self.levels.iter().zip(&wanted).take_while(|(level, (items, _))| level.items == *items).count();
        for level in self.levels.drain(keep..) {
            level.list.remove();
        }
        for (depth, (items, _)) in wanted.iter().enumerate().skip(keep) {
            let label = match depth.checked_sub(1).and_then(|d| Some(&wanted[d].0[wanted[d].1?])) {
                Some(parent) => parent.label.clone(),
                None if self.kind == Kind::Bar => "Menu bar".into(),
                None if self.kind == Kind::Actions => "Actions".into(),
                None => "Menu".into(),
            };
            self.build(depth, items.clone(), &label);
        }
        let mut focus = None;
        for (depth, (level, (_, at))) in self.levels.iter().zip(&wanted).enumerate() {
            for (i, e) in level.entries.iter().enumerate() {
                let on = *at == Some(i);
                let _ = e.class_list().toggle_with_force("active", on);
                if e.has_attribute("tabindex") {
                    // A bar not entered keeps its first item in the tab order.
                    let tab = on || (at.is_none() && self.row(depth) && i == 0);
                    let _ = e.set_attribute("tabindex", if tab { "0" } else { "-1" });
                }
                if e.has_attribute("aria-expanded") {
                    let _ = e.set_attribute("aria-expanded", if on && wanted.len() > depth + 1 { "true" } else { "false" });
                }
                if on {
                    focus = Some(e.clone());
                }
            }
        }
        if !self.state.active() {
            return;
        }
        match (focus, self.levels.last()) {
            (Some(e), _) => {
                let _ = e.focus();
            }
            // A popup opened by the pointer: its list takes the keys.
            (None, Some(level)) => {
                let _ = level.list.focus();
            }
            (None, None) => {}
        }
    }

    /// Acts on what the menus did: draws them again, or tells the session
    /// what was chosen and gives the window the focus back. Whether the
    /// event was the menus'.
    fn act(&mut self, outcome: Outcome) -> bool {
        let item = match outcome {
            Outcome::Ignored => return false,
            Outcome::Changed => {
                self.render();
                return true;
            }
            Outcome::Chosen(item) => Some(item),
            Outcome::Closed => None,
        };
        let window = self.window;
        let _ = match (self.kind, item) {
            (Kind::Bar, Some(item)) => self.ui.send(UiEvent::MenuBarChoice { window, item }),
            (Kind::Bar, None) => Ok(()),
            (Kind::Popup(menu), item) => self.ui.send(UiEvent::MenuChoice { window, menu, item: item.unwrap_or(0) }),
            (Kind::Actions, Some(item)) => match self.actions.1.get((item as usize).wrapping_sub(1)) {
                Some(action) => self.ui.send(UiEvent::InvokeAction { app_id: self.actions.0.clone(), action: action.clone() }),
                None => Ok(()),
            },
            (Kind::Actions, None) => Ok(()),
        };
        if matches!(self.kind, Kind::Popup(_) | Kind::Actions) {
            // Shown once: gone with its answer.
            for level in self.levels.drain(..) {
                level.list.remove();
            }
            self.container.remove();
        } else {
            self.render();
        }
        let _ = self.canvas.focus();
        true
    }

    /// The level and index of the item an event happened on.
    fn target(event: &web_sys::Event) -> Option<(usize, usize)> {
        let target: Element = event.target()?.dyn_into().ok()?;
        let item = target.closest("[data-index]").ok()??;
        Some((item.get_attribute("data-depth")?.parse().ok()?, item.get_attribute("data-index")?.parse().ok()?))
    }
}

impl MenuView {
    fn new(inner: Inner) -> MenuView {
        let inner = Rc::new(RefCell::new(inner));
        let container = inner.borrow().container.clone();
        let mut listeners = Vec::new();
        let target: &web_sys::EventTarget = container.as_ref();
        // Events that come while the menus are being drawn (the focus
        // leaving a list taken away) find them busy and are let be.
        let on = |name: &str, listeners: &mut Vec<Listener>, f: fn(&mut Inner, &web_sys::Event) -> bool| {
            let inner = inner.clone();
            crate::screen::listen(target, name, listeners, move |e| {
                let Ok(mut inner) = inner.try_borrow_mut() else { return };
                if f(&mut inner, &e) {
                    e.prevent_default();
                    e.stop_propagation();
                }
            });
        };
        on("keydown", &mut listeners, |inner, e| {
            let key = e.unchecked_ref::<web_sys::KeyboardEvent>().key();
            let outcome = inner.state.key(&key);
            // While open, the menus' keys are theirs alone.
            inner.act(outcome) || inner.state.active()
        });
        on("click", &mut listeners, |inner, e| match Inner::target(e) {
            Some((depth, index)) => {
                let outcome = inner.state.click(depth, index);
                inner.act(outcome)
            }
            None => false,
        });
        on("pointerover", &mut listeners, |inner, e| match Inner::target(e) {
            Some((depth, index)) => {
                let outcome = inner.state.hover(depth, index);
                inner.act(outcome)
            }
            None => false,
        });
        on("focusout", &mut listeners, |inner, e| {
            let to = e.unchecked_ref::<web_sys::FocusEvent>().related_target();
            let inside = to.and_then(|t| t.dyn_into::<web_sys::Node>().ok()).is_some_and(|t| inner.container.contains(Some(&t)));
            if !inside {
                let outcome = inner.state.close();
                inner.act(outcome);
            }
            false
        });
        MenuView { inner, _listeners: listeners }
    }

    /// A window's menu bar, put in its frame before its canvas.
    pub(crate) fn bar(panel: &Panel, menu: Menu) -> MenuView {
        let container = element(panel.document, "div");
        container.set_class_name("menus");
        let _ = panel.frame.insert_before(&container, Some(panel.canvas));
        let view = MenuView::new(panel.inner(container, Kind::Bar, Menus::bar(menu), (0.0, 0.0)));
        view.inner.borrow_mut().render();
        view
    }

    /// A menu the app shows, at `at` (the page's pixels: below its
    /// anchor), opened by the pointer.
    pub(crate) fn popup(panel: &Panel, menu: u32, items: Menu, at: (f64, f64)) -> MenuView {
        let container = element(panel.document, "div");
        container.set_class_name("menus");
        let _ = panel.frame.append_child(&container);
        let view = MenuView::new(panel.inner(container, Kind::Popup(menu), Menus::popup(items), at));
        view.inner.borrow_mut().render();
        view
    }

    /// The actions of the window's app, `app_id`, at `at` (the page's
    /// pixels), opened by its Actions button.
    pub(crate) fn actions(panel: &Panel, app_id: &str, actions: &[AppAction], at: (f64, f64)) -> MenuView {
        let container = element(panel.document, "div");
        container.set_class_name("menus");
        let _ = panel.frame.append_child(&container);
        let items = actions.iter().zip(1..).map(|(a, id)| MenuItem { id, label: a.label.clone(), ..Default::default() }).collect();
        let mut inner = panel.inner(container, Kind::Actions, Menus::popup(Menu { items }), at);
        inner.actions = (app_id.to_string(), actions.iter().map(|a| a.id.clone()).collect());
        let view = MenuView::new(inner);
        view.inner.borrow_mut().render();
        view
    }

    /// The window it's for.
    pub(crate) fn window(&self) -> WindowId {
        self.inner.borrow().window
    }

    /// The menu shown (to see whether the app's changed).
    pub(crate) fn menu(&self) -> Menu {
        self.inner.borrow().state.menu().clone()
    }

    /// What the canvas's F10 enters.
    pub(crate) fn slot(&self) -> Rc<RefCell<Inner>> {
        self.inner.clone()
    }
}

/// Enters the bar in `slot`, if there is one: F10's.
pub(crate) fn enter(slot: &BarSlot) -> bool {
    let Some(inner) = slot.borrow().clone() else { return false };
    let Ok(mut inner) = inner.try_borrow_mut() else { return false };
    let outcome = inner.state.enter();
    inner.act(outcome)
}

impl Drop for MenuView {
    fn drop(&mut self) {
        if let Ok(inner) = self.inner.try_borrow() {
            inner.container.remove();
        }
    }
}
