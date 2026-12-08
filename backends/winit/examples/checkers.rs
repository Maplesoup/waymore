//! The checkers test app (as `backends/sdl/tests/checkers.c`), on winit's
//! API through pw-winit: 16 px checks, a click paints its square red, and
//! each event is printed for tests:
//!   ready winit W H | resized W H | click X Y | key CODE | text T | wheel Y | quit

use pw_winit::EventLoop;
use winit_core::{
    application::ApplicationHandler,
    event::{ElementState, Ime, MouseScrollDelta, WindowEvent},
    event_loop::ActiveEventLoop,
    keyboard::PhysicalKey,
    window::{WindowAttributes, WindowId},
};

const SQUARE: u32 = 16;
const LIGHT: [u8; 4] = [0xd0, 0xe0, 0xe0, 0];
const DARK: [u8; 4] = [0x60, 0x40, 0x30, 0];
const RED: [u8; 4] = [0, 0, 0xff, 0];

#[derive(Default)]
struct App {
    window: Option<Box<dyn winit_core::window::Window>>,
    pointer: (f64, f64),
    clicks: Vec<(u32, u32)>,
    pixels: Vec<u8>,
}

impl App {
    fn draw(&mut self) {
        let Some(window) = &self.window else { return };
        let size = window.surface_size();
        let (w, h) = (size.width, size.height);
        self.pixels.resize((w * h * 4) as usize, 0);
        for y in 0..h {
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
        let window = window.cast_ref::<pw_winit::Window>().expect("a pw-winit window");
        if let Err(e) = window.present(w, h, &self.pixels, &[]) {
            eprintln!("present: {e}");
        }
    }
}

impl ApplicationHandler for App {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        let attributes = WindowAttributes::default().with_title("winit checkers").with_surface_size(dpi::LogicalSize::new(160.0, 128.0));
        match event_loop.create_window(attributes) {
            Ok(window) => {
                self.window = Some(window);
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
            WindowEvent::PointerMoved { position, .. } => self.pointer = (position.x, position.y),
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

fn main() {
    let event_loop = match EventLoop::new("org.waymore.WinitCheckers") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("no host: {e}");
            std::process::exit(1);
        }
    };
    if let Err(e) = event_loop.run_app(App::default()) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
