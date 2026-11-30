//! EXPERIMENT: in a ring-buffer layout a scroll of N rows only replaces N rows
//! in place. P-frame size when N rows (at a non-macroblock-aligned position)
//! are replaced by other text, against QP offset.
//!
//!     cargo run --release -p spike-video --example ring_probe -- frame.ppm
use anyhow::{Context, Result};
use spike_video::{EncoderOptions, H264Encoder};

fn read_ppm(path: &str) -> Result<(u32, u32, Vec<u8>)> {
    let data = std::fs::read(path).with_context(|| path.to_string())?;
    let text = String::from_utf8_lossy(&data[..32.min(data.len())]).to_string();
    let mut it = text.split_ascii_whitespace();
    let (_, w, h, _) = (it.next(), it.next().unwrap().parse::<u32>()?, it.next().unwrap().parse::<u32>()?, it.next());
    let header_len = data.len() - (w * h * 3) as usize;
    let bgrx = data[header_len..].chunks_exact(3).flat_map(|p| [p[2], p[1], p[0], 0]).collect();
    Ok((w, h, bgrx))
}

fn main() -> Result<()> {
    unsafe { ffmpeg_sys_next::av_log_set_level(ffmpeg_sys_next::AV_LOG_ERROR as i32) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (w, h, frame) = read_ppm(&args[0])?;
    let row = (w * 4) as usize;
    for n in [40usize, 150, 300, 600] {
        for off in [0, 10, 20] {
            let mut e = H264Encoder::new(w, h, &EncoderOptions { qp: 22, device: None })?;
            e.encode(&frame, false)?;
            e.qp_offset = off;
            // Replace rows 1000..1000+n with rows from 200 above, shifted 37 px right: new text.
            let mut next = frame.clone();
            let at = 1003;
            for y in at..(at + n).min(h as usize) {
                let src = &frame[(y - 700) * row..][..row];
                let dst = &mut next[y * row..][..row];
                dst[37 * 4..].copy_from_slice(&src[..row - 37 * 4]);
            }
            let (_, p) = e.encode(&next, false)?;
            println!("{n:3} new rows, offset {off:2}: {:6} bytes ({:.0} B/row)", p.len(), p.len() as f64 / n as f64);
        }
    }
    Ok(())
}
