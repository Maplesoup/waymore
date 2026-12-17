//! NV12 (a plane of luma, then one of interleaved Cb and Cr at half the
//! resolution both ways) to packed BGRX, by BT.601's matrix at limited
//! range: the matrix FFmpeg's converter uses by default, so a lossy window
//! looks the same on every viewer.

/// A decoded NV12 picture in memory: rows of `pitch` bytes, its chroma
/// plane starting `chroma_offset` bytes in.
pub struct Nv12<'a> {
    pub data: &'a [u8],
    pub pitch: usize,
    pub chroma_offset: usize,
}

/// Converts the top-left `width` by `height` of `picture` into `out`
/// (resized to `width * height * 4`), X as 0xff. False if the picture is
/// smaller than that.
pub fn to_bgrx(picture: &Nv12<'_>, width: usize, height: usize, out: &mut Vec<u8>) -> bool {
    let Nv12 { data, pitch, chroma_offset } = *picture;
    let chroma_rows = height.div_ceil(2);
    let needed_luma = (height.saturating_sub(1)) * pitch + width;
    let needed_chroma = chroma_offset + chroma_rows.saturating_sub(1) * pitch + width.div_ceil(2) * 2;
    if width == 0 || height == 0 || pitch < width || data.len() < needed_luma || data.len() < needed_chroma || chroma_offset < needed_luma {
        return false;
    }
    out.resize(width * height * 4, 0);
    for (y, row) in out.chunks_exact_mut(width * 4).enumerate() {
        let luma = &data[y * pitch..][..width];
        let chroma = &data[chroma_offset + (y / 2) * pitch..][..width.div_ceil(2) * 2];
        for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let c = i32::from(luma[x]) - 16;
            let d = i32::from(chroma[x / 2 * 2]) - 128;
            let e = i32::from(chroma[x / 2 * 2 + 1]) - 128;
            let clamp = |v: i32| ((v + 128) >> 8).clamp(0, 255) as u8;
            px[0] = clamp(298 * c + 516 * d);
            px[1] = clamp(298 * c - 100 * d - 208 * e);
            px[2] = clamp(298 * c + 409 * e);
            px[3] = 0xff;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// BT.601 limited range's codes for a colour.
    fn yuv(r: f64, g: f64, b: f64) -> (u8, u8, u8) {
        let y = 16.0 + (65.481 * r + 128.553 * g + 24.966 * b) / 255.0;
        let u = 128.0 + (-37.797 * r - 74.203 * g + 112.0 * b) / 255.0;
        let v = 128.0 + (112.0 * r - 93.786 * g - 18.214 * b) / 255.0;
        (y.round() as u8, u.round() as u8, v.round() as u8)
    }

    #[test]
    fn colours_come_back_within_a_step_and_odd_sizes_and_padding_are_cropped() {
        let colours =
            [(255.0, 0.0, 0.0), (0.0, 255.0, 0.0), (0.0, 0.0, 255.0), (255.0, 255.0, 255.0), (0.0, 0.0, 0.0), (128.0, 64.0, 32.0)];
        for &(r, g, b) in &colours {
            let (y, u, v) = yuv(r, g, b);
            // 5 by 3, in a padded buffer: pitch 8, chroma after 4 rows.
            let (pitch, rows) = (8, 4);
            let mut data = vec![y; pitch * rows];
            data.extend(std::iter::repeat_n([u, v], pitch / 2 * rows / 2).flatten());
            let mut out = Vec::new();
            assert!(to_bgrx(&Nv12 { data: &data, pitch, chroma_offset: pitch * rows }, 5, 3, &mut out));
            assert_eq!(out.len(), 5 * 3 * 4);
            for px in out.as_chunks::<4>().0 {
                let near = |got: u8, want: f64| (f64::from(got) - want).abs() <= 2.0;
                assert!(near(px[2], r) && near(px[1], g) && near(px[0], b), "{:?} for {r},{g},{b}", px);
                assert_eq!(px[3], 0xff);
            }
        }
    }

    #[test]
    fn a_picture_too_small_is_refused() {
        let data = vec![0u8; 16];
        let mut out = Vec::new();
        assert!(!to_bgrx(&Nv12 { data: &data, pitch: 4, chroma_offset: 8 }, 4, 4, &mut out));
        assert!(!to_bgrx(&Nv12 { data: &data, pitch: 2, chroma_offset: 8 }, 4, 1, &mut out), "rows narrower than the picture");
    }
}
