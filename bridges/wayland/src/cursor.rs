//! Apps' cursors, from Wayland to AP: named shapes (cursor-shape-v1) map one
//! to one onto the protocol's CSS shapes; a cursor surface's picture is read
//! from its shared-memory buffer (cursors are small: at most 256 pixels a
//! side, so a copy costs little).

use pw_libap::CursorShape;
use smithay::{
    input::pointer::CursorIcon,
    reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm},
    wayland::shm::with_buffer_fd,
};

/// The largest cursor picture the protocol takes, pixels a side.
const MAX_SIDE: u32 = 256;

/// A cursor surface's picture: packed premultiplied BGRA.
#[derive(Clone, Debug, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub pixels: Vec<u8>,
}

pub fn shape(icon: CursorIcon) -> CursorShape {
    use CursorShape as S;
    match icon {
        CursorIcon::Default => S::Default,
        CursorIcon::ContextMenu => S::ContextMenu,
        CursorIcon::Help => S::Help,
        CursorIcon::Pointer => S::Pointer,
        CursorIcon::Progress => S::Progress,
        CursorIcon::Wait => S::Wait,
        CursorIcon::Cell => S::Cell,
        CursorIcon::Crosshair => S::Crosshair,
        CursorIcon::Text => S::Text,
        CursorIcon::VerticalText => S::VerticalText,
        CursorIcon::Alias => S::Alias,
        CursorIcon::Copy => S::Copy,
        CursorIcon::Move => S::Move,
        CursorIcon::NoDrop => S::NoDrop,
        CursorIcon::NotAllowed => S::NotAllowed,
        CursorIcon::Grab => S::Grab,
        CursorIcon::Grabbing => S::Grabbing,
        CursorIcon::EResize => S::EResize,
        CursorIcon::NResize => S::NResize,
        CursorIcon::NeResize => S::NeResize,
        CursorIcon::NwResize => S::NwResize,
        CursorIcon::SResize => S::SResize,
        CursorIcon::SeResize => S::SeResize,
        CursorIcon::SwResize => S::SwResize,
        CursorIcon::WResize => S::WResize,
        CursorIcon::EwResize => S::EwResize,
        CursorIcon::NsResize => S::NsResize,
        CursorIcon::NeswResize => S::NeswResize,
        CursorIcon::NwseResize => S::NwseResize,
        CursorIcon::ColResize => S::ColResize,
        CursorIcon::RowResize => S::RowResize,
        CursorIcon::AllScroll => S::AllScroll,
        CursorIcon::ZoomIn => S::ZoomIn,
        CursorIcon::ZoomOut => S::ZoomOut,
        // Newer names than CSS's set: the nearest.
        _ => S::Default,
    }
}

/// A shared-memory buffer's picture, if it's one a cursor can be: ARGB or
/// XRGB (opaque), 1 to 256 pixels a side. `scale`: buffer pixels per
/// logical pixel. Read from the pool's descriptor, as the host reads
/// windows' pictures.
pub fn read(buffer: &WlBuffer, scale: f64) -> Option<Picture> {
    use std::os::unix::fs::FileExt;
    let (fd, data) = with_buffer_fd(buffer, |fd, data| (fd.try_clone_to_owned(), data)).ok()?;
    let (w, h) = (u32::try_from(data.width).ok()?, u32::try_from(data.height).ok()?);
    if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
        return None;
    }
    let opaque = match data.format {
        wl_shm::Format::Argb8888 => false,
        wl_shm::Format::Xrgb8888 => true,
        _ => return None,
    };
    let (offset, stride, row) = (u64::try_from(data.offset).ok()?, u64::try_from(data.stride).ok()?, u64::from(w) * 4);
    if stride < row {
        return None;
    }
    let pool = std::fs::File::from(fd.ok()?);
    let mut pixels = vec![0; (row * u64::from(h)) as usize];
    for (y, dst) in pixels.chunks_exact_mut(row as usize).enumerate() {
        pool.read_exact_at(dst, offset + y as u64 * stride).ok()?;
    }
    if opaque {
        pixels.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
    }
    Some(Picture { width: w, height: h, scale, pixels })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_css_shape_has_its_own() {
        let icons = [
            CursorIcon::Default,
            CursorIcon::ContextMenu,
            CursorIcon::Help,
            CursorIcon::Pointer,
            CursorIcon::Progress,
            CursorIcon::Wait,
            CursorIcon::Cell,
            CursorIcon::Crosshair,
            CursorIcon::Text,
            CursorIcon::VerticalText,
            CursorIcon::Alias,
            CursorIcon::Copy,
            CursorIcon::Move,
            CursorIcon::NoDrop,
            CursorIcon::NotAllowed,
            CursorIcon::Grab,
            CursorIcon::Grabbing,
            CursorIcon::EResize,
            CursorIcon::NResize,
            CursorIcon::NeResize,
            CursorIcon::NwResize,
            CursorIcon::SResize,
            CursorIcon::SeResize,
            CursorIcon::SwResize,
            CursorIcon::WResize,
            CursorIcon::EwResize,
            CursorIcon::NsResize,
            CursorIcon::NeswResize,
            CursorIcon::NwseResize,
            CursorIcon::ColResize,
            CursorIcon::RowResize,
            CursorIcon::AllScroll,
            CursorIcon::ZoomIn,
            CursorIcon::ZoomOut,
        ];
        let shapes: std::collections::BTreeSet<i32> = icons.iter().map(|&i| shape(i) as i32).collect();
        assert_eq!(shapes.len(), icons.len());
        // The CSS names agree (the protocol's enum is CSS's list in order, after none).
        for icon in icons {
            let css = icon.name().replace('-', "_").to_uppercase();
            assert_eq!(format!("CURSOR_SHAPE_{css}"), shape(icon).as_str_name(), "{icon:?}");
        }
    }
}
