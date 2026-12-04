//! The microphone (decision 20, draft 17): apps granted the capability open
//! microphone streams; while any is open, the driving viewer is asked to
//! capture, and its packets (Opus, 10 ms, as datagrams) are decoded once
//! and handed to every open stream as 48 kHz mono f32. Only the viewer
//! asked is heard; the ask follows the driver, and ends with the last stream.

use pw_audio::{AudioCodec, AudioDecoder, FRAME_SAMPLES};

use super::*;

/// Microphone streams an app may have open (the protocol's floor: ap.proto).
pub const MIC_STREAMS_PER_APP: usize = 4;
/// Packets lost in a row that are concealed; past it, the gap stays silent.
const CONCEAL: u64 = 5;

/// The session's microphone state.
pub(crate) struct Mic<D> {
    /// Bound: Limits::mic_streams in all, MIC_STREAMS_PER_APP per app (one
    /// more of an app's is a protocol error; past the session's, MicrophoneEnded).
    /// Open streams: the app, and its number for the stream.
    streams: Vec<(AppId, u32)>,
    /// Made when the first packet arrives (the codec's, at 48 kHz mono).
    decoder: Option<D>,
    /// The viewer asked to capture, and the apps it was told of.
    asked: Option<ViewerId>,
    /// Bound: one per open stream: Limits::mic_streams.
    told: Vec<String>,
    /// The streams changed since the viewer was told.
    changed: bool,
    /// The last packet heard from the viewer asked.
    seq: u64,
    /// Bound: one frame. Decoding's scratch, and the samples as bytes.
    frame: Box<[f32; FRAME_SAMPLES]>,
    /// Bound: one frame's mono samples (480 × 4 bytes).
    bytes: Vec<u8>,
}

impl<D> Default for Mic<D> {
    fn default() -> Self {
        Mic {
            streams: Vec::new(),
            decoder: None,
            asked: None,
            told: Vec::new(),
            changed: false,
            seq: 0,
            frame: Box::new([0.0; FRAME_SAMPLES]),
            bytes: Vec::with_capacity(FRAME_SAMPLES * 2),
        }
    }
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    pub(crate) fn microphone_open(&mut self, app: AppId, stream: u32, out: &mut Vec<Effect>) -> Result<(), String> {
        let mic = &mut self.mic;
        if mic.streams.contains(&(app, stream)) {
            return Err(format!("microphone stream {stream} is already open"));
        }
        if mic.streams.iter().filter(|(a, _)| *a == app).count() >= MIC_STREAMS_PER_APP {
            return Err(format!("this app already has {MIC_STREAMS_PER_APP} microphone streams open"));
        }
        let app_id = self.apps.get(&app).map(|a| a.app_id.as_str()).unwrap_or_default();
        let ended = |reason: &str| Effect::ToApp(app, ap::HostMessage::MicrophoneEnded { stream, reason: reason.into() });
        if !self.permissions.granted(app_id, pw_proto::common::Capability::Microphone) {
            out.push(ended("the microphone isn't granted to this app (RequestCapability first)"));
            return Ok(());
        }
        if mic.streams.len() >= self.limits.mic_streams {
            out.push(ended("the session has as many microphone streams open as it allows"));
            return Ok(());
        }
        mic.streams.push((app, stream));
        mic.changed = true;
        Ok(())
    }

    pub(crate) fn microphone_close(&mut self, app: AppId, stream: u32) {
        let before = self.mic.streams.len();
        self.mic.streams.retain(|&s| s != (app, stream));
        self.mic.changed |= self.mic.streams.len() != before;
    }

    /// An app went: its streams close.
    pub(crate) fn microphone_app_gone(&mut self, app: AppId) {
        let before = self.mic.streams.len();
        self.mic.streams.retain(|(a, _)| *a != app);
        self.mic.changed |= self.mic.streams.len() != before;
    }

    /// The capability was revoked for `app_id`: its apps' streams end.
    pub(crate) fn microphone_revoked(&mut self, app_id: &str, out: &mut Vec<Effect>) {
        let Self { mic, apps, .. } = self;
        mic.streams.retain(|&(app, stream)| {
            let theirs = apps.get(&app).is_some_and(|a| a.app_id == app_id);
            if theirs {
                out.push(Effect::ToApp(app, ap::HostMessage::MicrophoneEnded { stream, reason: "the microphone was revoked".into() }));
                mic.changed = true;
            }
            !theirs
        });
    }

    /// Asks the driving viewer to capture while streams are open (telling it
    /// which apps use it), and stops asking one that no longer should.
    pub(crate) fn microphone_route(&mut self, out: &mut Vec<Effect>) {
        let target =
            if self.mic.streams.is_empty() { None } else { self.driver().filter(|v| self.viewers.get(v).is_some_and(|s| !s.view_only)) };
        let mic = &mut self.mic;
        if target != mic.asked {
            if let Some(old) = mic.asked
                && self.viewers.contains_key(&old)
            {
                out.push(Effect::ToViewer(old, vp::HostMessage::MicrophoneWanted { on: false, apps: Vec::new() }));
            }
            mic.asked = target;
            mic.told.clear();
            mic.seq = 0;
            mic.changed = true;
        }
        if !mic.changed {
            return;
        }
        mic.changed = false;
        let Some(viewer) = mic.asked else { return };
        let mut apps: Vec<String> = mic.streams.iter().filter_map(|(a, _)| self.apps.get(a).map(|a| a.app_id.clone())).collect();
        apps.sort();
        apps.dedup();
        apps.truncate(vp::MAX_MICROPHONE_APPS);
        if apps != mic.told {
            mic.told = apps.clone();
            out.push(Effect::ToViewer(viewer, vp::HostMessage::MicrophoneWanted { on: true, apps }));
        }
    }

    /// A packet of a viewer's microphone: heard if it's the viewer asked,
    /// decoded once (losses concealed) and sent to every open stream.
    pub(crate) fn microphone_packet(&mut self, viewer: ViewerId, packet: vp::MicrophonePacket, out: &mut Vec<Effect>) {
        let Self { mic, audio, packets, now, .. } = self;
        if mic.asked != Some(viewer) || mic.streams.is_empty() {
            return;
        }
        // Each capture counts from 1 (the count resets when a viewer is
        // asked); anything not past the last is old.
        if packet.seq <= mic.seq {
            return;
        }
        if mic.decoder.is_none() {
            match audio.decoder(pw_audio::PLAY_RATE, 1) {
                Ok(d) => mic.decoder = Some(d),
                Err(_) => return,
            }
        }
        let decoder = mic.decoder.as_mut().expect("made above");
        let lost = if mic.seq == 0 { 0 } else { (packet.seq - mic.seq - 1).min(CONCEAL) };
        mic.seq = packet.seq;
        for k in 0..=lost {
            let data = if k == lost { Some(&packet.data[..]) } else { None };
            if decoder.decode(data, &mut mic.frame).is_err() {
                continue;
            }
            // Stereo out of the decoder; mono to the apps.
            mic.bytes.clear();
            for pair in mic.frame.as_chunks::<2>().0 {
                mic.bytes.extend_from_slice(&((pair[0] + pair[1]) * 0.5).to_le_bytes());
            }
            let samples = packets.carve(&mic.bytes);
            for &(app, stream) in &mic.streams {
                out.push(Effect::ToApp(app, ap::HostMessage::MicrophoneData { stream, pts_us: *now, samples: samples.clone() }));
            }
        }
    }
}
