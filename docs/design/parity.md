# The workflow parity suite (v0, 2026-12-04)

Stage 2 asks for the workflow parity suite to run nightly through the bridges, so gaps show up years before Stage 7 depends on them. The workflows are the ones people cite for staying on X11 (the plan's Testing strategy). `scripts/parity.sh` builds what it needs, runs each workflow's end-to-end check through the real Wayland bridge with real apps, and prints a table. It exits non-zero only if a workflow that has a check fails; a gap isn't a failure.

| Workflow | Status | Checked by |
| --- | --- | --- |
| xdotool-style scripts | pass | `parity`: `hostctl type`, `key` (with a modifier held) and `click` into a bridged GTK entry |
| xdotool and wmctrl as an app | pass | `parity`: an app granted window control and input injection lists the windows, finds a bridged GTK entry and types into it; without screen capture it gets no screenshot |
| force-quit | pass | `parity`: `hostctl kill` ends a bridged app at once |
| colour pick, screenshots | pass | `parity`: `hostctl pick` and `screenshot` read a bridged GTK window's colour |
| screen readers (bridged app) | pass | `parity`: a viewer whose screen reader runs gets the GTK entry's tree, its text input included |
| assistive technology as an app | pass | `parity`: an app granted assistive technology watches every window's tree and gets the bridged GTK entry's, its text input included |
| multi-window apps | pass | `coexisting`: popups and dialogs as windows of their parent, and on the desktop as its own |
| X11 apps, X11 desktops (rootful) | pass | `coexisting` |
| the clipboard both ways | pass | `coexisting` |
| app sound and the microphone | pass | `coexisting` |
| one-command SSH remote | pass | `remote` |
| keyboard grab (desktop mode) | pass | `coexisting`: the viewer grabs, and the bridge it runs under passes the grab to its host |
| notifications (native apps) | pass | `coexisting`: an app granted notify sends one; the reference viewer shows it through the desktop's notification service (a stand-in on a private bus), a click reaches the app, and closing another takes it off the desktop |
| notifications (bridged apps) | gap | Bridged apps call `org.freedesktop.Notifications` on the session bus they inherit: the host machine's desktop's, not the session's. |
| window status: an agent waiting, a build's progress (native apps) | pass | `coexisting`: a libap window working, then waiting on the user, while another program has the desktop's keys: the reference viewer tells the user through the desktop's notification service (a stand-in on a private bus) and marks the window urgent (its xdg-activation reaches the stand-in desktop's host, through the bridge, as attention to the window titled "[Waiting for you] Agent"), takes it down once the work goes on, and tells again when it's done |
| window status (bridged terminals: OSC 7501, OSC 133, OSC 9;4) | gap | foot reads its programs' status sequences but no Wayland protocol carries them to the compositor, so the bridge never sees them. Its urgent bell does reach the session (xdg-activation, below). |
| pointer lock in games | pass | `coexisting`: an app's lock reaches the desktop, goes active when the desktop locks it, and relative motion comes back |
| keyboard grab in VM clients | pass | `coexisting`: an app's grab reaches the viewer, which grabs the desktop's shortcuts for that window |
| permission prompts | pass | `prompt` |
| global hotkeys (native apps, in the session) | pass | `stack`: an app granted them registers Ctrl+Alt+K; pressed in another app's window, it reaches the app and not the window |
| global hotkeys (bridged apps, outside the session) | gap | Bridged apps ask the desktop portal (GlobalShortcuts); the bridge offers none, and the viewer doesn't register them on its desktop. |
| screen sharing (native apps, a window) | pass | `prompt`: an app granted screen capture asks; the prompt lists the session's windows; the user picks one through the screen reader's tree; the app gets its pixels. Escape shares none |
| screen sharing (bridged apps: Zoom, Slack, OBS) | gap | Bridged apps ask the desktop portal (ScreenCast) and PipeWire for video; the bridge offers neither. |

xdotool-style scripts are new with the suite. `hostctl type WINDOW TEXT` sends a key press and release per character, as typed on a US keyboard (Shift for capitals and symbols; a character no key types is refused). `hostctl key WINDOW CODE --with control,shift` presses a key with modifiers held, and `hostctl click WINDOW X Y` moves, presses and releases. The session already accepted scripted input from devices that control it; view-only devices can't send it.

A VM client's keyboard grab closed a gap the suite found: the bridge now passes a client's keyboard-shortcuts-inhibit to the host as the window's `InhibitShortcuts`. That includes one asked for before the window first shows, which the bridge remembers. The reference viewer then grabs the desktop's shortcuts for that window on Wayland desktops; winit has no grab.

Pointer lock closed another gap. The bridge offers pointer-constraints and relative-pointer to its clients: a lock or confinement goes to the host as the window's `PointerConstraint`, and it goes active when the host says the viewer has locked it. Relative motion from the host reaches the client, moving the pointer into the window first if it isn't there. The reference viewer locks or confines the pointer for a window whose app asks, on Wayland desktops. It tells the session when the desktop has done so, and sends unaccelerated relative motion while the lock holds. Checked through the stand-in desktop, which runs the whole chain both ways. A Wine game itself isn't run.

Left: a dedicated runner to run it nightly, apps people actually cite (KiCad, GIMP, Zoom, OBS, a VM client, a Wine game) in place of the small GTK and libap stand-ins, and the gaps.

Global shortcuts (AP draft 19) are in for native apps.
- **Registering.** An app granted the global-shortcut capability registers key combinations: a W3C code and the modifiers held, at most 32 per app and 256 in the session. Without the grant, or when another app already holds the combination, the shortcut is refused. Revoking the grant drops the app's shortcuts.
- **Pressing.** When the driving viewer presses one in any session window, the session sends the owner `ShortcutActivated` instead of delivering the key, and takes its release and repeats too.
- **Checked** by session tests, a conformance case and the end-to-end test above.

The control channel is open to apps (AP draft 21): `HostControl` carries the same commands as hostctl (VP's `ControlRequest`), answered by `HostControlReply`.
- **Each command needs its capability:** window control to list, focus, close, force-quit, move and resize windows and switch workspaces; input injection to send input; screen capture for screenshots and colours.
- **Device, pairing and permission commands** stay with devices that control the session.
- **Checked** by session tests, a conformance case and the end-to-end test above. libap has `host_control` and the `control` types.

Notifications are in for native apps (AP/VP draft 23).
- **Showing.** An app granted notify sends `Notify` (its own number, summary, body, urgency; the same number again replaces it). The host shows it on the device the user is driving (`Notification`) and moves it when another device drives.
- **Answering.** It stays until the user clicks or dismisses it (`NotificationAnswered`) or the app closes it; the app hears `NotificationClosed`, with `activated` for a click.
- **Limits.** Without the grant it's closed at once, with the reason. An app's 33rd drops its oldest, and revoking the grant takes them all down.
- **The reference viewer** shows them through the desktop's own notification service (`org.freedesktop.Notifications`), so they look and read like the desktop's and its screen reader announces them. One that merely expires there stays up at the host. `--no-notifications` turns this off.
- **Checked** by session tests, a conformance case and the end-to-end test above. libap has `notify` and `close_notification`.

Window status is in for native apps (AP/VP draft 24): what a window's work is doing, for a coding agent in a terminal, a build, a download or a render.
- **Setting.** An app sends `SetWindowStatus` for its own window: a state (nothing, idle, working, waiting on the user, done, failed; OSC 7501's states), progress from 0 to 100 if known, and a message of up to 256 bytes. No capability: it's the app's own window, like its title.
- **Showing.** The host keeps each window's latest and tells every viewer when it changes (`WindowStatusChanged`). The same status again goes nowhere, and a viewer attaching later gets the latest after the window.
- **Telling.** The viewer SDK has the words and the rule, so every viewer uses them. `status::mark` gives "Working 40%", "Waiting for you", "Done" or "Failed". `status::alert` says to tell the user only when the work starts waiting on them, finishes or fails; working and progress are shown, never told.
- **The reference viewer** marks the window's title, so the title bar, taskbar, window list and screen reader all show it ("[Waiting for you] Agent"). It tells the user through the screen reader while that window has the keys. Otherwise it uses a notification from the desktop's service, one per window and replaced as the status changes, and marks the window urgent through xdg-activation. A click focuses the window, with the service's activation token when it gives one. A state that needs nothing of the user takes the notification down, for example after the user answered on another device. Desktop mode does the same for the canvas and the window with the canvas's keys.
- **Checked** by session tests, the SDK's rule over every pair of states, a conformance case and the end-to-end test above. libap has `set_window_status`, and its C ABI `pw_ap_set_window_status`, so a terminal written in C can pass its programs' status on. The viewer's C ABI reports `PwViewerEventStatus` and `PwViewerEventAlert`.
- **Bridged apps' urgency.** The bridge offers xdg-activation. A client asking to activate a window, such as a terminal's urgent bell (foot's `bell.urgent`) or a finished download, asks the host for attention to it, and the viewer marks it urgent. It never asks for focus: the host focuses a window only for a token from the user's recent input on the driving viewer. Unspent tokens are kept for a minute, at most 64 at once.
- **Left:** bridged terminals. Status reaches the host only from apps that speak AP, so a terminal has to pass its programs' OSC 7501, OSC 133 and OSC 9;4 on. That means a patch to foot (a Wayland protocol the bridge offers), or a terminal of the project's own on libap.

Assistive technology can be an app (AP draft 22; decisions 18 and 19), such as an in-session screen reader or switch access.
- **Watching.** An app granted the capability watches (`A11yWatch`). It gets every window's tree whole, then each change, as `A11yTreeOf`, with the window's host id and its app's id. A window that goes comes as an empty tree.
- **Acting.** While watching, it can act on any node (`A11yActOn`: focus, press, set a value), which the window's app hears as `A11yAction`.
- **Limits.** Without the grant there's no watching, and revoking it ends the watch. At most 16 apps watch at once.
- **Checked** by session tests, a conformance case and the end-to-end test above. libap has `watch_trees` and `act_on`.

Screen capture (AP draft 20) is in for native apps, the user picking the window in the host's prompt.
- **Asking.** An app granted screen capture opens a capture stream. Without the grant it ends at once.
- **Picking.** The host asks its prompt to pick: system clients get `CapturePick` with the session's windows, newest first, none of the host's own. A prompt that connects later hears the picks still waiting.
- **The picker** lists the windows. Up and Down choose, Enter or Share shares, and Escape, Don't share or closing it shares none. Its tree is a dialog with a list whose items a screen reader can press, and each request is announced.
- **Frames.** The app gets `CaptureStarted` with the window's title, then the window's picture, packed BGRX, at most 15 a second (a newer picture waits for the session's next wake). That goes on until it closes the stream, the window goes, or the grant is revoked.
- **Limits.** A non-system app picking is a protocol error. Captures are limited to 4 per app and 16 in the session.
- **Checked** by session tests (the pick, rate-limited frames and the wake, a closed window, refusals, revocation, a late prompt), a conformance case, and the end-to-end test above with the real `pw-prompt`.
- **Not yet:**
  - capturing the whole session (the host doesn't composite);
  - frames in shared memory rather than the socket;
  - the bridge's portal and PipeWire video for legacy apps.
