//! Remote windows grouped on the taskbar by app, as native programs' are.
//! Windows groups a program's windows under one button; a window's own
//! AppUserModelID (`PKEY_AppUserModel_ID`, through its property store)
//! moves it to that id's group instead. Each window gets
//! `Waymore.<its app id>`, so each remote app has a button of its own, with
//! its windows' icon (draft 45), as it would running here. Windows without
//! an app id stay in the viewer's own group.
#![allow(unsafe_code)]

use windows::{
    Win32::{
        Foundation::{E_OUTOFMEMORY, HWND},
        Storage::EnhancedStorage::PKEY_AppUserModel_ID,
        System::{
            Com::{
                CoTaskMemAlloc,
                StructuredStorage::{PROPVARIANT, PropVariantClear},
            },
            Variant::VT_LPWSTR,
        },
        UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow},
    },
    core::PWSTR,
};

/// The most characters an AppUserModelID has (Windows' limit).
const MAX_ID: usize = 128;

/// The id grouping `app_id`'s windows: Windows' ids are letters, digits,
/// dots and dashes, at most 128 characters; None for no app id.
pub(crate) fn id_for(app_id: &str) -> Option<String> {
    if app_id.is_empty() {
        return None;
    }
    let clean = app_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' });
    Some("Waymore.".chars().chain(clean).take(MAX_ID).collect())
}

/// Groups the window `hwnd` with `app_id`'s others.
pub(crate) fn group(hwnd: isize, app_id: &str) {
    let Some(id) = id_for(app_id) else { return };
    // SAFETY: `hwnd` is a window of this thread's, alive (winit's).
    if let Err(e) = unsafe { set_id(HWND(hwnd as *mut _), &id) } {
        tracing::debug!(%id, error = %e, "the window's taskbar group wasn't set");
    }
}

/// Sets the window's AppUserModelID.
///
/// # Safety
/// `hwnd` is a live window.
unsafe fn set_id(hwnd: HWND, id: &str) -> windows::core::Result<()> {
    // SAFETY: as the caller says.
    let store: IPropertyStore = unsafe { SHGetPropertyStoreForWindow(hwnd)? };
    let mut value = string_variant(id)?;
    // SAFETY: the key is Windows' constant; the value is the string above.
    let set = unsafe { store.SetValue(&PKEY_AppUserModel_ID, &value).and_then(|()| store.Commit()) };
    // SAFETY: frees the string the variant owns.
    let _ = unsafe { PropVariantClear(&mut value) };
    set
}

/// A string as a property's value, its text in COM's memory: free it with
/// `PropVariantClear`.
pub(crate) fn string_variant(text: &str) -> windows::core::Result<PROPVARIANT> {
    let wide: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // A string PROPVARIANT owns its text in COM's memory (PropVariantClear frees it).
    // SAFETY: a plain allocation, checked.
    let text = unsafe { CoTaskMemAlloc(wide.len() * 2) }.cast::<u16>();
    if text.is_null() {
        return Err(E_OUTOFMEMORY.into());
    }
    // SAFETY: `text` holds `wide.len()` units, just allocated.
    unsafe { std::ptr::copy_nonoverlapping(wide.as_ptr(), text, wide.len()) };
    let mut value = PROPVARIANT::default();
    // SAFETY: the variant's tag and the string it says it holds, written together.
    unsafe {
        let inner = &mut *value.Anonymous.Anonymous;
        inner.vt = VT_LPWSTR;
        inner.Anonymous.pwszVal = PWSTR(text);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps_ids_become_windows_ids() {
        assert_eq!(id_for("org.gnome.Nautilus").as_deref(), Some("Waymore.org.gnome.Nautilus"));
        assert_eq!(id_for("my app/1").as_deref(), Some("Waymore.my_app_1"));
        assert_eq!(id_for(""), None);
        assert_eq!(id_for(&"x".repeat(300)).map(|i| i.len()), Some(MAX_ID));
    }
}
