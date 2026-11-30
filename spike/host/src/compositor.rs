//! Headless Smithay compositor. It never renders: on every commit it copies the
//! toplevel's shm buffer and hands it to the network thread. A window's frame
//! callbacks fire when its stream takes the previous frame, so apps draw at the
//! pace the network consumes, and go idle when no viewer is attached.

use std::{ffi::OsString, sync::Arc, time::Instant};

use anyhow::Result;
use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, KeyState},
    delegate_compositor, delegate_data_device, delegate_dmabuf, delegate_fractional_scale, delegate_output, delegate_seat,
    delegate_shm, delegate_viewporter, delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{PopupKind, PopupManager, utils::send_frames_surface_tree},
    input::{
        Seat, SeatHandler, SeatState,
        keyboard::{FilterResult, Keycode, XkbConfig},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        calloop::{
            EventLoop, Interest, Mode, PostAction,
            channel::{Channel, Event as ChannelEvent},
            generic::Generic,
        },
        wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{
            Client, Display, DisplayHandle, Resource,
            backend::ClientData,
            protocol::{wl_buffer::WlBuffer, wl_seat, wl_shm, wl_surface::WlSurface},
        },
    },
    utils::{SERIAL_COUNTER, Serial, Transform},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, Damage, SurfaceAttributes,
            with_states,
        },
        dmabuf::{DmabufFeedbackBuilder, DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
        fractional_scale::{FractionalScaleHandler, FractionalScaleManagerState, with_fractional_scale},
        output::{OutputHandler, OutputManagerState},
        selection::{
            SelectionHandler,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
        },
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            SurfaceCachedState, XdgToplevelSurfaceData,
            decoration::{XdgDecorationHandler, XdgDecorationState},
        },
        shm::{ShmHandler, ShmState, with_buffer_contents},
        socket::ListeningSocketSource,
        viewporter::ViewportCachedState,
    },
};
use spike_proto::{HostMsg, Pixels, ViewerMsg, WindowId};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

use crate::{
    net::{HostEvent, NetEvent, RawFrame},
    text_input::{CaretChange, TextInputs},
};
use smithay::reexports::{
    wayland_protocols::wp::text_input::zv3::server::{
        zwp_text_input_manager_v3::{self, ZwpTextInputManagerV3},
        zwp_text_input_v3::{self, ZwpTextInputV3},
    },
    wayland_server::{DataInit, Dispatch, GlobalDispatch, New},
};

/// Size offered to new windows until a viewer resizes them (logical pixels).
const INITIAL_SIZE: (i32, i32) = (1280, 800);

/// How the session presents itself to apps. A blind A/B against local apps
/// needs these to match the viewer's desktop: scale (text size), keyboard
/// layout and key repeat.
pub struct Options {
    /// Output scale. Apps that support fractional scaling (foot, GTK4) draw
    /// buffers at exactly this scale, which the viewer shows pixel for pixel.
    pub scale: f64,
    pub kb_layout: String,
    pub kb_variant: String,
    pub kb_options: Option<String>,
    /// Key repeat delay (ms) and rate (per second). Apps repeat keys themselves.
    pub repeat_delay: i32,
    pub repeat_rate: i32,
    /// Frames go to the hardware encoder: GPU apps' dmabufs are converted on
    /// the GPU and never read by the CPU. Otherwise they're downloaded.
    pub gpu_encode: bool,
    /// Import dmabufs through VA-API (else the CPU reads them).
    pub gpu_import: bool,
    /// Launch the command when the first viewer attaches instead of at start
    /// (the blind A/B: the app should visibly start up, as a local one does).
    pub launch_on_attach: bool,
}

/// A popup (menu, dropdown, tooltip) drawn into its toplevel's frame.
/// Spike shortcut: the real host doesn't composite (viewers place popups,
/// see the plan), but this is enough to judge menus in the blind A/B.
struct PopupLayer {
    popup: PopupSurface,
    window: WindowId,
    /// Top-left in the toplevel's (cropped) frame, buffer pixels.
    pos: (i32, i32),
    frame: RawFrame,
    /// The popup's window, logical pixels relative to the toplevel's window geometry.
    rect: smithay::utils::Rectangle<i32, smithay::utils::Logical>,
    /// Where the popup surface's (0, 0) sits in toplevel surface coordinates.
    surface_origin: (f64, f64),
}

struct Window {
    id: WindowId,
    toplevel: ToplevelSurface,
    /// Where the window geometry (the window minus client-side shadows) starts
    /// in the surface, in logical pixels. Frames are cropped to it, and
    /// pointer positions from the viewer are relative to it.
    origin: (i32, i32),
    /// Announced to viewers. Apps set their title and app id after creating
    /// the toplevel, so a window is announced with its first frame.
    announced: bool,
}

pub struct Host {
    start: Instant,
    display_handle: DisplayHandle,
    to_net: UnboundedSender<HostEvent>,
    /// True while a viewer is connected. Surfaces whose frames aren't streamed
    /// get their frame callbacks immediately while attached.
    attached: bool,
    /// Sequence number of the last input event applied (stamped onto captured frames).
    input_seq: u64,
    next_id: WindowId,
    windows: Vec<Window>,
    output: Output,
    /// Output scale: viewers send physical pixels, apps work in logical ones.
    scale: f64,
    /// Where each app's text caret is, for viewers' predicted keystrokes.
    text_inputs: TextInputs,
    /// Each window's latest frame without popups, and the popups drawn over it.
    toplevel_frames: std::collections::HashMap<WindowId, RawFrame>,
    /// The crop each window's latest frame was captured with: a new capture
    /// shares undamaged bands with it only if the crop is the same.
    toplevel_crops: std::collections::HashMap<WindowId, Option<(usize, usize, usize, usize)>>,
    popup_layers: Vec<PopupLayer>,
    /// The pointer is over a popup (so a click there doesn't dismiss it).
    pointer_on_popup: bool,
    /// GPU buffers (linux-dmabuf), so GPU-rendered apps run.
    dmabuf_state: DmabufState,
    /// VA-API import of dmabufs (made on the first one), and whether frames
    /// go to the hardware encoder.
    gpu: Option<spike_video::GpuPipeline>,
    gpu_encode: bool,
    gpu_import: bool,
    /// Each surface's latest dmabuf, held until its next commit: the GPU reads
    /// it asynchronously after capture, so the app mustn't reuse it yet.
    held_buffers: std::collections::HashMap<smithay::reexports::wayland_server::backend::ObjectId, WlBuffer>,
    /// A command waiting for the first viewer (`launch_on_attach`).
    pending_launch: Option<Vec<String>>,
    socket_name: OsString,

    compositor_state: CompositorState,
    xdg_shell_state: XdgShellState,
    shm_state: ShmState,
    seat_state: SeatState<Host>,
    data_device_state: DataDeviceState,
    popups: PopupManager,
    seat: Seat<Host>,
}

impl Host {
    fn window_by_surface(&self, surface: &WlSurface) -> Option<&Window> {
        self.windows.iter().find(|w| w.toplevel.wl_surface() == surface)
    }

    fn surface(&self, id: WindowId) -> Option<WlSurface> {
        self.windows.iter().find(|w| w.id == id).map(|w| w.toplevel.wl_surface().clone())
    }

    fn now_ms(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }

    fn notify(&self, msg: HostMsg) {
        let _ = self.to_net.send(HostEvent::Window(msg));
    }

    fn toplevel_title(toplevel: &ToplevelSurface) -> (String, String) {
        with_states(toplevel.wl_surface(), |states| {
            let data = states.data_map.get::<XdgToplevelSurfaceData>().unwrap().lock().unwrap();
            (data.title.clone().unwrap_or_default(), data.app_id.clone().unwrap_or_default())
        })
    }

    /// Copies a committed shm buffer, cropped to `crop` (buffer pixels: x, y,
    /// w, h) if given. With `prev` (the surface's previous frame, same size),
    /// only bands touching `damage` (buffer rows, inclusive) are copied and
    /// the rest are shared with `prev`.
    fn capture(
        buffer: &WlBuffer,
        input_seq: u64,
        crop: Option<(usize, usize, usize, usize)>,
        prev: Option<&Pixels>,
        damage: &[(i64, i64)],
    ) -> Option<RawFrame> {
        if get_dmabuf(buffer).is_ok() {
            unreachable!("dmabufs are captured by Host::capture_gpu");
        }
        let result = with_buffer_contents(buffer, |ptr, len, data| {
            if !matches!(data.format, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888) {
                warn!(format = ?data.format, "unsupported shm format");
                return None;
            }
            let (w, h, stride, offset) =
                (data.width as usize, data.height as usize, data.stride as usize, data.offset as usize);
            if w == 0 || h == 0 || stride < w * 4 || offset + stride * h > len {
                return None;
            }
            // SAFETY: bounds checked above; smithay guarantees ptr..ptr+len is mapped.
            let pool = unsafe { std::slice::from_raw_parts(ptr, len) };
            let (cx, cy, cw, ch) = crop
                .map(|(x, y, cw, ch)| (x.min(w - 1), y.min(h - 1), cw, ch))
                .map(|(x, y, cw, ch)| (x, y, cw.min(w - x).max(1), ch.min(h - y).max(1)))
                .unwrap_or((0, 0, w, h));
            let damaged = |first: usize, last: usize| damage.iter().any(|&(a, b)| a <= (cy + last) as i64 && b >= (cy + first) as i64);
            let pixels = Pixels::update(prev, cw as u32, ch as u32, damaged, |y, row| {
                let start = offset + (cy + y) * stride + cx * 4;
                row.copy_from_slice(&pool[start..start + cw * 4]);
            });
            Some(RawFrame { width: cw as u32, height: ch as u32, input_seq, pixels, gpu: None })
        });
        result.ok().flatten()
    }

    /// Fires the frame callbacks of `surface` and its subsurfaces.
    fn send_frames(&self, surface: &WlSurface) {
        send_frames_surface_tree(surface, &self.output, self.start.elapsed(), None, |_, _| Some(self.output.clone()));
    }

    fn handle_net(&mut self, event: NetEvent) {
        match event {
            NetEvent::Attached => {
                self.attached = true;
                info!("viewer attached: apps resume drawing");
                if let Some(command) = self.pending_launch.take() {
                    launch(&command, &self.socket_name);
                }
                // Wake every app, including ones waiting on a commit that carried no buffer.
                for w in &self.windows {
                    self.send_frames(w.toplevel.wl_surface());
                }
            }
            NetEvent::Detached => {
                self.attached = false;
                info!("viewer detached: apps idle until reattach");
            }
            NetEvent::FrameTaken(id) => {
                if let Some(surface) = self.surface(id) {
                    self.send_frames(&surface);
                }
            }
            NetEvent::Input { seq, msg } => {
                tracing::trace!(seq, "input applied");
                self.handle_input(msg);
                self.input_seq = seq;
            }
        }
    }

    fn focus(&mut self, id: WindowId, serial: Serial) {
        let Some(surface) = self.surface(id) else { return };
        let keyboard = self.seat.get_keyboard().unwrap();
        if keyboard.current_focus().as_ref() == Some(&surface) {
            return;
        }
        keyboard.set_focus(self, Some(surface), serial);
        for w in &self.windows {
            w.toplevel.with_pending_state(|s| {
                if w.id == id {
                    s.states.set(xdg_toplevel::State::Activated);
                } else {
                    s.states.unset(xdg_toplevel::State::Activated);
                }
            });
            w.toplevel.send_pending_configure();
        }
    }

    fn handle_input(&mut self, msg: ViewerMsg) {
        let serial = SERIAL_COUNTER.next_serial();
        let time = self.now_ms();
        match msg {
            ViewerMsg::Hello { .. } => {}
            ViewerMsg::Focus { window } => self.focus(window, serial),
            ViewerMsg::Key { window, evdev, pressed } => {
                self.focus(window, serial);
                let state = if pressed { KeyState::Pressed } else { KeyState::Released };
                let keyboard = self.seat.get_keyboard().unwrap();
                // evdev -> xkb keycode is +8.
                keyboard.input::<(), _>(self, Keycode::from(evdev + 8), state, serial, time, |_, _, _| {
                    FilterResult::Forward
                });
            }
            ViewerMsg::PointerMove { window, x, y } => {
                let Some(surface) = self.surface(window) else { return };
                // Every window sits at the global origin; the viewer sends surface-local coords.
                let pointer = self.seat.get_pointer().unwrap();
                let origin = self.windows.iter().find(|w| w.id == window).map_or((0, 0), |w| w.origin);
                let location = (x / self.scale + origin.0 as f64, y / self.scale + origin.1 as f64);
                // Topmost popup under the pointer, else the toplevel.
                let (wx, wy) = ((x / self.scale) as i32, (y / self.scale) as i32);
                let hit = self
                    .popup_layers
                    .iter()
                    .rev()
                    .find(|l| l.window == window && l.rect.contains((wx, wy)))
                    .map(|l| (l.popup.wl_surface().clone(), l.surface_origin));
                self.pointer_on_popup = hit.is_some();
                let focus = hit.unwrap_or((surface, (0.0, 0.0)));
                let event = MotionEvent { location: location.into(), serial, time };
                pointer.motion(self, Some((focus.0, focus.1.into())), &event);
                pointer.frame(self);
            }
            ViewerMsg::PointerButton { window, button, pressed } => {
                if pressed {
                    self.focus(window, serial);
                    // A click outside a window's popups dismisses them, as a desktop does.
                    if !self.pointer_on_popup {
                        for layer in self.popup_layers.iter().filter(|l| l.window == window) {
                            layer.popup.send_popup_done();
                        }
                    }
                }
                let state = if pressed { ButtonState::Pressed } else { ButtonState::Released };
                let pointer = self.seat.get_pointer().unwrap();
                pointer.button(self, &ButtonEvent { button, state, serial, time });
                pointer.frame(self);
            }
            ViewerMsg::Scroll { dx, dy, .. } => {
                // Wheel steps arrive as 15 units each; browsers scroll by the
                // discrete step (value120: 120 per notch), terminals by the value.
                let mut frame = AxisFrame::new(time).source(AxisSource::Wheel);
                if dx != 0.0 {
                    frame = frame.value(Axis::Horizontal, dx).v120(Axis::Horizontal, (dx / 15.0 * 120.0).round() as i32);
                }
                if dy != 0.0 {
                    frame = frame.value(Axis::Vertical, dy).v120(Axis::Vertical, (dy / 15.0 * 120.0).round() as i32);
                }
                let pointer = self.seat.get_pointer().unwrap();
                pointer.axis(self, frame);
                pointer.frame(self);
            }
            ViewerMsg::Resize { window, width, height } => {
                if let Some(w) = self.windows.iter().find(|w| w.id == window) {
                    // The viewer sends physical pixels; apps are configured in logical ones.
                    let logical = |px: u32| (px as f64 / self.scale).round() as i32;
                    w.toplevel.with_pending_state(|s| s.size = Some((logical(width), logical(height)).into()));
                    w.toplevel.send_pending_configure();
                }
            }
        }
    }
}

pub fn run(
    to_net: UnboundedSender<HostEvent>,
    from_net: Channel<NetEvent>,
    command: Vec<String>,
    options: Options,
) -> Result<()> {
    let mut event_loop: EventLoop<Host> = EventLoop::try_new()?;
    let display: Display<Host> = Display::new()?;
    let dh = display.handle();

    // Globals that only need to stay alive for the life of the event loop.
    let _xdg_decoration_state = XdgDecorationState::new::<Host>(&dh);
    let _output_manager_state = OutputManagerState::new_with_xdg_output::<Host>(&dh);
    // mpv's shm output requires it. Capture ignores viewports: apps that use it
    // here (mpv) draw buffers at window size anyway.
    let _viewporter_state = smithay::wayland::viewporter::ViewporterState::new::<Host>(&dh);
    // Fractional scaling: apps draw at exactly the output scale (with a viewport
    // back to logical size), so their buffers are already in viewer pixels.
    let _fractional_scale_state = FractionalScaleManagerState::new::<Host>(&dh);
    // linux-dmabuf v4 with default feedback naming the GPU's render node, so
    // GPU-rendered apps (GTK 4, Chromium, mpv --vo=gpu) can share buffers.
    // Spike phase A: only the linear layout is offered, so capture can read
    // the buffer with the CPU (zero-copy encode from tiled buffers is phase B).
    let mut dmabuf_state = DmabufState::new();
    let _dmabuf_global = render_node_dev()
        .and_then(|dev| {
            use smithay::backend::allocator::{Format, Fourcc, Modifier};
            let formats = [Fourcc::Argb8888, Fourcc::Xrgb8888].map(|code| Format { code, modifier: Modifier::Linear });
            DmabufFeedbackBuilder::new(dev, formats).build().ok()
        })
        .map(|feedback| dmabuf_state.create_global_with_default_feedback::<Host>(&dh, &feedback));
    if _dmabuf_global.is_none() {
        warn!("no render node: GPU apps will fall back to shared memory");
    }
    // Our own text-input-v3 (see text_input.rs): apps report their text caret.
    dh.create_global::<Host, ZwpTextInputManagerV3, _>(1, ());

    let mut seat_state = SeatState::new();
    let mut seat: Seat<Host> = seat_state.new_wl_seat(&dh, "spike");
    let xkb = XkbConfig {
        layout: &options.kb_layout,
        variant: &options.kb_variant,
        options: options.kb_options.clone(),
        ..XkbConfig::default()
    };
    let (delay, rate) = (options.repeat_delay, options.repeat_rate);
    if let Err(e) = seat.add_keyboard(xkb, delay, rate) {
        // Desktop-specific xkb options may not exist here: drop them, keep the layout.
        warn!("keymap with options {:?} failed ({e}); retrying without options", options.kb_options);
        let xkb = XkbConfig { layout: &options.kb_layout, variant: &options.kb_variant, ..XkbConfig::default() };
        seat.add_keyboard(xkb, delay, rate)?;
    }
    seat.add_pointer();

    // A virtual 1080p output so clients have a scale and refresh to work with.
    let output = Output::new(
        "spike-0".into(),
        PhysicalProperties { size: (0, 0).into(), subpixel: Subpixel::Unknown, make: "spike".into(), model: "virtual".into() },
    );
    let _output_global = output.create_global::<Host>(&dh);
    let mode = OutputMode { size: (1920, 1080).into(), refresh: 60_000 };
    let scale = if options.scale == 1.0 { Scale::Integer(1) } else { Scale::Fractional(options.scale) };
    output.change_current_state(Some(mode), Some(Transform::Normal), Some(scale), Some((0, 0).into()));
    output.set_preferred(mode);

    let socket = ListeningSocketSource::new_auto()?;
    let socket_name: OsString = socket.socket_name().to_os_string();
    let handle = event_loop.handle();
    handle
        .insert_source(socket, |stream, _, host| {
            if let Err(e) = host.display_handle.insert_client(stream, Arc::new(ClientState::default())) {
                warn!("client insert failed: {e}");
            }
        })
        .map_err(|e| e.error)?;
    handle
        .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, host| {
            // SAFETY: the display is never dropped while the source is registered.
            unsafe { display.get_mut().dispatch_clients(host).unwrap() };
            Ok(PostAction::Continue)
        })
        .map_err(|e| e.error)?;
    handle
        .insert_source(from_net, |event, _, host| {
            if let ChannelEvent::Msg(event) = event {
                host.handle_net(event);
            }
        })
        .map_err(|e| e.error)?;

    let mut host = Host {
        start: Instant::now(),
        compositor_state: CompositorState::new::<Host>(&dh),
        xdg_shell_state: XdgShellState::new::<Host>(&dh),
        shm_state: ShmState::new::<Host>(&dh, vec![]),
        data_device_state: DataDeviceState::new::<Host>(&dh),
        display_handle: dh,
        to_net,
        attached: false,
        input_seq: 0,
        next_id: 1,
        windows: Vec::new(),
        output,
        scale: options.scale,
        text_inputs: TextInputs::default(),
        pending_launch: options.launch_on_attach.then(|| command.clone()),
        dmabuf_state,
        gpu: None,
        gpu_encode: options.gpu_encode,
        gpu_import: options.gpu_import,
        held_buffers: std::collections::HashMap::new(),
        toplevel_frames: std::collections::HashMap::new(),
        toplevel_crops: std::collections::HashMap::new(),
        popup_layers: Vec::new(),
        pointer_on_popup: false,
        socket_name: socket_name.clone(),
        seat_state,
        popups: PopupManager::default(),
        seat,
    };

    info!(socket = ?socket_name, "compositor ready: run apps with WAYLAND_DISPLAY={}", socket_name.to_string_lossy());
    if !options.launch_on_attach {
        launch(&command, &socket_name);
    }

    event_loop.run(None, &mut host, |host| {
        let _ = host.display_handle.flush_clients();
    })?;
    Ok(())
}

/// The GPU's render node device number, for dmabuf feedback.
fn render_node_dev() -> Option<libc::dev_t> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/dev/dri/renderD128").ok().map(|m| m.rdev() as libc::dev_t)
}

/// Reads a linear dmabuf with the CPU (spike phase A), cropped like a shm buffer.
/// Times the read, since reading GPU-written memory is the cost being measured.
fn capture_dmabuf(dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf, input_seq: u64, crop: Option<(usize, usize, usize, usize)>) -> Option<RawFrame> {
    use smithay::backend::allocator::{Buffer, Modifier};
    use std::os::fd::AsRawFd;
    let format = dmabuf.format();
    if format.modifier != Modifier::Linear {
        warn!(?format, "non-linear dmabuf: not readable by the CPU in the spike");
        return None;
    }
    let (w, h) = (dmabuf.width() as usize, dmabuf.height() as usize);
    let fd = dmabuf.handles().next()?;
    let (offset, stride) = (dmabuf.offsets().next()? as usize, dmabuf.strides().next()? as usize);
    let len = offset + stride * h;
    let started = Instant::now();
    // SAFETY: mapping the client's buffer read-only for the length it declared;
    // unmapped below. DMA_BUF_IOCTL_SYNC brackets the read so the GPU has finished.
    unsafe {
        let ptr = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, fd.as_raw_fd(), 0);
        if ptr == libc::MAP_FAILED {
            warn!("mmap of dmabuf failed: {}", std::io::Error::last_os_error());
            return None;
        }
        #[repr(C)]
        struct DmaBufSync {
            flags: u64,
        }
        const SYNC_READ: u64 = 1;
        const SYNC_START: u64 = 0;
        const SYNC_END: u64 = 4;
        const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200; // _IOW('b', 0, u64)
        let sync = |flags: u64| libc::ioctl(fd.as_raw_fd(), DMA_BUF_IOCTL_SYNC, &DmaBufSync { flags });
        sync(SYNC_START | SYNC_READ);
        let pool = std::slice::from_raw_parts(ptr as *const u8, len);
        let (cx, cy, cw, ch) = crop
            .map(|(x, y, cw, ch)| (x.min(w - 1), y.min(h - 1), cw, ch))
            .map(|(x, y, cw, ch)| (x, y, cw.min(w - x).max(1), ch.min(h - y).max(1)))
            .unwrap_or((0, 0, w, h));
        let mut bgrx = Vec::with_capacity(cw * ch * 4);
        for row in cy..cy + ch {
            let start = offset + row * stride + cx * 4;
            bgrx.extend_from_slice(&pool[start..start + cw * 4]);
        }
        sync(SYNC_END | SYNC_READ);
        libc::munmap(ptr, len);
        debug!(width = cw, height = ch, read = ?started.elapsed(), "dmabuf captured");
        Some(RawFrame { width: cw as u32, height: ch as u32, input_seq, pixels: Pixels::from_packed(cw as u32, ch as u32, &bgrx), gpu: None })
    }
}

/// Starts the session's app, connected to this compositor.
fn launch(command: &[String], socket_name: &OsString) {
    if let Some((program, args)) = command.split_first() {
        match std::process::Command::new(program).args(args).env("WAYLAND_DISPLAY", socket_name).env_remove("DISPLAY").spawn() {
            Ok(child) => info!(pid = child.id(), %program, "launched"),
            Err(e) => warn!(%program, "launch failed: {e}"),
        }
    }
}

#[derive(Default)]
struct ClientState {
    compositor_state: CompositorClientState,
}

impl ClientData for ClientState {}

impl CompositorHandler for Host {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor_state
    }

    fn commit(&mut self, surface: &WlSurface) {
        // Initial configure for toplevels and popups.
        if let Some(window) = self.window_by_surface(surface)
            && !window.toplevel.is_initial_configure_sent()
        {
            window.toplevel.send_configure();
        }
        self.popups.commit(surface);
        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface)
            && !popup.is_initial_configure_sent()
        {
            let _ = popup.send_configure();
        }

        // The buffer, and the window geometry in buffer pixels: apps that draw
        // their own shadows (Chromium, GTK) put them outside it, and a desktop
        // never shows them as part of the window.
        // Damage accumulates over commits until taken, so it's taken with
        // each new buffer: the damage since the last captured one.
        let (buffer, geometry, damage, dst, buffer_scale) = with_states(surface, |states| {
            let mut attrs = states.cached_state.get::<SurfaceAttributes>();
            let attrs = attrs.current();
            let buffer_scale = attrs.buffer_scale;
            let buffer = attrs.buffer.take();
            let damage = if matches!(buffer, Some(BufferAssignment::NewBuffer(_))) { std::mem::take(&mut attrs.damage) } else { Vec::new() };
            let dst = states.cached_state.get::<ViewportCachedState>().current().dst;
            let geometry = states.cached_state.get::<SurfaceCachedState>().current().geometry;
            (buffer, geometry, damage, dst, buffer_scale)
        });
        let new_buffer = match buffer {
            Some(BufferAssignment::NewBuffer(buffer)) => Some(buffer),
            _ => None,
        };
        // Buffer pixels per logical pixel: from the viewport if the app uses
        // one (fractional scaling), else its integer buffer scale.
        let ratio = new_buffer.as_ref().and_then(|buffer| {
            let width = smithay::wayland::shm::with_buffer_contents(buffer, |_, _, d| d.width).ok()?;
            Some(dst.map_or(buffer_scale as f64, |d| width as f64 / d.w.max(1) as f64))
        });
        let crop = ratio.zip(geometry).map(|(ratio, g)| {
            let px = |v: i32| (v.max(0) as f64 * ratio).round() as usize;
            ((g.loc.x, g.loc.y), (px(g.loc.x), px(g.loc.y), px(g.size.w), px(g.size.h)))
        });
        // Damaged buffer rows (inclusive), a row wider each way for rounding.
        let damage_rows: Vec<(i64, i64)> = damage
            .iter()
            .map(|d| match d {
                Damage::Surface(r) => {
                    let ratio = ratio.unwrap_or(1.0);
                    ((r.loc.y as f64 * ratio).floor() as i64 - 1, ((r.loc.y + r.size.h) as f64 * ratio).ceil() as i64)
                }
                Damage::Buffer(r) => (r.loc.y as i64 - 1, (r.loc.y + r.size.h) as i64),
            })
            .collect();
        if let (Some((origin, _)), Some(w)) = (crop, self.windows.iter_mut().find(|w| w.toplevel.wl_surface() == surface)) {
            w.origin = origin;
        }
        if new_buffer.is_some()
            && let Some(w) = self.windows.iter_mut().find(|w| w.toplevel.wl_surface() == surface && !w.announced)
        {
            w.announced = true;
            let (id, (title, app_id)) = (w.id, Self::toplevel_title(&w.toplevel));
            info!(id, %title, %app_id, "window opened");
            self.notify(HostMsg::WindowNew { id, title, app_id });
        }
        // Toplevels are captured (subsurfaces aren't, in the spike); popups are
        // captured and drawn into their toplevel's frame.
        let crop_px = crop.map(|(_, c)| c);
        let is_dmabuf = new_buffer.as_ref().is_some_and(|b| get_dmabuf(b).is_ok());
        let capture_started = Instant::now();
        let window = self.window_by_surface(surface).map(|w| w.id);
        let captured = match &new_buffer {
            Some(b) if is_dmabuf => self.capture_gpu(b, crop_px),
            Some(b) => {
                let same_crop = |id: &WindowId| self.toplevel_crops.get(id) == Some(&crop_px);
                let prev = window.filter(same_crop).and_then(|id| self.toplevel_frames.get(&id)).map(|f| &f.pixels);
                let frame = Self::capture(b, self.input_seq, crop_px, prev, &damage_rows);
                if let Some(id) = window {
                    self.toplevel_crops.insert(id, crop_px);
                }
                frame
            }
            None => None,
        };
        let popup = match self.popups.find_popup(surface) {
            Some(PopupKind::Xdg(popup)) => Some(popup),
            _ => None,
        };
        if let Some(buffer) = new_buffer {
            if is_dmabuf {
                // Release the previous one instead: the GPU may still be reading this one.
                if let Some(previous) = self.held_buffers.insert(surface.id(), buffer) {
                    previous.release();
                }
            } else {
                buffer.release();
            }
        }
        match (window, popup, captured) {
            // Its frame callbacks fire once the stream takes this frame.
            (Some(id), _, Some(frame)) => {
                let copied = self.toplevel_frames.get(&id).map_or(usize::MAX, |prev| frame.pixels.bands_not_shared_with(&prev.pixels));
                tracing::trace!(window = id, input_seq = frame.input_seq, capture = ?capture_started.elapsed(), copied_bands = copied, "commit captured");
                self.toplevel_frames.insert(id, frame);
                self.send_composite(id);
            }
            (None, Some(popup), Some(frame)) => {
                let popup_geo = crop.map_or((0, 0), |(origin, _)| origin);
                self.update_popup(popup, frame, popup_geo);
                if self.attached {
                    self.send_frames(surface);
                }
            }
            // Nothing streamed for this commit, so don't hold the app back.
            _ if self.attached => self.send_frames(surface),
            _ => {}
        }
    }
}

impl BufferHandler for Host {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for Host {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl XdgShellHandler for Host {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, toplevel: ToplevelSurface) {
        let id = self.next_id;
        self.next_id += 1;
        toplevel.with_pending_state(|s| {
            s.size = Some(INITIAL_SIZE.into());
            s.states.set(xdg_toplevel::State::Activated);
            // Tiled on every edge: the viewer decides the size, so apps should fill
            // it exactly. Otherwise foot snaps to whole character cells and leaves a
            // strip the viewer has to clear (and a blind A/B can spot).
            for edge in [
                xdg_toplevel::State::TiledLeft,
                xdg_toplevel::State::TiledRight,
                xdg_toplevel::State::TiledTop,
                xdg_toplevel::State::TiledBottom,
            ] {
                s.states.set(edge);
            }
        });
        self.windows.push(Window { id, toplevel, origin: (0, 0), announced: false });
    }

    fn toplevel_destroyed(&mut self, toplevel: ToplevelSurface) {
        if let Some(pos) = self.windows.iter().position(|w| w.toplevel == toplevel) {
            let window = self.windows.remove(pos);
            info!(id = window.id, "window closed");
            if window.announced {
                self.notify(HostMsg::WindowClosed { id: window.id });
            }
        }
    }

    fn title_changed(&mut self, toplevel: ToplevelSurface) {
        if let Some(id) = self.window_by_surface(toplevel.wl_surface()).filter(|w| w.announced).map(|w| w.id) {
            let (title, _) = Self::toplevel_title(&toplevel);
            debug!(id, %title, "title changed");
            self.notify(HostMsg::WindowTitle { id, title });
        }
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        // Keep popups inside their toplevel (flip, slide, resize): the spike
        // draws them into the toplevel's frame, so anything outside is lost.
        // (The real design has viewers place popups against the screen.)
        let kind = PopupKind::Xdg(surface.clone());
        let parent_offset = smithay::desktop::get_popup_toplevel_coords(&kind);
        let window_size = smithay::desktop::find_popup_root_surface(&kind)
            .ok()
            .and_then(|root| self.windows.iter().find(|w| *w.toplevel.wl_surface() == root))
            .and_then(|w| w.toplevel.current_state().size)
            .unwrap_or_else(|| INITIAL_SIZE.into());
        let target = smithay::utils::Rectangle::new((-parent_offset.x, -parent_offset.y).into(), window_size);
        let geometry = positioner.get_unconstrained_geometry(target);
        debug!(?geometry, ?target, "popup created");
        surface.with_pending_state(|s| s.geometry = geometry);
        let _ = self.popups.track_popup(kind);
    }

    fn popup_destroyed(&mut self, surface: PopupSurface) {
        if let Some(pos) = self.popup_layers.iter().position(|l| l.popup == surface) {
            let layer = self.popup_layers.remove(pos);
            self.pointer_on_popup = false;
            self.send_composite(layer.window);
        }
    }

    fn reposition_request(&mut self, surface: PopupSurface, positioner: PositionerState, token: u32) {
        surface.with_pending_state(|s| {
            s.geometry = positioner.get_geometry();
            s.positioner = positioner;
        });
        surface.send_repositioned(token);
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {}
}

/// Viewers draw window chrome (design decision 4), so decorations are always server-side.
impl XdgDecorationHandler for Host {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.request_mode(toplevel, DecorationMode::ServerSide);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, _mode: DecorationMode) {
        toplevel.with_pending_state(|s| s.decoration_mode = Some(DecorationMode::ServerSide));
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.request_mode(toplevel, DecorationMode::ServerSide);
    }
}

impl SeatHandler for Host {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Host> {
        &mut self.seat_state
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let client = focused.and_then(|s| self.display_handle.get_client(s.id()).ok());
        set_data_device_focus(&self.display_handle, seat, client);
        // (Not the keyboard's own focus getter: the keyboard is locked while it calls us.)
        if let Some(old) = self.text_inputs.focus().cloned()
            && Some(&old) != focused
        {
            self.caret_changed(&old, CaretChange::Gone);
        }
        self.text_inputs.set_focus(focused);
    }
}

impl SelectionHandler for Host {
    type SelectionUserData = ();
}

impl DataDeviceHandler for Host {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.data_device_state
    }
}

impl ClientDndGrabHandler for Host {}
impl ServerDndGrabHandler for Host {}
impl OutputHandler for Host {}

impl DmabufHandler for Host {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_imported(&mut self, _global: &DmabufGlobal, _dmabuf: smithay::backend::allocator::dmabuf::Dmabuf, notifier: ImportNotifier) {
        // Nothing to import into: capture maps the buffer when it's committed.
        let _ = notifier.successful::<Host>();
    }
}

impl Host {
    /// Captures a dmabuf through VA-API: converted to an NV12 GPU frame for the
    /// hardware encoder (no CPU copy), or downloaded for CPU codecs. Falls back
    /// to reading it with the CPU if VA-API can't import it.
    fn capture_gpu(&mut self, buffer: &WlBuffer, crop: Option<(usize, usize, usize, usize)>) -> Option<RawFrame> {
        use smithay::backend::allocator::Buffer;
        use std::os::fd::AsRawFd;
        let dmabuf = get_dmabuf(buffer).ok()?;
        if !self.gpu_import {
            return capture_dmabuf(dmabuf, self.input_seq, crop);
        }
        if self.gpu.is_none() {
            match spike_video::GpuPipeline::new() {
                Ok(p) => self.gpu = Some(p),
                Err(e) => warn!("VA-API import unavailable ({e:#}); reading dmabufs with the CPU"),
            }
        }
        let format = dmabuf.format();
        let desc = spike_video::DmabufDesc {
            fd: dmabuf.handles().next()?.as_raw_fd(),
            width: dmabuf.width() as u32,
            height: dmabuf.height() as u32,
            fourcc: format.code as u32,
            modifier: u64::from(format.modifier),
            offset: dmabuf.offsets().next()?,
            pitch: dmabuf.strides().next()?,
        };
        let (input_seq, gpu_encode) = (self.input_seq, self.gpu_encode);
        let Some(gpu) = self.gpu.as_mut() else { return capture_dmabuf(dmabuf, input_seq, crop) };
        let frame = if gpu_encode {
            // Spike: GPU frames aren't cropped to the window geometry.
            gpu.convert(&desc).map(|f| RawFrame { width: desc.width, height: desc.height, input_seq, pixels: Pixels::default(), gpu: Some(Arc::new(f)) })
        } else {
            gpu.download(&desc).map(|bgrx| {
                let (w, h) = (desc.width as usize, desc.height as usize);
                let (cx, cy, cw, ch) = crop
                    .map(|(x, y, cw, ch)| (x.min(w - 1), y.min(h - 1), cw, ch))
                    .map(|(x, y, cw, ch)| (x, y, cw.min(w - x).max(1), ch.min(h - y).max(1)))
                    .unwrap_or((0, 0, w, h));
                let bgrx = if (cx, cy, cw, ch) == (0, 0, w, h) {
                    bgrx
                } else {
                    (cy..cy + ch).flat_map(|row| bgrx[(row * w + cx) * 4..][..cw * 4].iter().copied()).collect()
                };
                RawFrame { width: cw as u32, height: ch as u32, input_seq, pixels: Pixels::from_packed(cw as u32, ch as u32, &bgrx), gpu: None }
            })
        };
        match frame {
            Ok(frame) => {
                debug!(gpu = gpu_encode, took = ?gpu.last, width = desc.width, height = desc.height, "dmabuf imported");
                Some(frame)
            }
            Err(e) => {
                warn!("VA-API import failed ({e:#}); reading with the CPU");
                capture_dmabuf(dmabuf, input_seq, crop)
            }
        }
    }

    /// Records a popup's new frame and redraws its toplevel. `popup_geo` is
    /// the popup's own window geometry origin in its surface (shadows).
    fn update_popup(&mut self, popup: PopupSurface, frame: RawFrame, popup_geo: (i32, i32)) {
        let kind = PopupKind::Xdg(popup.clone());
        let Some((id, origin)) = smithay::desktop::find_popup_root_surface(&kind)
            .ok()
            .and_then(|root| self.windows.iter().find(|w| *w.toplevel.wl_surface() == root).map(|w| (w.id, w.origin)))
        else {
            return;
        };
        // The popup's position relative to its parent (from the positioner, as committed).
        let placed = with_states(popup.wl_surface(), |states| {
            states.data_map.get::<smithay::wayland::shell::xdg::XdgPopupSurfaceData>().unwrap().lock().unwrap().current.geometry
        });
        let loc = smithay::desktop::get_popup_toplevel_coords(&kind) + placed.loc;
        let size = placed.size;
        debug!(window = id, ?loc, ?size, width = frame.width, height = frame.height, "popup frame");
        let px = |v: i32| (v as f64 * self.scale).round() as i32;
        let layer = PopupLayer {
            popup: popup.clone(),
            window: id,
            pos: (px(loc.x), px(loc.y)),
            frame,
            rect: smithay::utils::Rectangle::new(loc, size),
            surface_origin: ((origin.0 + loc.x - popup_geo.0) as f64, (origin.1 + loc.y - popup_geo.1) as f64),
        };
        match self.popup_layers.iter_mut().find(|l| l.popup == popup) {
            Some(existing) => *existing = layer,
            None => self.popup_layers.push(layer),
        }
        self.send_composite(id);
    }

    /// Sends a window's latest frame with its popups drawn over it.
    fn send_composite(&self, id: WindowId) {
        let Some(base) = self.toplevel_frames.get(&id) else { return };
        let started = Instant::now();
        let layers: Vec<&PopupLayer> = self.popup_layers.iter().filter(|l| l.window == id).collect();
        let mut frame = RawFrame {
            width: base.width,
            height: base.height,
            input_seq: base.input_seq,
            pixels: base.pixels.clone(),
            gpu: base.gpu.clone(),
        };
        // Spike: popups aren't drawn over GPU frames.
        let layers = if frame.gpu.is_some() { Vec::new() } else { layers };
        if !layers.is_empty() {
            frame.input_seq = self.input_seq;
        }
        let (fw, fh) = (frame.width as i32, frame.height as i32);
        for layer in layers {
            let (pw, ph) = (layer.frame.width as i32, layer.frame.height as i32);
            for row in 0..ph {
                let y = layer.pos.1 + row;
                if !(0..fh).contains(&y) {
                    continue;
                }
                let x0 = layer.pos.0.max(0);
                let x1 = (layer.pos.0 + pw).min(fw);
                if x1 <= x0 {
                    continue;
                }
                let src = &layer.frame.pixels.row(row as usize)[((x0 - layer.pos.0) * 4) as usize..][..((x1 - x0) * 4) as usize];
                frame.pixels.row_mut(y as usize)[(x0 * 4) as usize..][..src.len()].copy_from_slice(src);
            }
        }
        tracing::trace!(window = id, took = ?started.elapsed(), "composited");
        let _ = self.to_net.send(HostEvent::Frame { id, frame });
    }

    /// Tells the viewer where the window's text caret is now, in physical
    /// pixels, stamped with the last input applied.
    fn caret_changed(&self, surface: &WlSurface, change: CaretChange) {
        let Some(window) = self.window_by_surface(surface).map(|w| w.id) else { return };
        let px = |v: i32| (v as f64 * self.scale).round() as i32;
        let rect = match change {
            CaretChange::Moved(r) => Some((px(r.loc.x), px(r.loc.y), px(r.size.w), px(r.size.h))),
            CaretChange::Gone => None,
        };
        self.notify(HostMsg::Caret { window, rect, input_seq: self.input_seq });
    }
}

impl GlobalDispatch<ZwpTextInputManagerV3, ()> for Host {
    fn bind(_: &mut Host, _: &DisplayHandle, _: &Client, resource: New<ZwpTextInputManagerV3>, _: &(), init: &mut DataInit<'_, Host>) {
        init.init(resource, ());
    }
}

impl Dispatch<ZwpTextInputManagerV3, ()> for Host {
    fn request(
        host: &mut Host,
        _: &Client,
        _: &ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        _: &(),
        _: &DisplayHandle,
        init: &mut DataInit<'_, Host>,
    ) {
        if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
            let object = init.init(id, ());
            host.text_inputs.add(object);
        }
    }
}

impl Dispatch<ZwpTextInputV3, ()> for Host {
    fn request(
        host: &mut Host,
        _: &Client,
        object: &ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Host>,
    ) {
        if let Some((surface, change)) = host.text_inputs.request(object, request) {
            host.caret_changed(&surface, change);
        }
    }

    fn destroyed(host: &mut Host, _: smithay::reexports::wayland_server::backend::ClientId, object: &ZwpTextInputV3, _: &()) {
        host.text_inputs.remove(object);
    }
}

impl FractionalScaleHandler for Host {
    fn new_fractional_scale(&mut self, surface: WlSurface) {
        let scale = self.scale;
        with_states(&surface, |states| with_fractional_scale(states, |fs| fs.set_preferred_scale(scale)));
    }
}

delegate_compositor!(Host);
delegate_shm!(Host);
delegate_xdg_shell!(Host);
delegate_xdg_decoration!(Host);
delegate_seat!(Host);
delegate_data_device!(Host);
delegate_output!(Host);
delegate_viewporter!(Host);
delegate_fractional_scale!(Host);
delegate_dmabuf!(Host);
