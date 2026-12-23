//! Adapters for the browser's viewer (docs/design/web-viewer.md), compiled
//! to WebAssembly: VP over the browser's WebTransport ([`transport`]), the
//! device's key in WebCrypto ([`device`]), windows as DOM panels and input
//! from DOM events ([`screen`]), and the browser's clock and timers, which
//! the composition root gives the viewer shell.

pub mod aria;
pub mod clipboard;
pub mod cursor;
pub mod desktop;
pub mod device;
pub mod downloads;
pub mod echo;
mod edit_context;
pub mod files;
mod ime;
mod layout;
mod menus;
pub mod screen;
pub mod speaker;
pub mod transport;
pub mod video;

use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_name = setTimeout)]
    fn set_timeout(callback: &js_sys::Function, ms: i32) -> i32;
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn performance_now() -> f64;
}

/// Resolves after `ms` milliseconds (the browser's timer).
pub fn sleep_ms(ms: u32) -> impl Future<Output = ()> {
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        set_timeout(&resolve, ms.min(i32::MAX as u32) as i32);
    });
    async move {
        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
    }
}

/// Microseconds on the page's monotonic clock.
pub fn now_us() -> u64 {
    (performance_now() * 1000.0) as u64
}

/// Milliseconds since the Unix epoch (the device proof's time).
pub fn unix_ms() -> u64 {
    js_sys::Date::now() as u64
}

/// A line in the browser's console.
pub fn log(text: &str) {
    web_sys::console::log_1(&text.into());
}
