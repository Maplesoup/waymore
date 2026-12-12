//! Lossy windows (H.264) decoded by the browser's WebCodecs (`js/video.js`):
//! the video codec port with decoders that answer later. Each picture comes
//! back on the page's event loop and goes to the viewer as
//! `UiEvent::VideoDecoded`, which the shell hands to the SDK; the window's
//! frames wait behind it meanwhile.
//!
//! The port's decoders must be `Send`; a browser's aren't, so a decoder here
//! is a number naming its browser half in a table this thread keeps.

use std::{cell::RefCell, collections::BTreeMap};

use pw_frame::{Decoded, VideoCodec, VideoDecoder, VideoError, video::NoVideoCoder};
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc;
use wasm_bindgen::prelude::*;

#[wasm_bindgen(module = "/js/video.js")]
extern "C" {
    #[wasm_bindgen(js_name = videoSupported)]
    fn video_supported() -> bool;
    #[wasm_bindgen(js_name = videoOpen)]
    fn video_open(width: u32, height: u32, on_picture: &Closure<dyn FnMut(JsValue, String)>) -> JsValue;
    #[wasm_bindgen(js_name = videoDecode, catch)]
    fn video_decode(handle: &JsValue, data: &[u8], key: bool, codec: &str) -> Result<(), JsValue>;
    #[wasm_bindgen(js_name = videoClose)]
    fn video_close(handle: &JsValue);
}

/// One decoder's browser half, and what it calls with each picture.
struct Open {
    handle: JsValue,
    _on_picture: Closure<dyn FnMut(JsValue, String)>,
}

thread_local! {
    /// Bound: one per window lossy now, which the SDK limits
    /// (`ViewerLimits::video_decoders`); each goes with its decoder.
    static OPEN: RefCell<BTreeMap<u64, Open>> = const { RefCell::new(BTreeMap::new()) };
    static NEXT: RefCell<u64> = const { RefCell::new(0) };
}

/// H.264 through WebCodecs, where the browser has it.
#[derive(Clone)]
pub struct WebVideo {
    ui: mpsc::UnboundedSender<UiEvent>,
    supported: bool,
}

impl WebVideo {
    /// Pictures go back through `ui`.
    pub fn new(ui: mpsc::UnboundedSender<UiEvent>) -> Self {
        WebVideo { ui, supported: video_supported() }
    }
}

/// A window's decoder: its number in [`OPEN`].
pub struct WebDecoder {
    id: u64,
    /// The codec string, from the first key picture's SPS.
    codec: Option<String>,
}

impl VideoCodec for WebVideo {
    type Encoder = NoVideoCoder;
    type Decoder = WebDecoder;

    fn encoder(&self, _: u32, _: u32) -> Result<NoVideoCoder, VideoError> {
        Err(VideoError("a viewer doesn't encode video".into()))
    }

    fn decoder(&self, _: u32, _: u32) -> Result<WebDecoder, VideoError> {
        Err(VideoError("WebCodecs' decoders answer for a window".into()))
    }

    fn decoder_for(&self, window: u64, width: u32, height: u32) -> Result<WebDecoder, VideoError> {
        if !self.supported {
            return Err(VideoError("this browser has no WebCodecs".into()));
        }
        let ui = self.ui.clone();
        let on_picture = Closure::<dyn FnMut(JsValue, String)>::new(move |bytes: JsValue, error: String| {
            let picture = match bytes.dyn_into::<js_sys::Uint8Array>() {
                Ok(bytes) => Ok(bytes.to_vec()),
                Err(_) => Err(format!("WebCodecs: {error}")),
            };
            let _ = ui.send(UiEvent::VideoDecoded { window, picture });
        });
        let handle = video_open(width, height, &on_picture);
        let id = NEXT.with_borrow_mut(|n| {
            *n += 1;
            *n
        });
        OPEN.with_borrow_mut(|open| open.insert(id, Open { handle, _on_picture: on_picture }));
        Ok(WebDecoder { id, codec: None })
    }

    fn decodes(&self) -> bool {
        self.supported
    }
}

impl VideoDecoder for WebDecoder {
    fn decode(&mut self, access_unit: &[u8], _: &mut Vec<u8>) -> Result<Decoded, VideoError> {
        let key = is_key(access_unit);
        if self.codec.is_none() {
            self.codec = Some(avc_codec(access_unit).ok_or_else(|| VideoError("the first picture has no SPS".into()))?);
        }
        let codec = self.codec.as_deref().expect("set above");
        OPEN.with_borrow(|open| {
            let open = open.get(&self.id).ok_or_else(|| VideoError("the decoder is closed".into()))?;
            video_decode(&open.handle, access_unit, key, codec).map_err(|e| VideoError(format!("WebCodecs: {e:?}")))
        })?;
        Ok(Decoded::Later)
    }
}

impl Drop for WebDecoder {
    fn drop(&mut self) {
        if let Some(open) = OPEN.with_borrow_mut(|open| open.remove(&self.id)) {
            video_close(&open.handle);
        }
    }
}

/// The NAL units of an Annex B access unit (after each start code).
fn nal_units(au: &[u8]) -> impl Iterator<Item = &[u8]> {
    let starts: Vec<usize> =
        (0..au.len().saturating_sub(2)).filter(|&i| au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1).map(|i| i + 3).collect();
    let ends: Vec<usize> = starts.iter().skip(1).map(|&s| s - 3).chain(std::iter::once(au.len())).collect();
    starts.into_iter().zip(ends).map(move |(s, e)| {
        // A four-byte start code leaves a zero at the end of the unit before.
        let e = if e > s && au.get(e.wrapping_sub(1)) == Some(&0) && e != au.len() { e - 1 } else { e };
        &au[s..e.max(s)]
    })
}

/// Whether the access unit holds an IDR picture.
pub fn is_key(au: &[u8]) -> bool {
    nal_units(au).any(|nal| nal.first().is_some_and(|b| b & 0x1f == 5))
}

/// The codec string WebCodecs configures by (`avc1.PPCCLL`: profile,
/// constraints, level), from the access unit's SPS.
pub fn avc_codec(au: &[u8]) -> Option<String> {
    let sps = nal_units(au).find(|nal| nal.first().is_some_and(|b| b & 0x1f == 7))?;
    let [_, profile, constraints, level, ..] = *sps else { return None };
    Some(format!("avc1.{profile:02x}{constraints:02x}{level:02x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An access unit as VA-API writes a key one: AUD, SPS, PPS, IDR slice.
    const KEY: &[u8] = &[
        0, 0, 0, 1, 0x09, 0xf0, // access unit delimiter
        0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xd9, // SPS: High, level 4.0
        0, 0, 0, 1, 0x68, 0xeb, 0xe3, // PPS
        0, 0, 1, 0x65, 0x88, 0x84, // IDR slice
    ];
    const DELTA: &[u8] = &[0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x41, 0x9a, 0x02];

    #[test]
    fn key_pictures_are_told_by_their_idr_slices() {
        assert!(is_key(KEY));
        assert!(!is_key(DELTA));
        assert!(!is_key(&[]));
        assert!(!is_key(&[0, 0, 1]));
    }

    #[test]
    fn the_codec_string_comes_from_the_sps() {
        assert_eq!(avc_codec(KEY).as_deref(), Some("avc1.640028"));
        assert_eq!(avc_codec(DELTA), None, "no SPS");
        assert_eq!(avc_codec(&[0, 0, 1, 0x67, 0x42]), None, "an SPS too short");
    }

    #[test]
    fn nal_units_split_at_three_and_four_byte_start_codes() {
        let units: Vec<&[u8]> = nal_units(KEY).collect();
        assert_eq!(units, [&[0x09, 0xf0][..], &[0x67, 0x64, 0x00, 0x28, 0xac, 0xd9], &[0x68, 0xeb, 0xe3], &[0x65, 0x88, 0x84]]);
    }
}
