//! The app protocol: app <-> host on the same machine (`schema/ap.proto`).

use bytes::Bytes;
use prost::Message as _;

use crate::{
    DecodeError, Message,
    common::{self, A11yAction, A11yUpdate, InputEvent, PixelFormat},
    required,
    wire::ap::v0 as w,
};

/// An app's own number for one of its windows (from 1).
pub type LocalWindow = u32;

/// App -> host.
#[derive(Clone, Debug, PartialEq)]
pub enum AppMessage {
    Hello {
        version: u32,
        app_id: String,
    },
    CreateWindow {
        window: LocalWindow,
        title: String,
        width: u32,
        height: u32,
    },
    SetTitle {
        window: LocalWindow,
        title: String,
    },
    Commit(Commit),
    DestroyWindow {
        window: LocalWindow,
    },
    /// Shares a buffer; its handle travels beside the message (see `schema/ap.proto`).
    AddBuffer {
        buffer: BufferId,
    },
    RemoveBuffer {
        buffer: BufferId,
    },
    /// A change to the window's accessibility tree (draft).
    A11yUpdate {
        window: LocalWindow,
        update: A11yUpdate,
        input_serial: u64,
    },
}

/// An app's own number for a buffer it shared.
pub type BufferId = u32;

/// A new picture for a window; regions replace parts of the previous one.
#[derive(Clone, Debug, PartialEq)]
pub struct Commit {
    pub window: LocalWindow,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub format: PixelFormat,
    pub regions: Vec<Region>,
    pub input_serial: u64,
}

/// A rectangle of the buffer and its new pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub source: Source,
}

/// Where a region's pixels are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// In the message, rows packed.
    Inline(Bytes),
    /// In a shared buffer: the top-left pixel at `offset` bytes, rows `stride` apart.
    Shared { buffer: BufferId, offset: u64, stride: u32 },
}

/// Host -> app.
#[derive(Clone, Debug, PartialEq)]
pub enum HostMessage {
    Welcome {
        version: u32,
    },
    Configure {
        window: LocalWindow,
        width: u32,
        height: u32,
        scale: f64,
    },
    FrameDone {
        window: LocalWindow,
    },
    Input {
        window: LocalWindow,
        serial: u64,
        event: InputEvent,
    },
    CloseRequested {
        window: LocalWindow,
    },
    /// The shared pixels of the window's oldest commit naming any were copied.
    CommitCopied {
        window: LocalWindow,
    },
    /// A viewer's assistive technology asked a node of the window's tree to act.
    A11yAction {
        window: LocalWindow,
        action: A11yAction,
    },
    /// The window's tree didn't hang together and was dropped: send it whole.
    A11yResync {
        window: LocalWindow,
    },
}

impl Message for AppMessage {
    /// A full 8K commit is 133 MB.
    const MAX_LEN: usize = 256 << 20;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::app_message::Msg;
        Ok(match required(w::AppMessage::decode(buf)?.msg, "app message")? {
            Msg::Hello(h) => AppMessage::Hello { version: h.version, app_id: h.app_id },
            Msg::CreateWindow(c) => AppMessage::CreateWindow { window: c.window, title: c.title, width: c.width, height: c.height },
            Msg::SetTitle(s) => AppMessage::SetTitle { window: s.window, title: s.title },
            Msg::Commit(c) => AppMessage::Commit(Commit {
                window: c.window,
                width: c.width,
                height: c.height,
                scale: common::scale(c.scale)?,
                format: PixelFormat::from_wire(c.format)?,
                regions: c.regions.into_iter().map(Region::from_wire).collect::<Result<_, _>>()?,
                input_serial: c.input_serial,
            }),
            Msg::DestroyWindow(d) => AppMessage::DestroyWindow { window: d.window },
            Msg::AddBuffer(b) => AppMessage::AddBuffer { buffer: b.buffer },
            Msg::RemoveBuffer(b) => AppMessage::RemoveBuffer { buffer: b.buffer },
            Msg::A11yUpdate(u) => {
                AppMessage::A11yUpdate { window: u.window, update: A11yUpdate::from_wire(u.update)?, input_serial: u.input_serial }
            }
        })
    }

    fn encode(&self) -> Vec<u8> {
        self.wire().encode_to_vec()
    }

    fn encode_delimited(&self) -> Vec<u8> {
        self.wire().encode_length_delimited_to_vec()
    }

    fn encode_delimited_into(&self, out: &mut Vec<u8>) {
        self.wire().encode_length_delimited(out).expect("a Vec grows to fit");
    }
}

impl AppMessage {
    fn wire(&self) -> w::AppMessage {
        use w::app_message::Msg;
        let msg = match self {
            AppMessage::Hello { version, app_id } => Msg::Hello(w::Hello { version: *version, app_id: app_id.clone() }),
            AppMessage::CreateWindow { window, title, width, height } => {
                Msg::CreateWindow(w::CreateWindow { window: *window, title: title.clone(), width: *width, height: *height })
            }
            AppMessage::SetTitle { window, title } => Msg::SetTitle(w::SetTitle { window: *window, title: title.clone() }),
            AppMessage::Commit(c) => Msg::Commit(w::Commit {
                window: c.window,
                width: c.width,
                height: c.height,
                scale: c.scale,
                format: c.format.to_wire(),
                regions: c.regions.iter().map(Region::to_wire).collect(),
                input_serial: c.input_serial,
            }),
            AppMessage::DestroyWindow { window } => Msg::DestroyWindow(w::DestroyWindow { window: *window }),
            AppMessage::AddBuffer { buffer } => Msg::AddBuffer(w::AddBuffer { buffer: *buffer }),
            AppMessage::RemoveBuffer { buffer } => Msg::RemoveBuffer(w::RemoveBuffer { buffer: *buffer }),
            AppMessage::A11yUpdate { window, update, input_serial } => {
                Msg::A11yUpdate(w::A11yTreeUpdate { window: *window, update: Some(update.to_wire()), input_serial: *input_serial })
            }
        };
        w::AppMessage { msg: Some(msg) }
    }
}

impl Message for HostMessage {
    const MAX_LEN: usize = 1 << 20;

    fn decode(buf: Bytes) -> Result<Self, DecodeError> {
        use w::host_message::Msg;
        Ok(match required(w::HostMessage::decode(buf)?.msg, "host message")? {
            Msg::Welcome(m) => HostMessage::Welcome { version: m.version },
            Msg::Configure(c) => {
                HostMessage::Configure { window: c.window, width: c.width, height: c.height, scale: common::scale(c.scale)? }
            }
            Msg::FrameDone(f) => HostMessage::FrameDone { window: f.window },
            Msg::Input(i) => HostMessage::Input { window: i.window, serial: i.serial, event: InputEvent::from_wire(i.event)? },
            Msg::CloseRequested(c) => HostMessage::CloseRequested { window: c.window },
            Msg::CommitCopied(c) => HostMessage::CommitCopied { window: c.window },
            Msg::A11yAction(a) => HostMessage::A11yAction { window: a.window, action: A11yAction::from_wire(a.action)? },
            Msg::A11yResync(r) => HostMessage::A11yResync { window: r.window },
        })
    }

    fn encode(&self) -> Vec<u8> {
        self.wire().encode_to_vec()
    }

    fn encode_delimited(&self) -> Vec<u8> {
        self.wire().encode_length_delimited_to_vec()
    }

    fn encode_delimited_into(&self, out: &mut Vec<u8>) {
        self.wire().encode_length_delimited(out).expect("a Vec grows to fit");
    }
}

impl HostMessage {
    fn wire(&self) -> w::HostMessage {
        use w::host_message::Msg;
        let msg = match self {
            HostMessage::Welcome { version } => Msg::Welcome(w::Welcome { version: *version }),
            HostMessage::Configure { window, width, height, scale } => {
                Msg::Configure(w::Configure { window: *window, width: *width, height: *height, scale: *scale })
            }
            HostMessage::FrameDone { window } => Msg::FrameDone(w::FrameDone { window: *window }),
            HostMessage::Input { window, serial, event } => {
                Msg::Input(w::Input { window: *window, serial: *serial, event: Some(event.to_wire()) })
            }
            HostMessage::CloseRequested { window } => Msg::CloseRequested(w::CloseRequested { window: *window }),
            HostMessage::CommitCopied { window } => Msg::CommitCopied(w::CommitCopied { window: *window }),
            HostMessage::A11yAction { window, action } => {
                Msg::A11yAction(w::A11yActionRequest { window: *window, action: Some(action.to_wire()) })
            }
            HostMessage::A11yResync { window } => Msg::A11yResync(w::A11yResync { window: *window }),
        };
        w::HostMessage { msg: Some(msg) }
    }
}

impl Region {
    fn from_wire(r: w::Region) -> Result<Self, DecodeError> {
        use w::region::Source as S;
        let source = match required(r.source, "region pixels")? {
            S::Pixels(p) => Source::Inline(p),
            S::Shared(s) => Source::Shared { buffer: s.buffer, offset: s.offset, stride: s.stride },
        };
        Ok(Region { x: r.x, y: r.y, width: r.width, height: r.height, source })
    }

    fn to_wire(&self) -> w::Region {
        use w::region::Source as S;
        let source = match &self.source {
            Source::Inline(p) => S::Pixels(p.clone()),
            Source::Shared { buffer, offset, stride } => S::Shared(w::SharedPixels { buffer: *buffer, offset: *offset, stride: *stride }),
        };
        w::Region { x: self.x, y: self.y, width: self.width, height: self.height, source: Some(source) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_message_round_trips() {
        let msgs = [
            AppMessage::Hello { version: crate::VERSION, app_id: "a".into() },
            AppMessage::AddBuffer { buffer: 3 },
            AppMessage::RemoveBuffer { buffer: 3 },
            AppMessage::Commit(Commit {
                window: 1,
                width: 4,
                height: 2,
                scale: 1.5,
                format: PixelFormat::Bgrx8888,
                regions: vec![
                    Region { x: 0, y: 0, width: 1, height: 1, source: Source::Inline(Bytes::from_static(&[1, 2, 3, 4])) },
                    Region { x: 1, y: 0, width: 3, height: 2, source: Source::Shared { buffer: 3, offset: 4096, stride: 16 } },
                ],
                input_serial: 9,
            }),
        ];
        for m in msgs {
            assert_eq!(AppMessage::decode(Bytes::from(m.encode())).unwrap(), m);
        }
        for m in [HostMessage::CommitCopied { window: 1 }, HostMessage::FrameDone { window: 1 }] {
            assert_eq!(HostMessage::decode(Bytes::from(m.encode())).unwrap(), m);
        }
    }

    #[test]
    fn a_region_needs_pixels() {
        let commit = w::AppMessage {
            msg: Some(w::app_message::Msg::Commit(w::Commit {
                scale: 1.0,
                format: 1,
                regions: vec![w::Region { width: 1, height: 1, ..Default::default() }],
                ..Default::default()
            })),
        };
        assert!(matches!(AppMessage::decode(commit.encode_to_vec().into()), Err(DecodeError::Missing("region pixels"))));
    }
}
