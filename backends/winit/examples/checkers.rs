//! The checkers test app (as `backends/sdl/tests/checkers.c`), on winit's
//! API through pw-winit; the logic is `shared/checkers.rs`, which
//! `testkit/winit-twin` also runs on real winit through the Wayland bridge.

#[path = "shared/checkers.rs"]
mod checkers;

use pw_winit::EventLoop;

/// Pictures go to the host through `pw_winit::Window::present`.
struct ToHost;

impl checkers::Present for ToHost {
    fn present(&mut self, window: &std::sync::Arc<dyn winit_core::window::Window>, width: u32, height: u32, pixels: &[u8]) {
        let window = window.cast_ref::<pw_winit::Window>().expect("a pw-winit window");
        if let Err(e) = window.present(width, height, pixels, &[]) {
            eprintln!("present: {e}");
        }
    }
}

fn main() {
    let event_loop = match EventLoop::new("org.waymore.WinitCheckers") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("no host: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = event_loop.run_app(checkers::App::new(ToHost)) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
