//! The winit checkers test app (`backends/winit/examples/shared/checkers.rs`)
//! on real winit 0.31, drawn with softbuffer: run through the Wayland
//! bridge, its pictures must match the same app on pw-winit pixel for
//! pixel (`testkit/tests/toolkits.rs`).

#[path = "../../../backends/winit/examples/shared/checkers.rs"]
mod checkers;

use std::{num::NonZeroU32, sync::Arc};

use winit_core::window::Window;

type Win = Arc<dyn Window>;

/// Pictures through softbuffer: BGRX bytes are softbuffer's 0RGB words.
#[derive(Default)]
struct Soft {
    surface: Option<(softbuffer::Context<Win>, softbuffer::Surface<Win, Win>)>,
}

impl checkers::Present for Soft {
    fn present(&mut self, window: &Win, width: u32, height: u32, pixels: &[u8]) {
        if self.surface.is_none() {
            let made = softbuffer::Context::new(window.clone())
                .and_then(|context| softbuffer::Surface::new(&context, window.clone()).map(|surface| (context, surface)));
            match made {
                Ok(s) => self.surface = Some(s),
                Err(e) => return eprintln!("softbuffer: {e}"),
            }
        }
        let Some((_, surface)) = &mut self.surface else { return };
        let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) else { return };
        if let Err(e) = surface.resize(w, h) {
            return eprintln!("resize: {e}");
        }
        let mut buffer = match surface.buffer_mut() {
            Ok(b) => b,
            Err(e) => return eprintln!("buffer: {e}"),
        };
        for (word, bgrx) in buffer.iter_mut().zip(pixels.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*bgrx) & 0x00ff_ffff;
        }
        if let Err(e) = buffer.present() {
            eprintln!("present: {e}");
        }
    }
}

fn main() {
    let event_loop = match winit::event_loop::EventLoop::new() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("no display: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = event_loop.run_app(checkers::App::new(Soft::default())) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
