//! Apps in control (draft 25): apps acting on other apps' windows (input,
//! actions on their trees, window commands, their pictures), each until
//! ACTIVE_FOR after its last action. Every viewer is told the set when it
//! changes, so it shows it plainly, as the microphone in use is shown, and
//! lets the user take control back at once.

use super::*;

/// How long after its last action an app still counts as in control (µs).
pub const ACTIVE_FOR: u64 = 5_000_000;

impl<C: Compressor, S: SharedMemory, A: AudioCodec, V: VideoCodec> Session<C, S, A, V> {
    /// `app` acted on another app's window now.
    pub(crate) fn acted(&mut self, app: AppId, out: &mut Vec<Effect>) {
        let Some(a) = self.apps.get(&app).filter(|a| !a.system) else { return };
        if let Some(entry) = self.in_control.iter_mut().find(|(id, _)| *id == a.app_id) {
            entry.1 = self.now;
            return;
        }
        if self.in_control.len() >= vp::MAX_IN_CONTROL {
            self.in_control.remove(0);
        }
        self.in_control.push((a.app_id.clone(), self.now));
        self.tell_in_control(None, out);
    }

    /// Apps idle for ACTIVE_FOR are no longer in control: viewers hear.
    pub(crate) fn in_control_route(&mut self, out: &mut Vec<Effect>) {
        let now = self.now;
        let before = self.in_control.len();
        self.in_control.retain(|(_, last)| now.saturating_sub(*last) < ACTIVE_FOR);
        if self.in_control.len() != before {
            self.tell_in_control(None, out);
        }
    }

    /// The set, to every greeted viewer (or `to` one attaching).
    pub(crate) fn tell_in_control(&self, to: Option<ViewerId>, out: &mut Vec<Effect>) {
        let apps: Vec<String> = self.in_control.iter().map(|(id, _)| id.clone()).collect();
        match to {
            Some(viewer) => out.push(Effect::ToViewer(viewer, vp::HostMessage::AppsInControl { apps })),
            None => self.to_greeted_viewers(out, |_| vp::HostMessage::AppsInControl { apps: apps.clone() }),
        }
    }

    /// When the soonest app stops counting as in control.
    pub(crate) fn in_control_due(&self) -> Option<u64> {
        self.in_control.iter().map(|(_, last)| last + ACTIVE_FOR).min()
    }
}
