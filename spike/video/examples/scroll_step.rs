//! P-frame size against scroll distance: encodes a frame, then the same frame
//! shifted up by N pixel rows (new rows at the bottom from the frame's top, so
//! content is still text), and reports the second access unit's size.
//!
//!     cargo run --release -p spike-video --example scroll_step -- frame.ppm [qp]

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
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (w, h, frame) = read_ppm(args.first().context("usage: scroll_step FRAME.ppm [qp]")?)?;
    let qp = args.get(1).map_or(Ok(22), |q| q.parse())?;
    let row = (w * 4) as usize;
    for step in [0u32, 1, 4, 8, 16, 24, 32, 48, 64, 96, 128, 192, 256] {
        let mut enc = H264Encoder::new(w, h, &EncoderOptions { qp, device: None })?;
        let (_, key) = enc.encode(&frame, false)?;
        let split = (step.min(h) as usize) * row;
        let shifted: Vec<u8> = frame[split..].iter().chain(&frame[..split]).copied().collect();
        let (is_key, p) = enc.encode(&shifted, false)?;
        println!("scroll {step:3} px: P-frame {:6} bytes ({:3.0}% of keyframe {}){}", p.len(), 100.0 * p.len() as f64 / key.len() as f64, key.len(), if is_key { " KEY" } else { "" });
    }
    Ok(())
}
