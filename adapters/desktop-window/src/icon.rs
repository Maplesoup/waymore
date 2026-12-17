//! Windows' icons (draft 45) for the desktop: the app's picture nearest the
//! size the desktop shows, in winit's form (straight RGBA).

use pw_proto::common::{Icon, IconImage};

/// The picture to show at `side` pixels: the smallest at least that big,
/// else the biggest (none if the icon has no pictures).
pub(crate) fn nearest(icon: &Icon, side: f64) -> Option<&IconImage> {
    let size = |i: &&IconImage| i.width.min(i.height);
    let big_enough = icon.images.iter().filter(|i| f64::from(size(i)) >= side).min_by_key(size);
    big_enough.or_else(|| icon.images.iter().max_by_key(size))
}

/// Premultiplied BGRA (the protocol's) as straight RGBA (winit's).
pub(crate) fn rgba(image: &IconImage) -> Vec<u8> {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| {
            let a = p[3];
            let straight = |c: u8| if a == 0 { 0 } else { ((u32::from(c) * 255 + u32::from(a) / 2) / u32::from(a)).min(255) as u8 };
            [straight(p[2]), straight(p[1]), straight(p[0]), a]
        })
        .collect()
}

/// The picture as winit's icon, if winit takes it.
pub(crate) fn to_winit(image: &IconImage) -> Option<winit::window::Icon> {
    winit::window::Icon::from_rgba(rgba(image), image.width, image.height).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn square(side: u32) -> IconImage {
        IconImage { width: side, height: side, pixels: vec![0; (side * side * 4) as usize].into() }
    }

    #[test]
    fn the_picture_shown_is_the_smallest_big_enough_else_the_biggest() {
        let icon = Icon { images: vec![square(48), square(16), square(32)] };
        let side = |s| nearest(&icon, s).map(|i| i.width);
        assert_eq!((side(16.0), side(20.0), side(32.0), side(40.0), side(64.0)), (Some(16), Some(32), Some(32), Some(48), Some(48)));
        assert_eq!(nearest(&Icon::default(), 16.0), None);
    }

    #[test]
    fn premultiplied_bgra_becomes_straight_rgba() {
        let image = IconImage { width: 3, height: 1, pixels: vec![0x10, 0x20, 0x40, 0x80, 1, 2, 3, 0, 9, 8, 7, 0xff].into() };
        assert_eq!(rgba(&image), [0x80, 0x40, 0x20, 0x80, 0, 0, 0, 0, 7, 8, 9, 0xff]);
    }
}
