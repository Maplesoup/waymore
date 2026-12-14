//! Cursors from the protocol to winit: CSS shapes map one to one onto
//! winit's (the same CSS set), and an app's picture becomes straight RGBA at
//! one pixel per logical pixel, which is what winit draws (it gives a custom
//! cursor no scale of its own).
//!
//! Large cursors (decision 18), for both backends: [`sized`] turns a cursor
//! into a picture at a size the desktop wouldn't draw, a shape from the
//! XCursor theme ([`Themed`]) or an app's picture enlarged.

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

/// The size the desktop draws cursors at, logical pixels: `XCURSOR_SIZE`,
/// else 24.
pub fn desktop_size() -> f64 {
    std::env::var("XCURSOR_SIZE").ok().and_then(|s| s.parse::<f64>().ok()).filter(|s| *s > 0.0).unwrap_or(24.0)
}

/// `cursor` shown at `size` logical pixels (None: as the desktop likes) on
/// a desktop at `scale`: a shape drawn from the theme, or an app's picture
/// enlarged by `size` over the desktop's own. Hidden cursors, and shapes
/// the theme lacks, stay as they are.
pub fn sized(cursor: &Cursor, size: Option<f64>, scale: f64, themed: &mut Themed) -> Cursor {
    let Some(size) = size else { return cursor.clone() };
    match &cursor.cursor {
        Some(CursorKind::Image(image)) => {
            let factor = size / desktop_size();
            Cursor { cursor: Some(CursorKind::Image(CursorImage { scale: image.scale / factor, ..image.clone() })) }
        }
        _ => match look(cursor) {
            Look::Shape(icon) => match themed.get(icon, size, scale) {
                Some(image) => Cursor { cursor: Some(CursorKind::Image(image)) },
                None => cursor.clone(),
            },
            _ => cursor.clone(),
        },
    }
}

/// Shapes drawn from the XCursor theme (`XCURSOR_THEME`, else the
/// default), kept for when they're shown again.
#[derive(Default)]
pub struct Themed {
    /// Bound: THEMED; the oldest goes past it.
    kept: std::collections::VecDeque<((CursorIcon, u32), Option<CursorImage>)>,
}

/// Themed shapes kept (a pointer crossing an app shows a handful).
const THEMED: usize = 16;

impl Themed {
    /// `icon` at `size` logical pixels on a desktop at `scale`: the
    /// theme's nearest size to the pixels wanted, shown at `size`.
    pub fn get(&mut self, icon: CursorIcon, size: f64, scale: f64) -> Option<CursorImage> {
        let pixels = (size * scale).round().clamp(1.0, 1024.0) as u32;
        if let Some((_, image)) = self.kept.iter().find(|(key, _)| *key == (icon, pixels)) {
            return image.clone();
        }
        let image = load(icon, pixels).map(|i| CursorImage {
            width: i.width,
            height: i.height,
            // The theme's image stands for `size` at its nominal size.
            scale: f64::from(i.size) / size,
            hotspot_x: i.xhot.min(i.width.saturating_sub(1)),
            hotspot_y: i.yhot.min(i.height.saturating_sub(1)),
            // XCursor's pixels are premultiplied ARGB, little-endian: BGRA bytes.
            pixels: bytes::Bytes::from(i.pixels_rgba),
        });
        if image.is_none() {
            tracing::debug!(?icon, pixels, "no themed cursor: the desktop's shape stays");
        }
        if self.kept.len() >= THEMED {
            self.kept.pop_front();
        }
        self.kept.push_back(((icon, pixels), image.clone()));
        image
    }
}

/// The theme's image for `icon` (by its CSS name, else its older names)
/// nearest `pixels`, the larger on a tie; the first frame of an animation.
fn load(icon: CursorIcon, pixels: u32) -> Option<xcursor::parser::Image> {
    let name = std::env::var("XCURSOR_THEME").unwrap_or_else(|_| "default".into());
    let theme = xcursor::CursorTheme::load(&name);
    let path = std::iter::once(icon.name()).chain(icon.alt_names().iter().copied()).find_map(|n| theme.load_icon(n))?;
    let images = xcursor::parser::parse_xcursor(&std::fs::read(path).ok()?)?;
    let best = images.iter().map(|i| i.size).min_by_key(|&s| (s.abs_diff(pixels), std::cmp::Reverse(s)))?;
    images.into_iter().find(|i| i.size == best && i.width > 0 && i.height > 0 && i.width <= 1024 && i.height <= 1024)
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

/// The picture at one pixel per logical pixel, straight RGBA (the SDK's
/// rule), up to what winit takes.
fn picture(i: &CursorImage) -> Look {
    let p = pw_viewer_sdk::cursor::picture(i, 256);
    Look::Picture { rgba: p.rgba, width: p.width, height: p.height, hotspot: p.hotspot }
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
    fn large_cursors_enlarge_pictures_and_draw_shapes_from_the_theme() {
        let picture = image(24, 24, 1.0, vec![255; 24 * 24 * 4]);
        let mut themed = Themed::default();
        // As the desktop likes: unchanged.
        assert_eq!(sized(&picture, None, 1.0, &mut themed), picture);
        // Twice the desktop's: the picture's scale halves (shown twice the size).
        let size = desktop_size() * 2.0;
        let Some(CursorKind::Image(big)) = sized(&picture, Some(size), 1.0, &mut themed).cursor else { panic!() };
        assert_eq!((big.width, big.scale), (24, 0.5));
        // Hidden stays hidden.
        let hidden = Cursor { cursor: Some(CursorKind::Shape(CursorShape::None as i32)) };
        assert_eq!(sized(&hidden, Some(48.0), 1.0, &mut themed), hidden);
        // A shape, where a theme is installed: a picture standing for 48 logical pixels.
        if std::path::Path::new("/usr/share/icons/Adwaita/cursors/default").exists() {
            let text = Cursor { cursor: Some(CursorKind::Shape(CursorShape::Default as i32)) };
            let Some(CursorKind::Image(i)) = sized(&text, Some(48.0), 2.0, &mut themed).cursor else {
                return println!("cursor: no default cursor in the theme here: shapes unchecked");
            };
            let logical = f64::from(i.width) / i.scale;
            assert!((40.0..=56.0).contains(&logical) && i.scale >= 1.0, "{} px at {}: {logical}", i.width, i.scale);
            assert!(i.pixels.len() == (i.width * i.height * 4) as usize && i.hotspot_x < i.width);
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
}
