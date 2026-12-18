//! The session's ports. Adapters implement [`AppPort`] (the AP server) and
//! [`ViewerPort`] (the VP server), and report what happens through an
//! [`EventSink`] the shell gives them. Each has a testkit fake and a contract
//! test (`testkit/tests/contracts.rs`).

use pw_proto::{ap, vp};

use crate::{AppId, Event, ViewerId};

/// A buffer's handle as an adapter holds it (a descriptor, on Unix): from
/// the app port to the viewer port when an app's buffer is passed through
/// (draft 38). Opaque to the session and its shell.
pub struct Handle(pub Box<dyn std::any::Any + Send>);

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
    /// A handle of the app's buffer to pass to a viewer (draft 38): one
    /// that lasts after the app removes the buffer. None if the adapter
    /// can't (or there's no such buffer).
    fn buffer_handle(&mut self, app: AppId, buffer: ap::BufferId) -> Option<Handle> {
        let _ = (app, buffer);
        None
    }
}

/// Keeps the host's state that outlives it (implemented by a storage
/// adapter): paired devices and capability grants. Called when they change;
/// may block briefly (small files).
pub trait HostStore {
    fn store_devices(&mut self, devices: &[pw_identity::Device]);
    /// The lasting grants (those until revoked), each with the apps it reaches.
    fn store_grants(&mut self, grants: &[pw_permissions::Grant]);
    /// The session's records: its theme and accessibility settings.
    fn store_records(&mut self, theme: &pw_proto::common::Theme, settings: &pw_proto::common::AccessibilitySettings);
    /// Carries out an operation in the transfers folder (draft 47: files
    /// pulled from a device for an app's paste). Hosts that keep no
    /// transfers needn't.
    fn transfer(&mut self, op: &pw_files::Store) {
        let _ = op;
    }
    /// What walks and reads apps' files for devices (draft 48), run off
    /// the session's loop (it may wait on the disk); None: apps' files
    /// aren't served (the session shouldn't be built
    /// [`with_file_serving`](crate::Session::with_file_serving)).
    fn file_server(&self) -> Option<fn(pw_files::serve::Serve) -> pw_files::serve::Served> {
        None
    }
}

/// For hosts that keep nothing.
pub struct NoStore;

impl HostStore for NoStore {
    fn store_devices(&mut self, _: &[pw_identity::Device]) {}
    fn store_grants(&mut self, _: &[pw_permissions::Grant]) {}
    fn store_records(&mut self, _: &pw_proto::common::Theme, _: &pw_proto::common::AccessibilitySettings) {}
}

/// Sends to viewers (implemented by the VP server adapter). Never blocks.
pub trait ViewerPort {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage);
    /// Sends unreliably and unordered (audio): dropped rather than queued
    /// behind anything, or when the path can't take it.
    fn send_datagram(&mut self, viewer: ViewerId, datagram: vp::HostDatagram);
    /// Closes the connection; the adapter then reports `ViewerGone`.
    fn close(&mut self, viewer: ViewerId, reason: &str);
    /// Writes `rows` of `pixels` into the viewer's shared slot for the
    /// window (draft 32), whose memory went with the `SharedSlot` message
    /// sent before. Only transports that report `Event::ViewerShares` are
    /// asked; others needn't implement it.
    fn share_picture(&mut self, viewer: ViewerId, window: vp::WindowId, slot: u32, pixels: &pw_frame::Pixels, rows: &[vp::RowRun]) {
        let _ = (viewer, window, slot, pixels, rows);
    }
    /// Sends `msg` (a `PassedBuffer`, draft 38) with an app's buffer's
    /// handle beside it. Only transports that report `Event::ViewerShares`
    /// are asked; others needn't implement it.
    fn pass_buffer(&mut self, viewer: ViewerId, msg: vp::HostMessage, handle: Handle) {
        let _ = (viewer, msg, handle);
    }
}

/// Set in the numbers of viewers a second transport carries (the local
/// socket's), so [`Joined`] can tell whose they are.
pub const SECOND_PORT: u64 = 1 << 62;

/// Two viewer transports as one port: viewers whose numbers have
/// [`SECOND_PORT`] set are the second's, the rest the first's.
pub struct Joined<A, B>(pub A, pub B);

impl<A: ViewerPort, B: ViewerPort> ViewerPort for Joined<A, B> {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage) {
        if viewer.0 & SECOND_PORT != 0 { self.1.send(viewer, msg) } else { self.0.send(viewer, msg) }
    }

    fn send_datagram(&mut self, viewer: ViewerId, datagram: vp::HostDatagram) {
        if viewer.0 & SECOND_PORT != 0 { self.1.send_datagram(viewer, datagram) } else { self.0.send_datagram(viewer, datagram) }
    }

    fn close(&mut self, viewer: ViewerId, reason: &str) {
        if viewer.0 & SECOND_PORT != 0 { self.1.close(viewer, reason) } else { self.0.close(viewer, reason) }
    }

    fn share_picture(&mut self, viewer: ViewerId, window: vp::WindowId, slot: u32, pixels: &pw_frame::Pixels, rows: &[vp::RowRun]) {
        if viewer.0 & SECOND_PORT != 0 {
            self.1.share_picture(viewer, window, slot, pixels, rows)
        } else {
            self.0.share_picture(viewer, window, slot, pixels, rows)
        }
    }

    fn pass_buffer(&mut self, viewer: ViewerId, msg: vp::HostMessage, handle: Handle) {
        if viewer.0 & SECOND_PORT != 0 { self.1.pass_buffer(viewer, msg, handle) } else { self.0.pass_buffer(viewer, msg, handle) }
    }
}
