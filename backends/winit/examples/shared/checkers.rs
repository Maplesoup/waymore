//! The checkers test app's logic (as `backends/sdl/tests/checkers.c`),
//! shared by `examples/checkers.rs` (on pw-winit) and `testkit/winit-twin`
//! (the same app on real winit 0.31, run through the Wayland bridge): 16 px
//! checks, a click paints its square red, and each event is printed for
//! tests:
//!   ready winit W H | resized W H | click X Y | key CODE | text T | wheel Y | quit
//!
//! Its icon is 16 x 16 half-transparent green.
//! Only presenting differs: [`Present`] puts BGRX pixels on the window.

use winit_core::{
    application::ApplicationHandler,
    event::{ElementState, Ime, MouseScrollDelta, WindowEvent},
    event_loop::ActiveEventLoop,
    keyboard::PhysicalKey,
    window::{Window, WindowAttributes, WindowId},
};

const SQUARE: u32 = 16;
const LIGHT: [u8; 4] = [0xd0, 0xe0, 0xe0, 0];
const DARK: [u8; 4] = [0x60, 0x40, 0x30, 0];
const RED: [u8; 4] = [0, 0, 0xff, 0];

/// Shows packed BGRX pixels, `width` x `height` physical pixels, on `window`.
pub trait Present {
    fn present(&mut self, window: &std::sync::Arc<dyn Window>, width: u32, height: u32, pixels: &[u8]);
}

pub struct App<P> {
    present: P,
    window: Option<std::sync::Arc<dyn Window>>,
    clicks: Vec<(u32, u32)>,
    pixels: Vec<u8>,
}

impl<P: Present> App<P> {
    pub fn new(present: P) -> Self {
        App { present, window: None, clicks: Vec::new(), pixels: Vec::new() }
    }

    fn draw(&mut self) {
        let Some(window) = &self.window else { return };
        let size = window.surface_size();
        let (w, h) = (size.width, size.height);
        if w == 0 || h == 0 {
            return;
        }
        self.pixels.resize((w * h * 4) as usize, 0);
        let row = (w * 4) as usize;
        for y in 0..h {
            // A square's rows are all alike: each copies the one above.
            if y % SQUARE != 0 {
                let at = y as usize * row;
                self.pixels.copy_within(at - row..at, at);
                continue;
            }
            for x in 0..w {
                let red = self.clicks.iter().any(|&(cx, cy)| cx / SQUARE == x / SQUARE && cy / SQUARE == y / SQUARE);
                let colour = if red {
                    RED
                } else if (x / SQUARE + y / SQUARE) % 2 == 1 {
                    DARK
                } else {
                    LIGHT
                };
                let i = ((y * w + x) * 4) as usize;
                self.pixels[i..i + 4].copy_from_slice(&colour);
            }
        }
        self.present.present(window, w, h, &self.pixels);
    }
}

impl<P: Present> ApplicationHandler for App<P> {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        // Its icon: 16 x 16, half-transparent green.
        let icon = winit_core::icon::RgbaIcon::new([0, 0xff, 0, 0x80].repeat(16 * 16), 16, 16).ok().map(winit_core::icon::Icon::from);
        let attributes = WindowAttributes::default()
            .with_title("winit checkers")
            .with_surface_size(dpi::LogicalSize::new(160.0, 128.0))
            .with_window_icon(icon);
        match event_loop.create_window(attributes) {
            Ok(window) => {
                self.window = Some(window.into());
                self.draw();
                println!("ready winit 160 128");
            }
            Err(e) => {
                eprintln!("create_window: {e}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &dyn ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                println!("quit");
                event_loop.exit();
            }
            WindowEvent::SurfaceResized(size) => {
                println!("resized {} {}", size.width, size.height);
                self.draw();
            }
            WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::PointerButton { state: ElementState::Pressed, position, .. } => {
                let (x, y) = (position.x as u32, position.y as u32);
                println!("click {x} {y}");
                self.clicks.push((x, y));
                self.draw();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    println!("key {code}");
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => println!("text {text}"),
            WindowEvent::MouseWheel { delta: MouseScrollDelta::PixelDelta(d), .. } => println!("wheel {}", d.y / 40.0),
            _ => {}
        }
    }
}
