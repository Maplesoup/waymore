//! Visual aids (decision 18), the viewer SDK's part: the settings record's
//! colour filter as a transform presenters apply to pixels as they paint,
//! and how often visual alerts may flash.
//!
//! - Grayscale: Rec. 709 luma.
//! - Invert: each channel's complement.
//! - Protanopia, deuteranopia, tritanopia: daltonization (Fidaner et al.):
//!   the colour a viewer with that deficiency would lose is shifted into
//!   channels they see, `M = I + S·(I − Sim)` with Viénot-style simulation
//!   matrices in sRGB. Greys are left as they are. These are corrections
//!   for people with the deficiency, not simulations of it, and they are
//!   approximations.
//!
//! Pixels are 32-bit words with red in bits 16 to 23, green 8 to 15 and
//! blue 0 to 7 (BGRX bytes read little-endian, softbuffer's and
//! XRGB8888's layout); the top byte is cleared, except by
//! [`Filter::premultiplied`], for pictures with transparent parts, whose
//! top byte is alpha. Fixed point, no allocation.

use pw_proto::common::ColorFilter;

/// Fractional bits of the matrix.
const SHIFT: i32 = 12;
const ONE: f64 = (1 << SHIFT) as f64;

/// A colour filter, ready to apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Filter {
    /// Output channel (r, g, b) = row · (r, g, b) / 2^SHIFT + offset.
    m: [[i32; 3]; 3],
    offset: [i32; 3],
}

impl Filter {
    /// The filter for `filter`, or None for none.
    pub fn new(filter: ColorFilter) -> Option<Filter> {
        let identity = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let (m, offset) = match filter {
            ColorFilter::None => return None,
            ColorFilter::Grayscale => ([[0.2126, 0.7152, 0.0722]; 3], [0; 3]),
            ColorFilter::Invert => ([[-1.0, 0.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, -1.0]], [255; 3]),
            ColorFilter::Protanopia => (daltonize([[0.567, 0.433, 0.0], [0.558, 0.442, 0.0], [0.0, 0.242, 0.758]], identity), [0; 3]),
            ColorFilter::Deuteranopia => (daltonize([[0.625, 0.375, 0.0], [0.7, 0.3, 0.0], [0.0, 0.3, 0.7]], identity), [0; 3]),
            ColorFilter::Tritanopia => (daltonize([[0.95, 0.05, 0.0], [0.0, 0.433, 0.567], [0.0, 0.475, 0.525]], identity), [0; 3]),
        };
        Some(Filter { m: m.map(|row| row.map(|v| (v * ONE).round() as i32)), offset })
    }

    /// The filter for a settings value as the schema numbers it (unknown
    /// numbers: none).
    pub fn from_setting(value: i32) -> Option<Filter> {
        ColorFilter::try_from(value).ok().and_then(Filter::new)
    }

    /// One pixel.
    pub fn pixel(&self, p: u32) -> u32 {
        let c = [((p >> 16) & 0xff) as i32, ((p >> 8) & 0xff) as i32, (p & 0xff) as i32];
        let out = |i: usize| {
            let [a, b, d] = self.m[i];
            ((a * c[0] + b * c[1] + d * c[2] + (1 << (SHIFT - 1))) >> SHIFT) + self.offset[i]
        };
        let [r, g, b] = [out(0), out(1), out(2)].map(|v| v.clamp(0, 255) as u32);
        (r << 16) | (g << 8) | b
    }

    /// Every pixel of `row`, in place.
    pub fn apply(&self, row: &mut [u32]) {
        for p in row {
            *p = self.pixel(*p);
        }
    }

    /// One premultiplied pixel, alpha in the top byte: the filter applied
    /// to its colour as seen (unpremultiplied), then premultiplied again,
    /// its alpha kept, so a transparent part stays as transparent (an
    /// inverted clear corner stays clear, not white).
    pub fn premultiplied(&self, p: u32) -> u32 {
        let a = p >> 24;
        match a {
            0 => 0,
            255 => self.pixel(p) | 0xff00_0000,
            _ => {
                let straight = |shift: u32| ((((p >> shift) & 0xff) * 255 + a / 2) / a).min(255);
                let f = self.pixel((straight(16) << 16) | (straight(8) << 8) | straight(0));
                let pre = |shift: u32| (((f >> shift) & 0xff) * a + 127) / 255;
                (a << 24) | (pre(16) << 16) | (pre(8) << 8) | pre(0)
            }
        }
    }

    /// Every premultiplied pixel of `row`, in place ([`Filter::premultiplied`]).
    pub fn apply_premultiplied(&self, row: &mut [u32]) {
        for p in row {
            *p = self.premultiplied(*p);
        }
    }

    /// This filter, then inverted (within one step of rounding per
    /// channel: inverting a clamped channel is clamping the inverted one).
    pub fn inverted(self) -> Filter {
        Filter { m: self.m.map(|row| row.map(|v| -v)), offset: self.offset.map(|o| 255 - o) }
    }
}

/// The sizes cursors are shown at, logical pixels (the protocol's pictures
/// go to 256 pixels a side).
pub const CURSOR_SIZES: std::ops::RangeInclusive<f64> = 8.0..=256.0;

/// Large cursors (decision 18): the size to show cursors at, in logical
/// pixels, from the settings' `cursor_size` (0: the desktop's own), a
/// magnifier's zoom (a magnified screen's cursor is magnified with it)
/// and the desktop's own size. None: the desktop's own size, unmagnified,
/// which the desktop draws as it likes.
pub fn cursor_size(setting: f64, zoom: f64, desktop: f64) -> Option<f64> {
    let zoom = if zoom.is_finite() && zoom > 1.0 { zoom } else { 1.0 };
    let base = if setting.is_finite() && setting > 0.0 { setting } else { desktop };
    let size = (base * zoom).clamp(*CURSOR_SIZES.start(), *CURSOR_SIZES.end());
    (base != desktop || zoom != 1.0).then_some(size)
}

/// What a visual alert's flash paints through (draft 36): the colour
/// filter in use, if any, then inverted.
pub fn flashed(filter: Option<Filter>) -> Filter {
    let invert = Filter::new(ColorFilter::Invert).expect("a filter");
    filter.map_or(invert, Filter::inverted)
}

/// How long a visual alert's flash lasts (draft 36).
pub const FLASH_MS: u64 = 100;
/// The least time from one flash's start to the next: three flashes a
/// second at most, WCAG 2.3.1's general flash threshold, whatever the
/// window's size.
pub const FLASH_GAP_MS: u64 = 334;

/// When visual alerts may flash: bells that come faster than
/// [`FLASH_GAP_MS`] flash once.
#[derive(Clone, Copy, Debug, Default)]
pub struct Flashes {
    last_ms: Option<u64>,
}

impl Flashes {
    /// A bell at `now_ms` (any monotonic clock): whether it flashes.
    pub fn flash(&mut self, now_ms: u64) -> bool {
        if self.last_ms.is_some_and(|last| now_ms.saturating_sub(last) < FLASH_GAP_MS) {
            return false;
        }
        self.last_ms = Some(now_ms);
        true
    }
}

/// `I + S·(I − Sim)`: the error a deficiency loses, shifted into the
/// channels it keeps.
fn daltonize(sim: [[f64; 3]; 3], identity: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    const S: [[f64; 3]; 3] = [[0.0, 0.0, 0.0], [0.7, 1.0, 0.0], [0.7, 0.0, 1.0]];
    let lost: [[f64; 3]; 3] = std::array::from_fn(|i| std::array::from_fn(|j| identity[i][j] - sim[i][j]));
    std::array::from_fn(|i| std::array::from_fn(|j| identity[i][j] + (0..3).map(|k| S[i][k] * lost[k][j]).sum::<f64>()))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const ALL: [ColorFilter; 5] =
        [ColorFilter::Grayscale, ColorFilter::Invert, ColorFilter::Protanopia, ColorFilter::Deuteranopia, ColorFilter::Tritanopia];

    #[test]
    fn grayscale_and_invert() {
        let gray = Filter::new(ColorFilter::Grayscale).unwrap();
        assert_eq!(gray.pixel(0x00ff_0000), 0x0036_3636, "red's luma: 0.2126 × 255 = 54");
        assert_eq!(gray.pixel(0xffff_ffff), 0x00ff_ffff, "white stays, the top byte cleared");
        let invert = Filter::new(ColorFilter::Invert).unwrap();
        assert_eq!(invert.pixel(0x0010_2030), 0x00ef_dfcf);
        assert!(Filter::new(ColorFilter::None).is_none());
        assert!(Filter::from_setting(99).is_none());
        let mut row = [0x0010_2030, 0x00ff_ffff];
        invert.apply(&mut row);
        assert_eq!(row, [0x00ef_dfcf, 0]);
    }

    #[test]
    fn premultiplied_pixels_keep_their_alpha() {
        let invert = Filter::new(ColorFilter::Invert).unwrap();
        assert_eq!(invert.premultiplied(0), 0, "clear stays clear, not white");
        assert_eq!(invert.premultiplied(0xff10_2030), 0xffef_dfcf, "opaque: as an opaque pixel, alpha kept");
        // Half-transparent black: inverted, half-transparent white.
        assert_eq!(invert.premultiplied(0x8000_0000), 0x8080_8080);
        let mut row = [0x8000_0000, 0];
        invert.apply_premultiplied(&mut row);
        assert_eq!(row, [0x8080_8080, 0]);
    }

    proptest! {
        /// Whatever the filter and pixel, the result is a premultiplied
        /// pixel (no channel over its alpha) with the same alpha.
        #[test]
        fn filtered_premultiplied_pixels_stay_premultiplied(f in 0usize..5, a in 0u32..=255, c in any::<[u8; 3]>()) {
            let f = Filter::new(ALL[f]).unwrap();
            let channel = |v: u8| u32::from(v) * a / 255;
            let p = (a << 24) | (channel(c[0]) << 16) | (channel(c[1]) << 8) | channel(c[2]);
            let out = f.premultiplied(p);
            prop_assert_eq!(out >> 24, a);
            for shift in [16, 8, 0] {
                prop_assert!((out >> shift) & 0xff <= a, "{:08x} -> {:08x}", p, out);
            }
        }
    }

    #[test]
    fn daltonization_moves_what_protanopes_lose_into_what_they_see() {
        let f = Filter::new(ColorFilter::Protanopia).unwrap();
        // Pure red and pure green look alike to a protanope; corrected,
        // they differ in blue, which they see.
        let (red, green) = (f.pixel(0x00ff_0000), f.pixel(0x0000_ff00));
        assert!((red & 0xff) > 60 && (green & 0xff) < 10, "red {red:06x}, green {green:06x}");
    }

    #[test]
    fn cursors_are_the_desktops_unless_set_or_magnified() {
        assert_eq!(cursor_size(0.0, 1.0, 24.0), None, "the desktop's");
        assert_eq!(cursor_size(24.0, 1.0, 24.0), None, "the desktop's size anyway");
        assert_eq!(cursor_size(48.0, 1.0, 24.0), Some(48.0));
        assert_eq!(cursor_size(0.0, 2.0, 32.0), Some(64.0), "magnified with the screen");
        assert_eq!(cursor_size(48.0, 3.0, 24.0), Some(144.0));
        assert_eq!(cursor_size(200.0, 4.0, 24.0), Some(256.0), "at most the protocol's");
        assert_eq!(cursor_size(f64::NAN, 1.0, 24.0), None);
    }

    #[test]
    fn a_flash_inverts_whatever_filter_is_in_use() {
        let invert = Filter::new(ColorFilter::Invert).unwrap();
        assert_eq!(flashed(None), invert);
        for f in ALL {
            let f = Filter::new(f).unwrap();
            for p in (0..0x0100_0000u32).step_by(997) {
                let (a, b) = (flashed(Some(f)).pixel(p), invert.pixel(f.pixel(p)));
                for shift in [16, 8, 0] {
                    assert!(((a >> shift) & 0xff).abs_diff((b >> shift) & 0xff) <= 1, "{f:?} {p:06x}: {a:06x} {b:06x}");
                }
            }
        }
    }

    #[test]
    fn flashes_stay_under_three_a_second() {
        let mut f = Flashes::default();
        assert!(f.flash(1_000));
        assert!(!f.flash(1_100) && !f.flash(1_333), "too soon");
        assert!(f.flash(1_334));
        // A stream of bells every 50 ms for two seconds: at most 3 a second.
        let mut f = Flashes::default();
        let flashed: Vec<u64> = (0..40).map(|i| i * 50).filter(|&t| f.flash(t)).collect();
        assert!(flashed.windows(4).all(|w| w[3] - w[0] >= 1_000), "{flashed:?}");
    }

    proptest! {
        /// Greys stay grey under every filter (inverted, under invert).
        #[test]
        fn greys_stay_grey(v in 0u32..256) {
            let grey = v << 16 | v << 8 | v;
            for f in ALL {
                let want = if f == ColorFilter::Invert { 255 - v } else { v };
                let got = Filter::new(f).unwrap().pixel(grey);
                for shift in [16, 8, 0] {
                    prop_assert!(((got >> shift) & 0xff).abs_diff(want) <= 1, "{f:?} of {grey:06x}: {got:06x}");
                }
            }
        }
    }
}
