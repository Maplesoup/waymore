//! A test pattern for golden-image checks of viewers (`scripts/windows-vm.sh
//! golden`): a window "Pattern" whose every pixel is a function of where it
//! is, with detail a viewer's offset, scaling, filtering or colour change
//! would show: 1-pixel checkers, red and green gradients across and down,
//! a blue that steps every 4 pixels, and a 1-pixel grid every 16. Drawn
//! again at whatever size (and scale) the viewer gives it.
//!
//!     cargo run -p pw-libap --example pattern

use std::time::Duration;

use pw_libap::{Connection, Event};

/// The pattern's pixel at (x, y), as BGRX.
fn pixel(x: u32, y: u32) -> [u8; 4] {
    // A 1-pixel grid every 16, white.
    if x.is_multiple_of(16) || y.is_multiple_of(16) {
        return [0xff; 4];
    }
    // The top-left 64 by 64: 1-pixel checkers.
    if x < 64 && y < 64 {
        let v = if (x + y).is_multiple_of(2) { 0x00 } else { 0xff };
        return [v, v, v, 0xff];
    }
    let r = (x * 7 % 256) as u8;
    let g = (y * 5 % 256) as u8;
    let b = ((x / 4 + y / 4) * 37 % 256) as u8;
    [b, g, r, 0xff]
}

fn draw(width: u32, height: u32) -> Vec<u8> {
    (0..height).flat_map(|y| (0..width).flat_map(move |x| pixel(x, y))).collect()
}

fn main() -> Result<(), pw_libap::Error> {
    let mut conn = Connection::connect("org.post-wayland.Pattern")?;
    let (mut width, mut height, mut drawn_at) = (320, 200, 1.0);
    let window = conn.create_window("Pattern", width, height)?;
    conn.commit(window, width, height, 1.0, &draw(width, height), &[], 0)?;
    loop {
        match conn.wait_event(Duration::from_secs(1)) {
            Some(Event::Disconnected | Event::CloseRequested { .. }) => return Ok(()),
            Some(Event::Configure { width: w, height: h, scale, .. }) if (w, h) != (width, height) || scale != drawn_at => {
                (width, height, drawn_at) = (w, h, scale);
                // In the window's pixels: its logical size at its scale.
                let (pw, ph) = ((f64::from(w) * scale).round() as u32, (f64::from(h) * scale).round() as u32);
                conn.commit(window, pw, ph, scale, &draw(pw, ph), &[], 0)?;
            }
            _ => {}
        }
    }
}
