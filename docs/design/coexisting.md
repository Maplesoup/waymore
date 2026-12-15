# Coexisting with a desktop

Stage 2 starts with migration step 1 ("coexist", `docs/plan.md`, "Migration path"): an app launched into the host shows up on an unchanged desktop, Hyprland first, as an ordinary window there. It is tiled, put on workspaces and matched by window rules. It also survives the compositor and the viewer, and can be reached from other machines. The reference viewer already showed each remote window as a native one, but three things kept it from feeling like the app itself.

## First slice (2026-12-03, AP/VP draft 9)

- **App ids.** Window rules match on the app id (Wayland) or class (X11). The bridge connects as one app for all its Wayland clients, and a browser's web apps share one process, so an app's id from its Hello isn't enough. A window now has its own:
  - set in `CreateWindow.app_id` (empty: the app's) and changed with `SetAppId`;
  - sent to viewers in `WindowAdded.app_id` (always filled in) and `WindowAppId`.
  
  The bridge passes each toplevel's own, and the reference viewer gives it to the native window (Wayland's app id and X11's class). winit sets a window's app id only when it creates the window, so a later change is logged and not applied. Apps set it before their first commit in practice.
- **Cursors.** There was no cursor in the protocol. `SetCursor` (AP) and `WindowCursor` (VP) carry, per window, either a CSS cursor keyword or the app's own picture:
  - Keywords are the same set as Wayland's cursor-shape-v1, winit's `CursorIcon` and every platform's named cursors, so viewers draw them from the local theme.
  - Pictures are 1 to 256 pixels a side, premultiplied BGRA, at a scale, with a hotspot.
  
  The host keeps each window's latest, so a viewer that attaches later gets it. Shapes are always kept. Pictures are kept up to `Limits::cursor_bytes` (16 MiB) in all; past it a picture still reaches the viewers attached, and later ones see the arrow until the cursor changes, which pointing at the window again usually does. The same cursor set again goes nowhere (apps set theirs each time the pointer enters).
  - **Bridge:** offers cursor-shape-v1 and maps its shapes one to one. A cursor surface's picture is read from its shared-memory buffer, with the hotspot from `wl_pointer.set_cursor`. An app may draw a cursor surface before naming it its cursor, so small surfaces' last pictures are kept (64).
  - **Reference viewer:** maps shapes onto winit's. It un-premultiplies pictures and scales them to logical size, since winit gives custom cursors no scale.
- **`hostrun`** (`tools/hostrun`). `hostrun foot` starts whatever isn't running yet, in the background, logging to `$XDG_RUNTIME_DIR/post-wayland/`:
  - the host, if its app socket doesn't answer;
  - the bridge on a fixed Wayland socket (`waymore-0`, new `--wayland-socket`), if nothing listens there;
  - a viewer, if none holds the viewer lock (viewers hold `viewer.lock` shared, so any number may run and the launcher can still tell).
  
  Then it becomes the app with `WAYLAND_DISPLAY` pointing at the bridge, and without `DISPLAY`, so an X11-only app fails visibly instead of bypassing the host.

Checked:
- **Tests:** proto round trips and refusals, session tests (app ids, the cursor limit and what's kept), the viewer SDK, the winit and bridge mappings, and a conformance case (the suite now covers 102 messages).
- **The launcher, end to end** in an isolated runtime directory: two `hostrun` runs, the second reusing the host and bridge the first started; foot's windows reached the host with their app ids (`foot`, and one set with `--app-id`).
- **On a real Hyprland (0.56):**
  - `hostrun foot` on the desktop: Hyprland listed the viewer's window with class `foot`, so rules on the class apply.
  - With the pointer moved over it, foot's text cursor reached Hyprland: foot asked through cursor-shape-v1, then the bridge, host and viewer carried it to winit's `set_cursor`.
  
  It was a one-off check. A headless Hyprland can't run here: 0.56 has no allocator without a GPU session and falls back to taking the seat. So repeatable checks wait for the nested-compositor CI.

The C ABIs carry both. libap has `pw_ap_set_app_id`, `pw_ap_set_cursor_shape` and `pw_ap_set_cursor_image`. The viewer's events have an `app_id`, and a cursor event with its shape, or a picture read with `pw_viewer_cursor_picture`.

## Second slice: popups and dialogs as windows (2026-12-03)

The bridge used to paint popups into their toplevel's picture, so a menu was clipped at its window's edge, and a dialog was a window like any other. The protocol has had parents, positioners and `PopupPlaced` since draft 6, so this slice is the bridge and the viewer.

- **Bridge.** A popup is an AP window of its own: role popup, its parent's window (a popup's parent may be a popup), xdg-positioner's rules as AP's positioner (the same edges, gravity and adjustment bits, in the parent's window geometry), the grab it asked for, and its toplevel's app id. Until a viewer says where it put it, the popup is configured where its rules alone put it; `PopupConfigured` becomes `xdg_popup.configure`. A viewer closing it (the desktop dismissed it) is `popup_done`. A toplevel with a parent is a dialog of it.
  - The host removes a window's children with it, so when a window goes, the bridge forgets its children's AP windows. A dialog still open in Wayland is made again at once on its own; popups can't outlive their parent there.
  - Keys and clicks go to the popup's own surface. A menu takes the keyboard; other popups leave it with their toplevel, which stays active.
- **Placement in the SDK** (`pw_viewer_sdk::place`): for viewers that place popups themselves, the xdg-positioner algorithm, pure. It finds the anchor point, applies gravity and offset, and then per axis flips (only if the flipped place fits), else slides (keeping the start edge in view), else resizes. Property tests check that a sliding popup that can fit ends inside, and that resizing only shrinks.
- **Reference viewer.** The window adapter (now `adapters/desktop-window`, `pw-desktop-window`) has two backends behind one presenter, sharing painting, keys, cursors and accessibility:
  - **Wayland** (smithay-client-toolkit), whenever `WAYLAND_DISPLAY` is set (`PW_VIEWER_BACKEND=winit` overrides). winit 0.30 can't make an `xdg_popup` or set a toplevel's parent, and patching that into winit means reworking its Wayland window type; the Linux guest viewer is the one viewer allowed Wayland anyway (CLAUDE.md).
    - Popups are the desktop's `xdg_popup`s, placed by the compositor from the app's rules, so they flip and slide at the screen's edges rather than the window's. A menu takes the desktop's popup grab with the latest input's serial, and the desktop dismissing it closes it in the app. A popup waits for its parent to be mapped (xdg-shell requires it, and a viewer attaching to a session learns of a window and its open menu at once).
    - Dialogs are children of their window (`xdg_toplevel.set_parent`), so the desktop floats them over it.
    - Pictures are drawn into shared memory at the compositor's preferred scale, fractional ones exactly (`wp_fractional_scale` with `wp_viewporter`).
    - Cursors use cursor-shape-v1, and an app's picture is a cursor surface (its premultiplied BGRA is `wl_shm`'s ARGB8888 as is).
    - Keys are W3C codes from evdev and names from XKB keysyms. There's an AccessKit (AT-SPI) adapter per toplevel.
  - **winit** elsewhere (X11; Windows and macOS later). Popups are borderless windows placed with `place` against the parent's monitor, override-redirect on X11. Their toplevel passes keys to its newest menu, and a press in another window or the toplevel losing focus dismisses menus. On X11, dialogs are their window's transients (`WM_TRANSIENT_FOR`, which winit can't set: said on an x11rb connection of the viewer's own, `adapters/desktop-window/src/x11.rs`) of the dialog window type.

Checked:
- **Bridge, end to end** (`testkit/tests/popups.rs`): a GTK 4 window opens a popover menu and a dialog by itself (`testkit/apps/popups.py`). A viewer core sees the popover as a popup of the window, with its rules (anchored under the button, gravity down, may slide and flip), its grab and the app's id, and sees the dialog as a dialog of the window. Its placement reaches GTK, and closing it closes the popover.
- **The reference viewer, end to end, without a desktop:** a second bridge stands in for the desktop (a real xdg-shell compositor) with its own host and a viewer core watching it. The viewer shows the popover as an `xdg_popup` of its window with a grab, and the dialog as a child toplevel, with the app's id. When the stand-in desktop dismisses the popup, GTK closes it, through both bridges and the viewer.
- **On the real Hyprland 0.56**, the viewer on a hidden special workspace, a popover without a grab, no input sent:
  - Hyprland placed the popup exactly where its rules put it (under the button).
  - The dialog floated as a child.
  - It also showed that the parent must be mapped before its popup (fixed above).
  - Hyprland put the dialog on a normal workspace although the viewer was on the special one.
- **Unit tests:** placement, painting, key names, buttons and cursor shapes.

## Popups that move (AP/VP draft 10)

GTK moves a popover after it's shown, with `xdg_popup.reposition`: when its window is resized (its anchor moves) or its content changes size. Before this, AP couldn't change a popup's rules once it was made.

- **Protocol.** `SetPositioner` (AP) gives a popup new rules; only a window made with a positioner may have them, anything else is the app's error. The host keeps the latest on the window (so `WindowAdded` carries it to a viewer attaching later) and sends `WindowPositioner` (VP). The driving viewer answers with `PopupPlaced` as for a new popup, which reaches the app as `PopupConfigured`.
- **Bridge.** `xdg_popup.reposition` is answered at once from the rules alone (`repositioned`, then a configure) and passed on as `SetPositioner`. The viewer's placement follows as another configure.
- **SDK.** `Effect::Repositioned` and `Presenter::repositioned`, with the window's new rules in `RemoteWindow::positioner`.
- **Reference viewer.** Wayland: `xdg_popup.reposition` with the new rules (xdg-shell 3; older desktops keep the popup where it was), and the desktop's configure goes back as `PopupPlaced`. winit: the popup is placed again and moved.
- **libap:** `Connection::set_positioner`. Neither C ABI has popups yet; they gain them together.

Checked: proto round trips and refusals, a session test (the latest rules for late viewers, refused for a window that isn't a popup), the SDK, a conformance case (the suite now covers 104 messages), and both end-to-end tests. In those, the GTK app widens its popover from 133 to 302 px after showing it. The new rules reach the watcher through the bridge, and through bridge, viewer (its own `xdg_popup.reposition`) and the stand-in desktop.

### Numbered rules (VP draft 41, 2026-12-14)

Under load, and on any slow path, the viewer's placement of a popup can cross the app's new rules. GTK widens a popover about 300 ms after drawing it; when the viewer's placement by the old rules reached the bridge after that, the bridge told GTK the old place and size, and GTK closed the popover. CI caught it on GNOME's Wayland and KWin's X11. Now the host numbers each popup's rules: 1 when it's made, one more for each `SetPositioner`. `WindowAdded.rules` and `WindowPositioner.rules` carry the number, and `PopupPlaced.rules` says which rules a placement was made by. The session drops a placement by rules since replaced; the viewer places the popup again by the new ones. 0 means not said, and is taken as before.
- **Viewers.** The SDK keeps `RemoteWindow::rules`, and `UiEvent::PopupPlaced` and `Viewer::popup_placed` carry the number the presenter placed by: a backend may answer rules the SDK has since replaced. The reference viewer's Wayland backend knows by the `repositioned` token which rules a configure answers; winit places synchronously with the number it was given; desktop mode's canvas (`desktop::Shown::rules`, `Canvas::repositioned`) the same, for both the reference viewer and the web page.
- **Checked:** a session test (dropped by replaced rules, or by rules not yet given; taken by the latest, or unsaid), the conformance case (the same through the harness), proto round trips; mutation-checked (without the session's filter, both fail).
- **Explained and fixed (2026-12-15):** on GNOME's Wayland (and once on KWin), under the suite's load, the screen kept the popover where it was before, at its old size, though the viewer had the desktop's configure for the new rules. The bridge answers new rules at once, so the app's picture at the new size can reach the viewer before the desktop's configure for them: the viewer drew it into the popup's old size and gave the picture back, and the configure that followed had nothing to draw, so it went unanswered for good. A popup's picture of another size than the desktop gave it is now kept until a configure draws it at its size. Checked by holding the viewer's reposition back 300 ms, which puts the picture first every time: all three Wayland popup tests fail without the fix, pass with it. The test also took GNOME's narrow placement as the first: the app may never hear it (a placement by rules replaced since is dropped), so it now takes the last placement after the app says it widened (`testkit/apps/popups.py`).

## The clipboard across the boundary (2026-12-03)

The host's broker (decision 27) has had the clipboard and the primary selection since draft 6, but nothing on either side was connected to it: the bridge offered nothing, and the viewer answered the host's requests empty.

- **Bridge** (`bridges/wayland/src/clipboard.rs`): wl_data_device and the primary selection (zwp_primary_selection) both connect to the broker.
  - **A client copies:** its types go to the host. At most the protocol's 64 are sent, each name at most 256 bytes. A copy carrying KDE's password-manager hint is marked sensitive, so it never leaves the session or outlives its app.
  - **The broker asks for a type:** it's read from the client through a pipe on its own thread, up to the broker's 16 MiB limit. Past that the answer is empty, since a cut copy would paste wrong.
  - **The session's selection changes:** it becomes the bridge's own selection on the seat. A client pasting asks the host, and the answer is written to the client's pipe on a thread. At most 64 pastes wait at once.
  - **Cleared selections:** when a client's selection is cleared (it quit), the session keeps its copy.
- **SDK.** `UiEvent::ClipboardOffer`, `ClipboardData` and `ClipboardRead` carry the device's side. `Presenter::clipboard_offered`, `clipboard_request` and `clipboard_contents` carry the session's. `Viewer::clipboard_offer` keeps a device's offer within the protocol (browsers offer many types). A presenter without a clipboard says so and the shell answers empty, as before.
- **Reference viewer, Wayland** (`adapters/desktop-window/src/wayland/clipboard.rs`): the session's selection becomes the viewer's own on the desktop, and the desktop's is offered to the session.
  - **Keyboard focus:** Wayland lets a client set the selection only while it has the keyboard. A change made while another program has it waits for the viewer's next focus; copying in a remote app happens in the viewer anyway.
  - **No echo:** the viewer's own selection coming back as an offer is ignored.
  - **Transfers:** reads from the desktop and writes to it run on threads, with the same limits as the bridge.
  - **Drag and drop** isn't carried yet.
- **winit backend:** no clipboard of winit's own. On an X display it has the X display's (below, 2026-12-14); elsewhere the shell answers the host empty, as before.

Checked (`testkit/tests/coexisting.rs`, with `testkit/apps/clipboard.py`, a GTK 4 window that copies once it has the keyboard and prints what it pastes):
- **Through the bridge:** the watcher clicks the window and the app copies. The watcher reads "copied in the session", then copies "from the device", which the app pastes.
- **Through the reference viewer onto the stand-in desktop**, both ways. The watcher on the desktop's host clicks the viewer's window. The click reaches the app and the app copies. The viewer, which now has the desktop's keyboard, makes that its own selection there, and the watcher reads it. Then the watcher's copy on the desktop is offered to the session by the viewer and read from the desktop when the broker asks, and the app pastes it.
- Five runs in a row; unit tests for the bridge's offer limits and read cap, and the SDK's offer limits.

- **The primary selection** (2026-12-15), on sway, KWin and GNOME, under both backends (`on_*_the_primary_selection_crosses_both_ways`, `on_*_x11_the_primary_selection_crosses_both_ways`): the app (`clipboard.py --primary`) sets its primary selection and the desktop's has it (`wl-paste --primary`, St's `PRIMARY`); the desktop sets its own and the app pastes it. Under winit it's the X display's `PRIMARY`, which each desktop's Xwayland carries to and from its own. Mutation-checked: the app setting its clipboard instead (all six fail), the Wayland backend dropping the primary selection (the three Wayland ones), and the X11 one using `CLIPBOARD` for it (the three X11 ones; GNOME's passed once in five such runs and never again).

Not yet checked: the real desktop's clipboard (checking it would overwrite yours).

## GPU buffers (AP draft 11, 2026-12-03)

Before this the bridge offered only shared memory, so GPU-rendered apps either drew on the CPU (GTK 4 fell back to Cairo) or read their pictures back themselves. Now an app can share GPU memory with the host, the way it shares memory, and the host reads the damaged rectangles on the GPU.

- **Protocol.** `AddBuffer` may describe a GPU buffer: size, pixel format, a layout (on Linux, the DRM format modifier) and one to four planes (offset, pitch). Its handles, one per plane (dmabuf descriptors), travel beside the message as shared memory's does (decision 7). A region's pixels may be in one (`GpuPixels`: the buffer and the top-left pixel); the host reads them while handling the commit and sends `CommitCopied` as for memory. The Welcome lists the GPU formats and layouts the host reads (each format once, at most 64 layouts each). A GPU buffer in a format or layout it didn't offer is the app's error, and the session closes the app.
- **Host** (`adapters/ap-socket/src/gpu.rs`). An EGL display on the render node (EGL_EXT_platform_device; Mesa's surfaceless platform otherwise) and a GLES 3 context with no surface. A buffer is imported on its first read (`EGL_LINUX_DMA_BUF_EXT` with its modifier, as a texture attached to a framebuffer) and kept until the app removes it. Each GPU region is read with `glReadPixels`: the GPU detiles and decompresses, and the CPU gets only the rectangle, from cached memory. The window model stages a commit's GPU regions through its port (`SharedMemory::stage_gpu`), then copies them into band buffers like shared memory. The formats offered are those EGL imports for XRGB8888 and ARGB8888 that a framebuffer can read (not the ones only external textures can sample). `pw-host --gpu-buffers off` turns it off for comparison. Where there's no render node or no dmabuf import, the host offers nothing and apps share memory, as before.
- **Bridge** (`bridges/wayland/src/gpu.rs`). linux-dmabuf is offered only if the host reads GPU buffers: XRGB8888 and ARGB8888 in the host's BGRX layouts, with the render node as the main device. A client's dmabuf goes to the host as it is; the bridge never touches its pixels. ARGB buffers are shared as BGRX, as shared memory's are, since the bridge doesn't show translucent windows yet. A dmabuf the host can't read (another format, more than four planes, upside down) is refused at import, so the client falls back. Buffers are held until the host has copied every commit naming them, as with memory.
- **libap.** `Connection::gpu_formats` and `Connection::add_gpu_buffer`. The C ABI doesn't have GPU buffers yet.

What it costs (this machine: Ryzen with Radeon 780M, Mesa 26.2):
- **4K, linear buffer** (`cargo test -p pw-ap-socket --release -- --ignored --nocapture read_costs`, p50 of 50 reads): the whole picture in 3.2 ms, a quarter of its rows in 0.67 ms, a line of text in 0.09 ms. Mapping a linear dmabuf and reading it with the CPU took 123 ms for the whole picture (`docs/upstream.md`). Shared memory takes 2.0 ms.
- **A GTK 4 window, tiled (AMD's modifiers), 1280×800**, animating with a viewer attached: 959 reads at 0.42 ms p50 and 1.61 ms p95. The first read of a buffer includes its import (about 5 ms).
- **Chromium** with its GPU on (`--ozone-platform=wayland`, a WebGL page), 1280×800: 190 reads at 0.30 ms p50 and 1.50 ms p95.

Checked:
- Proto round trips and refusals.
- The window model: GPU regions staged and read, beside inline ones in one commit, and refused outside the image, for an unknown buffer, or on a host that reads none.
- A session test: the formats offered, each once, and a layout not offered closes the app.
- A conformance case.
- The socket adapter's contract: one descriptor per plane, so the buffers after a GPU buffer get theirs.
- The reader on the real GPU: a linear dmabuf made with `/dev/udmabuf`, rectangles read back exactly.
- End to end (`testkit/apps/gpu.py`, GTK 4 with GSK's GL renderer, through the bridge to a host reading GPU buffers): the app shares a dmabuf in a tiled layout, and the window's middle pixel the host read is the app's colour exactly.

Not yet:
- **The render node is chosen by convention.** Host and bridge both take `$PW_RENDER_NODE`, else the first `/dev/dri/renderD*`. On machines with several GPUs, the host should pass its device beside the Welcome.
- **No zero-copy video encoding.** Lossy frames still encode from the host's CPU copy; the spike's zero-copy VA-API import (0.27 ms a 4K frame) needs a GPU frame path through the window model and the encoder.
- **The local VP path**, passing the buffers on to a local viewer (decision 9), is Stage 3. The local socket itself is built (`docs/design/local-vp.md`); passing the buffers through it isn't yet.
- **No explicit sync** (linux-drm-syncobj): reads rely on the dmabufs' implicit fences.
- **Untested here:** games.

## Bridged apps as apps of their own (2026-12-03)

The bridge was one AP connection for all its clients, so the host saw every legacy app as one: one identity, one set of limits, and a protocol error from any of them closed them all. Permissions and audio's mapping of streams to apps are per app, so that had to change first.

- **One connection per client.** A Wayland client becomes an app of the host's when its first window shows: its own connection, named by its toplevel's app id (else its process's name, from `/proc/<pid>/comm`). Its windows, buffers, commits, input serials, cursors, carets and accessibility updates go through it. The connection closes when the client disconnects, and the host then removes its windows.
- **Failures stay with their app.** If the host closes an app's connection, or refuses something it sent, the bridge disconnects only that client, with a protocol error saying why. Before, the whole bridge stopped.
- **The clipboard stays on the bridge's own connection.** The seat has one selection for all its clients, and the broker offers the session's selection to every app. With one connection per client, each would get it and set the seat's selection again. Sensitive copies are still marked per copy (KDE's hint), but the broker sees the bridge as their owner, not the client.
- **Accessibility:** the reader names windows by a handle of the bridge's own, since AP window numbers are now per connection, and updates are stamped with their app's last input.

Checked (`testkit/tests/coexisting.rs`): two GTK clients on one bridge (one launched by it, one joining its display later) become two apps named by their app ids. When the second quits, only its window goes. The other coexisting tests, the golden images and the stack tests pass unchanged.

Left: the clipboard per app (it needs the broker to say whose a selection is, or to offer it to one connection per bridge), and Hello's app id for a client whose toplevel sets its app id only after its first commit (the connection keeps the process's name).

## X11 desktops as one window (rootful Xwayland, 2026-12-03)

The plan's rootful X11 desktop mode (a whole Xfce, MATE or i3 desktop as one host window, until Stage 7's direct X11 bridge) needed no bridge changes: rootful Xwayland is an ordinary Wayland client, one toplevel holding an X screen, so it runs through the bridge like any app and becomes an app of its own (`org.freedesktop.Xwayland`).

- **`hostrun --x11-desktop -- startxfce4`** starts a rootful Xwayland on the bridge, on the first free display from :10 (`--x11-size`, default 1920×1080, `-noreset`, so the screen outlives its clients), then runs the command on that display, without `WAYLAND_DISPLAY`, so everything inside uses X and its window manager. It also suits a single X11-only app until rootless X11 windows come.
- **The X screen goes when the bridge does:** Xwayland exits when it loses its Wayland connection.

Checked (`testkit/tests/coexisting.rs`): Xwayland rootful through the bridge, and a GTK app with its X11 backend on that screen. The host has one window, Xwayland's, and the app's colour shows in it. hostrun's choice of display skips displays with a socket or a lock file.

Not checked here: a real desktop session (no Xfce, MATE or i3 on this machine), keyboard layouts inside the X screen, and its resizing when a viewer resizes the window (rootful Xwayland keeps its `-geometry`).

## X11 apps as windows of their own (rootless Xwayland, 2026-12-03)

The bridge now starts Xwayland itself, rootless, with Smithay's X11 window manager (`bridges/wayland/src/x11.rs`). X11 windows become windows at the host like Wayland toplevels and popups. `--x11 off` turns it off.

- **The display.** Xwayland takes the first free display. The bridge passes it to the command it launches as `DISPLAY`, and writes it to `$XDG_RUNTIME_DIR/<wayland socket>.x11`. hostrun reads that file, so apps it runs get both `WAYLAND_DISPLAY` and `DISPLAY`, and X11-only apps reach the host instead of failing.
- **Managed windows** are mapped at the root's origin and sized by the viewer (`Configure` becomes an X configure). A window transient for another becomes a dialog of it. Titles follow `WM_NAME`, app ids come from `WM_CLASS`, and closing goes through `WM_DELETE_WINDOW`.
- **Override-redirect windows** (menus, tooltips) place themselves on the root. They become popups of their app's latest window, anchored at that point, and may slide to stay on the viewer's screen. Their input stays correct because events are relative to each surface.
- **Apps.** Every X11 client shares Xwayland's one Wayland connection, so the bridge tells X11 apps apart by `_NET_WM_PID`. Each process is an app of its own at the host, and its connection closes with its last window. If the host closes an X11 app, the bridge closes that app's windows, not Xwayland.
- **Focus.** The seat's keyboard focus is now a Wayland surface or an X11 window. Focusing an X11 window also sets X's input focus (Smithay's focus target), marks the window active, and raises it.
- **Stopping cleanly.** SIGTERM and SIGINT now end the bridge's loop, and the bridge removes Xwayland's lock and sockets in `/tmp` on the way out. Smithay would do that when its Xwayland source is dropped, but the loop's sources aren't dropped before the process ends. The tests ask the bridge to stop before killing it.

Checked (`testkit/tests/coexisting.rs`): a GTK app with its X11 backend, launched by the bridge, becomes a window of its own whose middle pixel is the app's colour; the X11 display is written beside the Wayland socket. All the other bridge tests pass with X11 on, and leave nothing in `/tmp/.X11-unix`.

Not yet:
- **The clipboard between X11 apps and the session.** Smithay's XWM has the hooks; until they're wired, X11 apps don't get the seat's selection.
- **Cursors** set by X11 apps.
- **Scaling.** X11 apps draw at 1×.
- **Real menus.** Placement of override-redirect menus isn't tested: GTK 4's X11 popovers are separate windows, and no classic X11 toolkit app (xterm, Tk) is installed here.

## Bridged apps' sound (2026-12-04)

The bridge runs a PipeWire of its own, as it runs an Xwayland of its own. Apps it or `hostrun` launch play to it, never to the desktop's speakers. It captures each stream and sends it on the AP connection of the app whose process plays it, tied to the app's window (a browser's helper process counts as the browser). See `docs/design/audio.md`, "The audio bridge".

## A real compositor: sway, headless (2026-12-09)

The stand-in desktop (a second bridge) covers the protocol. A real compositor also enforces its own rules and places popups itself. `testkit/tests/coexisting.rs` now runs the reference viewer on sway 1.12 on wlroots' headless backend, drawing with pixman. Each test gets its own runtime directory and config, so the user's desktop is never touched. The tests skip if sway isn't installed. Headless Hyprland isn't used: it needs the session's own environment.
- **Window rules:** a `for_window [app_id="org.waymore.EntryTest"]` rule marks and floats the viewer's window, so sway sees the app's own id.
- **Popups and dialogs:** sway places the app's popup itself, and the app hears where. Its dialog, a child of its window, floats.
- **Typing:** a virtual keyboard (wtype's, as on-screen keyboards' are) types "Hi!" into a GTK entry behind the bridge. A virtual keyboard's keymap numbers keys its own way, from 9 in the order it needs them, so reading its keycodes as evdev's typed digits. The viewer now asks the keymap whether it numbers keys as evdev does (`<AC01>` = 38, `pw_keymap::evdev_keycodes`). If not, it reads each key from its symbol, with Shift around it where a US keyboard needs it (`code_for_symbol`).
- **Clipboard and focus:** given sway's keyboard, the app shows itself active and copies; `wl-paste` reads it, and a `wl-copy` reaches the app. Moved to another workspace, the app shows itself inactive. This needed draft 37, keyboard focus (below). Before it, a bridged app became active only at its first key or click.

- **Predicted scrolls in desktop mode** (2026-12-14): `pw-viewer --desktop` on sway, an app (on libap, in the test's process) showing a document whose every row is a colour of its own and scrolling it 60 rows a notch. Two notches down, answered at once, teach the viewer how far a notch goes and confirm it. A notch back up, answered only after 3 s, shows on sway's screen (read with grim) about 120 ms after the wheel, the rows the region showed before shifted into place, and equal to what the app then draws. With desktop mode ignoring the prediction, nothing moves before the app does.

- **Clicks and cursors** (2026-12-14), windowed and in desktop mode: one app (on libap) with two windows side by side, A drawing its own cursor (magenta), B hiding it. Each is found on sway's screen by its colour, pointed at and clicked, left on A and right on B. The app hears the place in the window's own coordinates (from the corner its colour shows) and the button. Sway's screen with its cursor (`grim -c`) shows A's picture over A, nothing over B, and A's again back over A. Mutation-checked with the right and middle buttons swapped, and with an app's cursor picture ignored (sway's default arrow shows instead).
  - **Found:** desktop mode showed whichever window last set a cursor, wherever the pointer was. Both windows set theirs at start, so B's hid the pointer over A. It now keeps each window's cursor and shows that of the window under the pointer (`Canvas::pointer`, the SDK's), the default over none, told again when the pointer crosses into another window, when that window's cursor changes, and when windows come, go or move under it. Unit-tested on what the canvas is told.

- **Drags with the pointer** (2026-12-14): `testkit/apps/drag.py` (GTK 4) in the session, through the bridge and the viewer, and a copy of it on sway itself as the desktop's own program. Sway's pointer presses, moves a step at a time and lets go, three times: the session's Source dropped on the desktop's Target, which reads the text (the viewer starts sway's drag with the press's serial, which sway checks); the desktop's Source dropped on the session's Target, which reads it through the viewer; and the session's Source dropped on its own Target, two of the viewer's windows, the drag going through sway. No drag is cancelled. Each press waits for its window to say the pointer came in: sway lays windows out again as each opens, and pressing where its tree said a window would be went to another while it settled. Mutation-checked with the viewer starting its drag with another serial (sway refuses it, and the drag is cancelled) and with the viewer ignoring the desktop's drags over its windows.

- **Pointer locks and confinement** (2026-12-14): an app (on libap, in the test's process) whose window a rule floats at 400 × 300 asks for them, and sway's pointer moves over it (`pointer.py`'s `nudge` moving it as a mouse does). Locked once a click gives the window sway's focus, the app hears the lock and the pointer's motion as relative motion, exactly the mouse's (three nudges of (7, −3), and an absolute move's (150, 100)), and no places. Sway on another workspace lets the lock go and the app hears so; back, sway locks it again (the lock lasts until the app lets go). Let go by the app, places come back and relative motion stops. Confined and pushed far past the window's corner, the pointer slides to the window's last pixel and the app hears it there, never leaving. Mutation-checked with the viewer passing on no relative motion, never asking sway to confine, and not passing on sway's letting go: each fails at its step.

- **Cursor shapes from the desktop's theme** (2026-12-14), windowed and in desktop mode: sway's seat on Adwaita at 24 (sway's XCursor path the system's alone), an app's two windows asking for a crosshair and a text cursor. Pointed at, each shows on sway's screen (`grim -c`) as Adwaita's own 24-pixel picture of it (read from the theme's file with the `xcursor` crate), at its hotspot, blended over the window's colour, every pixel within 2; and the crosshair again back over the first. Mutation-checked with the viewer asking sway for the default arrow whatever the shape.

## A second compositor: KWin, headless (2026-12-14)

Every test above runs on KWin as well as sway (2026-12-14), the same test on each through a `Desktop` trait in `testkit/tests/coexisting.rs`: start (with settings of the test's own: sway's config, or KWin's files), run a program on it, read its screen, list its windows (title, app id, content rectangle, floating, parent, and whether the test's window rule took it), place one, give one the keyboard, type, and go to another workspace and back. The pointer tests place windows explicitly, so both desktops lay them out alike: sway floats every window for them, as KWin, a stacking window manager, has them. A placement counts once the desktop reports the window there twice running (sway's tree briefly shows a moved window's content at its frame's top), and a window once the screen shows it painted at its new size.
- **KWin:** `kwin_wayland --virtual` at 1280 × 800, its own home, config and runtime directory under the test's, and the test's private bus (`kwinrc`: two virtual desktops, no screen edges, no focus stealing prevention; Adwaita at 24; no animations, no screen lock). Its screen comes from `org.kde.KWin.ScreenShot2.CaptureWorkspace` on that bus, with the cursor or without, and its windows from KWin scripts (`org.kde.kwin.Scripting`) that print JSON to its log; scripts also place windows (`frameGeometry`) and switch desktops. KWin needs OpenGL for both: its QPainter backend crashes on the screenshot (`docs/upstream.md`), so without a GPU the KWin tests skip, saying so, as when KWin isn't installed.
- **Its pointer and keyboard:** KWin has no wlroots virtual pointer and no virtual keyboard, so `pointer.py` speaks KWin's own fake input (`org_kde_kwin_fake_input`, which KWin grants any client) when the desktop offers it: absolute and relative motion, buttons, the wheel, and keys by their evdev codes (the tests map keysym names and text to them, Shift by its key). Its keys come alone, so Ctrl+A on KWin presses Ctrl's key where sway's test has wtype's virtual keyboard say Ctrl is down with no key (the bridge's case for modifiers without their keys).
- **Its settings for the tests:** the window rule in `kwinrulesrc`, matching the window's class (the app's id) and keeping it above others; the key repeat in `kcminputrc` (600 ms, 25 a second, as sway's; `KeyRepeat=nothing` for none); focus and desktops through scripts. KWin knows the popup test's dialog as its window's child, where sway floats it.
- **Differences found:** KWin gives a locked pointer's absolute moves to no one, where sway turns them into relative motion; and a confined pointer pushed past both edges at once stays still rather than sliding to the corner, so the test pushes it in steps. Both are what the protocol allows, and the tests expect each desktop's own. KWin's title bar comes out of the 400 × 300 asked for the lock test's window, so the app's size is the content's (400 × 272).
- **Found:** in desktop mode, a wheel turned or a click made over a window that came under a pointer that hadn't moved went nowhere. KWin's pointer starts at the screen's middle, where the scroll test points, so the viewer only heard it enter, before the app's window was there. The canvas now tells the window under a still pointer when windows come, go or move under it (the one it left hears it leave), as it did only when the magnifier's view moved. Unit-tested (`windows_coming_and_going_under_a_still_pointer_hear_it`) and mutation-checked.
- **Timing:** KWin's screenshots take about 170 ms each against grim's few, so the predicted scroll shows on KWin's screen about 365 ms after the wheel by the test's reckoning (two screenshots), against sway's 120.
- **Mutation-checked** with KWin's screenshots leaving the cursor out (all four cursor tests fail, at the app's picture and at Adwaita's), with the rule not applied (`aboverule=1`) and with repeat left on in the repeat-off test.

## A third: GNOME Shell (Mutter), headless (2026-12-14)

Every test above runs on GNOME Shell 51 too, through the same `Desktop` trait.
- **GNOME Shell:** `gnome-shell --headless --wayland --no-x11 --virtual-monitor 1280x800`, with its own home, runtime directory and the test's private bus, and its settings from a keyfile (`GSETTINGS_BACKEND=keyfile`: Adwaita at 24, no animations, hot corners, edge tiling, banners, lock or idle, two fixed workspaces). An automation script (`--automation-script`) turns on its unsafe mode, which opens `org.gnome.Shell.Eval` and its screenshots to the test, and hides the overview it starts in. Its screen comes from `org.gnome.Shell.Screenshot` (a PNG, with the cursor or without), and everything else from JavaScript run through Eval: its windows (`list_all_windows`), placing them (`move_resize_frame`), workspaces and focus.
- **Its pointer and keyboard:** GNOME has no virtual pointer, virtual keyboard or fake input for clients, so `pointer.py` makes Clutter virtual devices inside the shell through Eval when the shell answers it: absolute and relative motion, the wheel, buttons (Clutter's numbers: 1 left, 2 middle, 3 right; it rejects evdev's) and keys by evdev code. A move is taken once the shell's pointer is there, as its input runs on a thread of its own.
- **Its settings for the tests:** the window rule is a `window-created` handler keeping windows of the app's id above others; the key repeat comes from `org.gnome.desktop.peripherals.keyboard`. It has no data control, so the clipboard test reads and sets GNOME's clipboard through the shell's own (`St.Clipboard`). Desktop mode's keyboard grab (inhibiting shortcuts) makes GNOME ask the user first, "Allow inhibiting shortcuts"; the test presses its Allow button, as assistive technology would (`Desktop::allow_shortcuts`; others grant it unasked).
- **Differences found:** like KWin, GNOME gives a locked pointer's absolute moves to no one, and knows the popup test's dialog as its window's child. It draws a cursor's faint shadow its own way (neither a plain blend nor one in linear light, up to 17 levels off) and Adwaita's text cursor a pixel below its hotspot (the crosshair exactly), so its cursor tests compare the solid pixels, within a pixel of the hotspot.
- **Found:** the viewer's clipboard never heard GNOME's selections. It made its data device when the seat first had a keyboard, after Mutter had focused its window, and Mutter tells only the data devices a client had when it got the keyboard, until the focus moves (sway and KWin tell later ones too). The viewer now makes its clipboard's devices when it learns of the seat, before it has any device; the GNOME clipboard test failed before the change.
- **Timing:** GNOME's screenshots are slow too (about 200 ms each, by the two the scroll test waits for), so the predicted scroll shows on its screen 350 to 420 ms after the wheel by the test's reckoning.
- **Mutation-checked** with GNOME's screenshots leaving the cursor out (all four cursor tests fail), the rule not applied, repeat left on in the repeat-off test, and the shortcuts dialog left unanswered (the desktop-mode tests never see their windows).

Headless sway has no pointer device, and its `seat cursor` commands move a cursor no client hears. `testkit/apps/pointer.py` gives it one: a virtual pointer (`zwlr_virtual_pointer_v1`), spoken by hand over the Wayland socket with Python's standard library, since the testkit takes no Wayland crates (the Wayland-free gate). It moves, turns a wheel and presses and releases buttons, a line on its stdin each (`Desktop::pointer` in the tests). It must be there before the viewer, which binds a pointer only once the seat has one: a pointer added for one action and gone after it is gone before the viewer has bound it.

### Keyboard focus (AP/VP draft 37)

The desktop's keyboard focus on a viewer's window reaches its app as input: `InputEvent::KeyboardFocus { focused }` (`common.KeyboardFocus`), the keyboard entering or leaving.
- **Viewer:** the Wayland backend sends it at `wl_keyboard.enter` and `leave`, and winit at `Focused`. Desktop mode tells the window keys go to, while the canvas has the keyboard, and tells again when that changes: a click, Super+arrows, a window come or gone. The C ABI has `pw_viewer_keyboard_focus`.
- **Session:** only the driving viewer's focus (or an own-seat viewer's, on its seat) reaches apps. Focus is the desktop's act, not the user's: desktops focus new windows by themselves, so a focus never takes the session over and earns no activation token. A viewer's focus is held like its keys. When another viewer takes over, or it leaves, the app hears the keyboard leave.
- **Apps:** the bridge gives the window the seat's keyboard, or takes it out if it's there. A late leave for one window after another took the keyboard changes nothing. Apps then show themselves active, as on any desktop. In libap the event is an input event; in its C ABI it's `PwApInputKeyboardFocus`, with `pressed` meaning focused. SDL's driver sets SDL's keyboard focus (`FOCUS_GAINED`/`LOST`), and pw-winit sends `Focused` and answers `has_focus`.
- **Checked:** a conformance case covers the driver's focus reaching the app, earning no token, a non-driver's focus being dropped without taking over, and focus let go on handoff and on leaving. Also unit tests for desktop mode and pw-winit, SDL's checkers losing and regaining focus natively, and the sway test above. Each was mutation-checked.

## The winit backend on real X11 desktops (2026-12-14)

The reference viewer's winit backend runs as an X11 client of each headless desktop's Xwayland, under its X11 window manager: sway's (wlroots'), KWin's and Mutter's. `Setup::x11` starts Xwayland (sway `xwayland force`, `kwin_wayland --xwayland`, GNOME without `--no-x11`); sway and KWin run a script once it's there that writes its `DISPLAY` and `XAUTHORITY`, and GNOME says them through Eval. `Desktop::x11_command` runs a program as an X11 client of it (no Wayland display).
- **sway on wlroots 0.20.3** (2026-12-15): wlroots 0.20.2, the system's, can leave an X11 window unmapped for good when Xwayland's message matching it with its surface is read after the surface's commit, as under load: the X11 drag test on sway failed about once in five suite runs, the desktop's own GTK window mapped on the X display yet missing from sway's tree. `scripts/wlroots.sh` builds 0.20.3, which fixes it, into `target/wlroots` with a copy of sway (the system's has a file capability, so the loader would ignore `LD_LIBRARY_PATH`), and `Sway` starts that copy against it when it's there; CI builds it (`docs/upstream.md`).
- **The test** (`on_*_x11_popups_*`): `popups.py` with its popover painted magenta. First a menu (with a grab, no dialog): once GTK has widened it (new rules, so the viewer places and moves it again), the desktop's screen shows it exactly where the app was told it is (its window's content plus the placement the app heard, within a pixel: the viewer places at half pixels), so no window manager took the window's focus and dismissed it. Then a popover without a grab and a dialog: the popover the same, and the dialog floated on sway and its window's child on KWin and GNOME.
- **Found:** winit gives a dialog no parent on X11, so KWin and GNOME knew it as a window of its own. The viewer now says `WM_TRANSIENT_FOR` itself, before winit maps the window, and gives it the dialog type (sway floats it by its type alone). A grabbed menu is dismissed when the app's dialog takes the keyboard, as desktops dismiss one, so the test opens the dialog beside a popover without a grab.
- **Harness:** sway lists X11 views (no app id: their class instead), and GNOME gives an X11 window's content inside the frame it draws (a Wayland window's frame is already its content).
- **Mutation-checked:** without the transient (KWin and GNOME fail), placing popups without the window's position, and new rules not moving the popup (all three fail).
- **Seen then:** popups' transparent pixels showed black (next).

## Translucent windows (2026-12-14)

A GTK menu's rounded corners and the row beside its arrow were black on every desktop and either backend: the bridge sent every commit as BGRX, even from ARGB buffers, and the viewers painted windows opaque. Now a window's transparent parts show what's under it, end to end, with no schema change (`BGRA8888_PREMULTIPLIED` was there):
- **Apps:** libap's `commit_buffer_with_format` (C: `pw_ap_commit_buffer_format`, 0 BGRX, 1 premultiplied BGRA) says a buffer's format; `commit_buffer` stays BGRX. The bridge says premultiplied BGRA for `wl_shm` ARGB8888 buffers (premultiplied, as Wayland's are) and a dmabuf's own format for GPU ones.
- **Host:** pictures keep their four bytes through the lossless codec; a translucent picture is never sent lossy (H.264 has no alpha), whatever the window's mode (`pictures_with_transparent_parts_stay_lossless`).
- **Viewer SDK:** `Picture::alpha`; the C SDK's `pw_viewer_picture_format` (a DRM fourcc, XR24 or AR24). Colour filters go through unpremultiplied colours and keep alpha (`Filter::apply_premultiplied`, a proptest that the result stays premultiplied).
- **Reference viewer:** painting keeps a translucent picture's alpha and makes an opaque one's unused byte 255 (predicted text is drawn opaque). On Wayland such windows get ARGB8888 buffers (XRGB8888 otherwise, so the desktop knows they're opaque); winit windows are transparent (a 32-bit visual on X11, which softbuffer takes). Desktop mode blends translucent windows over what's under them on its opaque canvas.
- **Web page:** a translucent picture reaches its canvas unpremultiplied (the canvas takes straight alpha), and the desktop's `drawImage` blends it.
- **The test:** the six popup tests (Wayland and X11 on sway, KWin and GNOME; the Wayland ones now check the menu on the screen too) find no black pixel in the popover's placed rectangle.
- **Mutation-checked:** the bridge saying BGRX (all six fail), XRGB8888 buffers on Wayland (the three Wayland ones), opaque winit windows (the three X11 ones).

## The clipboard under winit on X11 (2026-12-14)

The reference viewer's winit backend, which it uses on X11 desktops, had no clipboard: the session's copies never reached the desktop's programs, nor theirs the session. Now, on an X display, its clipboard and primary selection are the session's both ways, as the Wayland backend's are (`adapters/desktop-window/src/x11_clipboard.rs`: X11's selections by the ICCCM, on an x11rb connection and window of its own, run on a thread the winit thread wakes with a client message to its window, so it waits on the display alone).
- **Session to desktop.** The viewer owns `CLIPBOARD` or `PRIMARY` at a time the server gave it. A program's paste asks the host for the type (`TARGETS` and `TIMESTAMP` answered at once; X's text targets, `UTF8_STRING`, `STRING` and `TEXT`, mean the session's text), and the answer is written to its property: at once up to the server's largest request (about 16 MiB with BIG-REQUESTS, past the host's limit), as toolkits do, else in chunks (`INCR`).
- **Desktop to session.** XFixes says when another program owns a selection; its `TARGETS` are read and offered (text as `text/plain;charset=utf-8`, other MIME types as named), and a type the host asks for is converted into a property of the viewer's window and read, in chunks if the owner sends it so. The viewer's own ownership coming back is ignored.
- **Bounded:** pastes waiting on the host (64), chunked answers (16), reads at once (16, a property each), types (64), 16 MiB a type; anything nobody answers in 10 seconds is given up.
- **The tests** (`on_*_x11_the_clipboard_crosses_both_ways`, `on_*_x11_large_copies_cross_in_chunks`): the clipboard test's GTK app copies in the session and the desktop's own clipboard has it (`wl-paste`, GNOME's `St.Clipboard`), through each desktop's bridging of its Xwayland's selections; the desktop copies and the app pastes it; then 1 MiB from the app and 300 KiB back (sway's and KWin's Xwayland bridges send that in chunks). On sway, KWin and GNOME.
- **Mutation-checked:** without the X clipboard (all six fail), and without chunked reads (sway's and KWin's large ones).
- **Found:** GNOME's mutter never finishes reading a chunked answer (its read is dropped: "GTask meta_x11_selection_input_stream_read_async finalized without ever returning"), so answers up to a request's size go at once, as GTK's do; chunks are left for servers without BIG-REQUESTS.
- **The primary selection** is carried as the clipboard is, and checked on each desktop (above, with the Wayland backend's). Drag and drop: below.

## X11 apps' clipboard in the bridge (2026-12-14)

X11 apps in the bridge (rootless Xwayland) had no clipboard: Smithay's X11 window manager carries X selections, but the bridge refused X clients access and never told it of copies. Now X11 apps' clipboard and primary selection are the session's both ways, and the bridge's Wayland clients' too (`bridges/wayland/src/clipboard.rs`, `x11.rs`):
- **One party.** The host's broker never offers a copy back to the app that made it, and the bridge's Wayland clients and X11 apps are one party to it (the bridge's own connection). So the bridge joins them itself: whoever copied last owns each selection (`clipboard::Owner`: the session's, a Wayland client's or an X11 app's).
- **An X11 app copies.** Its types are offered to the host and become the seat's selection; a Wayland client's paste is read from the app through the window manager, and so is the host's request.
- **A Wayland client copies.** Offered to the host as before, and the X selection is the window manager's for it: an X11 app's paste is read from the client.
- **The session's selection changes.** The seat's and the X selection both; an X11 app's paste asks the host, as a Wayland client's does.
- **Found:** Smithay's `X11Wm::new_selection` never flushes, so X11 apps didn't learn of a new selection until something else did. Fixed in our fork (`docs/upstream.md`).
- **The tests:** `x11_apps_clipboard_crosses_the_bridge_both_ways` (GTK on X11 through the bridge, a scripted viewer reading its copy and copying back) and `wayland_and_x11_apps_in_one_bridge_copy_to_each_other` (GTK on Wayland and on X11 in one bridge, each pasting the other's copy). Mutation-checked: X11 apps refused the selection (the first fails), a Wayland client's copy not made the X selection, an X11 app's not made the seat's (the second fails each way), and without the fork's flush (the first fails).

## X11 apps' drag and drop in the bridge (2026-12-15)

X11 apps in the bridge had no drag and drop. Smithay master has XDND in its X11 window manager, so the bridge moved to master (`docs/upstream.md`), and now X11 apps' drags go in from the device, out to it, between their windows and between them and the bridge's Wayland clients, through the device as Wayland clients' do (`docs/design/drag-and-drop.md` has how).
- **Found, and fixed in our fork:** an X target's acceptance never reached the drag's source; GTK 4 on X11 refused text offered as `UTF8_STRING`; an X app couldn't hand its drag to the compositor; an X drag the device dropped before the app let go was never finished; the app heard the device's chosen action only at its next motion, which may never come, so it cancelled; and the window manager took the selection of an X drag it relayed. Each is a commit of its own (`docs/upstream.md`).
- **Found in the bridge:** X windows all sit at the root's origin, so the window the pointer enters is raised (the X server gives the pointer to the topmost). GTK's drag icon on X11 is an untyped window placed after it's mapped, so it's held until the drag starts; Xwayland commits it blank before GTK paints it, so its picture is taken once it shows something (under load the drag's types came first and the blank icon went: `x11_apps_drags_cross_the_bridge_every_way` failed once in about ten suite runs; with the paint held back 150 ms, three in six without the fix, none in six with it).
- **Found in the tests:** GTK starts a drag only on motion at least 100 ms after the press, so the tests' hand moves in 25 ms steps; and GTK honours `GDK_SCALE` on X11, which a developer's environment may set, so the tests pin it to 1.
- **The tests:** `x11_apps_drags_cross_the_bridge_every_way` (GTK on X11 through the bridge: the device's text dropped on it, its drag dropped on the device with its icon exact, and one window's drag to the other through the device) and `wayland_and_x11_apps_in_one_bridge_drag_to_each_other` (GTK on Wayland and on X11 in one bridge, each dragging to the other). Mutation-checked: each of the fork's six commits undone, the X source's grab left client-local, X windows not raised on entry, the icon windows not held, and the Wayland source's answers not reported (one test or the other fails each time).

## Drag and drop under winit on X11 (2026-12-15)

The reference viewer's winit backend had only winit's file drops: the desktop's text never reached the session, and the session's drags never left their window. Now, on an X display, drags cross both ways as on Wayland, by XDND on the X clipboard's connection and thread (`adapters/desktop-window/src/x11_clipboard/dnd.rs`; `docs/design/drag-and-drop.md` has how): the desktop's drags in through a proxy, the session's out to whatever program is under the pointer, or to the viewer's own windows, with the drag's icon following the pointer.
- **Found:** GTK 4 honours `XdndProxy` only at its first message to a window (once the target is unchanged it talks to the window itself, which is winit's), so the viewer covers the window with one of its own while a drag is over it. winit says it's aware on every window and passes on the pointer's motion during its implicit grab, even outside the window, which is what the session's drag follows. The pointer must stay the drag's until the drop: the app hearing its button go up first makes its own drop on itself fail. Under load a program's leave of the window and its enter of the cover come apart; ending the drag at the leave took the cover away, so the program went back to the window, was covered again, and so on at every motion, and its drop found no answer: a drag that leaves now has 150 ms to come back (`on_kwin_x11_drags_with_the_pointer_cross_every_way` failed under the whole suite before).
- **Found in the bridge:** a Wayland drag's wait for its icon's picture could start the next drag, an X11 app's still waiting for its types, with none (`wayland_and_x11_apps_in_one_bridge_drag_to_each_other` failed two runs in three); the wait now starts only its own drag.
- **Found in the tests:** GNOME places X windows by their frames, so the tests place them by their client areas. sway's Xwayland (sway 1.12) loses a press that moves the keyboard from one X client to another (the window hears a leave, an enter and the release, never the press); a second press there works, so on sway the test presses again when a drag hasn't begun 3 seconds after its press.
- **The tests:** `on_{sway,kwin,gnome}_x11_drags_with_the_pointer_cross_every_way`: the desktop's GTK app on X11 dropping on the session's Target, the session's Source dropping on it (its icon checked on the display: 32-bit, the picture's pixels, the hotspot at the pointer), and the session's Source on its own Target through the desktop. Mutation-checked: no proxy, the session never accepting, no `XdndFinished`, the viewer's own windows not known as such, no icon, its hotspot ignored, no empty input shape, and the pointer given back before the drop (one of the X11 tests fails each time).

## What's left for coexisting

Nothing is planned. Not yet checked: an X11 app's drag in the bridge entering a bridged window and then leaving it for the desktop. Under winit on X11 the session's drag icon is shown a buffer pixel to a screen pixel, whatever its scale.
