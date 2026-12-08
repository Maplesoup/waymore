# Drag and drop (AP/VP draft 33)

**Status (2026-12-08).** Built so far:
- the protocol;
- the broker's drag selection (`pw_clipboard`: offered by the drag's source, never fetched eagerly or kept, gone when the drag ends);
- the session core (`modules/session/src/drag.rs`);
- libap's calls and events (`start_drag`, `drag_feedback`, `finish_drop`; `Event::DragEntered` and the rest);
- the viewer SDK's plumbing (`Presenter::drag_started` and `drag_status`; `UiEvent::DragOver`, `DragLeave`, `Drop` and `DragDone`).

They're checked by session tests, a conformance case and SDK tests. Not yet built:
- the bridge's `wl_data_device` side: it declines drops at once for now, so a drag never waits on it;
- the reference viewer's Wayland drags: a presenter without drags ends the session's drag at once;
- libap's C ABI for drags.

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

**Bridge (Wayland, `wl_data_device`):**
- **A client starts a drag:** its source becomes `StartDrag` with the source's types (and the icon surface's picture if it has one). Reads go to the client through a pipe, as for the clipboard.
- **The host's `DragEntered`, `DragMotion` and `Dropped`** become a server-side drag into the bridge's own seat. Smithay's `start_dnd` with a server-owned source carries the types. The client's `wl_data_offer.accept` and `set_actions` come back as `DragFeedback`. Its `receive` reads the drag selection with `ClipboardRead`, and its `finish` becomes `FinishDrop`.
- **Between two windows of the same bridged app, or of two bridged apps:** it goes out and back through the viewer. That's correct when the windows are separate on the device, and it's the only path that is.

**Reference viewer (Wayland desktop, smithay-client-toolkit):**
- **`DragStarted`:** the viewer starts a drag from the window's surface with a `wl_data_source` offering the types, the icon as a drag icon surface, and the pointer's last press serial. A desktop program reading a type gets it by `ClipboardRead` (drag) through the session. `cancelled` or `dnd_finished` becomes `DragDone`.
- **A drag entering one of the viewer's windows** (from anywhere, including the session's own drag): `DragOver` with the offer's types (empty if it's the session's own `wl_data_source`), `DragLeave` and `Drop`. The target's `DragStatus` sets the offer's `accept` and `set_actions`. On a device drag dropped into the session, reads come to the viewer as `ClipboardRequest`s for the drag selection; the viewer reads them from the desktop's offer with `receive`. After `FinishDrop`, the viewer calls `finish` on the offer.
- **winit and the SDL and winit backends:** no drag and drop yet. winit has file drops only (`DroppedFile`), which could become a device drag of `text/uri-list`.

**Viewer SDK:**
- `UiEvent::DragOver`, `DragLeave`, `Drop` and `DragDone` carry the device's side.
- `Presenter::drag_started` and `drag_status` carry the session's.
- Reads for the drag selection reuse the clipboard paths (`clipboard_request`, `ClipboardData`).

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
- **The bridge:** a GTK app dragging text to another GTK app in a separate window, through the stand-in desktop, as the clipboard's coexisting test does. And a file dragged from the stand-in desktop's GTK app onto a session app.
- **Not on the real desktop:** dragging on it would move the user's own pointer.
