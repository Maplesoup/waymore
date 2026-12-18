//! Apps' actions (draft 49), seen from an app: offers "Take a Note" and
//! "New Window", which viewers show where their platform shows a
//! program's (Windows' jump lists). Each invoke is printed, with its
//! activation token's length, put in the window's title, and the window
//! raised with the token.
//!
//!     cargo run -p pw-libap --example actions

use std::time::Duration;

use pw_libap::{AppAction, Connection, Event};

const W: u32 = 360;
const H: u32 = 120;

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Actions")?;
    let window = conn.create_window("Actions", W, H)?;
    conn.commit(window, W, H, 1.0, &[0xd0; (W * H * 4) as usize], &[], 0)?;
    let action = |id: &str, label: &str| AppAction { id: id.into(), label: label.into() };
    conn.set_actions(&[action("note", "Take a Note"), action("new-window", "New Window")])?;
    println!("actions offered");
    let mut invoked = 0u32;
    loop {
        match conn.wait_event(Duration::from_millis(100)) {
            Some(Event::ActionInvoked { action, token, .. }) => {
                invoked += 1;
                println!("invoked: {action} token: {}", token.len());
                conn.set_title(window, &format!("Actions: {action} ({invoked})"))?;
                if !token.is_empty() {
                    conn.activate(window, &token)?;
                }
            }
            Some(Event::Disconnected) => return Ok(()),
            _ => {}
        }
    }
}
