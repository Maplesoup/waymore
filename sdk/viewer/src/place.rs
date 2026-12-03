//! Where a popup goes: its positioner (xdg-positioner's rules, AP's
//! `Positioner`) resolved against the space the viewer can show it in, for
//! viewers that place popups themselves (X11, the browser, bare metal; a
//! Wayland desktop's compositor places a viewer's xdg_popup itself and says
//! where). Pure: the answer goes to the host as `PopupPlaced`.
//!
//! As xdg-positioner: the anchor point is on the anchor rectangle's edge (or
//! centre), the popup extends from it in the gravity's direction, then the
//! offset applies. If it doesn't fit, each axis on its own is flipped (if
//! allowed and the flipped place fits), else slid (keeping its left or top
//! edge in view when it's larger than the space), else resized to the space.

use pw_proto::common::{Positioner, Rect};

const TOP: u32 = 1;
const BOTTOM: u32 = 2;
const LEFT: u32 = 4;
const RIGHT: u32 = 8;
const SLIDE_X: u32 = 1;
const SLIDE_Y: u32 = 2;
const FLIP_X: u32 = 4;
const FLIP_Y: u32 = 8;
const RESIZE_X: u32 = 16;
const RESIZE_Y: u32 = 32;

/// One axis of the problem: the anchor rectangle's span, the popup's
/// length and offset, its edge and gravity on this axis (-1 start, 0
/// centre, 1 end), and the space it must fit, all in the parent's
/// coordinates.
struct Axis {
    anchor: (f64, f64),
    length: f64,
    offset: f64,
    edge: i8,
    gravity: i8,
    space: (f64, f64),
    flip: bool,
    slide: bool,
    resize: bool,
}

impl Axis {
    fn start(&self, edge: i8, gravity: i8) -> f64 {
        let point = match edge {
            -1 => self.anchor.0,
            1 => self.anchor.0 + self.anchor.1,
            _ => self.anchor.0 + self.anchor.1 / 2.0,
        };
        let start = match gravity {
            -1 => point - self.length,
            1 => point,
            _ => point - self.length / 2.0,
        };
        // A flipped popup's offset is mirrored too.
        start + if (edge, gravity) == (self.edge, self.gravity) { self.offset } else { -self.offset }
    }

    fn fits(&self, start: f64, length: f64) -> bool {
        start >= self.space.0 && start + length <= self.space.0 + self.space.1
    }

    /// The popup's start and length on this axis.
    fn solve(&self) -> (f64, f64) {
        let start = self.start(self.edge, self.gravity);
        if self.fits(start, self.length) {
            return (start, self.length);
        }
        if self.flip {
            let flipped = self.start(-self.edge, -self.gravity);
            if self.fits(flipped, self.length) {
                return (flipped, self.length);
            }
        }
        let (lo, hi) = (self.space.0, self.space.0 + self.space.1);
        if self.slide {
            // Past the end: back to it; then past the start (too long): to the start.
            let slid = start.min(hi - self.length).max(lo);
            if self.fits(slid, self.length) || !self.resize {
                return (slid, self.length);
            }
            return (slid, (hi - slid).max(1.0));
        }
        if self.resize {
            let (s, e) = (start.max(lo), (start + self.length).min(hi));
            if e - s >= 1.0 {
                return (s, e - s);
            }
        }
        (start, self.length)
    }
}

fn sides(bits: u32, start: u32, end: u32) -> i8 {
    match (bits & start != 0, bits & end != 0) {
        (true, false) => -1,
        (false, true) => 1,
        _ => 0,
    }
}

/// Where the popup goes, in its parent's logical pixels (what `PopupPlaced`
/// says). `space`: where it may be shown, in the same coordinates: the
/// screen's work area less the parent's position, or the parent's own
/// rectangle (0, 0, width, height) for a viewer that draws popups inside
/// their parent.
pub fn place(p: &Positioner, space: Rect) -> Rect {
    let anchor = p.anchor.unwrap_or_default();
    let axis = |anchor: (f64, f64), length, offset, start, end, space: (f64, f64), flip, slide, resize| Axis {
        anchor,
        length,
        offset,
        edge: sides(p.anchor_edge, start, end),
        gravity: sides(p.gravity, start, end),
        space,
        flip: p.adjust & flip != 0,
        slide: p.adjust & slide != 0,
        resize: p.adjust & resize != 0,
    };
    let x = axis((anchor.x, anchor.width), p.width, p.offset_x, LEFT, RIGHT, (space.x, space.width), FLIP_X, SLIDE_X, RESIZE_X);
    let y = axis((anchor.y, anchor.height), p.height, p.offset_y, TOP, BOTTOM, (space.y, space.height), FLIP_Y, SLIDE_Y, RESIZE_Y);
    let ((x, width), (y, height)) = (x.solve(), y.solve());
    Rect { x, y, width, height }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect { x, y, width, height }
    }

    /// A menu under a button at (100, 20), 80 x 30, in a 400 x 300 space.
    fn menu(adjust: u32) -> Positioner {
        Positioner {
            anchor: Some(rect(100.0, 20.0, 80.0, 30.0)),
            anchor_edge: BOTTOM | LEFT,
            gravity: BOTTOM | RIGHT,
            adjust,
            width: 150.0,
            height: 120.0,
            ..Default::default()
        }
    }

    #[test]
    fn a_menu_that_fits_goes_where_its_rules_say() {
        assert_eq!(place(&menu(0), rect(0.0, 0.0, 400.0, 300.0)), rect(100.0, 50.0, 150.0, 120.0));
        // Centred on the anchor's centre, with an offset.
        let p = Positioner { anchor_edge: 0, gravity: 0, offset_x: 5.0, offset_y: -5.0, ..menu(0) };
        assert_eq!(place(&p, rect(0.0, 0.0, 400.0, 300.0)), rect(140.0 - 75.0 + 5.0, 35.0 - 60.0 - 5.0, 150.0, 120.0));
    }

    #[test]
    fn near_the_bottom_it_flips_up_and_near_the_side_it_slides() {
        // A button near the bottom of a 200 x 200 space: flipped above it, slid left to fit.
        let low = Positioner { anchor: Some(rect(100.0, 130.0, 80.0, 30.0)), ..menu(FLIP_Y | SLIDE_X) };
        assert_eq!(place(&low, rect(0.0, 0.0, 200.0, 200.0)), rect(50.0, 10.0, 150.0, 120.0));
        let space = rect(0.0, 0.0, 200.0, 160.0);
        // Not allowed to flip: it slides up instead, over the button.
        assert_eq!(place(&menu(SLIDE_X | SLIDE_Y), space), rect(50.0, 40.0, 150.0, 120.0));
        // Only resizing: cut at the space's edges.
        assert_eq!(place(&menu(RESIZE_X | RESIZE_Y), space), rect(100.0, 50.0, 100.0, 110.0));
        // Nothing allowed: where its rules say, outside or not.
        assert_eq!(place(&menu(0), space), rect(100.0, 50.0, 150.0, 120.0));
    }

    #[test]
    fn a_flip_that_wouldnt_fit_either_isnt_taken() {
        // 100 tall: neither below (50..150) nor above (-80..20) fits; it slides.
        let got = place(&menu(FLIP_Y | SLIDE_Y), rect(0.0, 0.0, 400.0, 100.0));
        assert_eq!((got.y, got.height), (0.0, 120.0), "slid to the top, too tall to fit");
    }

    proptest! {
        /// Allowed to slide both ways, a popup no larger than the space ends inside it, unresized.
        #[test]
        fn sliding_keeps_a_popup_that_can_fit_inside(
            ax in -500.0..500.0f64, ay in -500.0..500.0f64, aw in 0.0..100.0f64, ah in 0.0..100.0f64,
            edge in 0u32..16, gravity in 0u32..16, w in 1.0..300.0f64, h in 1.0..300.0f64, flip in 0u32..4,
        ) {
            let p = Positioner {
                anchor: Some(rect(ax, ay, aw, ah)), anchor_edge: edge, gravity, adjust: SLIDE_X | SLIDE_Y | (flip << 2),
                width: w, height: h, ..Default::default()
            };
            let space = rect(-50.0, -20.0, 300.0, 300.0);
            let got = place(&p, space);
            prop_assert_eq!((got.width, got.height), (w, h));
            prop_assert!(got.x >= space.x && got.x + got.width <= space.x + space.width + 1e-9, "{:?}", got);
            prop_assert!(got.y >= space.y && got.y + got.height <= space.y + space.height + 1e-9, "{:?}", got);
        }

        /// Allowed to resize, a popup never ends up larger than its rules ask,
        /// and never smaller than a pixel.
        #[test]
        fn resizing_only_shrinks(
            ax in -500.0..500.0f64, ay in -500.0..500.0f64, w in 1.0..600.0f64, h in 1.0..600.0f64, adjust in 0u32..64,
        ) {
            let p = Positioner { anchor: Some(rect(ax, ay, 10.0, 10.0)), anchor_edge: BOTTOM, gravity: BOTTOM | RIGHT, adjust, width: w, height: h, ..Default::default() };
            let got = place(&p, rect(0.0, 0.0, 300.0, 300.0));
            prop_assert!(got.width <= w && got.height <= h && got.width >= 1.0 && got.height >= 1.0, "{:?}", got);
        }
    }
}
