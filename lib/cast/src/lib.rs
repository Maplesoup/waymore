//! A PipeWire video source fed with a host window's pictures: what the
//! processes that share host windows with legacy apps give their readers.
//! The Wayland bridge makes one in its own PipeWire for a bridged app's
//! ScreenCast portal call; the portal backend makes one in the desktop's
//! PipeWire for an app outside the host. Pictures are packed BGRX, as AP's
//! `CaptureFrame` carries them, and come when the window changes (at most
//! 15 a second): the source drives its readers, so each is a cycle, and a
//! reader starting late gets the picture there is.
//!
//! Sources live on their PipeWire loop's thread, like the stream they own.

use std::{cell::RefCell, rc::Rc};

use pipewire as pw;
use pw::{properties::properties, spa};
use tracing::{debug, warn};

/// Buffers a source has: the fewest, the most.
const BUFFERS: (i32, i32) = (2, 8);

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

/// A shared window's source: a `Video/Source` node that drives its readers,
/// one buffer for each new picture.
pub struct Source {
    stream: pw::stream::StreamRc,
    _listener: pw::stream::StreamListener<()>,
    latest: Rc<RefCell<Latest>>,
    /// The size offered (a picture of another size offers that).
    size: (u32, u32),
    /// The source's node and its serial, once the owner has seen it in the
    /// graph (its registry's globals).
    pub node: Option<(u32, u32)>,
}

impl Source {
    /// Makes source `name` (its node's name), offering `width` x `height`
    /// BGRX.
    pub fn new(core: &pw::core::CoreRc, name: &str, width: u32, height: u32) -> Result<Source, pw::Error> {
        let props = properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CLASS => "Video/Source",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_NAME => name,
            *pw::keys::NODE_DESCRIPTION => "A window shared from the session",
            "node.autoconnect" => "false",
        };
        let stream = pw::stream::StreamRc::new(core.clone(), name, props)?;
        let latest = Rc::new(RefCell::new(Latest::default()));
        let listener = stream
            .add_local_listener_with_user_data(())
            .param_changed({
                let (latest, name) = (latest.clone(), name.to_owned());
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
                    debug!(name, width = size.width, height = size.height, "cast: the reader agreed on a size");
                    latest.borrow_mut().negotiated = Some((size.width, size.height));
                    let Some(bytes) = buffers_pod(size.width, size.height) else { return };
                    let Some(pod) = spa::pod::Pod::from_bytes(&bytes) else { return };
                    if let Err(e) = stream.update_params(&mut [pod]) {
                        warn!(error = %e, "cast: couldn't set the source's buffers");
                    }
                }
            })
            .state_changed({
                let (latest, name) = (latest.clone(), name.to_owned());
                move |stream, (), _, state| {
                    debug!(name, ?state, "cast: the source's state");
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
        Ok(Source { stream, _listener: listener, latest, size: (width, height), node: None })
    }

    /// A newer picture: offered at its size if that changed, and put in the
    /// next buffer (the source drives its readers, so a picture is a cycle).
    pub fn frame(&mut self, width: u32, height: u32, pixels: bytes::Bytes) {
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

    /// The source's node id, once PipeWire has made the node (the stream's
    /// state past connecting), else None.
    pub fn node_id(&self) -> Option<u32> {
        Some(self.stream.node_id()).filter(|&id| id != pw::constants::ID_ANY)
    }
}

impl Drop for Source {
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
