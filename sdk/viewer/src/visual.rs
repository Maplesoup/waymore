//! Visual aids (decision 18), the viewer SDK's part: the settings record's
//! colour filter as a transform presenters apply to pixels as they paint.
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
//! XRGB8888's layout); the top byte is cleared. Fixed point, no allocation.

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
    fn daltonization_moves_what_protanopes_lose_into_what_they_see() {
        let f = Filter::new(ColorFilter::Protanopia).unwrap();
        // Pure red and pure green look alike to a protanope; corrected,
        // they differ in blue, which they see.
        let (red, green) = (f.pixel(0x00ff_0000), f.pixel(0x0000_ff00));
        assert!((red & 0xff) > 60 && (green & 0xff) < 10, "red {red:06x}, green {green:06x}");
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
