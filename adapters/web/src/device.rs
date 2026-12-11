//! The browser's device identity: its key pair is WebCrypto's, kept in
//! IndexedDB (`js/device.js`); here, the proof the CONNECT request carries,
//! as `pw_quic::web::Proof` reads it.

use js_sys::{Array, Uint8Array};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen(module = "/js/device.js")]
extern "C" {
    #[wasm_bindgen(js_name = deviceSign)]
    fn device_sign(message: &[u8]) -> js_sys::Promise;
}

/// What a browser signs, before the certificate hash and the time (as
/// `pw_quic::web::CONTEXT`).
pub const CONTEXT: &[u8] = b"waymore web device v1\0";

/// The CONNECT request's path proving this browser's key to the host whose
/// certificate for browsers is `cert_hash`, at `time_ms`.
pub async fn proof_path(cert_hash: &[u8; 32], time_ms: u64) -> Result<String, String> {
    let message = [CONTEXT, cert_hash, &time_ms.to_be_bytes()].concat();
    let signed = JsFuture::from(device_sign(&message)).await.map_err(|e| format!("can't sign with the device key: {e:?}"))?;
    let signed: Array = signed.into();
    let (key, signature) = (Uint8Array::new(&signed.get(0)).to_vec(), Uint8Array::new(&signed.get(1)).to_vec());
    if key.len() != 65 || signature.len() != 64 {
        return Err(format!("the device key gave a {}-byte key and a {}-byte signature", key.len(), signature.len()));
    }
    Ok(format!("/vp?k={}&t={time_ms}&s={}", hex(&key), hex(&signature)))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
