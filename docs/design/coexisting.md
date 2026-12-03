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
  - **winit** elsewhere (X11; Windows and macOS later). Popups are borderless windows placed with `place` against the parent's monitor, override-redirect on X11. Their toplevel passes keys to its newest menu, and a press in another window or the toplevel losing focus dismisses menus.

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
- **winit backend:** no clipboard (winit has none). The shell answers the host empty, as before.

Checked (`testkit/tests/coexisting.rs`, with `testkit/apps/clipboard.py`, a GTK 4 window that copies once it has the keyboard and prints what it pastes):
- **Through the bridge:** the watcher clicks the window and the app copies. The watcher reads "copied in the session", then copies "from the device", which the app pastes.
- **Through the reference viewer onto the stand-in desktop**, both ways. The watcher on the desktop's host clicks the viewer's window. The click reaches the app and the app copies. The viewer, which now has the desktop's keyboard, makes that its own selection there, and the watcher reads it. Then the watcher's copy on the desktop is offered to the session by the viewer and read from the desktop when the broker asks, and the app pastes it.
- Five runs in a row; unit tests for the bridge's offer limits and read cap, and the SDK's offer limits.

Not yet checked: the primary selection end to end (wired the same way on both sides); the real desktop's clipboard (checking it would overwrite yours).

## What's left for coexisting

In order:
1. **GPU buffers (linux-dmabuf) in the bridge**, so browsers and games run without turning the GPU off.
2. **Bridged apps as separate apps.** The bridge is one AP connection for all its clients. Per-client connections would give each legacy app its own identity, budgets and grants (permissions, and audio's mapping of streams to apps, are per app).
3. **XWayland**, for X11-only apps.
4. **Nested-compositor CI:** Hyprland and others, nested, with the viewer, checking window rules, popups, the clipboard and cursors. The stand-in desktop (a second bridge) covers the protocol; a real compositor also enforces its rules (the mapped-parent one above) and places popups itself.
5. **The winit backend's popups on a real X11 desktop**: written, not yet run there.
6. **The clipboard under winit** (X11), and drag and drop on both sides.
