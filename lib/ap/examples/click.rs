//! A test app for audio (decision 20): a black window that flashes white and
//! clicks (50 ms of 1 kHz) on every keypress, the picture and the sound
//! stamped with the same time, so a viewer can measure both and their sync.
//! Its audio stream runs all the time (silence between clicks), written
//! 10 ms ahead of when it's heard.
//!
//!     cargo run --example click

use std::time::Duration;

use pw_libap::{Connection, Event, InputEvent, now_us};

const RATE: u32 = 48_000;
/// Samples per 10 ms write.
const CHUNK: usize = RATE as usize / 100;
/// How far ahead audio is written.
const LEAD_US: u64 = 10_000;
const CLICK_US: u64 = 50_000;
const FLASH: Duration = Duration::from_millis(100);
const W: u32 = 320;
const H: u32 = 200;

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Click")?;
    let window = conn.create_window("Click", W, H)?;
    let (black, white) = (vec![0u8; (W * H * 4) as usize], vec![0xffu8; (W * H * 4) as usize]);
    conn.commit(window, W, H, 1.0, &black, &[], 0)?;
    let stream = conn.open_audio(Some(window), RATE, 1, "Click")?;
    let mut chunk = [0f32; CHUNK];
    let mut next_pts = now_us() + LEAD_US;
    let mut click: Option<u64> = None;
    let mut flash_until: Option<std::time::Instant> = None;
    let mut serial = 0;
    loop {
        let now = now_us();
        if next_pts + 50_000 < now {
            // Fell behind (the machine stalled): start the timeline again.
            next_pts = now + LEAD_US;
        }
        while next_pts < now + LEAD_US {
            for (i, s) in chunk.iter_mut().enumerate() {
                let t = next_pts + i as u64 * 1_000_000 / u64::from(RATE);
                *s = match click {
                    Some(start) if (start..start + CLICK_US).contains(&t) => {
                        0.5 * (2.0 * std::f32::consts::PI * 1000.0 * (t - start) as f32 / 1e6).sin()
                    }
                    _ => 0.0,
                };
            }
            conn.write_audio(stream, next_pts, &chunk)?;
            next_pts += 10_000;
        }
        if flash_until.is_some_and(|t| std::time::Instant::now() >= t) {
            flash_until = None;
            conn.commit(window, W, H, 1.0, &black, &[], serial)?;
        }
        match conn.wait_event(Duration::from_millis(2)) {
            Some(Event::Input { serial: s, event: InputEvent::Key(k), .. }) if k.pressed => {
                serial = s;
                // The click starts at the first sample not yet written; the
                // flash is meant to be seen then too.
                click = Some(next_pts);
                conn.present_at(next_pts);
                conn.commit(window, W, H, 1.0, &white, &[], serial)?;
                flash_until = Some(std::time::Instant::now() + FLASH);
            }
            Some(Event::Input { serial: s, .. }) => serial = s,
            Some(Event::CloseRequested { .. } | Event::Disconnected) => return Ok(()),
            _ => {}
        }
    }
}
