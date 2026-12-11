//! Screen capture (decision 8, draft 20): an app granted the capability
//! opens a capture stream; the host's prompt (a system client) offers the
//! user the session's windows; the picked window's pictures go to the app,
//! at most 15 a second, until it closes the stream, the window goes, the
//! user refuses or the grant is revoked. An app that can also capture from
//! the desktop the session is shown on (a portal backend serving apps
//! outside the host, draft 39) has the prompt offer that too; picking it
//! ends the capture with `desktop`, and the app asks the desktop.

use pw_proto::common::{Capability, WindowRole};

use super::*;

/// Capture streams an app may have open (the protocol's floor: ap.proto).
pub const CAPTURES_PER_APP: usize = 4;
/// The least time between two frames of a capture (15 a second).
const FRAME_US: u64 = 1_000_000 / 15;

#[derive(Debug)]
struct Capture {
    app: AppId,
    stream: u32,
    /// The pick asked of the prompt, and the window picked (None: not yet).
    request: u32,
    window: Option<WindowId>,
    /// The prompt also offers something on the desktop (draft 39).
    desktop: bool,
    /// When the last frame went, and whether a newer picture waits.
    sent_at: u64,
    pending: bool,
}

/// The session's captures.
#[derive(Debug, Default)]
pub(crate) struct Captures {
    /// Bound: Limits::captures in all, CAPTURES_PER_APP per app (one more of
    /// an app's is a protocol error; past the session's, CaptureEnded).
    streams: Vec<Capture>,
    last_request: u32,
}

impl Captures {
    /// Nothing is being captured (commits needn't look).
    pub(crate) fn idle(&self) -> bool {
        self.streams.iter().all(|c| c.window.is_none())
    }

    /// When a capture's waiting frame is due, if any.
    pub(crate) fn next_due(&self) -> Option<u64> {
        self.streams.iter().filter(|c| c.pending).map(|c| c.sent_at + FRAME_US).min()
    }
}

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    pub(crate) fn capture_open(&mut self, app: AppId, stream: u32, desktop: bool, out: &mut Vec<Effect>) -> Result<(), String> {
        let caps = &mut self.captures;
        if caps.streams.iter().any(|c| c.app == app && c.stream == stream) {
            return Err(format!("capture stream {stream} is already open"));
        }
        if caps.streams.iter().filter(|c| c.app == app).count() >= CAPTURES_PER_APP {
            return Err(format!("this app already has {CAPTURES_PER_APP} capture streams open"));
        }
        let app_id = self.apps.get(&app).map(|a| a.app_id.clone()).unwrap_or_default();
        let ended = |reason: &str| Effect::ToApp(app, ap::HostMessage::CaptureEnded { stream, reason: reason.into(), desktop: false });
        if !self.permissions.granted(asker(&self.apps, app), Capability::ScreenCapture) {
            out.push(ended("screen capture isn't granted to this app (RequestCapability first)"));
            return Ok(());
        }
        if caps.streams.len() >= self.limits.captures {
            out.push(ended("the session has as many captures open as it allows"));
            return Ok(());
        }
        caps.last_request += 1;
        let request = caps.last_request;
        caps.streams.push(Capture { app, stream, request, window: None, desktop, sent_at: 0, pending: false });
        let pick = self.capture_pick(request, &app_id, desktop);
        for system in self.system_apps() {
            out.push(Effect::ToApp(system, pick.clone()));
        }
        Ok(())
    }

    /// What the prompt offers: the session's toplevels and dialogs, the
    /// newest first, none of the host's own.
    fn capture_pick(&self, request: u32, app_id: &str, desktop: bool) -> ap::HostMessage {
        let mut windows: Vec<ap::CaptureCandidate> = self
            .windows
            .iter()
            .filter(|w| matches!(w.role, WindowRole::Toplevel | WindowRole::Dialog))
            .filter(|w| !self.apps.get(&w.app).is_some_and(|a| a.system))
            .map(|w| ap::CaptureCandidate {
                window: w.id,
                title: w.title.clone(),
                app_id: self.apps.get(&w.app).map(|a| a.app_id.clone()).unwrap_or_default(),
            })
            .collect();
        // The newest first (window ids only grow).
        windows.sort_by_key(|c| std::cmp::Reverse(c.window));
        windows.truncate(ap::MAX_CAPTURE_CANDIDATES);
        ap::HostMessage::CapturePick { request, app_id: app_id.to_string(), windows, desktop }
    }

    fn system_apps(&self) -> Vec<AppId> {
        self.apps.iter().filter(|(_, a)| a.greeted && a.system).map(|(&id, _)| id).collect()
    }

    /// A prompt that just said hello hears the picks still waiting.
    pub(crate) fn capture_picks_to(&mut self, system: AppId, out: &mut Vec<Effect>) {
        let waiting: Vec<(u32, AppId, bool)> =
            self.captures.streams.iter().filter(|c| c.window.is_none()).map(|c| (c.request, c.app, c.desktop)).collect();
        for (request, app, desktop) in waiting {
            let app_id = self.apps.get(&app).map(|a| a.app_id.clone()).unwrap_or_default();
            out.push(Effect::ToApp(system, self.capture_pick(request, &app_id, desktop)));
        }
    }

    /// The user's pick, from a system client (from any other app it's a
    /// protocol error): the capture starts with the window's first frame,
    /// ends with `desktop` if they picked something on the desktop and the
    /// pick offered it, or ends if they didn't share.
    pub(crate) fn capture_picked(
        &mut self,
        from: AppId,
        request: u32,
        window: WindowId,
        desktop: bool,
        out: &mut Vec<Effect>,
    ) -> Result<(), String> {
        if !self.apps.get(&from).is_some_and(|a| a.system) {
            return Err("only the host's own clients pick what's captured".into());
        }
        let Some(i) = self.captures.streams.iter().position(|c| c.request == request && c.window.is_none()) else { return Ok(()) };
        let (app, stream, offered) = (self.captures.streams[i].app, self.captures.streams[i].stream, self.captures.streams[i].desktop);
        if desktop && offered {
            self.captures.streams.remove(i);
            let reason = "the user picked something on the desktop".into();
            out.push(Effect::ToApp(app, ap::HostMessage::CaptureEnded { stream, reason, desktop: true }));
            return Ok(());
        }
        let Some(title) = self.windows.get(window).filter(|_| window != 0 && !desktop).map(|w| w.title.clone()) else {
            self.captures.streams.remove(i);
            let reason = "the user didn't share a window".into();
            out.push(Effect::ToApp(app, ap::HostMessage::CaptureEnded { stream, reason, desktop: false }));
            return Ok(());
        };
        self.captures.streams[i].window = Some(window);
        out.push(Effect::ToApp(app, ap::HostMessage::CaptureStarted { stream, title }));
        self.capture_frame(i, out);
        Ok(())
    }

    pub(crate) fn capture_close(&mut self, app: AppId, stream: u32) {
        self.captures.streams.retain(|c| !(c.app == app && c.stream == stream));
    }

    pub(crate) fn captures_app_gone(&mut self, app: AppId) {
        self.captures.streams.retain(|c| c.app != app);
    }

    /// A captured window went: its captures end.
    pub(crate) fn captures_window_gone(&mut self, window: WindowId, out: &mut Vec<Effect>) {
        self.captures.streams.retain(|c| {
            let gone = c.window == Some(window);
            if gone {
                let reason = "the window closed".into();
                out.push(Effect::ToApp(c.app, ap::HostMessage::CaptureEnded { stream: c.stream, reason, desktop: false }));
            }
            !gone
        });
    }

    /// The capability revoked for `app_id`: its apps' captures end.
    pub(crate) fn captures_revoked(&mut self, app_id: &str, out: &mut Vec<Effect>) {
        let Self { captures, apps, .. } = self;
        captures.streams.retain(|c| {
            let theirs = apps.get(&c.app).is_some_and(|a| a.app_id == app_id);
            if theirs {
                out.push(Effect::ToApp(
                    c.app,
                    ap::HostMessage::CaptureEnded { stream: c.stream, reason: "screen capture was revoked".into(), desktop: false },
                ));
            }
            !theirs
        });
    }

    /// A window's picture changed: its captures get it, now or when due.
    pub(crate) fn captured_window_changed(&mut self, window: WindowId, out: &mut Vec<Effect>) {
        for i in 0..self.captures.streams.len() {
            if self.captures.streams[i].window == Some(window) {
                if self.now >= self.captures.streams[i].sent_at + FRAME_US {
                    self.capture_frame(i, out);
                } else {
                    self.captures.streams[i].pending = true;
                }
            }
        }
    }

    /// Frames that waited and are due now.
    pub(crate) fn captures_due(&mut self, out: &mut Vec<Effect>) {
        for i in 0..self.captures.streams.len() {
            let c = &self.captures.streams[i];
            if c.pending && self.now >= c.sent_at + FRAME_US {
                self.capture_frame(i, out);
            }
        }
    }

    fn capture_frame(&mut self, i: usize, out: &mut Vec<Effect>) {
        if let Some(id) = self.captures.streams[i].window {
            self.take_in(id, out);
        }
        let now = self.now;
        let Some(c) = self.captures.streams.get_mut(i) else { return };
        let Some(p) = c.window.and_then(|w| self.windows.get(w)).and_then(|w| w.picture.as_ref()) else { return };
        (c.sent_at, c.pending) = (now, false);
        let frame = ap::HostMessage::CaptureFrame {
            stream: c.stream,
            width: p.pixels.width(),
            height: p.pixels.height(),
            pixels: p.pixels.to_packed().into(),
        };
        out.push(Effect::ToApp(c.app, frame));
    }
}
