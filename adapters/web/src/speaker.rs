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
}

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
}

/// Plays the session's audio through Web Audio; dropping it stops the pump.
pub struct WebSpeaker<C: AudioCodec> {
    state: Rc<RefCell<State<C>>>,
}

impl<C: AudioCodec + 'static> WebSpeaker<C> {
    /// Opens the output and starts the pump.
    pub fn open(codec: C) -> Self {
        let state = Rc::new(RefCell::new(State { playout: Playout::new(codec), listening: false, output: None }));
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
                let State { playout, listening, output } = &mut *state;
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

    pub fn stats(&self) -> PlayoutStats {
        self.state.borrow().playout.stats()
    }
}

impl<C: AudioCodec> Speaker for WebSpeaker<C> {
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
}
