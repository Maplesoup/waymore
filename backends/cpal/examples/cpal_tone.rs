//! A cpal test app for waymore: plays a 440 Hz sine at half scale, stereo
//! at 48 kHz, for 1.5 s through pw-cpal's host, then says so:
//!     playing waymore | done
//! so tests can check what reaches a viewer (as SDL's tone.c does).

use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let host = pw_cpal::host("org.waymore.CpalTone");
    let device = host.default_output_device().ok_or("no output device")?;
    let config = device.default_output_config()?.config();
    let channels = usize::from(config.channels);
    let played = Arc::new(AtomicU64::new(0));
    let frames = played.clone();
    let stream = device.build_output_stream(
        config,
        move |data: &mut [f32], _| {
            let first = frames.fetch_add((data.len() / channels) as u64, Ordering::Relaxed);
            for (i, frame) in data.chunks_mut(channels).enumerate() {
                let t = (first + i as u64) as f32 / 48_000.0;
                frame.fill(0.5 * (2.0 * std::f32::consts::PI * 440.0 * t).sin());
            }
        },
        |e| eprintln!("tone: {e}"),
        None,
    )?;
    stream.play()?;
    println!("playing waymore");
    while played.load(Ordering::Relaxed) < 72_000 {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    println!("done");
    Ok(())
}
