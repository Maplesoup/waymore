# Window states (AP/VP draft 34)

Apps ask to go fullscreen (a video player, a game, a browser's F11), to be maximized, or to be minimized, and they need to know which of these their window is in so they can draw for it (no rounded corners or shadows when maximized, no controls when fullscreen). Until draft 34 AP had none of this. The layout record had a fullscreen window per workspace (draft 30), but only a layout authority could set it, and apps were never told. The bridge dropped xdg_toplevel's requests.

## Who decides

Viewers draw windows (rule 5), so a viewer decides what a window's state is, as a compositor decides on Wayland. An app's request is a request. The driving viewer decides, the one that sizes windows (session semantics). Other viewers scale its pictures as they already do. That driver might be a windowed viewer making its native window fullscreen on its desktop, or, in desktop mode, the layout's authority putting the window over its workspace. Under role A, a desktop on waymore decides through the layout API like any other layout authority. There's no policy in the host.

## The messages

- **AP, app to host:** `RequestWindowState { window, state, on }`, with state FULLSCREEN, MAXIMIZED or MINIMIZED. `on` false asks to leave the state. Minimized has no off: a minimized window comes back when the user (or an activation token) brings it back, as on Wayland.
- **VP, host to viewer:** `WindowStateRequested { window, state, on }`, to the driving viewer only. The session keeps each window's latest wish for fullscreen and maximized (bounded: two bits per window). It sends them to a viewer when that viewer becomes the driver, so a viewer attaching later still knows the video wanted to be fullscreen.
- **VP, viewer to host:** `ResizeWindow` gains `fullscreen` and `maximized`: the viewer's window is now this size and in these states.
- **AP, host to app:** `Configure` gains `fullscreen` and `maximized`, from the driving viewer's `ResizeWindow`, so the size and the states that go with it arrive together (as in xdg's configure).

A viewer that can't, or won't, do what's asked sends nothing. The app keeps the state it was told. Minimizing has no answer, because the app isn't told it's minimized. A minimized window is hidden, so it costs no encoding and its app goes idle (draft 14's hidden windows).

## Who does what

- **Session (`modules/session`):** checks the window is the app's, keeps the wish, routes it to the driver (and to a new driver), and passes the driver's states into `Configure`.
- **libap:** `request_window_state`; `Event::Configure` carries the states. In the C ABI these are `pw_ap_request_window_state`, and a configure event's `button` field holds the states as bits (1 fullscreen, 2 maximized), so `PwApEvent` keeps its layout.
- **Viewer SDK:** `Presenter::state_requested`, and `Viewer::resize_with_states`. Presenters without states ignore the request.
- **Reference viewer (`adapters/desktop-window`):** on Wayland, `xdg_toplevel.set_fullscreen`, `set_maximized` and `set_minimized`, and the native window's configured states go back with its size. On winit, `set_fullscreen(Borderless)`, `set_maximized` and `set_minimized`. In desktop mode, fullscreen does what Super+F does (the workspace's fullscreen window in the layout record), and Super+F now tells the app it's fullscreen too. Maximized is a no-op there, since tiles already fill their place. Minimizing isn't a layout's yet, so desktop mode ignores it.
- **Wayland bridge:** xdg_toplevel's `set_fullscreen`/`unset_fullscreen`, `set_maximized`/`unset_maximized` and `set_minimized` become requests. Configure's states become xdg's `fullscreen` and `maximized` states alongside the tiled ones.
- **pw-winit:** `set_fullscreen` (any kind, as borderless), `set_maximized` and `set_minimized` ask; `fullscreen()` and `is_maximized()` answer from the last configure, which arrives as `SurfaceResized`.
- **SDL's driver:** `SetWindowFullscreen` asks for fullscreen (desktop fullscreen; SDL's exclusive modes are treated as desktop, since a viewer never changes its display's mode for an app), `MaximizeWindow`, `RestoreWindow` and `MinimizeWindow`. Configure's states become SDL's `ENTER_FULLSCREEN`/`LEAVE_FULLSCREEN` and `MAXIMIZED`/`RESTORED` window events.

## Checked by

- The conformance case "window: states asked by the app, decided by the driving viewer, told with the size": routed only to the driver, told with the size, asked again of a new driver, a non-driver's states ignored, another app's window refused. Mutation-checked twice (a new driver not asked, the states dropped from Configure).
- `testkit/tests/coexisting.rs`: a GTK 4 app (`testkit/apps/states.py`) goes fullscreen, leaves it and maximizes, through the bridge, and through the bridge and the reference viewer on a stand-in desktop whose xdg configures answer it. Mutation-checked: the bridge not setting xdg's states, the viewer not calling `set_fullscreen`.
- Desktop mode's unit test: Super+F and an app's request both tell the window it's fullscreen, and asking twice changes nothing. Mutation-checked.
- SDL's (`backends/sdl/tests/cursor.c`: F2 fullscreen in and out, F3 maximized) and pw-winit's (`examples/a11y.rs`: F2) toolkit tests. Both mutation-checked.

## Bounds

The session's per-window wish is two bits in the window's record, sized with the windows module's window limit. A request for a window that isn't the app's is ignored. VP's `WindowStateRequested` is one message per request. A viewer applies only the latest, so an app flipping fullscreen in a loop costs the driver what flips cost it, and nothing queues.
