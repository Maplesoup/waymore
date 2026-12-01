//! An app that announces things to screen readers (decision 18's
//! announcements): "Tick N" every two seconds, and "Key N" on each key
//! press, assertively. Its tree is a window with one label.
//!
//!     cargo run -p pw-libap --example announce

use std::time::{Duration, Instant};

use pw_libap::{A11yNodeChange, A11yProperty, A11yUpdate, Connection, Event, InputEvent};

const TICK: Duration = Duration::from_secs(2);

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Announce")?;
    let (width, height) = (320, 120);
    let window = conn.create_window("Announcer", width, height)?;
    conn.commit(window, width, height, 1.0, &vec![0x30; (width * height * 4) as usize], &[], 0)?;
    let node = |id, role: &str, label: &str, children: Vec<u64>| A11yNodeChange {
        id,
        set: vec![A11yProperty::Role(role.into()), A11yProperty::Label(label.into()), A11yProperty::Children(children)],
        cleared: Vec::new(),
    };
    let tree = A11yUpdate {
        nodes: vec![node(1, "Window", "Announcer", vec![2]), node(2, "Label", "Press any key", vec![])],
        root: 1,
        reset: true,
        ..Default::default()
    };
    conn.a11y_update(window, tree, 0)?;
    let (mut ticks, mut keys, mut next) = (0, 0, Instant::now() + TICK);
    loop {
        while let Some(event) = conn.poll_event() {
            match event {
                Event::Disconnected | Event::CloseRequested { .. } => return Ok(()),
                Event::Input { event: InputEvent::Key(k), .. } if k.pressed => {
                    keys += 1;
                    conn.announce(window, &format!("Key {keys}"), true)?;
                }
                _ => {}
            }
        }
        if Instant::now() >= next {
            ticks += 1;
            conn.announce(window, &format!("Tick {ticks}"), false)?;
            next += TICK;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
