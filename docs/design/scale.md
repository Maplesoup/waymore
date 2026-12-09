# Scale (AP/VP draft 35)

An app should draw at the scale of the screen its window is seen on: a window on a 2× laptop panel drawn at 1 and stretched is blurry, and one on a 1.5× screen should get exactly 1.5. AP's `Configure` has carried a scale since draft 1, and pictures have said theirs, but until draft 35 the session always sent 1, because a viewer had no way to say what scale it shows a window at.

## Who decides

The driving viewer, as for sizes and states (`docs/design/session-semantics.md`, `window-states.md`). It knows where the window is on its desktop: the desktop's preferred scale for the native window (Wayland's `wp_fractional_scale` or `wl_surface.preferred_buffer_scale`, winit's scale factor, a Windows or macOS window's backing scale). Other viewers scale the driver's pictures, as they already do for its sizes. Scale is per window, since a viewer's windows may sit on screens of different scales.

## The messages

- **VP, viewer to host:** `ResizeWindow` gains `scale`: the viewer's buffer pixels per logical pixel where the window is shown, fractional where the desktop's is. 0 on the wire, as an older viewer sends, reads as 1. The session keeps it with the size and states. A scale outside a quarter to eight closes the viewer, as a size out of range does (`SCALES` in `modules/session`).
- **AP, host to app:** `Configure`'s `scale`, unchanged in the schema, now carries the driving viewer's scale, with the size, and when the driver changes, the new driver's. A change of scale alone, at the same size, is a new `Configure`.

## Who does what

- **Session:** keeps each viewer's size, scale and states per window, and applies the driver's: on its `ResizeWindow`, and on a handoff when any of them differ from what the app was last told. `hostctl resize` keeps the window's scale.
- **Viewer SDK:** `UiEvent::Resize` and `Viewer::resize_scaled` carry the scale (`resize` and `resize_with_states` send 1); C: `pw_viewer_resize_scaled`.
- **Reference viewer (`adapters/desktop-window`):** on Wayland, each toplevel's scale from the desktop (fractional or whole), sent when it or the size or states change; on winit, the scale factor with each resize (winit resizes when the scale changes). In desktop mode, the canvas's scale goes to every window it lays out. With the magnifier on, it sends the canvas's scale times the zoom, within a budget (`magnify::sharp_scale`, `docs/design/input-aids.md`), so zoomed text stays sharp. The canvas is composed at the desktop's scale.
- **Wayland bridge:** `Configure`'s scale goes to the toplevel's client as `wp_fractional_scale.preferred_scale`, exact, and as `wl_surface.preferred_buffer_scale` rounded up, for clients that draw whole scales only. Smithay sends each only on change. Popups get their parent's. X11 apps aren't told: Xwayland has no per-window scale.
- **libap:** already passes `Configure`'s scale (`Event::Configure`, `PwApEvent.scale`), and commits say the picture's scale.
- **SDL's driver:** windows created with `SDL_WINDOW_HIGH_PIXEL_DENSITY` take the scale as their pixel density (`GetWindowSizeInPixels`, `GetWindowContentScale`), so SDL sends `PIXEL_SIZE_CHANGED` and `DISPLAY_SCALE_CHANGED`, and framebuffers and GL surfaces are made at the new pixels. Commits, software and GPU alike, say the scale they're drawn at. Other windows draw a pixel per logical pixel, and viewers scale them.
- **pw-winit:** already turned a new scale into `ScaleFactorChanged` and a `SurfaceResized` at the physical size; now it gets one.

## Checked by

- The conformance case "window: the driving viewer's scale, told with the size": the driver's scale reaches the app, a new driver's replaces it, a non-driver's is ignored, a handoff applies a kept scale that differs only in scale, and a nonsense scale closes the viewer. Mutation-checked twice (Configure's scale fixed at 1; the handoff comparing without the scale).
- `proto`: a scale left out reads as 1; negative, NaN and infinite ones are refused.
- `testkit/tests/coexisting.rs`: a GTK 4 app through the bridge draws at 2, then at exactly 1.5 (pictures 600 and 450 pixels wide for 300 logical); and the whole way, a stand-in desktop going to scale 2 at the same size reaches the reference viewer, the session and the app behind it, which says it draws at 2. Mutation-checked: the bridge not telling the client, the viewer not reporting a scale change.
- Desktop mode's unit test: a new canvas scale reaches every window. Mutation-checked.
- SDL's (`backends/sdl/tests/cursor.c`: pixels 320×256 at 2, 150×75 at 1.5, pictures at those scales) and pw-winit's (`examples/a11y.rs`: scale 1.5, 240×192) toolkit tests. Mutation-checked: SDL's pixel-size hook unregistered, pw-winit's scale event not sent.

## Bounds

One `f64` per window in each viewer's record of sizes, which is bounded by the window limit as before. A viewer flipping scales costs what flipping sizes costs: one `Configure` each, and nothing queues.
