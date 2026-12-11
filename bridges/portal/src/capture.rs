//! The host's side of a request: an AP connection as the app that asked,
//! the screen-capture capability (the prompt may ask the user first), then
//! a capture whose window the user picks in the host's prompt, which also
//! offers "something on the desktop" (draft 39). Blocking (libap's); the
//! portal runs it off its async threads.

use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use pw_libap::{Capability, Connection, Event};

/// How often a wait looks at whether it was cancelled.
const POLL: Duration = Duration::from_millis(100);
/// The app id the host is told when the desktop's portal couldn't name the
/// app that asked (an unsandboxed app outside a systemd scope): such apps
/// share their grant.
pub(crate) const UNNAMED: &str = "org.waymore.PortalClient";

/// What the user picked.
pub(crate) enum Picked {
    /// A host window: the capture, and its first picture (packed BGRX).
    Window { conn: Connection, stream: u32, width: u32, height: u32, pixels: bytes::Bytes },
    /// The desktop's backend gets the request: the user picked something on
    /// the desktop, the host isn't running, or the app may not capture the
    /// session (the desktop's own picker still asks).
    Desktop(String),
    /// Not shared (or cancelled, or the host went away).
    Refused(String),
}

/// Asks the host, as `app_id`, for a window to capture; `why` is the reason
/// the prompt shows. Waits for the user, until `cancel`.
pub(crate) fn pick(socket: Option<&Path>, app_id: &str, why: &str, cancel: &AtomicBool) -> Picked {
    let app_id = if app_id.is_empty() { UNNAMED } else { app_id };
    let conn = match socket {
        Some(socket) => Connection::connect_to(socket, app_id),
        None => Connection::connect(app_id),
    };
    let mut conn = match conn {
        Ok(conn) => conn,
        Err(e) => return Picked::Desktop(format!("the host isn't running ({e})")),
    };
    if let Err(e) = conn.request_capability(Capability::ScreenCapture, why) {
        return Picked::Refused(e.to_string());
    }
    let mut stream = None;
    while !cancel.load(Ordering::Acquire) {
        let Some(event) = conn.wait_event(POLL) else { continue };
        match event {
            Event::CapabilityResult { capability: Capability::ScreenCapture, granted: true, .. } if stream.is_none() => {
                match conn.open_capture_or_desktop() {
                    Ok(s) => stream = Some(s),
                    Err(e) => return Picked::Refused(e.to_string()),
                }
            }
            Event::CapabilityResult { capability: Capability::ScreenCapture, granted: false, .. } => {
                return Picked::Desktop("the app may not capture the session".into());
            }
            Event::CaptureFrame { stream: s, width, height, pixels, .. } if Some(s) == stream => {
                return Picked::Window { conn, stream: s, width, height, pixels };
            }
            Event::CaptureEnded { stream: s, desktop: true, .. } if Some(s) == stream => {
                return Picked::Desktop("the user picked something on the desktop".into());
            }
            Event::CaptureEnded { stream: s, reason, .. } if Some(s) == stream => return Picked::Refused(reason),
            Event::Disconnected => return Picked::Refused("the host went away".into()),
            _ => {}
        }
    }
    Picked::Refused("cancelled".into())
}

/// Follows a picked window: each new picture to `frame`, until `stop` or
/// the capture ends (the window closed, the grant revoked, the host gone).
/// Why it ended.
pub(crate) fn follow(mut conn: Connection, stream: u32, stop: &AtomicBool, mut frame: impl FnMut(u32, u32, bytes::Bytes)) -> String {
    while !stop.load(Ordering::Acquire) {
        let Some(event) = conn.wait_event(POLL) else { continue };
        match event {
            Event::CaptureFrame { stream: s, width, height, pixels, .. } if s == stream => frame(width, height, pixels),
            Event::CaptureEnded { stream: s, reason, .. } if s == stream => return reason,
            Event::Disconnected => return "the host went away".into(),
            _ => {}
        }
    }
    let _ = conn.close_capture(stream);
    "the app closed the session".into()
}

/// A picture (packed BGRX) as a PNG (RGB).
pub(crate) fn png(width: u32, height: u32, bgrx: &[u8]) -> Result<Vec<u8>, String> {
    let size = width as usize * height as usize;
    if bgrx.len() < size * 4 {
        return Err("the picture is short".into());
    }
    let mut rgb = Vec::with_capacity(size * 3);
    for px in bgrx[..size * 4].as_chunks::<4>().0 {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(&rgb).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BGRX in, RGB out, row by row.
    #[test]
    fn pictures_become_rgb_pngs() {
        let bgrx = [0x11, 0x88, 0xee, 0xff, 0x00, 0x00, 0xff, 0x00];
        let png = png(2, 1, &bgrx).unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height, info.color_type), (2, 1, png::ColorType::Rgb));
        assert_eq!(&buf[..6], &[0xee, 0x88, 0x11, 0xff, 0x00, 0x00]);
        assert!(super::png(2, 2, &bgrx).is_err(), "short");
    }
}
