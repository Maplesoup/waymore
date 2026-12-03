//! Cursors from the protocol to winit: CSS shapes map one to one onto
//! winit's (the same CSS set), and an app's picture becomes straight RGBA at
//! one pixel per logical pixel, which is what winit draws (it gives a custom
//! cursor no scale of its own).

use pw_proto::common::{Cursor, CursorImage, CursorKind, CursorShape};
use winit::window::CursorIcon;

/// What to do with a window's cursor.
#[derive(Debug, PartialEq)]
pub enum Look {
    Shape(CursorIcon),
    Hidden,
    /// Straight (not premultiplied) RGBA, `width` x `height`, and the hotspot.
    Picture {
        rgba: Vec<u8>,
        width: u16,
        height: u16,
        hotspot: (u16, u16),
    },
}

pub fn look(cursor: &Cursor) -> Look {
    match &cursor.cursor {
        None => Look::Shape(CursorIcon::Default),
        Some(CursorKind::Shape(s)) => match CursorShape::try_from(*s).unwrap_or_default() {
            CursorShape::None => Look::Hidden,
            shape => Look::Shape(icon(shape)),
        },
        Some(CursorKind::Image(image)) => picture(image),
    }
}

fn icon(shape: CursorShape) -> CursorIcon {
    use CursorShape as S;
    match shape {
        S::Default | S::None => CursorIcon::Default,
        S::ContextMenu => CursorIcon::ContextMenu,
        S::Help => CursorIcon::Help,
        S::Pointer => CursorIcon::Pointer,
        S::Progress => CursorIcon::Progress,
        S::Wait => CursorIcon::Wait,
        S::Cell => CursorIcon::Cell,
        S::Crosshair => CursorIcon::Crosshair,
        S::Text => CursorIcon::Text,
        S::VerticalText => CursorIcon::VerticalText,
        S::Alias => CursorIcon::Alias,
        S::Copy => CursorIcon::Copy,
        S::Move => CursorIcon::Move,
        S::NoDrop => CursorIcon::NoDrop,
        S::NotAllowed => CursorIcon::NotAllowed,
        S::Grab => CursorIcon::Grab,
        S::Grabbing => CursorIcon::Grabbing,
        S::EResize => CursorIcon::EResize,
        S::NResize => CursorIcon::NResize,
        S::NeResize => CursorIcon::NeResize,
        S::NwResize => CursorIcon::NwResize,
        S::SResize => CursorIcon::SResize,
        S::SeResize => CursorIcon::SeResize,
        S::SwResize => CursorIcon::SwResize,
        S::WResize => CursorIcon::WResize,
        S::EwResize => CursorIcon::EwResize,
        S::NsResize => CursorIcon::NsResize,
        S::NeswResize => CursorIcon::NeswResize,
        S::NwseResize => CursorIcon::NwseResize,
        S::ColResize => CursorIcon::ColResize,
        S::RowResize => CursorIcon::RowResize,
        S::AllScroll => CursorIcon::AllScroll,
        S::ZoomIn => CursorIcon::ZoomIn,
        S::ZoomOut => CursorIcon::ZoomOut,
    }
}

/// The picture at one pixel per logical pixel (nearest neighbour when its
/// scale isn't 1), un-premultiplied and in RGBA order. The decoder checked
/// its size, hotspot and scale.
fn picture(i: &CursorImage) -> Look {
    let scaled = |n: u32| ((f64::from(n) / i.scale).round() as u32).clamp(1, n.max(1));
    let (width, height) = (scaled(i.width), scaled(i.height));
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        let sy = ((f64::from(y) + 0.5) * f64::from(i.height) / f64::from(height)) as usize;
        for x in 0..width {
            let sx = ((f64::from(x) + 0.5) * f64::from(i.width) / f64::from(width)) as usize;
            let at = (sy.min(i.height as usize - 1) * i.width as usize + sx.min(i.width as usize - 1)) * 4;
            let [b, g, r, a] = [i.pixels[at], i.pixels[at + 1], i.pixels[at + 2], i.pixels[at + 3]];
            let straight = |c: u8| if a == 0 { 0 } else { ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8 };
            rgba.extend_from_slice(&[straight(r), straight(g), straight(b), a]);
        }
    }
    let hotspot = |h: u32, from: u32, to: u32| ((u64::from(h) * u64::from(to) / u64::from(from)) as u32).min(to - 1) as u16;
    Look::Picture {
        rgba,
        width: width as u16,
        height: height as u16,
        hotspot: (hotspot(i.hotspot_x, i.width, width), hotspot(i.hotspot_y, i.height, height)),
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;

    fn image(width: u32, height: u32, scale: f64, pixels: Vec<u8>) -> Cursor {
        Cursor {
            cursor: Some(CursorKind::Image(CursorImage { width, height, scale, hotspot_x: 3, hotspot_y: 1, pixels: Bytes::from(pixels) })),
        }
    }

    #[test]
    fn shapes_map_to_winits_and_none_hides() {
        let shape = |s: CursorShape| look(&Cursor { cursor: Some(CursorKind::Shape(s as i32)) });
        assert_eq!(look(&Cursor::default()), Look::Shape(CursorIcon::Default));
        assert_eq!(shape(CursorShape::Text), Look::Shape(CursorIcon::Text));
        assert_eq!(shape(CursorShape::NwseResize), Look::Shape(CursorIcon::NwseResize));
        assert_eq!(shape(CursorShape::None), Look::Hidden);
        // Every shape has its own icon (none collapses onto another by mistake).
        let icons: std::collections::BTreeSet<String> =
            (2..=34).map(|n| format!("{:?}", look(&Cursor { cursor: Some(CursorKind::Shape(n)) }))).collect();
        assert_eq!(icons.len(), 33);
    }

    #[test]
    fn pictures_are_unpremultiplied_and_brought_to_logical_size() {
        // 4 x 2 at scale 1: half-transparent red (premultiplied BGRA 0,0,128,128), opaque blue.
        let px = [[0, 0, 128, 128], [255, 0, 0, 255]].repeat(4).concat();
        let Look::Picture { rgba, width, height, hotspot } = look(&image(4, 2, 1.0, px)) else { panic!() };
        assert_eq!((width, height, hotspot), (4, 2, (3, 1)));
        assert_eq!(rgba[..8], [255, 0, 0, 128, 0, 0, 255, 255]);
        // 8 x 4 at scale 2 shows as 4 x 2, hotspot halved.
        let Look::Picture { rgba, width, height, hotspot } = look(&image(8, 4, 2.0, vec![255; 128])) else { panic!() };
        assert_eq!((width, height, hotspot, rgba.len()), (4, 2, (1, 0), 32));
        // Fully transparent pixels stay black and clear.
        let Look::Picture { rgba, .. } = look(&image(4, 2, 1.0, vec![0; 32])) else { panic!() };
        assert!(rgba.iter().all(|&c| c == 0));
    }
}
