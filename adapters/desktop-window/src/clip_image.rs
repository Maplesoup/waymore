//! Images between the session's clipboard (`image/png`) and Windows' (a
//! bitmap, read and written as a BMP file by clipboard-win): uncompressed
//! 24- and 32-bit BMPs, bottom-up or top-down, either way. A 32-bit
//! bitmap whose alpha is all zero (most programs leave it so) or all 255
//! is opaque, and goes as RGB.

/// The largest image converted (64 megapixels: 256 MiB as RGBA).
pub(crate) const MAX_PIXELS: usize = 64 << 20;

const FILE_HEADER: usize = 14;
const INFO_HEADER: usize = 40;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// A BMP file as PNG; None if it isn't one this reads.
pub(crate) fn bmp_to_png(bmp: &[u8]) -> Option<Vec<u8>> {
    if bmp.get(..2)? != b"BM" {
        return None;
    }
    let offset = u32_at(bmp, 10)? as usize;
    let info = FILE_HEADER;
    if u32_at(bmp, info)? < INFO_HEADER as u32 {
        return None;
    }
    let width = u32_at(bmp, info + 4)? as i32;
    let height = u32_at(bmp, info + 8)? as i32;
    let bits = u16_at(bmp, info + 14)?;
    let compression = u32_at(bmp, info + 16)?;
    // BI_RGB, or BI_BITFIELDS at 32 bits (taken as BGRA, as Windows' are).
    if !(compression == 0 || (compression == 3 && bits == 32)) || !(bits == 24 || bits == 32) || width <= 0 || height == 0 {
        return None;
    }
    let (w, h) = (width as usize, height.unsigned_abs() as usize);
    if w.checked_mul(h)? > MAX_PIXELS {
        return None;
    }
    let px = bits as usize / 8;
    let stride = (w * px).div_ceil(4) * 4;
    let pixels = bmp.get(offset..offset.checked_add(stride.checked_mul(h)?)?)?;
    let row = |y: usize| {
        // Bottom-up unless the height is negative.
        let from = if height > 0 { h - 1 - y } else { y };
        &pixels[from * stride..][..w * px]
    };
    let alpha_all = |a: u8| (0..h).all(|y| row(y).as_chunks::<4>().0.iter().all(|p| p[3] == a));
    let opaque = bits == 24 || alpha_all(0) || alpha_all(255);
    let channels = if opaque { 3 } else { 4 };
    let mut rgba = Vec::with_capacity(w * h * channels);
    for y in 0..h {
        for p in row(y).chunks_exact(px) {
            rgba.extend_from_slice(&[p[2], p[1], p[0]]);
            if !opaque {
                rgba.push(p[3]);
            }
        }
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w as u32, h as u32);
    encoder.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().ok()?.write_image_data(&rgba).ok()?;
    Some(out)
}

/// A PNG as a 32-bit bottom-up BMP file (its alpha kept in the fourth
/// byte); None if it isn't one, or is too large.
pub(crate) fn png_to_bmp(data: &[u8]) -> Option<Vec<u8>> {
    let limits = png::Limits { bytes: MAX_PIXELS * 4 };
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(data), limits);
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let frame = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (frame.width as usize, frame.height as usize);
    if w == 0 || h == 0 || w.checked_mul(h)? > MAX_PIXELS || frame.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let channels = match frame.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => return None, // EXPAND makes it RGB(A)
    };
    let image = (w * h * 4) as u32;
    let mut out = Vec::with_capacity(FILE_HEADER + INFO_HEADER + image as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((FILE_HEADER + INFO_HEADER) as u32 + image).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&((FILE_HEADER + INFO_HEADER) as u32).to_le_bytes());
    out.extend_from_slice(&(INFO_HEADER as u32).to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&image.to_le_bytes());
    out.extend_from_slice(&[0; 16]); // resolution, colours used and important
    let line = &buf[..frame.buffer_size()];
    for y in (0..h).rev() {
        for p in line[y * w * channels..][..w * channels].chunks_exact(channels) {
            let (r, g, b, a) = match *p {
                [v] => (v, v, v, 255),
                [v, a] => (v, v, v, a),
                [r, g, b] => (r, g, b, 255),
                [r, g, b, a] => (r, g, b, a),
                _ => unreachable!(),
            };
            out.extend_from_slice(&[b, g, r, a]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(png: &[u8]) -> (u32, u32, png::ColorType, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        buf.truncate(info.buffer_size());
        (info.width, info.height, info.color_type, buf)
    }

    /// A 3 by 2 RGBA image: red, green, blue over half-transparent white,
    /// black, grey.
    const RGBA: [u8; 24] = [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 128, 0, 0, 0, 255, 128, 128, 128, 255];

    fn png_of(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        e.write_header().unwrap().write_image_data(rgba).unwrap();
        out
    }

    #[test]
    fn a_png_round_trips_through_a_bmp() {
        let bmp = png_to_bmp(&png_of(&RGBA, 3, 2)).unwrap();
        assert_eq!(&bmp[..2], b"BM");
        assert_eq!(bmp.len(), 14 + 40 + 3 * 2 * 4);
        // Bottom-up: the file's first row is the image's last (white first).
        assert_eq!(&bmp[54..58], &[255, 255, 255, 128]);
        let (w, h, colour, pixels) = decode(&bmp_to_png(&bmp).unwrap());
        assert_eq!((w, h, colour), (3, 2, png::ColorType::Rgba));
        assert_eq!(pixels, RGBA);
    }

    #[test]
    fn windows_bitmaps_without_alpha_are_opaque_and_rows_are_padded() {
        // What Windows gives: 32-bit, alpha all zero; and a 24-bit one,
        // 3 pixels wide (9 bytes a row, padded to 12), top-down.
        let mut bmp32 = png_to_bmp(&png_of(&RGBA, 3, 2)).unwrap();
        for p in bmp32[54..].as_chunks_mut::<4>().0 {
            p[3] = 0;
        }
        let (_, _, colour, pixels) = decode(&bmp_to_png(&bmp32).unwrap());
        assert_eq!(colour, png::ColorType::Rgb);
        assert_eq!(&pixels[..6], &[255, 0, 0, 0, 255, 0]);
        for p in bmp32[54..].as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
        assert_eq!(decode(&bmp_to_png(&bmp32).unwrap()).2, png::ColorType::Rgb);
        let mut bmp24 = bmp32[..54].to_vec();
        bmp24[2..6].copy_from_slice(&(54u32 + 24).to_le_bytes());
        bmp24[22..26].copy_from_slice(&(-2i32).to_le_bytes());
        bmp24[28..30].copy_from_slice(&24u16.to_le_bytes());
        bmp24.extend_from_slice(&[0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0]);
        bmp24.extend_from_slice(&[255, 255, 255, 0, 0, 0, 128, 128, 128, 0, 0, 0]);
        let (w, h, colour, pixels) = decode(&bmp_to_png(&bmp24).unwrap());
        assert_eq!((w, h, colour), (3, 2, png::ColorType::Rgb));
        assert_eq!(pixels, [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 128, 128, 128]);
    }

    #[test]
    fn what_isnt_an_image_is_refused() {
        assert!(bmp_to_png(b"BM").is_none());
        assert!(bmp_to_png(b"not a bitmap at all, just some text here.....................").is_none());
        assert!(png_to_bmp(b"\x89PNG but not").is_none());
        // Claims more pixels than it has.
        let mut bmp = png_to_bmp(&png_of(&RGBA, 3, 2)).unwrap();
        bmp[22..26].copy_from_slice(&1000i32.to_le_bytes());
        assert!(bmp_to_png(&bmp).is_none());
    }
}
