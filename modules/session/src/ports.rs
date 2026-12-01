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
}

/// Sends to viewers (implemented by the VP server adapter). Never blocks.
pub trait ViewerPort {
    fn send(&mut self, viewer: ViewerId, msg: vp::HostMessage);
    /// Closes the connection; the adapter then reports `ViewerGone`.
    fn close(&mut self, viewer: ViewerId, reason: &str);
}
