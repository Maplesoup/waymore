//! The app protocol: app <-> host on the same machine (`schema/ap.proto`).

use bytes::Bytes;
use prost::Message as _;

use crate::{
    DecodeError, Message,
    common::{self, InputEvent, PixelFormat},
    required,
    wire::ap::v0 as w,
};

/// An app's own number for one of its windows (from 1).
pub type LocalWindow = u32;

/// App -> host.
#[derive(Clone, Debug, PartialEq)]
pub enum AppMessage {
    Hello { version: u32, app_id: String },
    CreateWindow { window: LocalWindow, title: String, width: u32, height: u32 },
    SetTitle { window: LocalWindow, title: String },
    Commit(Commit),
    DestroyWindow { window: LocalWindow },
}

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

/// A rectangle of the buffer and its new pixels, rows packed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Bytes,
}

/// Host -> app.
#[derive(Clone, Debug, PartialEq)]
pub enum HostMessage {
    Welcome { version: u32 },
    Configure { window: LocalWindow, width: u32, height: u32, scale: f64 },
    FrameDone { window: LocalWindow },
    Input { window: LocalWindow, serial: u64, event: InputEvent },
    CloseRequested { window: LocalWindow },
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
                regions: c
                    .regions
                    .into_iter()
                    .map(|r| Region { x: r.x, y: r.y, width: r.width, height: r.height, pixels: r.pixels })
                    .collect(),
                input_serial: c.input_serial,
            }),
            Msg::DestroyWindow(d) => AppMessage::DestroyWindow { window: d.window },
        })
    }

    fn encode(&self) -> Vec<u8> {
        self.wire().encode_to_vec()
    }

    fn encode_delimited(&self) -> Vec<u8> {
        self.wire().encode_length_delimited_to_vec()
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
                regions: c
                    .regions
                    .iter()
                    .map(|r| w::Region { x: r.x, y: r.y, width: r.width, height: r.height, pixels: r.pixels.clone() })
                    .collect(),
                input_serial: c.input_serial,
            }),
            AppMessage::DestroyWindow { window } => Msg::DestroyWindow(w::DestroyWindow { window: *window }),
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
        })
    }

    fn encode(&self) -> Vec<u8> {
        self.wire().encode_to_vec()
    }

    fn encode_delimited(&self) -> Vec<u8> {
        self.wire().encode_length_delimited_to_vec()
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
        };
        w::HostMessage { msg: Some(msg) }
    }
}
