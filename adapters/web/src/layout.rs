//! The browser's keyboard layout as the protocol's table (decision 23),
//! from the Keyboard API's layout map (`navigator.keyboard.getLayoutMap()`,
//! Chromium's): each key's first level only (what it types unshifted), all
//! a page can learn. Bridges type by it (`pw_keymap::xkb_keymap` gives
//! letters their capitals); what it can't say comes as the commits the page
//! sends with every key. Browsers without the API send none.

use js_sys::{Function, Promise, Reflect};
use pw_proto::common::{KeyLevels, KeyboardLayout};
use pw_viewer_sdk::UiEvent;
use tokio::sync::mpsc;
use wasm_bindgen::{JsCast, JsValue};

/// Reads the layout map and sends its table, if the browser has one.
pub fn tell(ui: mpsc::UnboundedSender<UiEvent>) {
    wasm_bindgen_futures::spawn_local(async move {
        match read().await {
            Ok(Some(layout)) => {
                let _ = ui.send(UiEvent::KeyboardLayout(layout));
            }
            Ok(None) => {}
            Err(e) => web_sys::console::warn_2(&"the keyboard's layout map:".into(), &e),
        }
    });
}

async fn read() -> Result<Option<KeyboardLayout>, JsValue> {
    let Some(window) = web_sys::window() else { return Ok(None) };
    let keyboard = Reflect::get(&window.navigator(), &"keyboard".into())?;
    if keyboard.is_undefined() || keyboard.is_null() {
        return Ok(None);
    }
    let Ok(get) = Reflect::get(&keyboard, &"getLayoutMap".into())?.dyn_into::<Function>() else { return Ok(None) };
    let map = wasm_bindgen_futures::JsFuture::from(get.call0(&keyboard)?.dyn_into::<Promise>()?).await?;
    let get = Reflect::get(&map, &"get".into())?.dyn_into::<Function>()?;
    let mut keys = Vec::new();
    for (code, _) in pw_keymap::printable_keys() {
        if let Some(key) = get.call1(&map, &code.into())?.as_string().filter(|k| !k.is_empty()) {
            keys.push(KeyLevels { code: code.into(), levels: vec![key], dead: vec![] });
        }
    }
    Ok((!keys.is_empty()).then_some(KeyboardLayout { keys }))
}
