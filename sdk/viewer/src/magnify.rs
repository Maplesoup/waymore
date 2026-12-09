//! The magnifier (decision 18): the settings record's `magnifier` zooms a
//! viewer's screen, following the pointer, the text caret and the
//! accessibility focus, whichever moved last. Pure: a presenter that is the
//! screen (desktop mode, a bare-metal shell) keeps a [`Magnifier`], feeds it
//! what moved, and paints and maps input through its [`View`].
//!
//! - The pointer is followed proportionally (GNOME's default): the view
//!   sits so the point under the pointer is the point the pointer would be
//!   over unzoomed, so the whole screen is reached by moving across it, and
//!   nothing jumps while the pointer moves.
//! - The caret and focus are pushed into view: the view moves only when
//!   they'd leave it, then far enough to keep [`MARGIN`] of the view around
//!   them; something larger than the view shows from its top-left corner.
//! - Zoomed text stays sharp where it can (decision 24): the presenter asks
//!   windows for [`sharp_scale`], the desktop's scale times the zoom, within
//!   the protocol's scales and [`MAX_SHARP_PIXELS`]. Only the driving
//!   viewer's scale reaches apps; others zoom the pictures they get.
//!
//! All in the screen's logical pixels.

use pw_proto::common::Rect;

/// The most a screen is magnified: the setting is clamped to it.
pub const MAX_ZOOM: f64 = 16.0;

/// The part of the view kept around a caret or focus pushed into it, on
/// the side it was pushed from.
pub const MARGIN: f64 = 0.1;

/// The most picture pixels a window is asked to draw for sharpness: past
/// it the app draws, and the session keeps, more than zoomed text gains
/// (16 Mpx, 64 MB a picture). Windows bigger than this at the desktop's
/// own scale are asked for that.
pub const MAX_SHARP_PIXELS: f64 = 16_777_216.0;

/// What a screen shows: the screen from `(x, y)`, magnified `zoom` times.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct View {
    pub x: f64,
    pub y: f64,
    pub zoom: f64,
}

impl View {
    /// The whole screen, unmagnified.
    pub const WHOLE: View = View { x: 0.0, y: 0.0, zoom: 1.0 };

    /// Where a point of the screen is shown.
    pub fn shown(&self, x: f64, y: f64) -> (f64, f64) {
        ((x - self.x) * self.zoom, (y - self.y) * self.zoom)
    }

    /// The point of the screen shown at `(x, y)`: where input there goes.
    pub fn unshown(&self, x: f64, y: f64) -> (f64, f64) {
        (self.x + x / self.zoom, self.y + y / self.zoom)
    }

    /// Where a rectangle of the screen is shown.
    pub fn shown_rect(&self, r: Rect) -> Rect {
        let (x, y) = self.shown(r.x, r.y);
        Rect { x, y, width: r.width * self.zoom, height: r.height * self.zoom }
    }
}

/// The zoom a `magnifier` setting means: 0 to 1 (and nonsense) are off.
pub fn zoom(setting: f64) -> f64 {
    if setting.is_finite() && setting > 1.0 { setting.min(MAX_ZOOM) } else { 1.0 }
}

/// The scale to ask a window of `size` logical pixels to draw at, shown
/// at `desk` buffer pixels per logical pixel magnified `zoom` times: never
/// less than `desk`, at most the protocol's largest, and at most
/// [`MAX_SHARP_PIXELS`] unless `desk` alone is more.
pub fn sharp_scale(desk: f64, zoom: f64, (width, height): (u32, u32)) -> f64 {
    let area = f64::from(width.max(1)) * f64::from(height.max(1));
    let budget = (MAX_SHARP_PIXELS / area).sqrt();
    let top = *pw_proto::vp::SCALES.end();
    (desk * zoom).min(budget).min(top).max(desk)
}

/// The magnifier's state: one view of one screen.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Magnifier {
    view: View,
    screen: (f64, f64),
}

impl Default for Magnifier {
    fn default() -> Self {
        Magnifier { view: View::WHOLE, screen: (1.0, 1.0) }
    }
}

impl Magnifier {
    pub fn view(&self) -> View {
        self.view
    }

    pub fn magnifying(&self) -> bool {
        self.view.zoom > 1.0
    }

    /// The setting, or the screen's size, changed: the view keeps its
    /// centre where it can. Whether the view changed.
    pub fn set(&mut self, setting: f64, (width, height): (f64, f64)) -> bool {
        let before = self.view;
        let (cx, cy) = self.view.unshown(self.screen.0 / 2.0, self.screen.1 / 2.0);
        self.screen = (width.max(1.0), height.max(1.0));
        let zoom = zoom(setting);
        self.view = View { x: cx - self.screen.0 / zoom / 2.0, y: cy - self.screen.1 / zoom / 2.0, zoom };
        self.clamp();
        self.view != before
    }

    /// The pointer is at `(x, y)` on the screen as shown: the view follows
    /// it proportionally. Whether the view changed.
    pub fn pointer(&mut self, x: f64, y: f64) -> bool {
        let before = self.view;
        let z = self.view.zoom;
        let (x, y) = (x.clamp(0.0, self.screen.0), y.clamp(0.0, self.screen.1));
        self.view.x = x * (1.0 - 1.0 / z);
        self.view.y = y * (1.0 - 1.0 / z);
        self.clamp();
        self.view != before
    }

    /// A caret or focused element at `r` (screen pixels): pushed into view.
    /// Whether the view changed.
    pub fn show(&mut self, r: Rect) -> bool {
        let before = self.view;
        let (vw, vh) = (self.screen.0 / self.view.zoom, self.screen.1 / self.view.zoom);
        self.view.x = push(self.view.x, vw, r.x, r.x + r.width.max(0.0));
        self.view.y = push(self.view.y, vh, r.y, r.y + r.height.max(0.0));
        self.clamp();
        self.view != before
    }

    /// Keeps the view on the screen.
    fn clamp(&mut self) {
        let z = self.view.zoom;
        let fix = |v: f64, extent: f64| if v.is_finite() { v.clamp(0.0, extent - extent / z) } else { 0.0 };
        self.view.x = fix(self.view.x, self.screen.0);
        self.view.y = fix(self.view.y, self.screen.1);
    }
}

/// One axis of [`Magnifier::show`]: the view from `at`, `extent` long,
/// moved as little as keeps `lo..hi` in it with a margin.
fn push(at: f64, extent: f64, lo: f64, hi: f64) -> f64 {
    let margin = extent * MARGIN;
    // Too big for the view (shown from its start), or off its start.
    if hi - lo + 2.0 * margin > extent || lo < at {
        lo - margin
    } else if hi > at + extent {
        hi + margin - extent
    } else {
        at
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const SCREEN: (f64, f64) = (1920.0, 1080.0);

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect { x, y, width, height }
    }

    #[test]
    fn off_unless_more_than_one_and_at_most_the_most() {
        for s in [0.0, 0.5, 1.0, -3.0, f64::NAN, f64::INFINITY] {
            assert_eq!(zoom(s), 1.0, "{s}");
        }
        assert_eq!(zoom(2.5), 2.5);
        assert_eq!(zoom(100.0), MAX_ZOOM);
        let mut m = Magnifier::default();
        assert!(!m.set(1.0, SCREEN), "off is the whole screen still");
        assert_eq!(m.view(), View::WHOLE);
        assert!(m.set(2.0, SCREEN) && m.magnifying());
        // Zoomed about the centre.
        assert_eq!(m.view(), View { x: 480.0, y: 270.0, zoom: 2.0 });
    }

    #[test]
    fn a_caret_typing_off_the_edge_moves_the_view_once_then_not_for_a_while() {
        let mut m = Magnifier::default();
        m.set(4.0, SCREEN);
        // The view is 480 x 270; a caret inside it moves nothing.
        let v = m.view();
        assert!(!m.show(rect(v.x + 100.0, v.y + 100.0, 2.0, 16.0)));
        // Off the right: pushed in with a 48-pixel margin.
        assert!(m.show(rect(v.x + 490.0, v.y + 100.0, 2.0, 16.0)));
        assert_eq!(m.view().x, v.x + 490.0 + 2.0 + 48.0 - 480.0);
        // The next characters stay inside the margin's room.
        let after = m.view();
        for i in 1..=5 {
            assert!(!m.show(rect(v.x + 490.0 + 8.0 * f64::from(i), v.y + 100.0, 2.0, 16.0)), "character {i}");
        }
        assert_eq!(m.view(), after);
        // Something bigger than the view shows from its top-left corner.
        m.show(rect(100.0, 200.0, 900.0, 40.0));
        assert_eq!(m.view().x, 100.0 - 48.0);
    }

    #[test]
    fn sharp_scales_stay_within_the_protocol_and_the_budget() {
        assert_eq!(sharp_scale(1.0, 2.0, (800, 600)), 2.0);
        assert_eq!(sharp_scale(2.0, 8.0, (100, 100)), 8.0, "the protocol's most");
        // 1920 x 1080 at 4 is 33 Mpx: held to 16.
        let s = sharp_scale(2.0, 2.0, (1920, 1080));
        assert!((1920.0 * s) * (1080.0 * s) <= MAX_SHARP_PIXELS + 1.0 && s > 2.0, "{s}");
        // Never below the desktop's own.
        assert_eq!(sharp_scale(2.0, 4.0, (8000, 8000)), 2.0);
        assert_eq!(sharp_scale(1.5, 1.0, (800, 600)), 1.5, "unmagnified: the desktop's");
    }

    proptest! {
        /// Wherever the pointer is, the view stays on the screen and the
        /// point under the pointer is the one it would be over unzoomed.
        #[test]
        fn the_pointer_is_over_where_it_would_be(zoom in 1.0f64..16.0, x in 0.0f64..1920.0, y in 0.0f64..1080.0) {
            let mut m = Magnifier::default();
            m.set(zoom, SCREEN);
            m.pointer(x, y);
            let v = m.view();
            let (ux, uy) = v.unshown(x, y);
            prop_assert!((ux - x).abs() < 1e-6 && (uy - y).abs() < 1e-6, "{v:?}: {ux} {uy}");
            prop_assert!(v.x >= 0.0 && v.y >= 0.0 && v.x + SCREEN.0 / v.zoom <= SCREEN.0 + 1e-6 && v.y + SCREEN.1 / v.zoom <= SCREEN.1 + 1e-6);
        }

        /// A caret on the screen and smaller than the view is in view after
        /// it's shown, and the view stays on the screen.
        #[test]
        fn a_caret_shown_is_in_view(zoom in 1.0f64..16.0, px in 0.0f64..1920.0, py in 0.0f64..1080.0,
                                     x in 0.0f64..1900.0, y in 0.0f64..1050.0, w in 0.0f64..20.0, h in 0.0f64..30.0) {
            let mut m = Magnifier::default();
            m.set(zoom, SCREEN);
            m.pointer(px, py);
            let r = rect(x, y, w.min(SCREEN.0 - x), h.min(SCREEN.1 - y));
            m.show(r);
            let v = m.view();
            let (vw, vh) = (SCREEN.0 / v.zoom, SCREEN.1 / v.zoom);
            if r.width <= vw * (1.0 - 2.0 * MARGIN) && r.height <= vh * (1.0 - 2.0 * MARGIN) {
                prop_assert!(r.x >= v.x - 1e-6 && r.x + r.width <= v.x + vw + 1e-6, "{r:?} {v:?}");
                prop_assert!(r.y >= v.y - 1e-6 && r.y + r.height <= v.y + vh + 1e-6, "{r:?} {v:?}");
            }
            prop_assert!(v.x >= 0.0 && v.y >= 0.0 && v.x + vw <= SCREEN.0 + 1e-6 && v.y + vh <= SCREEN.1 + 1e-6);
        }
    }
}
