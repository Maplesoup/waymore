//! Menus as data (decision 26) as Windows' own: a window's menu bar is its
//! native menu bar, and a menu its app shows (a context menu, a dropdown)
//! a native popup menu, so both open at once, at any round trip, and
//! Narrator, NVDA and the keyboard (Alt, F10, arrows, Enter, Escape) work
//! them as any program's.
//!
//! A menu's items are numbered for Windows by their place in it (Windows'
//! commands are 16 bits; apps' ids 32), and a choice is told by the app's
//! id. A menu bar's choices come to its window as `WM_COMMAND`, which winit
//! doesn't pass on, so a window with a menu bar is subclassed to hear them.
//! A popup menu runs in Windows' own modal loop on winit's thread
//! (`TrackPopupMenuEx`), which answers with the choice or nothing.

#![allow(unsafe_code)]

use std::sync::Mutex;

use pw_proto::common::{Menu, MenuItem, MenuItemKind, Rect};
use pw_proto::vp::WindowId;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::ClientToScreen,
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            CreateMenu, CreatePopupMenu, DestroyMenu, DrawMenuBar, HMENU, InsertMenuItemW, MENUITEMINFOW, MFS_CHECKED, MFS_DISABLED,
            MFT_RADIOCHECK, MFT_SEPARATOR, MFT_STRING, MIIM_FTYPE, MIIM_ID, MIIM_STATE, MIIM_STRING, MIIM_SUBMENU, PostMessageW,
            SetForegroundWindow, SetMenu, TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TPM_TOPALIGN, TPM_VERTICAL, TPMPARAMS,
            TrackPopupMenuEx, WM_COMMAND, WM_NCDESTROY, WM_NULL,
        },
    },
};

use crate::UiEvent;

/// The most items (those that can be chosen) in one menu, submenus and all;
/// past it the rest aren't shown (logged). Windows' commands are 16 bits.
const MAX_ITEMS: usize = 4096;
/// The deepest a menu's submenus go; deeper ones aren't shown.
const MAX_DEPTH: usize = 8;
/// The most windows with a menu bar at once; past it a window's isn't shown.
const MAX_BARS: usize = 1024;
/// The subclass's id on a window (one per window).
const SUBCLASS: usize = 0x5077;

/// A menu built for Windows.
struct Built {
    /// Its handle (as a number, so the record can be shared).
    menu: isize,
    /// The app's ids, by Windows' command less one. Bound: MAX_ITEMS.
    items: Vec<u32>,
}

impl Built {
    fn new(items: &[MenuItem], bar: bool) -> Option<Built> {
        let mut ids = Vec::new();
        let menu = build(items, bar, &mut ids, 0)?;
        Some(Built { menu: menu.0 as isize, items: ids })
    }

    fn handle(&self) -> HMENU {
        HMENU(self.menu as *mut _)
    }

    /// The app's id for Windows' command.
    fn item(&self, command: usize) -> Option<u32> {
        command.checked_sub(1).and_then(|i| self.items.get(i)).copied()
    }
}

/// `items` as a menu (a menu bar's top row, or a popup), its choosable
/// items' ids pushed to `ids`, numbered from 1 as Windows' commands.
fn build(items: &[MenuItem], bar: bool, ids: &mut Vec<u32>, depth: usize) -> Option<HMENU> {
    // SAFETY: no arguments; the menu is destroyed by its owner (`Built`'s
    // holder, or the menu it's put in).
    let menu = unsafe { if bar { CreateMenu() } else { CreatePopupMenu() } }.ok()?;
    for (place, item) in items.iter().enumerate() {
        let kind = MenuItemKind::try_from(item.kind).unwrap_or(MenuItemKind::Normal);
        let mut text: Vec<u16> = label(item, bar).encode_utf16().chain([0]).collect();
        let mut info = MENUITEMINFOW { cbSize: size_of::<MENUITEMINFOW>() as u32, ..Default::default() };
        if kind == MenuItemKind::Separator {
            info.fMask = MIIM_FTYPE;
            info.fType = MFT_SEPARATOR;
        } else {
            info.fMask = MIIM_FTYPE | MIIM_STRING | MIIM_STATE;
            info.fType = if kind == MenuItemKind::Radio { MFT_STRING | MFT_RADIOCHECK } else { MFT_STRING };
            info.dwTypeData = windows::core::PWSTR(text.as_mut_ptr());
            if item.checked {
                info.fState |= MFS_CHECKED;
            }
            if item.disabled {
                info.fState |= MFS_DISABLED;
            }
            let sub = item.submenu.as_ref().filter(|s| kind == MenuItemKind::Submenu || !s.items.is_empty());
            match sub {
                Some(_) if depth + 1 >= MAX_DEPTH => continue,
                Some(sub) => {
                    let Some(submenu) = build(&sub.items, false, ids, depth + 1) else { continue };
                    info.fMask |= MIIM_SUBMENU;
                    info.hSubMenu = submenu;
                }
                None if ids.len() >= MAX_ITEMS => {
                    tracing::warn!("a menu past {MAX_ITEMS} items: the rest aren't shown");
                    break;
                }
                None => {
                    ids.push(item.id);
                    info.fMask |= MIIM_ID;
                    info.wID = ids.len() as u32;
                }
            }
        }
        // SAFETY: `info` and the text it points at live through the call,
        // which copies them; a submenu given is owned by `menu` from now.
        if unsafe { InsertMenuItemW(menu, place as u32, true, &info) }.is_err() && !info.hSubMenu.is_invalid() {
            // SAFETY: not inserted, so still ours.
            let _ = unsafe { DestroyMenu(info.hSubMenu) };
        }
    }
    Some(menu)
}

/// An item's text as Windows shows it: `&` doubled (Windows' mark for a
/// mnemonic), and its accelerator after a tab, right-aligned (none on a
/// menu bar's top row).
fn label(item: &MenuItem, bar: bool) -> String {
    let mut s = item.label.replace('&', "&&");
    if !bar && !item.accelerator.is_empty() {
        s.push('\t');
        s.push_str(&item.accelerator);
    }
    s
}

struct Bar {
    hwnd: isize,
    window: WindowId,
    built: Built,
}

struct Bars {
    ui: tokio::sync::mpsc::UnboundedSender<UiEvent>,
    /// Bound: MAX_BARS; past it a window's menu bar isn't shown (logged).
    bars: Vec<Bar>,
}

static BARS: Mutex<Option<Bars>> = Mutex::new(None);

fn bars() -> std::sync::MutexGuard<'static, Option<Bars>> {
    BARS.lock().unwrap_or_else(|e| e.into_inner())
}

/// The window's menu bar is now `menu` (no items: none). Returns whether
/// its having a menu bar changed (its client area did too).
pub(crate) fn set_bar(ui: &tokio::sync::mpsc::UnboundedSender<UiEvent>, hwnd: isize, window: WindowId, menu: &Menu) -> bool {
    let had = bars().as_ref().is_some_and(|s| s.bars.iter().any(|b| b.hwnd == hwnd));
    let full = !had && bars().as_ref().is_some_and(|s| s.bars.len() >= MAX_BARS);
    if full && !menu.items.is_empty() {
        tracing::warn!("too many windows with menu bars: this one's isn't shown");
        return false;
    }
    let built = if menu.items.is_empty() { None } else { Built::new(&menu.items, true) };
    let h = HWND(hwnd as *mut _);
    // SAFETY: the window is ours and alive (winit's); the menu given is
    // built, or none; the subclass is `hear`, valid for the program's life.
    unsafe {
        if built.is_some() && !had {
            let _ = SetWindowSubclass(h, Some(hear), SUBCLASS, 0);
        }
        let _ = SetMenu(h, built.as_ref().map(Built::handle));
        let _ = DrawMenuBar(h);
    }
    let has = built.is_some();
    let old = {
        let mut guard = bars();
        let state = guard.get_or_insert_with(|| Bars { ui: ui.clone(), bars: Vec::new() });
        let old = state.bars.iter().position(|b| b.hwnd == hwnd).map(|i| state.bars.remove(i));
        if let Some(built) = built {
            state.bars.push(Bar { hwnd, window, built });
        }
        old
    };
    // SAFETY: the old menu is no longer the window's, so ours to destroy;
    // the subclass is the one set above.
    unsafe {
        if let Some(old) = old {
            let _ = DestroyMenu(old.built.handle());
        }
        if had && !has {
            let _ = RemoveWindowSubclass(h, Some(hear), SUBCLASS);
        }
    }
    had != has
}

/// Hears a menu bar's choices (`WM_COMMAND` from a menu), and forgets the
/// window's bar as it goes (Windows destroys the menu with the window).
unsafe extern "system" fn hear(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM, _: usize, _: usize) -> LRESULT {
    let from_menu = msg == WM_COMMAND && (wparam.0 >> 16) & 0xffff == 0 && lparam.0 == 0;
    if from_menu || msg == WM_NCDESTROY {
        let heard = {
            let mut guard = bars();
            guard.as_mut().and_then(|state| {
                let i = state.bars.iter().position(|b| b.hwnd == hwnd.0 as isize)?;
                if !from_menu {
                    state.bars.remove(i);
                    return None;
                }
                let item = state.bars[i].built.item(wparam.0 & 0xffff)?;
                let _ = state.ui.send(UiEvent::MenuBarChoice { window: state.bars[i].window, item });
                Some(())
            })
        };
        if heard.is_some() {
            return LRESULT(0);
        }
        if msg == WM_NCDESTROY {
            // SAFETY: this subclass, removed as its window goes, as Windows asks.
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(hear), SUBCLASS) };
        }
    }
    // SAFETY: passing on what this doesn't take, as every subclass must.
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Shows `items` at `anchor` (the window's logical pixels, at `scale`)
/// until one is chosen (its id) or the menu is dismissed (0).
pub(crate) fn show(hwnd: isize, items: &Menu, anchor: Rect, scale: f64) -> u32 {
    let Some(built) = Built::new(&items.items, false) else { return 0 };
    let h = HWND(hwnd as *mut _);
    let px = |v: f64| (v * scale).round() as i32;
    let mut top_left = POINT { x: px(anchor.x), y: px(anchor.y) };
    let mut bottom_right = POINT { x: px(anchor.x + anchor.width), y: px(anchor.y + anchor.height) };
    // SAFETY: the window is ours; the points are ours to change.
    unsafe {
        let _ = ClientToScreen(h, &mut top_left);
        let _ = ClientToScreen(h, &mut bottom_right);
    }
    // Below the anchor, or above it if there's no room; never over it.
    let params = TPMPARAMS {
        cbSize: size_of::<TPMPARAMS>() as u32,
        rcExclude: RECT { left: top_left.x, top: top_left.y, right: bottom_right.x, bottom: bottom_right.y },
    };
    // SAFETY: as Windows asks of a popup menu: its owner in front first, and
    // a message after, so the menu closes when the user clicks elsewhere.
    // The menu is ours, destroyed after.
    let command = unsafe {
        let _ = SetForegroundWindow(h);
        let flags = (TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_VERTICAL).0;
        let command = TrackPopupMenuEx(built.handle(), flags, top_left.x, bottom_right.y, h, Some(&params)).0;
        let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(built.handle());
        command
    };
    built.item(command as usize).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: u32, label: &str) -> MenuItem {
        MenuItem { id, label: label.into(), ..Default::default() }
    }

    #[test]
    fn labels_keep_their_ampersands_and_show_accelerators_in_menus_only() {
        let copy = MenuItem { accelerator: "Ctrl+C".into(), ..item(1, "Copy & paste") };
        assert_eq!(label(&copy, false), "Copy && paste\tCtrl+C");
        assert_eq!(label(&copy, true), "Copy && paste");
    }

    #[test]
    fn only_choosable_items_are_numbered_for_windows_in_order() {
        let separator = MenuItem { kind: MenuItemKind::Separator as i32, ..item(0, "") };
        let sub = |id, items| MenuItem { kind: MenuItemKind::Submenu as i32, submenu: Some(Menu { items }), ..item(id, "Sub") };
        let items = vec![item(7, "A"), separator, sub(100, vec![item(9, "B"), sub(101, vec![item(3, "C")])]), item(5, "D")];
        let built = Built::new(&items, true).expect("built");
        assert_eq!(built.items, [7, 9, 3, 5]);
        assert_eq!((built.item(1), built.item(4), built.item(0), built.item(5)), (Some(7), Some(5), None, None));
        // SAFETY: the menu built above, not given to a window.
        unsafe { DestroyMenu(built.handle()) }.expect("destroyed");
    }

    #[test]
    fn a_menu_past_its_limits_is_cut_short() {
        let items: Vec<MenuItem> = (1..=MAX_ITEMS as u32 + 10).map(|id| item(id, "x")).collect();
        let built = Built::new(&items, false).expect("built");
        assert_eq!(built.items.len(), MAX_ITEMS);
        // SAFETY: as above.
        unsafe { DestroyMenu(built.handle()) }.expect("destroyed");
        let mut deep = item(1, "leaf");
        for id in 2..=MAX_DEPTH as u32 + 2 {
            deep = MenuItem { kind: MenuItemKind::Submenu as i32, submenu: Some(Menu { items: vec![deep] }), ..item(id, "Sub") };
        }
        let built = Built::new(&[deep], true).expect("built");
        assert!(built.items.is_empty(), "the leaf is past the deepest shown");
        // SAFETY: as above.
        unsafe { DestroyMenu(built.handle()) }.expect("destroyed");
    }
}
