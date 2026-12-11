//! A cpal recording test app for waymore: records 0.6 s from pw-cpal's
//! input device (the session's microphone), then prints its pitch (by zero
//! crossings, past the first 100 ms) and level:
//!     recording waymore | heard SAMPLES PITCH LEVEL
//! so tests can check what a viewer's microphone gave it (as SDL's
//! record.c does).

use std::sync::mpsc;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

const RATE: usize = 48_000;
const WANT: usize = RATE * 6 / 10;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let host = pw_cpal::host("org.waymore.CpalRecord");
    let device = host.default_input_device().ok_or("no input device")?;
    let config = device.default_input_config()?.config();
    let (tx, rx) = mpsc::channel::<Vec<f32>>();
    let stream = device.build_input_stream(
        config,
        move |data: &[f32], _| {
            let _ = tx.send(data.to_vec());
        },
        |e| eprintln!("record: {e}"),
        None,
    )?;
    stream.play()?;
    println!("recording waymore");
    let mut heard = Vec::with_capacity(WANT);
    while heard.len() < WANT {
        heard.extend(rx.recv()?);
    }
    heard.truncate(WANT);
    let tail = &heard[RATE / 10..];
    let crossings = tail.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
    let power = tail.iter().map(|s| f64::from(*s) * f64::from(*s)).sum::<f64>() / tail.len() as f64;
    println!("heard {} {:.0} {:.3}", heard.len(), crossings as f64 / (tail.len() as f64 / RATE as f64), power.sqrt());
    Ok(())
}
