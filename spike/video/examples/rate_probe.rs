//! Per-frame QP offsets (`H264Encoder::qp_offset`, a whole-frame region of
//! interest): keyframe and 300-row-scroll P-frame size against offset, then
//! P-frames of a slowly scrolling frame with the offset changing frame to
//! frame. Shows whether the driver honours ROI per frame (Mesa's VCN does).
//!
//!     cargo run --release -p spike-video --example rate_probe -- frame.ppm [qp]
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
    let qp = args.get(1).map_or(Ok(22), |q| q.parse())?;
    let row = (w * 4) as usize;
    for off in [0, 4, 8, 12, 16, 20] {
        let mut e = H264Encoder::new(w, h, &EncoderOptions { qp, device: None })?;
        e.qp_offset = off;
        let (_, k) = e.encode(&frame, false)?;
        let split = 300 * row;
        let shifted: Vec<u8> = frame[split..].iter().chain(&frame[..split]).copied().collect();
        let (_, p) = e.encode(&shifted, false)?;
        println!("offset {off:2}: key {:7} bytes, 300-row scroll P {:7} bytes", k.len(), p.len());
    }
    let mut enc = H264Encoder::new(w, h, &EncoderOptions { qp, device: None })?;
    let (_, key) = enc.encode(&frame, false)?;
    println!("key {} bytes", key.len());
    let mut shift = 0usize;
    for offset in [0, 0, -10, 10, 20, 30, -20, 0] {
        enc.qp_offset = offset;
        shift += 40;
        let split = (shift % h as usize) * row;
        let shifted: Vec<u8> = frame[split..].iter().chain(&frame[..split]).copied().collect();
        let (k, p) = enc.encode(&shifted, false)?;
        println!("offset {offset:3}: {} bytes{} encode {:?}", p.len(), if k { " KEY" } else { "" }, enc.last.encode);
    }
    Ok(())
}
