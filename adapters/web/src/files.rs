//! Files pasted into the page, offered to the session as their contents
//! (draft 47, `docs/design/file-transfer.md`): a browser gives a page the
//! `File`s of a paste (never their paths), which are listed for the
//! session and read in the pieces the host asks for, by `Blob.slice`.

use std::collections::VecDeque;

use bytes::Bytes;
use pw_viewer_sdk::{
    UiEvent,
    files::{Entry, MAX_OFFERS, Offers},
};
use tokio::sync::mpsc;
use wasm_bindgen::JsCast;

/// The device's files offered, kept to be read.
#[derive(Default)]
pub struct DeviceFiles {
    offers: Offers,
    /// The `File`s of each offer, by its number (an entry's `local` is
    /// `<number>/<index>`). Bound: [`MAX_OFFERS`], as the offers are; the
    /// oldest goes first.
    kept: VecDeque<(u32, Vec<web_sys::File>)>,
    next: u32,
}

impl DeviceFiles {
    /// Lists `files` for the session: the list's bytes, None if it breaks
    /// the protocol's rules (its names, how many).
    pub fn offer(&mut self, files: Vec<web_sys::File>) -> Option<Bytes> {
        self.next = self.next.wrapping_add(1);
        let number = self.next;
        let items = files
            .iter()
            .enumerate()
            .map(|(i, f)| vec![Entry { path: f.name(), size: f.size() as u64, folder: false, local: format!("{number}/{i}") }])
            .collect();
        let list = self.offers.offer(items)?;
        if self.kept.len() == MAX_OFFERS {
            self.kept.pop_front();
        }
        self.kept.push_back((number, files));
        Some(list)
    }

    /// The host reads a piece of a file offered: read from its `File` and
    /// answered with [`UiEvent::FileData`]. False if it wasn't offered or
    /// is past its end.
    pub fn read(&self, read: u32, transfer: u32, entry: u32, offset: u64, length: u32, ui: &mpsc::UnboundedSender<UiEvent>) -> bool {
        let Some(r) = self.offers.read(transfer, entry, offset, length) else { return false };
        let Some((number, index)) = r.local.split_once('/') else { return false };
        let (Ok(number), Ok(index)) = (number.parse::<u32>(), index.parse::<usize>()) else { return false };
        let Some(file) = self.kept.iter().find(|k| k.0 == number).and_then(|k| k.1.get(index)) else { return false };
        let Ok(piece) = file.slice_with_f64_and_f64(offset as f64, (offset + u64::from(length)) as f64) else { return false };
        let ui = ui.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let data = wasm_bindgen_futures::JsFuture::from(piece.array_buffer())
                .await
                .ok()
                .and_then(|b| b.dyn_into::<js_sys::ArrayBuffer>().ok())
                .map(|b| Bytes::from(js_sys::Uint8Array::new(&b).to_vec()))
                .filter(|d| d.len() == length as usize);
            let _ = ui.send(UiEvent::FileData { read, data });
        });
        true
    }
}
