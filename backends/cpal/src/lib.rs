//! pw-cpal: a cpal host on libap. Rust apps that play and record through
//! cpal (rodio, kira, games) do so in the waymore session, with no PipeWire:
//! the counterpart of SDL's waymore audio driver, for apps without SDL
//! (Stage 3, "audio in libap, with SDL and winit audio backends"; winit has
//! no audio of its own).
//!
//! ```no_run
//! use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
//! let host = if pw_cpal::available() { pw_cpal::host("org.example.Game") } else { cpal::default_host() };
//! let device = host.default_output_device().expect("a device");
//! let config = device.default_output_config().expect("a config").config();
//! let stream = device.build_output_stream(config, |data: &mut [f32], _| data.fill(0.0), |e| eprintln!("{e}"), None)?;
//! stream.play()?;
//! # Ok::<(), cpal::Error>(())
//! ```
//!
//! - **Playing:** the output device is an audio stream of the app's at the
//!   host (decision 20), which sends it as Opus to the viewer that drives
//!   the session, played in step with the app's pictures. Samples are f32,
//!   mono or stereo, at one of the rates the protocol carries (48 kHz by
//!   default), stamped on libap's clock [`LEAD_US`] ahead of now. A stream's
//!   thread wakes for each buffer (10 ms by default), asks the app's
//!   callback for it, and sends it.
//! - **Recording:** the input device is the session's microphone (AP draft
//!   17): what the driving viewer's microphone hears, 10 ms of 48 kHz mono
//!   at a time. Building a stream asks the host for the microphone
//!   capability, so the user may be asked; the samples start once it's
//!   granted, and a refusal or revocation is the stream's error.
//! - **Connections:** each stream has a libap connection of its own, under
//!   the host's app id, so audio never waits behind the app's windows.
//!
//! The one `unsafe` is cpal's: a custom host hands the app its samples as a
//! `cpal::Data` made from a pointer and a length (`Data::from_parts`), here
//! always the stream's own `Vec<f32>` (decided 2026-12-11, beside the C ABIs
//! and codec-ffmpeg).

use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use cpal::{
    BufferSize, ChannelCount, Data, DeviceDescription, DeviceDescriptionBuilder, DeviceId, Error, ErrorKind, FrameCount, InputCallbackInfo,
    InputStreamTimestamp, OutputCallbackInfo, OutputStreamTimestamp, SampleFormat, SampleRate, StreamConfig, StreamInstant,
    SupportedBufferSize, SupportedStreamConfig, SupportedStreamConfigRange,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};
use pw_libap::{AUDIO_RATES, Capability, Connection, Event};

/// How far ahead of now samples are stamped, in microseconds: the host and
/// viewer add their own buffering on top (as SDL's driver does).
pub const LEAD_US: u64 = 20_000;
/// The rate a stream has unless the app asks for another.
pub const DEFAULT_RATE: SampleRate = 48_000;
/// The microphone's rate, channels and frames a callback: libap's.
pub const MIC_RATE: SampleRate = 48_000;
pub const MIC_FRAMES: FrameCount = 480;
/// How long a stream's thread waits for the host before looking at its
/// controls again, in milliseconds.
const POLL_MS: u64 = 20;

/// Whether the host is there to connect to (`POST_WAYLAND_SOCKET`, else the
/// runtime directory's socket).
pub fn available() -> bool {
    pw_libap::default_socket_path().is_some_and(|p| p.exists())
}

/// cpal's host for the session, as app `app_id` (reverse-DNS): pass it
/// wherever a `cpal::Host` goes.
pub fn host(app_id: &str) -> cpal::Host {
    cpal::Host::from(cpal::platform::CustomHost::from_host(Host { app_id: app_id.into() }))
}

/// The session's host: one output device and one input device.
#[derive(Clone, Debug)]
pub struct Host {
    app_id: Arc<str>,
}

impl HostTrait for Host {
    type Device = Device;
    type Devices = std::array::IntoIter<Device, 2>;

    fn is_available() -> bool {
        available()
    }

    fn devices(&self) -> Result<Self::Devices, Error> {
        Ok([self.device(Kind::Output), self.device(Kind::Input)].into_iter())
    }

    fn default_input_device(&self) -> Option<Device> {
        Some(self.device(Kind::Input))
    }

    fn default_output_device(&self) -> Option<Device> {
        Some(self.device(Kind::Output))
    }
}

impl Host {
    fn device(&self, kind: Kind) -> Device {
        Device { app_id: self.app_id.clone(), kind }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Output,
    Input,
}

/// The session's speaker (the driving viewer's) or microphone.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Device {
    app_id: Arc<str>,
    kind: Kind,
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.kind {
            Kind::Output => "waymore session",
            Kind::Input => "waymore session microphone",
        })
    }
}

/// The buffer sizes a stream takes: 1 to 100 ms at `rate`.
fn buffer_sizes(rate: SampleRate) -> SupportedBufferSize {
    SupportedBufferSize::Range { min: rate / 1000, max: rate / 10 }
}

/// What the output device plays: f32, mono or stereo, at each rate the
/// protocol carries.
fn output_configs() -> Vec<SupportedStreamConfigRange> {
    let mut all = Vec::with_capacity(AUDIO_RATES.len() * 2);
    for channels in [1, 2] {
        for rate in AUDIO_RATES {
            all.push(SupportedStreamConfigRange::new(channels, rate, rate, buffer_sizes(rate), SampleFormat::F32));
        }
    }
    all
}

fn mic_config() -> SupportedStreamConfigRange {
    SupportedStreamConfigRange::new(
        1,
        MIC_RATE,
        MIC_RATE,
        SupportedBufferSize::Range { min: MIC_FRAMES, max: MIC_FRAMES },
        SampleFormat::F32,
    )
}

/// A stream's frames a callback, if the device takes `config` in `format`.
fn frames_for(kind: Kind, config: &StreamConfig, format: SampleFormat) -> Result<FrameCount, Error> {
    let unsupported = |why: &'static str| Err(Error::with_message(ErrorKind::UnsupportedConfig, why));
    if format != SampleFormat::F32 {
        return unsupported("waymore takes f32 samples");
    }
    let (channels, rate) = (config.channels, config.sample_rate);
    match kind {
        Kind::Output if !(1..=2).contains(&channels) => return unsupported("waymore plays mono or stereo"),
        Kind::Output if !AUDIO_RATES.contains(&rate) => return unsupported("waymore plays at 8, 12, 16, 24 or 48 kHz"),
        Kind::Input if (channels, rate) != (1, MIC_RATE) => return unsupported("the session's microphone is 48 kHz mono"),
        _ => {}
    }
    let SupportedBufferSize::Range { min, max } = (match kind {
        Kind::Output => buffer_sizes(rate),
        Kind::Input => SupportedBufferSize::Range { min: MIC_FRAMES, max: MIC_FRAMES },
    }) else {
        return unsupported("no buffer sizes");
    };
    match config.buffer_size {
        BufferSize::Default => Ok(match kind {
            Kind::Output => rate / 100,
            Kind::Input => MIC_FRAMES,
        }),
        BufferSize::Fixed(n) if (min..=max).contains(&n) => Ok(n),
        BufferSize::Fixed(_) => unsupported("a buffer of 1 to 100 ms (the microphone's: 10 ms)"),
    }
}

impl DeviceTrait for Device {
    type SupportedInputConfigs = std::vec::IntoIter<SupportedStreamConfigRange>;
    type SupportedOutputConfigs = std::vec::IntoIter<SupportedStreamConfigRange>;
    type Stream = Stream;

    fn description(&self) -> Result<DeviceDescription, Error> {
        Ok(DeviceDescriptionBuilder::new(self.to_string()).build())
    }

    fn id(&self) -> Result<DeviceId, Error> {
        let id = match self.kind {
            Kind::Output => "waymore-output",
            Kind::Input => "waymore-microphone",
        };
        Ok(DeviceId::new(cpal::HostId::Custom, id))
    }

    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, Error> {
        Ok(match self.kind {
            Kind::Input => vec![mic_config()],
            Kind::Output => Vec::new(),
        }
        .into_iter())
    }

    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, Error> {
        Ok(match self.kind {
            Kind::Output => output_configs(),
            Kind::Input => Vec::new(),
        }
        .into_iter())
    }

    fn default_input_config(&self) -> Result<SupportedStreamConfig, Error> {
        match self.kind {
            Kind::Input => Ok(mic_config().with_max_sample_rate()),
            Kind::Output => Err(Error::new(ErrorKind::UnsupportedConfig)),
        }
    }

    fn default_output_config(&self) -> Result<SupportedStreamConfig, Error> {
        match self.kind {
            Kind::Output => Ok(SupportedStreamConfig::new(2, DEFAULT_RATE, buffer_sizes(DEFAULT_RATE), SampleFormat::F32)),
            Kind::Input => Err(Error::new(ErrorKind::UnsupportedConfig)),
        }
    }

    fn build_input_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        format: SampleFormat,
        data_callback: D,
        error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&Data, &InputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        if self.kind != Kind::Input {
            return Err(Error::with_message(ErrorKind::UnsupportedOperation, "the session's speaker doesn't record"));
        }
        frames_for(self.kind, &config, format)?;
        let mut conn = connect(&self.app_id)?;
        conn.request_capability(Capability::Microphone, "Records from the microphone").map_err(backend)?;
        Ok(Stream::spawn(MIC_FRAMES, move |controls| record(conn, controls, data_callback, error_callback)))
    }

    fn build_output_stream_raw<D, E>(
        &self,
        config: StreamConfig,
        format: SampleFormat,
        data_callback: D,
        error_callback: E,
        _timeout: Option<Duration>,
    ) -> Result<Stream, Error>
    where
        D: FnMut(&mut Data, &OutputCallbackInfo) + Send + 'static,
        E: FnMut(Error) + Send + 'static,
    {
        if self.kind != Kind::Output {
            return Err(Error::with_message(ErrorKind::UnsupportedOperation, "the session's microphone doesn't play"));
        }
        let frames = frames_for(self.kind, &config, format)?;
        let mut conn = connect(&self.app_id)?;
        let stream = conn.open_audio(None, config.sample_rate, u32::from(config.channels), &self.app_id).map_err(backend)?;
        let shape = Shape { channels: config.channels, rate: config.sample_rate, frames };
        Ok(Stream::spawn(frames, move |controls| play(conn, stream, shape, controls, data_callback, error_callback)))
    }
}

fn connect(app_id: &str) -> Result<Connection, Error> {
    Connection::connect(app_id).map_err(|e| Error::with_message(ErrorKind::DeviceNotAvailable, e.to_string()))
}

fn backend(e: pw_libap::Error) -> Error {
    Error::with_message(ErrorKind::BackendError, e.to_string())
}

/// A time on libap's clock (microseconds) as cpal's.
fn instant(us: u64) -> StreamInstant {
    StreamInstant::new(us / 1_000_000, (us % 1_000_000) as u32 * 1000)
}

/// What a stream's thread is told: to pause, and to end.
#[derive(Default)]
struct Controls {
    paused: AtomicBool,
    exit: AtomicBool,
}

/// A playing or recording stream: its thread, ended when it's dropped.
/// Streams start paused, as cpal's do.
pub struct Stream {
    controls: Arc<Controls>,
    thread: Option<thread::JoinHandle<()>>,
    frames: FrameCount,
}

impl Stream {
    fn spawn(frames: FrameCount, run: impl FnOnce(Arc<Controls>) + Send + 'static) -> Stream {
        let controls = Arc::new(Controls { paused: AtomicBool::new(true), exit: AtomicBool::new(false) });
        let theirs = controls.clone();
        let thread = thread::Builder::new().name("pw-cpal".into()).spawn(move || run(theirs)).ok();
        Stream { controls, thread, frames }
    }

    fn wake(&self) {
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }
}

impl StreamTrait for Stream {
    fn play(&self) -> Result<(), Error> {
        self.controls.paused.store(false, Ordering::Release);
        self.wake();
        Ok(())
    }

    fn pause(&self) -> Result<(), Error> {
        self.controls.paused.store(true, Ordering::Release);
        Ok(())
    }

    fn buffer_size(&self) -> Result<FrameCount, Error> {
        Ok(self.frames)
    }

    fn now(&self) -> StreamInstant {
        instant(pw_libap::now_us())
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.controls.exit.store(true, Ordering::Release);
        self.wake();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// An output stream's shape.
#[derive(Clone, Copy, Debug)]
struct Shape {
    channels: ChannelCount,
    rate: SampleRate,
    frames: FrameCount,
}

/// Where a stream's stamps start and how far they've come: continuous
/// stamps play gaplessly, and after a pause or a stall they start afresh
/// ([`LEAD_US`] from now), as libap says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Clock {
    start_us: u64,
    frames: u64,
}

impl Clock {
    /// The stamp of the next buffer at `rate`, starting afresh if it's
    /// fallen within half the lead of `now_us`.
    fn next(&mut self, now_us: u64, rate: SampleRate) -> u64 {
        let pts = self.start_us + self.frames * 1_000_000 / u64::from(rate);
        if self.start_us == 0 || pts < now_us + LEAD_US / 2 {
            *self = Clock { start_us: now_us + LEAD_US, frames: 0 };
            return self.start_us;
        }
        pts
    }
}

/// Plays: each buffer asked of the app when it's due, stamped and sent.
fn play<D, E>(mut conn: Connection, stream: pw_libap::AudioStream, shape: Shape, controls: Arc<Controls>, mut data: D, mut error: E)
where
    D: FnMut(&mut Data, &OutputCallbackInfo),
    E: FnMut(Error),
{
    let mut samples = vec![0.0f32; shape.frames as usize * usize::from(shape.channels)];
    let mut clock = Clock::default();
    while !controls.exit.load(Ordering::Acquire) {
        if controls.paused.load(Ordering::Acquire) {
            clock = Clock::default();
            thread::park_timeout(Duration::from_millis(POLL_MS));
            continue;
        }
        // The host's events: only its going matters here.
        while let Some(event) = conn.poll_event() {
            if event == Event::Disconnected {
                return error(Error::with_message(ErrorKind::DeviceNotAvailable, "the host went away"));
            }
        }
        let now = pw_libap::now_us();
        let pts = clock.next(now, shape.rate);
        let due = pts.saturating_sub(LEAD_US);
        if now < due {
            thread::park_timeout(Duration::from_micros(due - now));
            continue;
        }
        samples.fill(0.0);
        // SAFETY: the pointer is the first of `samples.len()` f32 samples,
        // which `samples` owns and nothing else touches until the callback
        // returns; the format says f32.
        #[allow(unsafe_code)]
        let mut buffer = unsafe { Data::from_parts(samples.as_mut_ptr().cast(), samples.len(), SampleFormat::F32) };
        data(&mut buffer, &OutputCallbackInfo::new(OutputStreamTimestamp { callback: instant(now), playback: instant(pts) }));
        if let Err(e) = conn.write_audio(stream, pts, &samples) {
            return error(Error::with_message(ErrorKind::DeviceNotAvailable, e.to_string()));
        }
        clock.frames += u64::from(shape.frames);
    }
    let _ = conn.close_audio(stream);
}

/// Records: once the microphone is granted, each 10 ms the host sends is
/// handed to the app.
fn record<D, E>(mut conn: Connection, controls: Arc<Controls>, mut data: D, mut error: E)
where
    D: FnMut(&Data, &InputCallbackInfo),
    E: FnMut(Error),
{
    let mut samples = vec![0.0f32; MIC_FRAMES as usize];
    let mut mic = None;
    while !controls.exit.load(Ordering::Acquire) {
        let Some(event) = conn.wait_event(Duration::from_millis(POLL_MS)) else { continue };
        match event {
            Event::CapabilityResult { capability: Capability::Microphone, granted: true, .. } if mic.is_none() => {
                match conn.open_microphone() {
                    Ok(stream) => mic = Some(stream),
                    Err(e) => return error(backend(e)),
                }
            }
            Event::CapabilityResult { capability: Capability::Microphone, granted: false, .. } => {
                return error(Error::with_message(ErrorKind::PermissionDenied, "the microphone wasn't granted"));
            }
            Event::Microphone { stream, pts_us, samples: heard, .. } if Some(stream) == mic => {
                if controls.paused.load(Ordering::Acquire) {
                    continue;
                }
                let n = samples.iter_mut().zip(pw_libap::mic_samples(&heard)).map(|(slot, s)| *slot = s).count();
                // SAFETY: the pointer is the first of `n` f32 samples, owned by
                // `samples` and untouched until the callback returns.
                #[allow(unsafe_code)]
                let buffer = unsafe { Data::from_parts(samples.as_mut_ptr().cast(), n, SampleFormat::F32) };
                let now = pw_libap::now_us();
                data(&buffer, &InputCallbackInfo::new(InputStreamTimestamp { callback: instant(now), capture: instant(pts_us) }));
            }
            Event::MicrophoneEnded { stream, reason, .. } if Some(stream) == mic => {
                return error(Error::with_message(ErrorKind::DeviceNotAvailable, format!("the microphone ended: {reason}")));
            }
            Event::Disconnected => return error(Error::with_message(ErrorKind::DeviceNotAvailable, "the host went away")),
            _ => {}
        }
    }
    if let Some(stream) = mic {
        let _ = conn.close_microphone(stream);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(channels: ChannelCount, rate: SampleRate, buffer_size: BufferSize) -> StreamConfig {
        StreamConfig { channels, sample_rate: rate, buffer_size }
    }

    /// What the devices take: f32 only; mono or stereo at the protocol's
    /// rates for playing, 48 kHz mono for the microphone; buffers of 1 to
    /// 100 ms, 10 ms by default.
    #[test]
    fn devices_take_what_the_protocol_carries() {
        let f32 = SampleFormat::F32;
        assert_eq!(frames_for(Kind::Output, &config(2, 48_000, BufferSize::Default), f32).unwrap(), 480);
        assert_eq!(frames_for(Kind::Output, &config(1, 16_000, BufferSize::Default), f32).unwrap(), 160);
        assert_eq!(frames_for(Kind::Output, &config(2, 48_000, BufferSize::Fixed(4800)), f32).unwrap(), 4800);
        assert_eq!(frames_for(Kind::Output, &config(2, 48_000, BufferSize::Fixed(48)), f32).unwrap(), 48);
        assert_eq!(frames_for(Kind::Input, &config(1, 48_000, BufferSize::Default), f32).unwrap(), 480);
        for (kind, c, format) in [
            (Kind::Output, config(2, 48_000, BufferSize::Default), SampleFormat::I16),
            (Kind::Output, config(6, 48_000, BufferSize::Default), f32),
            (Kind::Output, config(2, 44_100, BufferSize::Default), f32),
            (Kind::Output, config(2, 48_000, BufferSize::Fixed(4801)), f32),
            (Kind::Output, config(2, 48_000, BufferSize::Fixed(47)), f32),
            (Kind::Input, config(2, 48_000, BufferSize::Default), f32),
            (Kind::Input, config(1, 16_000, BufferSize::Default), f32),
            (Kind::Input, config(1, 48_000, BufferSize::Fixed(960)), f32),
        ] {
            assert!(frames_for(kind, &c, format).is_err(), "{kind:?} {c:?} {format:?}");
        }
        let host = Host { app_id: "org.example.Test".into() };
        let (out, mic) = (host.default_output_device().unwrap(), host.default_input_device().unwrap());
        assert_eq!(out.supported_output_configs().unwrap().count(), 10);
        assert_eq!(out.supported_input_configs().unwrap().count(), 0);
        assert_eq!(mic.supported_input_configs().unwrap().count(), 1);
        let default = out.default_output_config().unwrap();
        assert_eq!((default.channels(), default.sample_rate(), default.sample_format()), (2, 48_000, f32));
        assert!(mic.default_output_config().is_err() && out.default_input_config().is_err());
    }

    /// Stamps run on from where they started, frame by frame, and start
    /// afresh a lead ahead when they've fallen behind now (a pause, a stall).
    #[test]
    fn stamps_are_continuous_until_they_fall_behind() {
        let mut clock = Clock::default();
        assert_eq!(clock.next(1_000_000, 48_000), 1_000_000 + LEAD_US);
        clock.frames += 480;
        assert_eq!(clock.next(1_000_000, 48_000), 1_010_000 + LEAD_US);
        // An odd buffer at an odd rate: no drift from rounding each one.
        let mut clock = Clock::default();
        let start = clock.next(5_000_000, 24_000);
        for _ in 0..3 {
            clock.frames += 7;
        }
        assert_eq!(clock.next(5_000_000, 24_000), start + 21 * 1_000_000 / 24_000);
        // Fallen behind: afresh.
        let mut clock = Clock::default();
        clock.next(1_000_000, 48_000);
        assert_eq!(clock.next(1_000_000 + LEAD_US, 48_000), 1_000_000 + 2 * LEAD_US);
    }
}
