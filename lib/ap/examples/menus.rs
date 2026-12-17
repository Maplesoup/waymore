//! A window with a menu bar, and a context menu on a right click, as data
//! (decision 26), for checking that viewers draw them natively and answer
//! (`scripts/windows-vm.sh`). Prints each answer as a line:
//!
//!     bar <item>             an item of the menu bar was chosen
//!     menu <menu> <item>     an item of a menu it showed
//!     menu <menu> closed     a menu it showed was dismissed
//!
//! The bar: File (New 1, Open 2, Quit 3), Edit (Copy 10, Paste 11
//! disabled, Word wrap 12 checked, Zoom: Small 20, Large 21 chosen); the
//! context menu: Cut 30, Copy 31. (Submenus have ids too: 100 to 102.)
//! Its icon (draft 45) is a square of one colour per size, so a viewer's
//! choice shows: 16 red, 32 blue, 48 green.
//!
//!     cargo run -p pw-libap --example menus

use std::time::Duration;

use pw_libap::{Connection, Event, IconImage, InputEvent, LogicalRect, Menu, MenuItem, MenuItemKind};

const W: u32 = 360;
const H: u32 = 200;

fn item(id: u32, label: &str) -> MenuItem {
    MenuItem { id, label: label.into(), ..Default::default() }
}

fn kind(item: MenuItem, kind: MenuItemKind) -> MenuItem {
    MenuItem { kind: kind as i32, ..item }
}

fn submenu(id: u32, label: &str, items: Vec<MenuItem>) -> MenuItem {
    MenuItem { id, label: label.into(), kind: MenuItemKind::Submenu as i32, submenu: Some(Menu { items }), ..Default::default() }
}

fn separator() -> MenuItem {
    kind(item(0, ""), MenuItemKind::Separator)
}

fn bar() -> Menu {
    let file = submenu(
        100,
        "File",
        vec![item(1, "New"), MenuItem { accelerator: "Ctrl+O".into(), ..item(2, "Open…") }, separator(), item(3, "Quit")],
    );
    let zoom = submenu(
        102,
        "Zoom",
        vec![kind(item(20, "Small"), MenuItemKind::Radio), MenuItem { checked: true, ..kind(item(21, "Large"), MenuItemKind::Radio) }],
    );
    let edit = submenu(
        101,
        "Edit",
        vec![
            MenuItem { accelerator: "Ctrl+C".into(), ..item(10, "Copy") },
            MenuItem { disabled: true, ..item(11, "Paste") },
            separator(),
            MenuItem { checked: true, ..kind(item(12, "Word wrap"), MenuItemKind::Check) },
            zoom,
        ],
    );
    Menu { items: vec![file, edit] }
}

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Menus")?;
    let window = conn.create_window("Menus", W, H)?;
    conn.commit(window, W, H, 1.0, &[0xd0; (W * H * 4) as usize], &[], 0)?;
    conn.set_menu_bar(window, bar())?;
    // Premultiplied BGRA: red, blue, green.
    let square = |side: u32, bgra: [u8; 4]| IconImage { width: side, height: side, pixels: bgra.repeat((side * side) as usize).into() };
    conn.set_window_icon(window, &[square(16, [0, 0, 0xff, 0xff]), square(32, [0xff, 0, 0, 0xff]), square(48, [0, 0xff, 0, 0xff])])?;
    let (mut x, mut y, mut shown) = (0.0, 0.0, 0);
    loop {
        match conn.wait_event(Duration::from_millis(100)) {
            Some(Event::Input { event: InputEvent::PointerMotion { x: px, y: py }, .. }) => (x, y) = (px, py),
            Some(Event::Input { event: InputEvent::PointerButton { button: 2, pressed: true }, serial, .. }) => {
                shown += 1;
                let menu = Menu { items: vec![item(30, "Cut"), item(31, "Copy")] };
                conn.show_menu(window, shown, menu, LogicalRect { x, y, width: 1.0, height: 1.0 }, serial)?;
            }
            Some(Event::MenuBarChosen { item, .. }) => println!("bar {item}"),
            Some(Event::MenuChosen { menu, item, .. }) => println!("menu {menu} {item}"),
            Some(Event::MenuClosed { menu, .. }) => println!("menu {menu} closed"),
            Some(Event::Disconnected) => return Ok(()),
            _ => {}
        }
    }
}
