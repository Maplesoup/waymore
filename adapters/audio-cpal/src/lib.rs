//! The viewer SDK's [`Speaker`] on cpal: ALSA's default device, so PipeWire
//! or PulseAudio through their ALSA plugins. With
//! [`CpalSpeaker::with_microphone`], it also captures the default input
//! while the session asks (draft 17), never otherwise.
//!
//! A device thread owns the output stream; its callback renders the pure
//! [`Playout`] (jitter buffers, concealment, slip, mixing) for the instant
//! the device says the samples will be heard. Packets are stamped on arrival
//! with the same clock. Rendering allocates nothing; the playout is shared
//! under a mutex held only to insert a packet or render one buffer.

use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use pw_audio::{AudioCodec, PLAY_RATE, Playout, PlayoutStats};
use pw_proto::vp;
use pw_viewer_sdk::Speaker;

/// The buffer asked of the device: 5 ms (the device may pick another).
pub const BUFFER_FRAMES: u32 = 240;
/// How often the device thread logs playout counters while they change.
const STATS_EVERY: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum SpeakerError {
    #[error("no audio output device")]
    NoDevice,
    #[error("opening the output: {0}")]
    Open(String),
    #[error("starting the audio thread: {0}")]
    Thread(#[from] std::io::Error),
}

pub struct CpalSpeaker<C: AudioCodec> {
    playout: Arc<Mutex<Playout<C>>>,
    epoch: Instant,
    /// Dropping it stops the device thread.
    _stop: mpsc::Sender<()>,
    mic: Option<Microphone<C::Encoder>>,
}

/// Captures the default input while the session asks: 10 ms frames at 48 kHz
/// mono, encoded and handed to `sink`.
struct Microphone<E> {
    encoder: Arc<Mutex<E>>,
    sink: Arc<dyn Fn(bytes::Bytes) + Send + Sync>,
    /// Dropping it stops the capture thread (and closes the device).
    running: Option<mpsc::Sender<()>>,
}

/// Microphone samples waiting to be encoded at most (1 s; Bound: past it the
/// oldest are dropped).
const MIC_QUEUE: usize = PLAY_RATE as usize;
/// One frame: 10 ms at 48 kHz mono.
const MIC_FRAME: usize = PLAY_RATE as usize / 100;

impl<C> CpalSpeaker<C>
where
    C: AudioCodec + Send + 'static,
{
    /// Opens the default output at 48 kHz stereo.
    pub fn open(codec: C) -> Result<Self, SpeakerError> {
        let playout = Arc::new(Mutex::new(Playout::new(codec)));
        let epoch = Instant::now();
        let (stop, stopped) = mpsc::channel::<()>();
        let (ready_tx, ready) = mpsc::channel();
        let shared = playout.clone();
        std::thread::Builder::new().name("audio-out".into()).spawn(move || {
            let stream = match output(shared.clone(), epoch) {
                Ok(s) => s,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));
            let mut last = PlayoutStats::default();
            while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(STATS_EVERY) {
                let stats = shared.lock().unwrap().stats();
                if stats != last {
                    tracing::info!(?stats, "audio playout");
                    last = stats;
                }
            }
            drop(stream);
        })?;
        ready.recv().map_err(|_| SpeakerError::Open("the audio thread stopped".into()))??;
        Ok(Self { playout, epoch, _stop: stop, mic: None })
    }

    /// Also captures the microphone while the session asks for it, each
    /// 10 ms encoded by `encoder` (48 kHz mono) and handed to `sink` (as
    /// `UiEvent::Microphone` for the shell).
    pub fn with_microphone(mut self, encoder: C::Encoder, sink: impl Fn(bytes::Bytes) + Send + Sync + 'static) -> Self {
        self.mic = Some(Microphone { encoder: Arc::new(Mutex::new(encoder)), sink: Arc::new(sink), running: None });
        self
    }

    pub fn stats(&self) -> PlayoutStats {
        self.playout.lock().unwrap().stats()
    }
}

fn output<C: AudioCodec + Send + 'static>(playout: Arc<Mutex<Playout<C>>>, epoch: Instant) -> Result<cpal::Stream, SpeakerError> {
    let device = cpal::default_host().default_output_device().ok_or(SpeakerError::NoDevice)?;
    let try_build = |buffer_size| {
        let playout = playout.clone();
        let render = move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
            let ts = info.timestamp();
            let delay = ts.playback.checked_duration_since(ts.callback).unwrap_or_default();
            let now = epoch.elapsed();
            playout.lock().unwrap().render(now.as_micros() as u64, (now + delay).as_micros() as u64, data);
        };
        let config = cpal::StreamConfig { channels: 2, sample_rate: PLAY_RATE, buffer_size };
        device.build_output_stream(config, render, |e| tracing::warn!(error = %e, "audio output"), None)
    };
    // A small buffer if the device takes one, else its own.
    let stream = match try_build(cpal::BufferSize::Fixed(BUFFER_FRAMES)) {
        Ok(s) => {
            tracing::info!(frames = BUFFER_FRAMES, "audio output open");
            s
        }
        Err(e) => {
            tracing::info!(error = %e, "audio output open with the device's own buffer");
            try_build(cpal::BufferSize::Default).map_err(|e| SpeakerError::Open(e.to_string()))?
        }
    };
    stream.play().map_err(|e| SpeakerError::Open(e.to_string()))?;
    Ok(stream)
}

impl<C: AudioCodec + Send + 'static> Speaker for CpalSpeaker<C> {
    fn stream_started(&mut self, start: &vp::AudioStart) {
        if let Err(e) = self.playout.lock().unwrap().start(start.stream, start.rate, start.channels) {
            tracing::warn!(stream = start.stream, error = %e, "can't play this audio stream");
        }
    }

    fn stream_ended(&mut self, stream: vp::AudioStreamId) {
        self.playout.lock().unwrap().end(stream);
    }

    fn listening(&mut self, listening: bool) {
        tracing::info!(listening, "audio routing");
        if !listening {
            self.playout.lock().unwrap().clear();
        }
    }

    fn packet(&mut self, p: vp::AudioPacket) {
        let arrival = self.epoch.elapsed().as_micros() as u64;
        self.playout.lock().unwrap().packet(p.stream, p.seq, p.pts_us, p.data, arrival);
    }

    fn microphone(&mut self, on: bool, apps: &[String]) {
        let Some(mic) = &mut self.mic else {
            if on {
                tracing::info!(?apps, "the session asks for the microphone; this viewer doesn't capture (--microphone)");
            }
            return;
        };
        match (on, mic.running.is_some()) {
            (true, false) => match capture(mic.encoder.clone(), mic.sink.clone()) {
                Ok(stop) => {
                    tracing::warn!(?apps, "MICROPHONE ON: the session hears this device's microphone");
                    mic.running = Some(stop);
                }
                Err(e) => tracing::warn!(error = %e, "can't open the microphone"),
            },
            (true, true) => tracing::warn!(?apps, "MICROPHONE ON: now for these apps"),
            (false, true) => {
                mic.running = None;
                tracing::warn!("microphone off");
            }
            (false, false) => {}
        }
    }
}

/// Opens the default input on a thread of its own; frames go to `sink`
/// until the returned sender is dropped.
fn capture<E: pw_audio::AudioEncoder + 'static>(
    encoder: Arc<Mutex<E>>,
    sink: Arc<dyn Fn(bytes::Bytes) + Send + Sync>,
) -> Result<mpsc::Sender<()>, SpeakerError> {
    let (stop, stopped) = mpsc::channel::<()>();
    let (ready_tx, ready) = mpsc::channel();
    std::thread::Builder::new().name("audio-in".into()).spawn(move || {
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::<f32>::with_capacity(MIC_QUEUE)));
        let stream = match input(queue.clone()) {
            Ok(s) => s,
            Err(e) => {
                let _ = ready_tx.send(Err(e));
                return;
            }
        };
        let _ = ready_tx.send(Ok(()));
        let (mut frame, mut packet) = (vec![0.0f32; MIC_FRAME], Vec::new());
        while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(Duration::from_millis(5)) {
            loop {
                {
                    let mut q = queue.lock().unwrap();
                    if q.len() < MIC_FRAME {
                        break;
                    }
                    for (slot, sample) in frame.iter_mut().zip(q.drain(..MIC_FRAME)) {
                        *slot = sample;
                    }
                }
                if encoder.lock().unwrap().encode(&frame, &mut packet).is_ok() {
                    sink(bytes::Bytes::copy_from_slice(&packet));
                }
            }
        }
        drop(stream);
    })?;
    ready.recv().map_err(|_| SpeakerError::Open("the microphone thread stopped".into()))??;
    Ok(stop)
}

/// The default input at 48 kHz, its first channel queued as mono.
fn input(queue: Arc<Mutex<std::collections::VecDeque<f32>>>) -> Result<cpal::Stream, SpeakerError> {
    let device = cpal::default_host().default_input_device().ok_or(SpeakerError::NoDevice)?;
    let channels = device.default_input_config().map(|c| c.channels()).unwrap_or(1).max(1);
    let config = cpal::StreamConfig { channels, sample_rate: PLAY_RATE, buffer_size: cpal::BufferSize::Default };
    let heard = move |data: &[f32], _: &cpal::InputCallbackInfo| {
        let mut q = queue.lock().unwrap();
        q.extend(data.iter().step_by(channels as usize));
        let over = q.len().saturating_sub(MIC_QUEUE);
        q.drain(..over);
    };
    let stream = device
        .build_input_stream(config, heard, |e| tracing::warn!(error = %e, "audio input"), None)
        .map_err(|e| SpeakerError::Open(e.to_string()))?;
    stream.play().map_err(|e| SpeakerError::Open(e.to_string()))?;
    Ok(stream)
}
