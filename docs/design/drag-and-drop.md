# Drag and drop (AP/VP draft 33)

**Status (2026-12-08).** Built:
- the protocol;
- the broker's drag selection (`pw_clipboard`: offered by the drag's source, never fetched eagerly or kept, gone when the drag ends);
- the session core (`modules/session/src/drag.rs`);
- libap's calls and events (`start_drag`, `drag_feedback`, `finish_drop`; `Event::DragEntered` and the rest);
- the viewer SDK's plumbing (`Presenter::drag_started` and `drag_status`; `UiEvent::DragOver`, `DragLeave`, `Drop` and `DragDone`);
- the bridge's `wl_data_device` side (`bridges/wayland/src/bridge/drag.rs`);
- the reference viewer's Wayland drags (`adapters/desktop-window/src/wayland/clipboard.rs`).
- both C ABIs, with the clipboard they read through (libap's `pw_ap_start_drag`, `pw_ap_drag_feedback`, `pw_ap_finish_drop` and `pw_ap_clipboard_*`; the viewer SDK's `pw_viewer_drag_over`, `pw_viewer_drop`, `pw_viewer_drag_done` and `pw_viewer_clipboard_*`). The events reuse the fixed event structs' fields, so the ABI version stays 1. Types travel one per line.

They're checked by session tests, a conformance case, SDK tests, and two coexisting tests with a real GTK 4 app (`testkit/tests/coexisting.rs`, `drags_cross_*`). Each test runs three drags: the device's text dropped on a session window, a session window's text dropped on a desktop program (moved), and one session window's text dropped on another window of the same app. One test goes through the bridge alone; the other goes through the bridge, the reference viewer and a stand-in desktop. A third runs the same three ways on headless sway with sway's own (virtual) pointer pressing, moving and letting go, a copy of the app on sway as the desktop's program (`on_sway_drags_with_the_pointer_cross_every_way`; `docs/design/coexisting.md`). The bridge test also checks the GTK app's drag icon: its picture and hotspot reach the device exactly. Two more run them for X11 apps in the bridge: the same three drags with the GTK app on X11, its icon checked too (`x11_apps_drags_cross_the_bridge_every_way`), and a GTK app on Wayland and one on X11 in one bridge dragging to each other both ways (`wayland_and_x11_apps_in_one_bridge_drag_to_each_other`). `sdk/viewer/capi/tests/clipboard.rs` runs a copy, a drag out and a drag in between an app and a viewer that use only the C ABIs. `testkit/tests/toolkits.rs` drops files and text on SDL and winit apps, and moves a winit app's drag. Three more run the sway test's three drags with the reference viewer's winit backend on the X displays of headless sway, KWin and GNOME, the desktop's program a GTK app on X11 (`on_*_x11_drags_with_the_pointer_cross_every_way`; the session's drag's icon checked on the display too; on sway a press its Xwayland loses is pressed again). Not yet built:
- drags on seats of their own (draft 29).

Drag and drop across the session's boundary is a Stage 2 exit item (the plan's "Clipboard and drag-and-drop across the boundary"). Three kinds of drag need to work:
- **between apps in the session**, even when they're different windows on the viewer's desktop;
- **from the device into the session**: a file dragged from the desktop's file manager onto a session window;
- **from the session out to the device**: text dragged from a session app into a desktop program.

The aim is that each feels native: the device's own drag cursor and feedback, and the desktop's own drop targets.

## The idea: a drag is a third selection

What a drag carries is an offer of MIME types, read when the drop happens. The clipboard broker already does that: an owner (app or device), types, reads routed to the owner, with limits. So the drag's data is a third selection, `SELECTION_DRAG`. Its owner is whoever started the drag. A drop target reads it with the same `ClipboardRead`, and the broker fetches it from the owner as for a paste. Unlike the clipboard, it isn't copied eagerly or kept: it's read only by the drop, and goes when the drag ends.

The drag itself (where the pointer is, which window it's over, the action) is new protocol. It's run by the device the user is dragging on: the driving viewer. The device's own windowing system does what it's good at: the drag cursor, the drag icon, hit-testing windows, and other programs' drop targets. Over the network, motion during a drag is ordinary input latency; nothing waits on a round trip except the drop's data, as with a paste.

## The protocol

**common:** `Selection` gains `SELECTION_DRAG = 2`. `DragActions` is a bit set: copy 1, move 2, ask 4.

**AP, app → host:**
- `StartDrag { window, types, actions, icon? }`, sent while a pointer button is held. The app's drag: its types become the drag selection, owned by the app, and the host asks the driving viewer to run it. The icon is an optional small picture (at most 256 × 256 BGRA, inline): what the device shows under the cursor.
- `DragFeedback { accepted_type, action }`, the target app's answer to the latest `DragMotion`: whether it would take a drop here, as which type and action. Empty `accepted_type` means no.
- `FinishDrop { action }`, from the target app once it has read the drop's data: the action it did (copy or move; 0 if it took nothing).

**AP, host → app:**
- `DragEntered { window, x, y, types, actions }`, `DragMotion { window, x, y }`, `DragLeft { window }`: a drag is over one of the app's windows, at logical coordinates. Each `DragMotion` asks for `DragFeedback` again.
- `Dropped { window, x, y, action }`: the drop happened here. The app reads the types it wants with `ClipboardRead` (selection drag), then sends `FinishDrop`.
- `DragEnded { action }`, to the app that started the drag: it was dropped with this action (0: cancelled, or nothing taken). On move, the source deletes what moved.

**VP, host → driving viewer:**
- `DragStarted { window, types, actions, icon }`: a session app started a drag in this window. Run it on the device, as the window's own drag.

**VP, viewer → host:**
- `DragOver { window, x, y, types, actions }`: a drag on the device is over this session window. On the first one over a window, the types are those of a drag from elsewhere on the device, owned by the device. They're empty when it's the session's own drag. `x` and `y` are the window's logical coordinates. Repeated as the pointer moves; the host turns these into `DragEntered`, `DragMotion` and `DragLeft`.
- `DragLeave { window }`.
- `Drop { window, x, y, action }`.
- `DragDone { action }`: the device's drag of a session app's data ended. Either it was dropped outside the session's windows, onto a desktop program, which read the data through `ClipboardRead` on the viewer's side, or it was cancelled. The host tells the source app `DragEnded`.

**VP, host → viewer:**
- `DragStatus { window, accepted, action }`: what the target app said (its `DragFeedback`), so the device can show the right cursor.

## The session core

The drag is part of the session module's state, beside the broker: at most one drag at a time (seat 0's; seats of their own get drags later), so it is bounded by construction.
- **`StartDrag`** from an app is accepted only while that app holds a pointer button from the driving viewer: drags start from a press, and an app can't start one by itself. The session offers the types as the drag selection (broker owner: the app) and sends `DragStarted` to the driving viewer. A second `StartDrag` while one is running replaces it; the first source gets `DragEnded { 0 }`.
- **`DragOver`** from the driving viewer (only the driving viewer; others' are ignored) for a window starts or moves the drag over it. If the types are non-empty and no session drag is running, it's a device drag: the broker's drag selection is offered by the viewer. The target app gets `DragEntered` once (with the selection's types), then `DragMotion`. A `DragOver` for another window first sends `DragLeft` to the last.
- **`DragFeedback`** from the app under the drag goes to the viewer as `DragStatus`.
- **`Drop`** sends `Dropped` to the target app. Its `ClipboardRead`s for the drag selection go through the broker to the owner (app or device). Its `FinishDrop` is passed on to the source: to the source app as `DragEnded`, or to the device as `DragStatus { accepted, action }` with the drop's outcome. The drag ends.
- **`DragDone`** ends a session drag that left the session; the source app gets `DragEnded`.
- **Ending:** the source app going away, the driving viewer changing or leaving, or 60 s without a drag message cancel the drag. The target gets `DragLeft`, and the source app `DragEnded { 0 }`.

## The bridge and the viewer

**Bridge (Wayland, `wl_data_device`; `bridges/wayland/src/bridge/drag.rs`):**
- **A client starts a drag:** its source becomes its app's `StartDrag` with the source's types. The host's reads of the drag selection come on the app's connection and go to the source through a pipe, as for the clipboard. `DragEnded` with an action becomes the source's `action`, `dnd_drop_performed` and `dnd_finished`.
- **The client's drag icon** goes with the `StartDrag` as a cursor image: the icon surface's picture (copied as cursors' are, up to 256 px a side) with its hotspot, which is the surface's accumulated offset the other way. Clients usually draw the icon just after starting the drag, so the start waits for the icon's first picture, up to 250 ms, and goes without an icon after that. Only drags given an icon wait. 50 ms was too short for GTK under CI's load.
- **The host's `DragEntered`, `DragMotion` and `Dropped`** become a server-side drag into the bridge's own seat. Smithay's drag grab with a source of the bridge's own (`SessionSource`) carries the types; its drop is a button let go. The client's `wl_data_offer.accept`, and its `set_actions` (seen in `DataDeviceHandler::action_choice`), come back as `DragFeedback`. Its `receive` reads the drag selection with `ClipboardRead` on its app's connection, and its `finish` becomes `FinishDrop`. `DragLeft` ends the server drag without a drop: the bridge moves the pointer out of the window first, so the grab's end finds no offer.
- **Between two windows of the same bridged app, or of two bridged apps:** it goes out and back through the viewer. That's correct when the windows are separate on the device, and it's the only path that is. But the seat's pointer can hold only one grab, and the source client's Smithay grab is already there. So the session's motion and drop for a bridged window are fed into that grab: the target reads straight from the source, and the target's chosen action is its feedback (with the drag's first type).
- **Smithay's client grab ends only in its own drop.** It cancels its source whenever it ends without a validated drop of its own. That includes when the session lets go of the source app's button after a drag the device ran. So a source whose drag went elsewhere hears `dnd_finished` from the bridge and then `cancelled` from the grab. GTK 4 has destroyed the source by then, so nothing reaches the app, and the coexisting test checks that GTK reports no cancel. A grab that can be ended with a result would remove the stray event (logged in `docs/upstream.md`).

**Bridge, X11 apps** (its rootless Xwayland; XDND by Smithay master's window manager, with our fork's fixes, `docs/upstream.md`; `bridge/drag.rs`, `x11.rs`):
- **The pointer's focus over an X11 window is the window** (`x11::Focus`), so a drag over it speaks XDND to it through the window manager. X windows all sit at the root's origin, so the one the pointer enters is raised: the X server gives the pointer to the topmost.
- **The session's drag onto an X11 app:** the server-side drag's offer becomes `XdndEnter`, `XdndPosition` and `XdndDrop`, and the app's `XdndStatus` its `DragFeedback`. Text is offered by its MIME type's name too: GTK 4 takes atom names as MIME types and doesn't know `UTF8_STRING` as text.
- **An X11 app's drag:** the window manager's proxy window hears it and hands it to the bridge (`XwmHandler::xdnd_requested`, the fork's), which runs it in its grab and sends `StartDrag` once its types and actions are known (up to 2 s). While the device runs it the app is told its drag is taken (a move if it offers one) at once, not at its next `XdndPosition`, so its release drops; the drop's outcome answers its `XdndDrop`, even when the outcome came first.
- **Its icon:** GTK's is an untyped override-redirect window, mapped at (0,0) and moved under the pointer after. While the drag starts, the bridge holds the dragging client's override-redirect windows (up to 4) and takes the one under the pointer as the icon (where it is: `last_configure`); the rest are shown as usual. Its picture is taken once it shows something, within `ICON_WAIT`: Xwayland commits a new window blank (all transparent) before GTK paints it, 3 to 20 ms later.
- **Between X11 windows, and between X11 and Wayland windows of one bridge:** out and back through the device, as between Wayland windows. The X source's grab is never client-local, so the window manager relays it to the X target, leaving the source its `XdndSelection` (the fork's), and the target's answers come back as the drag's feedback; a Wayland source's are reported by a wrapper of its source, since X targets answer the source alone.
- **Not yet:** an X11 app's drag entering a bridged window and then leaving it for the desktop; the device runs it again then, but no test does that.

**Reference viewer (Wayland desktop, smithay-client-toolkit):**
- **`DragStarted`:** the viewer starts a drag from the window's surface with a `wl_data_source` offering the types, the icon as a drag icon surface (premultiplied BGRA as `wl_shm`'s ARGB8888, sized through a viewport by the icon's scale, offset so the pointer is at its hotspot), and the pointer's last press serial. A desktop program reading a type gets it by `ClipboardRead` (drag) through the session. `cancelled` or `dnd_finished` becomes `DragDone`.
- **A drag entering one of the viewer's windows** (from anywhere, including the session's own drag): `DragOver` with the offer's types (empty if it's the session's own `wl_data_source`), `DragLeave` and `Drop`. The target's `DragStatus` sets the offer's `accept` and `set_actions`. On a device drag dropped into the session, reads come to the viewer as `ClipboardRequest`s for the drag selection; the viewer reads them from the desktop's offer with `receive`. After `FinishDrop`, the viewer calls `finish` on the offer.
- **The reference viewer under winit on X11:** XDND (version 5) on the X clipboard's connection and thread (`adapters/desktop-window/src/x11_clipboard/dnd.rs`), both ways:
  - **In:** each of the viewer's windows names the thread's window its `XdndProxy`, so a program's drag over one speaks to the thread: `XdndEnter`, `XdndPosition`, `XdndLeave` and `XdndDrop` become the window's `DragOver` (types read as the clipboard's are), `DragLeave` and `Drop`; the session's `DragStatus` is the `XdndStatus`, the host's reads convert `XdndSelection` at the drop's time, and `FinishDrop` is `XdndFinished`. GTK 4 honours a proxy only at its first message to a window and then talks to winit, so a drag over a window is covered by an input-only window of the thread's, aware, on top while the drag lasts.
  - **Out:** the session's drag runs while the app's button is held (winit has the pointer, an implicit grab): at each motion the thread finds the window under the pointer that says `XdndAware` and speaks XDND to it (through its proxy if it has one) as the owner of `XdndSelection` with the session's types (text by `UTF8_STRING` too); programs' reads ask the host. Over the viewer's own windows it's the session's own drag, `DragOver` and `Drop` straight to them. Letting go drops where a program accepted (its `XdndFinished` the `DragDone`) or ends it; the app hears nothing of the pointer before the drop. The icon follows the pointer as a 32-bit ARGB override-redirect window the pointer passes through (an empty input shape).
- **The reference viewer on Windows:** OLE, both ways (`adapters/desktop-window/src/windows_drag.rs`; text, HTML and, in only, files; see `docs/design/windows-viewer.md`). The session's drag reads its text and HTML from the host before `SHDoDragDrop` runs it, its icon the drag's picture (the shell's drag helper, at the window's density); its windows are drop targets of the viewer's own, answered with the app's `DragStatus`, and draw drags' pictures over them through the shell's drop helper.
- **The reference viewer under winit elsewhere** (macOS later): winit has file drops only. Files dragged from the desktop become a device drag of `text/uri-list` (`adapters/desktop-window/src/files.rs`): the first `HoveredFile` sends `DragOver`, `HoveredFileCancelled` sends `DragLeave`, and the `DroppedFile`s, which winit gives one at a time with no end marker, are collected until the loop is about to wait, when `Drop` goes. The session's read of the drag is answered with the files' `file://` URIs, percent-encoded. The session's own drags don't leave the window there.
- **The toolkit backends:** SDL's driver takes drops of files (`SDL_EVENT_DROP_FILE`) and text, and has no drag source. pw-winit maps winit-core 0.31's data transfer both ways, so its drags start, end and drop.

**Viewer SDK:**
- `UiEvent::DragOver`, `DragLeave`, `Drop` and `DragDone` carry the device's side.
- `Presenter::drag_started` and `drag_status` carry the session's.
- Reads for the drag selection reuse the clipboard paths (`clipboard_request`, `ClipboardData`).

**In order with input:** a drag's messages go on the control stream, while input also goes as datagrams, which can overtake the stream. Once GTK's drag between the session's two windows overtook its own drop on GNOME's X11: the pointer leaving the Source window after the drop reached the bridge first. Its client grab left the Target and entered it again at the drop with a fresh offer, which GTK hadn't answered yet, so the drop was refused (one run in 23; forced, by holding the drop back on the stream 60 ms, it failed every time). So the transports (QUIC's and the browser's) send the input just after a drag's message (`vp::InputCopies`) on the stream only. The host applies input in order, so that input and every one after it reach the apps after the drag's message (the forced race passes since).

## Accessibility

A drag needs a pointer, so every drag needs a non-pointer equivalent. That's the app's job: cut and paste, or a "move to" menu. The protocol doesn't invent one. What the protocol does:
- the drag's start and drop are announced through the live region, so a screen reader user isn't left wondering what happened;
- `DragStatus` changes the cursor, which magnifier users see;
- the device's own windowing system handles keyboard drags where it has them (GNOME's keyboard drag-and-drop), since the device runs the drag.

## Checked by (when built)

- **Session tests:**
  - an app's drag only from a held button;
  - over two windows of two apps, with enter, motion, leave and drop in order;
  - the drop read from the source app through the broker, and the move reported back;
  - a device drag read from the viewer;
  - a drag leaving the session;
  - cancelling when the source goes, the driver changes, or the timeout runs out;
  - other viewers' drag messages ignored.
- **Conformance:** a case covering every new message.
- **The bridge and the viewer:** a GTK app's two windows, `testkit/apps/drag.py`, through the bridge alone, and through the bridge, the reference viewer and the stand-in desktop, as the clipboard's coexisting tests do. Its three drags: in from the device, out to the device (moved), and between the windows through the device.
- **Not on the real desktop:** dragging on it would move the user's own pointer.
