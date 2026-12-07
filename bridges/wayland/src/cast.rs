//! Screen sharing for bridged apps (the bridge's own bus, decided
//! 2026-12-04). A window a bridged app shares through the ScreenCast portal
//! becomes a video source in the bridge's PipeWire: the bridge opens an AP
//! capture for the app (the user picks the window in the host's prompt), and
//! each `CaptureFrame` (packed BGRX, at most 15 a second) is a buffer of the
//! source's. The app reads the source as portal apps do: through the remote
//! `OpenPipeWireRemote` gives it, from the node the portal's `Start` named.
//!
//! The bridge is its PipeWire's session manager, so it also links: an app's
//! video stream (`Stream/Input/Video`) that targets a source here (by node
//! id or serial, as `pipewiresrc path=` and Chromium give it) is linked to it.
//!
//! This runs on the PipeWire thread (`audio::manage`).

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use pipewire as pw;
use pw::{properties::properties, spa};
use tracing::{debug, warn};

/// Windows shared at once (Bound: another isn't shared; its app hears the
/// portal session closed).
pub(crate) const CASTS: usize = 16;
/// The sources' node names: this, then the bridge's number for the cast.
pub(crate) const PREFIX: &str = "waymore-cast-";
/// Buffers a source has: the fewest, the most.
const BUFFERS: (i32, i32) = (2, 8);

/// What the bridge tells the PipeWire thread about casts.
pub(crate) enum ToCast {
    /// The shared window's picture (`width` x `height`, packed BGRX): the
    /// cast's source is made with the first.
    Frame { cast: u32, width: u32, height: u32, pixels: bytes::Bytes },
    /// The cast is over: its source goes.
    Close { cast: u32 },
}

/// The newest picture, waiting for the source's next buffer.
#[derive(Default)]
struct Latest {
    /// Bound: one picture (a newer replaces it).
    frame: Option<(u32, u32, bytes::Bytes)>,
    /// Not yet in a buffer.
    fresh: bool,
    /// The size the source and its reader agreed on, once they have.
    negotiated: Option<(u32, u32)>,
}

/// A shared window's source.
pub(crate) struct Cast {
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<()>,
    latest: Rc<RefCell<Latest>>,
    /// The size offered (a picture of another size offers that).
    size: (u32, u32),
    /// The source's node and its serial, once it's in the graph.
    pub(crate) node: Option<(u32, u32)>,
}

impl Cast {
    /// Makes the source for cast `cast`, offering `width` x `height` BGRX.
    pub(crate) fn new(core: &pw::core::CoreRc, cast: u32, width: u32, height: u32) -> Result<Cast, pw::Error> {
        let name = format!("{PREFIX}{cast}");
        let props = properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_NAME => name.as_str(),
            *pw::keys::NODE_DESCRIPTION => "A window shared from the session",
            "node.autoconnect" => "false",
        };
        let stream = pw::stream::StreamRc::new(core.clone(), &name, props)?;
        let latest = Rc::new(RefCell::new(Latest::default()));
        let listener = stream
            .add_local_listener_with_user_data(())
            .param_changed({
                let latest = latest.clone();
                move |stream, (), id, param| {
                    let Some(param) = param else { return };
                    if id != spa::param::ParamType::Format.as_raw() {
                        return;
                    }
                    let mut info = spa::param::video::VideoInfoRaw::new();
                    if info.parse(param).is_err() {
                        return;
                    }
                    let size = info.size();
                    debug!(cast, width = size.width, height = size.height, "cast: the reader agreed on a size");
                    latest.borrow_mut().negotiated = Some((size.width, size.height));
                    let Some(bytes) = buffers_pod(size.width, size.height) else { return };
                    let Some(pod) = spa::pod::Pod::from_bytes(&bytes) else { return };
                    if let Err(e) = stream.update_params(&mut [pod]) {
                        warn!(error = %e, "cast: couldn't set the source's buffers");
                    }
                }
            })
            .state_changed({
                let latest = latest.clone();
                move |stream, (), _, state| {
                    debug!(cast, ?state, "cast: the source's state");
                    // Readers starting (or starting again) get the picture
                    // there is: a still window sends no newer.
                    if matches!(state, pw::stream::StreamState::Streaming) {
                        let again = {
                            let mut latest = latest.borrow_mut();
                            latest.fresh |= latest.frame.is_some();
                            latest.fresh
                        };
                        if again {
                            let _ = stream.trigger_process();
                        }
                    }
                }
            })
            .process({
                let latest = latest.clone();
                move |stream, ()| fill(stream, &mut latest.borrow_mut())
            })
            .register()?;
        let bytes = format_pod(width, height).ok_or(pw::Error::CreationFailed)?;
        let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or(pw::Error::CreationFailed)?];
        // PipeWire allocates the buffers (shared memory), mapped here.
        let flags = pw::stream::StreamFlags::DRIVER | pw::stream::StreamFlags::MAP_BUFFERS;
        stream.connect(spa::utils::Direction::Output, None, flags, &mut params)?;
        Ok(Cast { stream, _listener: listener, latest, size: (width, height), node: None })
    }

    /// A newer picture: offered at its size if that changed, and put in the
    /// next buffer (the source drives its readers, so a picture is a cycle).
    pub(crate) fn frame(&mut self, width: u32, height: u32, pixels: bytes::Bytes) {
        if (width, height) != self.size {
            self.size = (width, height);
            self.latest.borrow_mut().negotiated = None;
            match format_pod(width, height) {
                Some(bytes) => {
                    if let Some(pod) = spa::pod::Pod::from_bytes(&bytes)
                        && let Err(e) = self.stream.update_params(&mut [pod])
                    {
                        warn!(error = %e, "cast: couldn't offer the new size");
                    }
                }
                None => return,
            }
        }
        {
            let mut latest = self.latest.borrow_mut();
            latest.frame = Some((width, height, pixels));
            latest.fresh = true;
        }
        let _ = self.stream.trigger_process();
    }
}

impl Drop for Cast {
    fn drop(&mut self) {
        let _ = self.stream.disconnect();
    }
}

/// Puts the newest picture in a buffer, if it's new and the size agreed.
fn fill(stream: &pw::stream::Stream, latest: &mut Latest) {
    let (Some((width, height)), true) = (latest.negotiated, latest.fresh) else { return };
    let Some((w, h, pixels)) = &latest.frame else { return };
    let (stride, size) = (width as usize * 4, width as usize * height as usize * 4);
    if (*w, *h) != (width, height) || pixels.len() < size {
        return;
    }
    let Some(mut buffer) = stream.dequeue_buffer() else { return };
    let Some(data) = buffer.datas_mut().first_mut() else { return };
    let Some(bytes) = data.data() else { return };
    if bytes.len() < size {
        return;
    }
    bytes[..size].copy_from_slice(&pixels[..size]);
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = stride as i32;
    *chunk.size_mut() = size as u32;
    latest.fresh = false;
}

fn serialize(object: spa::pod::Object) -> Option<Vec<u8>> {
    spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(object))
        .ok()
        .map(|(cursor, _)| cursor.into_inner())
}

/// What a source offers: raw BGRx video of one size, at up to 15 a second
/// (pictures come when the window changes: no fixed rate).
fn format_pod(width: u32, height: u32) -> Option<Vec<u8>> {
    use spa::{
        param::format::{FormatProperties, MediaSubtype, MediaType},
        pod::property,
        utils::{Fraction, Rectangle},
    };
    serialize(spa::pod::object! {
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        property!(FormatProperties::MediaType, Id, MediaType::Video),
        property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        property!(FormatProperties::VideoFormat, Id, spa::param::video::VideoFormat::BGRx),
        property!(FormatProperties::VideoSize, Rectangle, Rectangle { width, height }),
        property!(FormatProperties::VideoFramerate, Fraction, Fraction { num: 0, denom: 1 }),
        property!(
            FormatProperties::VideoMaxFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 15, denom: 1 },
            Fraction { num: 1, denom: 1 },
            Fraction { num: 15, denom: 1 }
        ),
    })
}

/// The source's buffers: one block of packed rows each, in shared memory.
fn buffers_pod(width: u32, height: u32) -> Option<Vec<u8>> {
    use spa::{
        pod::{ChoiceValue, Property, Value},
        sys,
        utils::{Choice, ChoiceEnum, ChoiceFlags},
    };
    let stride = width as i32 * 4;
    let int = |key: u32, v: i32| Property::new(key, Value::Int(v));
    let count = ChoiceEnum::Range { default: BUFFERS.1, min: BUFFERS.0, max: BUFFERS.1 };
    serialize(spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
        id: spa::param::ParamType::Buffers.as_raw(),
        properties: vec![
            Property::new(sys::SPA_PARAM_BUFFERS_buffers, Value::Choice(ChoiceValue::Int(Choice(ChoiceFlags::empty(), count)))),
            int(sys::SPA_PARAM_BUFFERS_blocks, 1),
            int(sys::SPA_PARAM_BUFFERS_size, stride * height as i32),
            int(sys::SPA_PARAM_BUFFERS_stride, stride),
        ],
    })
}

/// An app's video stream (a reader), and the source it asks for.
pub(crate) struct Reader {
    _node: pw::node::Node,
    _info: pw::node::NodeListener,
    /// The node id or serial it targets, once its properties are in.
    pub(crate) target: Rc<std::cell::Cell<Option<u32>>>,
    /// By its input port: from which source port, and the link. Bound: its ports.
    pub(crate) links: HashMap<u32, (u32, pw::link::Link)>,
}

impl Reader {
    /// Watches reader `node` for the source it targets; `then` runs once that's known.
    pub(crate) fn new(node: pw::node::Node, then: impl Fn() + 'static) -> Reader {
        let target = Rc::new(std::cell::Cell::new(None));
        let info = node
            .add_listener_local()
            .info({
                let target = target.clone();
                move |info| {
                    let Some(props) = info.props() else { return };
                    let asked = props.get("target.object").or_else(|| props.get("node.target")).and_then(|t| t.parse::<u32>().ok());
                    if asked.is_some() && target.get() != asked {
                        target.set(asked);
                        then();
                    }
                }
            })
            .register();
        Reader { _node: node, _info: info, target, links: HashMap::new() }
    }
}

/// The source reader targets: a cast whose node id or serial it names.
pub(crate) fn source_of(casts: &HashMap<u32, Cast>, target: u32) -> Option<u32> {
    casts.values().filter_map(|c| c.node).find(|&(id, serial)| id == target || serial == target).map(|(id, _)| id)
}
