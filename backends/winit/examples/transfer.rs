//! winit's data transfer through pw-winit, for tests (as
//! `backends/sdl/tests/clipboard.c`): copies "copied in winit" and selects
//! "selected in winit" at start;
//! a key pastes the session's clipboard; drops of files or text are taken;
//! a secondary-button press drags "dragged from winit". Prints:
//!   copied | pasted: T | dropped file: URI | dropped text: T |
//!   drag started | drag ended ACTION | drag cancelled | quit

use pw_winit::EventLoop;
use winit_core::{
    application::ApplicationHandler,
    data_transfer::{DataTransferId, DataTransferSendBuilder, TypeHint},
    event::{ButtonSource, ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, DndAction},
    window::{WindowAttributes, WindowId},
};

#[derive(Default)]
struct App {
    window: Option<Box<dyn winit_core::window::Window>>,
    /// The drag over the window, and whether it's files.
    drag: Option<(DataTransferId, bool)>,
}

impl App {
    fn draw(&self) {
        let Some(window) = &self.window else { return };
        let size = window.surface_size();
        let pixels = vec![0x80; (size.width * size.height * 4) as usize];
        let window = window.cast_ref::<pw_winit::Window>().expect("a pw-winit window");
        if let Err(e) = window.present(size.width, size.height, &pixels, &[]) {
            eprintln!("present: {e}");
        }
    }
}

impl ApplicationHandler for App {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        let attributes = WindowAttributes::default().with_title("winit transfer").with_surface_size(dpi::LogicalSize::new(160.0, 128.0));
        match event_loop.create_window(attributes) {
            Ok(window) => {
                self.window = Some(window);
                self.draw();
            }
            Err(e) => {
                eprintln!("create_window: {e}");
                return event_loop.exit();
            }
        }
        let copy = DataTransferSendBuilder::new(()).with_type(TypeHint::Plaintext, |_, _| Some("copied in winit".to_string())).build();
        let select = DataTransferSendBuilder::new(()).with_type(TypeHint::Plaintext, |_, _| Some("selected in winit".to_string())).build();
        let primary = event_loop.primary_selection_ext().expect("the primary selection");
        match event_loop.set_clipboard(copy).and_then(|()| primary.set_primary_selection(select)) {
            Ok(()) => println!("copied"),
            Err(e) => eprintln!("set_clipboard: {e}"),
        }
    }

    fn window_event(&mut self, event_loop: &dyn ActiveEventLoop, window: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                println!("quit");
                event_loop.exit();
            }
            WindowEvent::SurfaceResized(_) | WindowEvent::RedrawRequested => self.draw(),
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let fetched = event_loop.clipboard().ok().flatten().map(|id| event_loop.fetch_data_transfer(id, &TypeHint::Plaintext));
                if !matches!(fetched, Some(Ok(_))) {
                    eprintln!("paste: nothing to fetch ({fetched:?})");
                }
            }
            WindowEvent::DragEntered { id, .. } => {
                let Ok(offer) = event_loop.data_transfer(id) else { return };
                let files = offer.has_type(&TypeHint::UriList);
                if files || offer.has_type(&TypeHint::Plaintext) {
                    self.drag = Some((id, files));
                    let _ = event_loop.set_valid_dnd_actions(id, &[DndAction::Copy]);
                }
            }
            WindowEvent::DragLeft { .. } => self.drag = None,
            WindowEvent::DragDropped { id, .. } => {
                if let Some((_, files)) = self.drag.filter(|(d, _)| *d == id) {
                    let ty = if files { TypeHint::UriList } else { TypeHint::Plaintext };
                    if let Err(e) = event_loop.fetch_data_transfer(id, &ty) {
                        eprintln!("fetch: {e}");
                    }
                }
            }
            WindowEvent::DataTransferReceived { id, value, .. } => match self.drag.take_if(|(d, _)| *d == id) {
                Some((_, true)) => value.try_as_uris().unwrap_or_default().iter().for_each(|u| println!("dropped file: {u}")),
                Some((_, false)) => println!("dropped text: {}", value.try_as_string().unwrap_or_default()),
                None => println!("pasted: {}", value.try_as_string().unwrap_or_default()),
            },
            WindowEvent::PointerButton { state: ElementState::Pressed, button: ButtonSource::Mouse(MouseButton::Right), .. } => {
                let data =
                    DataTransferSendBuilder::new(()).with_type(TypeHint::Plaintext, |_, _| Some("dragged from winit".to_string())).build();
                match event_loop.start_drag(window, data, &[DndAction::Copy, DndAction::Move], None) {
                    Ok(_) => println!("drag started"),
                    Err(e) => eprintln!("start_drag: {e}"),
                }
            }
            WindowEvent::OutgoingDragDropped { action, .. } => println!("drag ended {action:?}"),
            WindowEvent::OutgoingDragCanceled { .. } => println!("drag cancelled"),
            _ => {}
        }
    }
}

fn main() {
    let event_loop = match EventLoop::new("org.waymore.WinitTransfer") {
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
