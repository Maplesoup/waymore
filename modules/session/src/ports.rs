//! The session's ports. Adapters implement [`AppPort`] (the AP server) and
//! [`ViewerPort`] (the VP server), and report what happens through an
//! [`EventSink`] the shell gives them. Each has a testkit fake and a contract
//! test (`testkit/tests/contracts.rs`).

use pw_proto::{ap, vp};

use crate::{AppId, Event, ViewerId};

/// Where adapters report events (implemented by the shell). Never blocks.
pub trait EventSink: Send + Sync {
    fn push(&self, event: Event);
}

/// Sends to apps (implemented by the AP server adapter). Never blocks: an
/// adapter queues per connection.
pub trait AppPort {
    fn send(&mut self, app: AppId, msg: ap::HostMessage);
    /// Closes the connection; the adapter then reports `AppGone`.
    fn close(&mut self, app: AppId, reason: &str);
    /// Drops the handle of a buffer the app removed (the session has handled
    /// every commit naming it). An adapter drops all of an app's handles when
    /// the app goes.
    fn forget_buffer(&mut self, app: AppId, buffer: ap::BufferId);
}

/// Keeps the paired devices (implemented by a storage adapter), so pairings
/// outlive the host. Called when they change; may block briefly (a small file).
pub trait DeviceStore {
    fn store(&mut self, devices: &[pw_identity::Device]);
}

/// For hosts that don't keep pairings.
pub struct NoDeviceStore;

impl DeviceStore for NoDeviceStore {
    fn store(&mut self, _: &[pw_identity::Device]) {}
}

/// Sends to viewers (implemented by the VP server adapter). Never blocks.
pub trait ViewerPort {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage);
    /// Sends unreliably and unordered (audio): dropped rather than queued
    /// behind anything, or when the path can't take it.
    fn send_datagram(&mut self, viewer: ViewerId, datagram: vp::HostDatagram);
    /// Closes the connection; the adapter then reports `ViewerGone`.
    fn close(&mut self, viewer: ViewerId, reason: &str);
}
