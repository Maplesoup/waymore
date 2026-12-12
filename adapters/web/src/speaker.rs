//! The viewer SDK's [`Speaker`] in the browser: the pure [`Playout`]
//! (jitter buffers, concealment, slip, mixing) rendered ahead into an
//! AudioWorklet's ring (`js/speaker.js`), as cpal's callback renders it on
//! native viewers.
//!
//! A task on the page's event loop keeps [`LEAD_MS`] of audio queued in
//! 10 ms blocks, each rendered for the instant it will be heard: now, plus
//! what's queued ahead of it, plus the output's latency. Packets are stamped
//! on arrival by the same clock (`performance.now`). Until the person first
//! presses something the browser keeps the output suspended, and nothing is
//! rendered; the playout drops what's late, as it does for any device.
//!
//! With [`WebSpeaker::with_microphone`], it also captures the microphone
//! while the session asks (draft 17): the browser asks the person the first
//! time, which is this device's consent (native viewers ask for
//! `--microphone` instead, having no prompt); a worklet cuts what it hears
//! into 10 ms of 48 kHz mono, encoded here and sent as
//! `UiEvent::Microphone`. The tracks stop when the session stops asking.

use std::{cell::RefCell, rc::Rc};

use pw_audio::{AudioCodec, FRAME_SAMPLES, PLAY_RATE, Playout, PlayoutStats};
use pw_proto::vp;
use pw_viewer_sdk::Speaker;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen(module = "/js/speaker.js")]
extern "C" {
    #[wasm_bindgen(js_name = speakerOpen)]
    fn speaker_open() -> js_sys::Promise;
    #[wasm_bindgen(js_name = speakerRunning)]
    fn speaker_running(handle: &JsValue) -> bool;
    #[wasm_bindgen(js_name = speakerQueued)]
    fn speaker_queued(handle: &JsValue) -> f64;
    #[wasm_bindgen(js_name = speakerLatency)]
    fn speaker_latency(handle: &JsValue) -> f64;
    #[wasm_bindgen(js_name = speakerPush)]
    fn speaker_push(handle: &JsValue, samples: js_sys::Float32Array);
    #[wasm_bindgen(js_name = speakerClear)]
    fn speaker_clear(handle: &JsValue);
    #[wasm_bindgen(js_name = micOpen)]
    fn mic_open(handle: &JsValue, on_frame: &Closure<dyn FnMut(js_sys::Float32Array, f64)>) -> js_sys::Promise;
    #[wasm_bindgen(js_name = micClose)]
    fn mic_close(mic: &JsValue);
}

/// A block of the microphone this late (the page was too busy to take it)
/// is dropped rather than sent: the host's microphone playout would only
/// drop it, and a backlog would keep everything after it late.
const MIC_LATE_S: f64 = 0.2;
/// How long a capture asked for waits for the output's audio context,
/// which it shares, to open.
const MIC_WAIT_MS: u32 = 2_000;

/// Audio kept queued in the worklet: enough to ride out the page's timers
/// (which wake every [`PUMP_MS`], later under load), little enough to add
/// no more delay than a native device's buffers.
pub const LEAD_MS: u32 = 20;
/// How often the queue is topped up.
const PUMP_MS: u32 = 5;
/// How often playout counters are logged while they change (in pump wakes).
const STATS_EVERY: u32 = 10_000 / PUMP_MS;
/// One block: 10 ms of stereo.
const BLOCK_FRAMES: f64 = (PLAY_RATE / 100) as f64;

struct State<C: AudioCodec> {
    playout: Playout<C>,
    listening: bool,
    /// The output, once open (None before, or if the browser has none).
    output: Option<JsValue>,
    mic: Option<Microphone<C::Encoder>>,
}

/// Says the browser refused the microphone: its reason, the apps that asked.
type Refused = Rc<dyn Fn(&str, &str)>;

/// The microphone's half.
struct Microphone<E> {
    encoding: Rc<RefCell<Encoding<E>>>,
    /// Told when the browser refuses it: the reason's name (a DOMException's,
    /// such as `NotAllowedError`) and the apps that asked.
    refused: Option<Refused>,
    /// Bumped whenever the session asks or stops asking, so a capture that
    /// opens after it was stopped closes at once.
    generation: u64,
    capture: Option<Capture>,
}

struct Encoding<E> {
    encoder: E,
    sink: Box<dyn Fn(bytes::Bytes)>,
    /// One block's samples and packet, kept between blocks.
    pcm: [f32; MIC_FRAME],
    packet: Vec<u8>,
    /// Blocks dropped as late ([`MIC_LATE_S`]).
    late: u64,
}

/// 10 ms of 48 kHz mono.
const MIC_FRAME: usize = (PLAY_RATE / 100) as usize;

/// A running capture; dropping it stops the microphone.
struct Capture {
    handle: JsValue,
    _on_frame: Closure<dyn FnMut(js_sys::Float32Array, f64)>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        mic_close(&self.handle);
    }
}

impl<E: pw_audio::AudioEncoder> Encoding<E> {
    /// Encodes and sends one block, unless it's late or not 10 ms.
    fn frame(&mut self, samples: &js_sys::Float32Array, late: f64) {
        if late > MIC_LATE_S {
            self.late += 1;
            if self.late.is_power_of_two() {
                crate::log(&format!("microphone: {} blocks dropped as late", self.late));
            }
            return;
        }
        if samples.length() as usize != MIC_FRAME {
            return;
        }
        samples.copy_to(&mut self.pcm);
        match self.encoder.encode(&self.pcm, &mut self.packet) {
            Ok(()) => (self.sink)(bytes::Bytes::copy_from_slice(&self.packet)),
            Err(e) => crate::log(&format!("microphone: can't encode: {e}")),
        }
    }
}

/// Plays the session's audio through Web Audio; dropping it stops the pump.
pub struct WebSpeaker<C: AudioCodec> {
    state: Rc<RefCell<State<C>>>,
}

impl<C: AudioCodec + 'static> WebSpeaker<C> {
    /// Opens the output and starts the pump.
    pub fn open(codec: C) -> Self {
        let state = Rc::new(RefCell::new(State { playout: Playout::new(codec), listening: false, output: None, mic: None }));
        let weak = Rc::downgrade(&state);
        wasm_bindgen_futures::spawn_local(async move {
            let output = match JsFuture::from(speaker_open()).await {
                Ok(output) => output,
                Err(e) => return crate::log(&format!("no audio output: {e:?}")),
            };
            match weak.upgrade() {
                Some(state) => state.borrow_mut().output = Some(output),
                None => return,
            }
            let mut block = [0.0f32; FRAME_SAMPLES];
            let (mut wakes, mut logged) = (0u32, PlayoutStats::default());
            loop {
                crate::sleep_ms(PUMP_MS).await;
                let Some(state) = weak.upgrade() else { return };
                let mut state = state.borrow_mut();
                let State { playout, listening, output, .. } = &mut *state;
                let output = output.as_ref().expect("set before the pump runs");
                if *listening && speaker_running(output) {
                    let latency_us = speaker_latency(output) * 1e6;
                    let mut queued = speaker_queued(output);
                    while queued < f64::from(LEAD_MS) * BLOCK_FRAMES / 10.0 {
                        let now = crate::now_us();
                        let play_at = now + (queued / f64::from(PLAY_RATE) * 1e6 + latency_us) as u64;
                        playout.render(now, play_at, &mut block);
                        speaker_push(output, js_sys::Float32Array::from(&block[..]));
                        queued += BLOCK_FRAMES;
                    }
                }
                wakes += 1;
                if wakes.is_multiple_of(STATS_EVERY) && playout.stats() != logged {
                    logged = playout.stats();
                    crate::log(&format!("audio playout: {logged:?}"));
                }
            }
        });
        WebSpeaker { state }
    }

    /// Also captures the microphone while the session asks for it, each
    /// 10 ms encoded by `encoder` (48 kHz mono) and given to `sink` (as
    /// `UiEvent::Microphone` for the shell).
    pub fn with_microphone(self, encoder: C::Encoder, sink: impl Fn(bytes::Bytes) + 'static) -> Self {
        let encoding = Encoding { encoder, sink: Box::new(sink), pcm: [0.0; MIC_FRAME], packet: Vec::new(), late: 0 };
        let mic = Microphone { encoding: Rc::new(RefCell::new(encoding)), refused: None, generation: 0, capture: None };
        self.state.borrow_mut().mic = Some(mic);
        self
    }

    /// Calls `refused` (the reason's name, the apps that asked) when the
    /// browser doesn't give the microphone, so the page can say so.
    pub fn on_microphone_refused(self, refused: impl Fn(&str, &str) + 'static) -> Self {
        if let Some(mic) = &mut self.state.borrow_mut().mic {
            mic.refused = Some(Rc::new(refused));
        }
        self
    }

    pub fn stats(&self) -> PlayoutStats {
        self.state.borrow().playout.stats()
    }
}

impl<C: AudioCodec + 'static> Speaker for WebSpeaker<C>
where
    C::Encoder: 'static,
{
    fn stream_started(&mut self, start: &vp::AudioStart) {
        if let Err(e) = self.state.borrow_mut().playout.start(start.stream, start.rate, start.channels) {
            crate::log(&format!("can't play audio stream {}: {e}", start.stream));
        }
    }

    fn stream_ended(&mut self, stream: vp::AudioStreamId) {
        self.state.borrow_mut().playout.end(stream);
    }

    fn listening(&mut self, listening: bool) {
        let mut state = self.state.borrow_mut();
        state.listening = listening;
        if !listening {
            state.playout.clear();
            if let Some(output) = &state.output {
                speaker_clear(output);
            }
        }
    }

    fn packet(&mut self, p: vp::AudioPacket) {
        self.state.borrow_mut().playout.packet(p.stream, p.seq, p.pts_us, p.data, crate::now_us());
    }

    fn microphone(&mut self, on: bool, apps: &[String]) {
        let mut state = self.state.borrow_mut();
        let Some(mic) = &mut state.mic else {
            if on {
                crate::log(&format!("the session asks for the microphone for {apps:?}; this viewer doesn't capture"));
            }
            return;
        };
        mic.generation += 1;
        // Stops any capture running.
        mic.capture = None;
        if !on {
            crate::log("microphone off");
            return;
        }
        let (generation, encoding, refused, weak) = (mic.generation, mic.encoding.clone(), mic.refused.clone(), Rc::downgrade(&self.state));
        let apps = apps.join(", ");
        wasm_bindgen_futures::spawn_local(async move {
            // Still asked for (and the speaker still here)?
            let current = |weak: &std::rc::Weak<RefCell<State<C>>>| {
                weak.upgrade().filter(|s| s.borrow().mic.as_ref().is_some_and(|m| m.generation == generation))
            };
            // The output's context, which the capture shares.
            let mut waited = 0;
            let output = loop {
                let Some(state) = current(&weak) else { return };
                if let Some(output) = state.borrow().output.clone() {
                    break output;
                }
                if waited >= MIC_WAIT_MS {
                    return crate::log("microphone: no audio context to capture with");
                }
                drop(state);
                crate::sleep_ms(50).await;
                waited += 50;
            };
            let on_frame = Closure::<dyn FnMut(js_sys::Float32Array, f64)>::new(move |samples, late| {
                encoding.borrow_mut().frame(&samples, late);
            });
            let handle = match JsFuture::from(mic_open(&output, &on_frame)).await {
                Ok(handle) => handle,
                Err(e) => {
                    let name = js_sys::Reflect::get(&e, &"name".into()).ok().and_then(|n| n.as_string()).unwrap_or_default();
                    crate::log(&format!("microphone: the browser didn't give it: {name} {e:?}"));
                    // Said only while it's still asked for.
                    if let (Some(refused), Some(_)) = (refused, current(&weak)) {
                        refused(&name, &apps);
                    }
                    return;
                }
            };
            // Dropped (closing it) unless it's still asked for.
            let capture = Capture { handle, _on_frame: on_frame };
            if let Some(state) = current(&weak) {
                crate::log(&format!("MICROPHONE ON: the session hears this device's microphone, for {apps}"));
                state.borrow_mut().mic.as_mut().expect("checked").capture = Some(capture);
            }
        });
    }
}
