//! In-memory fakes for the session's ports.

use std::sync::{Arc, Mutex};

use pw_proto::{ap, vp};
use pw_session::{
    AppId, Event, ViewerId,
    ports::{AppPort, EventSink, ViewerPort},
};

/// Collects events adapters push.
#[derive(Clone, Default)]
pub struct VecSink(pub Arc<Mutex<Vec<Event>>>);

impl VecSink {
    pub fn take(&self) -> Vec<Event> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl EventSink for VecSink {
    fn push(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
}

/// Records what the session sends to apps.
#[derive(Debug, Default)]
pub struct RecordingAppPort {
    pub sent: Vec<(AppId, ap::HostMessage)>,
    pub closed: Vec<(AppId, String)>,
    pub forgotten: Vec<(AppId, ap::BufferId)>,
}

impl AppPort for RecordingAppPort {
    fn send(&mut self, app: AppId, msg: ap::HostMessage) {
        self.sent.push((app, msg));
    }

    fn close(&mut self, app: AppId, reason: &str) {
        self.closed.push((app, reason.to_string()));
    }

    fn forget_buffer(&mut self, app: AppId, buffer: ap::BufferId) {
        self.forgotten.push((app, buffer));
    }
}

/// Records what the session sends to viewers.
#[derive(Debug, Default)]
pub struct RecordingViewerPort {
    pub sent: Vec<(ViewerId, vp::HostMessage)>,
    pub datagrams: Vec<(ViewerId, vp::HostDatagram)>,
    pub closed: Vec<(ViewerId, String)>,
}

impl ViewerPort for RecordingViewerPort {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage) {
        self.sent.push((viewer, msg));
    }

    fn send_datagram(&mut self, viewer: ViewerId, datagram: vp::HostDatagram) {
        self.datagrams.push((viewer, datagram));
    }

    fn close(&mut self, viewer: ViewerId, reason: &str) {
        self.closed.push((viewer, reason.to_string()));
    }
}

/// The host store port in memory: what was stored last.
#[derive(Clone, Default)]
pub struct MemoryStore {
    pub devices: std::sync::Arc<std::sync::Mutex<Vec<pw_session::Device>>>,
    pub grants: std::sync::Arc<std::sync::Mutex<Vec<(String, pw_session::Capability)>>>,
    pub records: std::sync::Arc<std::sync::Mutex<Option<(pw_proto::common::Theme, pw_proto::common::AccessibilitySettings)>>>,
}

impl pw_session::ports::HostStore for MemoryStore {
    fn store_devices(&mut self, devices: &[pw_session::Device]) {
        *self.devices.lock().unwrap() = devices.to_vec();
    }

    fn store_grants(&mut self, grants: &[(String, pw_session::Capability)]) {
        *self.grants.lock().unwrap() = grants.to_vec();
    }

    fn store_records(&mut self, theme: &pw_proto::common::Theme, settings: &pw_proto::common::AccessibilitySettings) {
        *self.records.lock().unwrap() = Some((theme.clone(), *settings));
    }
}
