//! A scripted input method for testkit's nested-compositor tests (never
//! shipped): on the compositor's input-method-v2, once a text input is
//! activated, it composes にほ, commits 日本, waits to be told 日本 around
//! the caret, then deletes the 本 before it (its 3 bytes) and commits 語,
//! as a conversion redone does. It prints what it's told ("surrounding
//! <text> <cursor>", "content <hint> <purpose>") and each step
//! ("activated", "composed", "committed", "redone").
//!
//! Run on the display in `WAYLAND_DISPLAY`.

use smithay_client_toolkit::reexports::client::{
    Connection, Dispatch, QueueHandle,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry, wl_seat::WlSeat},
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
    zwp_input_method_v2::{self, ZwpInputMethodV2},
};

#[derive(Default)]
struct Ime {
    /// `done`s received: what commits name.
    serial: u32,
    active: bool,
    /// The step reached: 0 none, 1 composed, 2 committed, 3 redone.
    step: u8,
    surrounding: Option<(String, u32)>,
    pending_surrounding: Option<(String, u32)>,
    pending_active: Option<bool>,
}

fn main() {
    let conn = Connection::connect_to_env().expect("a Wayland display");
    let (globals, mut queue) = registry_queue_init::<Ime>(&conn).expect("its globals");
    let qh = queue.handle();
    let seat: WlSeat = globals.bind(&qh, 1..=8, ()).expect("a seat");
    let manager: ZwpInputMethodManagerV2 = globals.bind(&qh, 1..=1, ()).expect("input-method-v2");
    let method = manager.get_input_method(&seat, &qh, ());
    let mut ime = Ime::default();
    println!("ready");
    loop {
        // Each step a moment after the last, and the display read just
        // before it, so its commit names the latest `done` (the compositor
        // drops a commit naming an older one).
        std::thread::sleep(std::time::Duration::from_millis(150));
        // The display gone (the test's over): done.
        if queue.roundtrip(&mut ime).is_err() {
            return;
        }
        if !ime.active {
            continue;
        }
        match ime.step {
            0 => {
                method.set_preedit_string("にほ".into(), 6, 6);
                method.commit(ime.serial);
                ime.step = 1;
                println!("composed");
            }
            1 => {
                method.commit_string("日本".into());
                method.commit(ime.serial);
                ime.step = 2;
                println!("committed");
            }
            2 if ime.surrounding.as_ref().is_some_and(|(t, c)| t == "日本" && *c == 6) => {
                method.delete_surrounding_text(3, 0);
                method.commit_string("語".into());
                method.commit(ime.serial);
                ime.step = 3;
                println!("redone");
            }
            _ => {}
        }
        let _ = conn.flush();
    }
}

impl Dispatch<ZwpInputMethodV2, ()> for Ime {
    fn event(ime: &mut Self, _: &ZwpInputMethodV2, event: zwp_input_method_v2::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwp_input_method_v2::Event::Activate => ime.pending_active = Some(true),
            zwp_input_method_v2::Event::Deactivate => ime.pending_active = Some(false),
            zwp_input_method_v2::Event::SurroundingText { text, cursor, .. } => ime.pending_surrounding = Some((text, cursor)),
            zwp_input_method_v2::Event::ContentType { hint, purpose } => {
                println!("content {} {}", u32::from(hint), u32::from(purpose));
            }
            zwp_input_method_v2::Event::Done => {
                ime.serial += 1;
                if let Some(active) = ime.pending_active.take() {
                    ime.active = active;
                    println!("{}", if active { "activated" } else { "deactivated" });
                }
                if let Some((text, cursor)) = ime.pending_surrounding.take() {
                    println!("surrounding {text} {cursor}");
                    ime.surrounding = Some((text, cursor));
                }
            }
            zwp_input_method_v2::Event::Unavailable => {
                println!("unavailable");
                std::process::exit(1);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Ime {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for Ime {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: <WlSeat as smithay_client_toolkit::reexports::client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpInputMethodManagerV2, ()> for Ime {
    fn event(
        _: &mut Self,
        _: &ZwpInputMethodManagerV2,
        _: <ZwpInputMethodManagerV2 as smithay_client_toolkit::reexports::client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
