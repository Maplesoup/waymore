//! Encodes a still BGRX frame (from a PPM, e.g. a lossless zstd viewer dump) at
//! several QPs and reports size, PSNR and encode phase timings. Writes each
//! decoded frame next to the input for eyeballing.
//!
//!     cargo run --release -p spike-video --example roundtrip -- frame.ppm 18 22 28 34

use std::time::Duration;

use anyhow::{Context, Result, bail};
use spike_video::{EncoderOptions, H264Decoder, H264Encoder, psnr_bgrx};

fn read_ppm(path: &str) -> Result<(u32, u32, Vec<u8>)> {
    let data = std::fs::read(path).with_context(|| path.to_string())?;
    let mut fields = Vec::new();
    let mut pos = 0;
    while fields.len() < 4 {
        while data[pos].is_ascii_whitespace() {
            pos += 1;
        }
        let start = pos;
        while !data[pos].is_ascii_whitespace() {
            pos += 1;
        }
        fields.push(std::str::from_utf8(&data[start..pos])?.to_string());
    }
    if fields[0] != "P6" || fields[3] != "255" {
        bail!("only 8-bit P6 PPM is supported");
    }
    let (w, h): (u32, u32) = (fields[1].parse()?, fields[2].parse()?);
    let rgb = &data[pos + 1..];
    let bgrx = rgb.chunks_exact(3).flat_map(|p| [p[2], p[1], p[0], 0]).collect();
    Ok((w, h, bgrx))
}

fn write_ppm(path: &str, w: u32, h: u32, bgrx: &[u8]) -> Result<()> {
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.extend(bgrx.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]));
    Ok(std::fs::write(path, out)?)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let input = args.first().context("usage: roundtrip FRAME.ppm QP...")?;
    let (w, h, frame) = read_ppm(input)?;
    println!("{input}: {w}x{h}");
    for qp in &args[1..] {
        let qp: u32 = qp.parse()?;
        let mut enc = H264Encoder::new(w, h, &EncoderOptions { qp, device: None })?;
        let mut dec = H264Decoder::new()?;
        // Keyframe, then 30 repeats of the same frame to time the steady state.
        let (_, key) = enc.encode(&frame, false)?;
        let decoded = dec.decode(&key, w, h)?.to_vec();
        let (mut convert, mut upload, mut encode, mut repeat_bytes) = (Duration::ZERO, Duration::ZERO, Duration::ZERO, 0);
        const N: u32 = 30;
        for _ in 0..N {
            let (_, au) = enc.encode(&frame, false)?;
            repeat_bytes += au.len();
            dec.decode(&au, w, h)?;
            convert += enc.last.convert;
            upload += enc.last.upload;
            encode += enc.last.encode;
        }
        let ms = |d: Duration| d.as_secs_f64() * 1000.0 / N as f64;
        println!(
            "qp {qp:2}: keyframe {:6} bytes, psnr {:5.2} dB | unchanged frame {:4} bytes | convert {:.2} ms, upload {:.2} ms, encode {:.2} ms | setup {:.0} ms",
            key.len(),
            psnr_bgrx(&frame, &decoded),
            repeat_bytes / N as usize,
            ms(convert),
            ms(upload),
            ms(encode),
            enc.setup.as_secs_f64() * 1000.0,
        );
        write_ppm(&format!("{input}.qp{qp}.ppm"), w, h, &decoded)?;
    }
    Ok(())
}
