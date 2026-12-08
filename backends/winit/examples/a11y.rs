//! A winit app's AccessKit tree through pw-winit, for tests: a window with
//! a "Press me" button and a "Pressed N times" text run. The button's Click
//! action (from a viewer's screen reader) counts. It also follows the
//! session's theme, shows a pointer cursor, and has a text field the input
//! method knows about (its caret, purpose and surrounding text). F2 asks
//! for fullscreen, and again to leave it. Prints:
//!   ready THEME | clicked N | theme THEME | fullscreen BOOL |
//!   scale FACTOR WIDTHxHEIGHT (a new scale factor, with the physical size) | quit

use std::sync::mpsc;

use accesskit::{
    Action, ActionHandler, ActionRequest, ActivationHandler, DeactivationHandler, Node, NodeId, Rect, Role, TreeInfo, TreeUpdate,
};
use pw_winit::{EventLoop, a11y::Adapter};
use winit_core::{
    application::ApplicationHandler,
    cursor::CursorIcon,
    event::WindowEvent,
    event_loop::{ActiveEventLoop, EventLoopProxy},
    window::{
        ImeCapabilities, ImeEnableRequest, ImeHint, ImePurpose, ImeRequest, ImeRequestData, ImeSurroundingText, WindowAttributes, WindowId,
    },
};

const WINDOW: NodeId = NodeId(0);
const BUTTON: NodeId = NodeId(1);
const LABEL: NodeId = NodeId(2);

fn label(count: u32) -> Node {
    let text = format!("Pressed {count} times");
    let mut n = Node::new(Role::TextRun);
    n.set_value(text.as_str());
    n.set_bounds(Rect { x0: 10.0, y0: 50.0, x1: 10.0 + 8.0 * text.len() as f64, y1: 66.0 });
    n.set_character_lengths(vec![1; text.len()]);
    n.set_character_widths(vec![8.0; text.len()]);
    n.set_word_starts(text.match_indices(' ').map(|(i, _)| (i + 1) as u8).collect::<Vec<_>>());
    n
}

fn tree(count: u32) -> TreeUpdate {
    let mut window = Node::new(Role::Window);
    window.set_label("winit a11y");
    window.set_children(vec![BUTTON, LABEL]);
    let mut button = Node::new(Role::Button);
    button.set_label("Press me");
    button.set_bounds(Rect { x0: 10.0, y0: 10.0, x1: 90.0, y1: 40.0 });
    button.add_action(Action::Click);
    button.add_action(Action::Focus);
    TreeUpdate {
        nodes: vec![(WINDOW, window), (BUTTON, button), (LABEL, label(count))],
        tree: Some(TreeInfo::new(WINDOW)),
        tree_id: accesskit::TreeId::ROOT,
        focus: BUTTON,
    }
}

struct Initial;
impl ActivationHandler for Initial {
    fn request_initial_tree(&mut self) -> Option<TreeUpdate> {
        Some(tree(0))
    }
}

/// Actions go to the loop, which handles them on its own thread.
struct Actions(mpsc::Sender<ActionRequest>, EventLoopProxy);
impl ActionHandler for Actions {
    fn do_action(&mut self, request: ActionRequest) {
        let _ = self.0.send(request);
        self.1.wake_up();
    }
}

struct Gone;
impl DeactivationHandler for Gone {
    fn deactivate_accessibility(&mut self) {}
}

struct App {
    window: Option<Box<dyn winit_core::window::Window>>,
    adapter: Option<Adapter>,
    actions: (mpsc::Sender<ActionRequest>, mpsc::Receiver<ActionRequest>),
    count: u32,
    /// Whether the window was fullscreen when last told its size.
    fullscreen: bool,
    /// A new scale factor, printed with the size that follows it.
    scale: Option<f64>,
}

impl ApplicationHandler for App {
    fn can_create_surfaces(&mut self, event_loop: &dyn ActiveEventLoop) {
        let attributes = WindowAttributes::default().with_title("winit a11y").with_surface_size(dpi::LogicalSize::new(160.0, 128.0));
        let window = match event_loop.create_window(attributes) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("create_window: {e}");
                return event_loop.exit();
            }
        };
        let actions = Actions(self.actions.0.clone(), event_loop.create_proxy());
        self.adapter = Adapter::with_direct_handlers(window.as_ref(), Initial, actions, Gone);
        window.set_cursor(CursorIcon::Pointer.into());
        let caps = ImeCapabilities::new().with_cursor_area().with_hint_and_purpose().with_surrounding_text();
        let data = ImeRequestData::default()
            .with_cursor_area(dpi::LogicalPosition::new(20.0, 30.0).into(), dpi::LogicalSize::new(2.0, 16.0).into())
            .with_hint_and_purpose(ImeHint::COMPLETION, ImePurpose::Email)
            .with_surrounding_text(ImeSurroundingText::new("me@exämple".into(), 3, 3).expect("short text"));
        let enable = ImeEnableRequest::new(caps, data).expect("data for each capability");
        if let Err(e) = window.request_ime_update(ImeRequest::Enable(enable)) {
            eprintln!("ime: {e}");
        }
        let size = window.surface_size();
        let pixels = vec![0xff; (size.width * size.height * 4) as usize];
        if let Some(w) = window.cast_ref::<pw_winit::Window>() {
            let _ = w.present(size.width, size.height, &pixels, &[]);
        }
        self.window = Some(window);
        println!("ready {:?}", event_loop.system_theme());
    }

    fn proxy_wake_up(&mut self, _: &dyn ActiveEventLoop) {
        while let Ok(request) = self.actions.1.try_recv() {
            if request.action == Action::Click && request.target_node == BUTTON {
                self.count += 1;
                println!("clicked {}", self.count);
                let count = self.count;
                if let Some(adapter) = &mut self.adapter {
                    adapter.update_if_active(|| TreeUpdate {
                        nodes: vec![(LABEL, label(count))],
                        tree: None,
                        tree_id: accesskit::TreeId::ROOT,
                        focus: BUTTON,
                    });
                }
            }
        }
    }

    fn window_event(&mut self, event_loop: &dyn ActiveEventLoop, _: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                println!("quit");
                event_loop.exit();
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state.is_pressed()
                    && !event.repeat
                    && event.physical_key == winit_core::keyboard::PhysicalKey::Code(winit_core::keyboard::KeyCode::F2) =>
            {
                if let Some(w) = &self.window {
                    w.set_fullscreen((!self.fullscreen).then_some(winit_core::monitor::Fullscreen::Borderless(None)));
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => self.scale = Some(scale_factor),
            WindowEvent::SurfaceResized(size) => {
                if let Some(scale) = self.scale.take() {
                    println!("scale {scale} {}x{}", size.width, size.height);
                }
                let now = self.window.as_ref().is_some_and(|w| w.fullscreen().is_some());
                if now != self.fullscreen {
                    self.fullscreen = now;
                    println!("fullscreen {now}");
                }
            }
            WindowEvent::ThemeChanged(theme) => {
                let window = self.window.as_ref().and_then(|w| w.theme());
                println!("theme {theme:?} {window:?}");
            }
            _ => {}
        }
    }
}

fn main() {
    let event_loop = match EventLoop::new("org.waymore.WinitA11y") {
        Ok(l) => l,
        Err(e) => {
            eprintln!("no host: {e}");
            std::process::exit(1);
        }
    };
    let app = App { window: None, adapter: None, actions: mpsc::channel(), count: 0, fullscreen: false, scale: None };
    if let Err(e) = event_loop.run_app(app) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
