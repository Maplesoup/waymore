//! Notifications (VP draft 23), seen from an app: asks for the `notify`
//! capability, then shows "Build finished" at once and another each time
//! N is pressed; how each one was answered (clicked or dismissed) is
//! printed and put in the window's title.
//!
//!     cargo run -p pw-libap --example notify
//!     (with the host started as `pw-host --grant org.post-wayland.Notify=notify`,
//!     or allowed at the prompt)

use std::time::Duration;

use pw_libap::{Capability, Connection, Event, InputEvent};

const W: u32 = 360;
const H: u32 = 120;

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Notify")?;
    let window = conn.create_window("Notify", W, H)?;
    conn.commit(window, W, H, 1.0, &[0xd0; (W * H * 4) as usize], &[], 0)?;
    conn.request_capability(Capability::Notify, "to say when a build finishes")?;
    let mut sent = 0u32;
    loop {
        let notify = match conn.wait_event(Duration::from_millis(100)) {
            Some(Event::CapabilityResult { capability: Capability::Notify, granted, .. }) => {
                println!("notify granted: {granted}");
                granted
            }
            Some(Event::Input { event: InputEvent::Key(k), .. }) => k.pressed && k.code == "KeyN",
            Some(Event::NotificationClosed { id, activated, reason, .. }) => {
                let how = if activated { "clicked" } else { "dismissed" };
                println!("notification {id}: {how} ({reason})");
                conn.set_title(window, &format!("Notify: {id} {how}"))?;
                false
            }
            Some(Event::Disconnected) => return Ok(()),
            _ => false,
        };
        if notify {
            sent += 1;
            conn.notify(sent, "Build finished", &format!("Build {sent} of waymore: 0 errors, 0 warnings"), 1)?;
            println!("notification {sent}: sent");
        }
    }
}
