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

## What's left for coexisting

In order:
1. **Popups and dialogs as real windows.** The bridge paints popups into their toplevel's picture, so menus are clipped at its edge, and dialogs aren't tied to their parent. The protocol has had parents, positioners and `PopupPlaced` since draft 6; the bridge and viewer don't use them yet.
2. **The clipboard across the boundary.** The host's broker exists. The bridge doesn't connect it to Wayland's data device yet, nor the viewer to the desktop's clipboard.
3. **GPU buffers (linux-dmabuf) in the bridge**, so browsers and games run without turning the GPU off.
4. **Bridged apps as separate apps.** The bridge is one AP connection for all its clients. Per-client connections would give each legacy app its own identity, budgets and grants (permissions, and audio's mapping of streams to apps, are per app).
5. **XWayland**, for X11-only apps.
6. **Nested-compositor CI:** Hyprland and others, nested, with the viewer, checking window rules, popups, the clipboard and cursors.
