# The workflow parity suite (v0, 2026-12-04)

Stage 2 asks for the workflow parity suite to run nightly through the bridges, so gaps show up years before Stage 7 depends on them. The workflows are the ones people cite for staying on X11 (the plan's Testing strategy). `scripts/parity.sh` builds what it needs, runs each workflow's end-to-end check through the real Wayland bridge with real apps, and prints a table. It exits non-zero only if a workflow that has a check fails; a gap isn't a failure.

| Workflow | Status | Checked by |
| --- | --- | --- |
| xdotool-style scripts | pass | `parity`: `hostctl type`, `key` (with a modifier held) and `click` into a bridged GTK entry |
| xdotool and wmctrl as an app | pass | `parity`: an app granted window control and input injection lists the windows, finds a bridged GTK entry and types into it; without screen capture it gets no screenshot |
| force-quit | pass | `parity`: `hostctl kill` ends a bridged app at once |
| colour pick, screenshots | pass | `parity`: `hostctl pick` and `screenshot` read a bridged GTK window's colour |
| screen readers (bridged app) | pass | `parity`: a viewer whose screen reader runs gets the GTK entry's tree, its text input included |
| agents drive apps (MCP) | pass | `parity`: `pw-mcp`, as a coding agent runs it, lists the windows, reads the bridged GTK entry's tree and types into it; a screenshot it wasn't granted waits on the user in the host's prompt |
| assistive technology as an app | pass | `parity`: an app granted assistive technology watches every window's tree and gets the bridged GTK entry's, its text input included |
| multi-window apps | pass | `coexisting`: popups and dialogs as windows of their parent, and on the desktop as its own |
| X11 apps, X11 desktops (rootful) | pass | `coexisting` |
| the clipboard both ways | pass | `coexisting` |
| app sound and the microphone | pass | `coexisting` |
| one-command SSH remote | pass | `remote` |
| keyboard grab (desktop mode) | pass | `coexisting`: the viewer grabs, and the bridge it runs under passes the grab to its host |
| notifications (native apps) | pass | `coexisting`: an app granted notify sends one; the reference viewer shows it through the desktop's notification service (a stand-in on a private bus), a click reaches the app, and closing another takes it off the desktop |
| notifications (bridged apps) | gap | Bridged apps call `org.freedesktop.Notifications` on the session bus they inherit: the host machine's desktop's, not the session's. |
| window status: an agent waiting, a build's progress (native apps) | pass | `coexisting`: a libap window's OSC 7501 reports, working, then blocked on the user's permission, while another program has the desktop's keys: the reference viewer tells the user through the desktop's notification service (a stand-in on a private bus) and marks the window urgent (its xdg-activation reaches the stand-in desktop's host, through the bridge, as attention to the window titled "[Waiting for you] Agent"), takes it down once the work goes on, and tells again when it's done |
| window status (bridged terminals: OSC 7501) | pass | `coexisting`: in a bridged foot running `pw-status-relay`, a program asks a question (OSC 7501); the stand-in desktop's notification service shows "agent has a question", and the next shell prompt (OSC 133 A) takes it down |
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
- **The host's own windows answer only the user.** No app can send input to, focus, close, force-quit, move, resize, screenshot or colour-pick a system client's window (the permission prompt, later the lock screen), whatever it's granted. Assistive technology apps may read such a window's tree but not act on it. Otherwise an app granted input injection or assistive technology could press Allow on its own request and grant itself anything. The user operates the prompt from their own device, with its screen reader if they use one.
- **Checked** by session tests, a conformance case and the end-to-end test above. libap has `host_control` and the `control` types.

Notifications are in for native apps (AP/VP draft 23).
- **Showing.** An app granted notify sends `Notify` (its own number, summary, body, urgency; the same number again replaces it). The host shows it on the device the user is driving (`Notification`) and moves it when another device drives.
- **Answering.** It stays until the user clicks or dismisses it (`NotificationAnswered`) or the app closes it; the app hears `NotificationClosed`, with `activated` for a click.
- **Limits.** Without the grant it's closed at once, with the reason. An app's 33rd drops its oldest, and revoking the grant takes them all down.
- **The reference viewer** shows them through the desktop's own notification service (`org.freedesktop.Notifications`), so they look and read like the desktop's and its screen reader announces them. One that merely expires there stays up at the host. `--no-notifications` turns this off.
- **Checked** by session tests, a conformance case and the end-to-end test above. libap has `notify` and `close_notification`.

Window status is in (AP/VP draft 24), for apps on libap and for programs in bridged terminals. It is OSC 7501, the Program Status Protocol (Mitchell Hashimoto's, revision 0.4, [spec](https://www.superlogical.com/rex/docs/build/program-status)), which coding agents (Claude Code, Codex and others), kitty, Rex and herdr already speak. A program says what it's doing: working with progress, blocked on the user (for permission, a question or sign-in), done, failed or idle, with a title and a message.
- **The protocol carries OSC 7501's records exactly.** `SetWindowStatus` carries one `StatusRecord`, field for field and with the spec's limits: an id path, a state, a kind, progress, app, title and message. Each report replaces its record; a clear removes a record and those beneath it. A window keeps at most 64 records; past that, the least recently set record with none beneath it goes, and viewers are told of it as a clear. No capability is needed, since it is the app's own window, like its title.
- **The host just stores and forwards.** It keeps each window's records for viewers that attach later, within a byte budget (`Limits::status_bytes`), and sends every change on. It doesn't interpret them.
- **Viewers decide how to show them.** The shared pure crate `crates/status` holds the records, the most pressing one, the words and the rule for telling the user, so every viewer behaves alike. `mark` gives "Working 40%", "Waiting for you", "Done" or "Failed". `alert` tells the user only when a record starts waiting on them, finishes or fails ("claude needs your permission", "agent has a question"), never for work or progress.
- **The reference viewer** marks the window's title with the most pressing record, so the title bar, taskbar, window list and screen reader all show it. While that window has the keys, the screen reader says the alert. Otherwise it is a notification from the desktop's service (one per window, replaced), with the window marked urgent through xdg-activation, and a click focuses the window. A record that needed the user and no longer does takes the notification down, for example after the user answered on another device. Desktop mode does the same for its canvas.
- **Bridged terminals: `pw-status-relay`.** No Wayland protocol carries a terminal's OSC 7501 to the compositor, and foot doesn't read it. Instead, a relay runs between the terminal and the shell. It passes every byte on unchanged and reads the reports, answering the protocol's query itself and holding it back from the terminal outside, which would answer too. It ends working and blocked records at each shell prompt (OSC 133 A) and when the shell ends, as the spec says. It sends the reports to the bridge's status socket beside its Wayland socket (`<runtime>/<socket>-status`). The bridge finds the terminal by the relay's process (its nearest ancestor with a Wayland client in the bridge; of that client's windows, the newest) and sets that window's records, holding them until the window shows if it hasn't yet. For foot, the setup is once: `shell=pw-status-relay` in foot.ini. Outside a bridge, the relay only passes bytes on.
- **Checked** by the crate's tests, including property tests: reports survive any chunking, any output yields only records the protocol accepts, the bound holds and a viewer's mirror stays equal to the host's. The spec's own example is a test, as are its rules about which reports to ignore. Also: session tests, a conformance case, the relay's pass-through at every split point, and two end-to-end tests on the stand-in desktop. In the first, a libap app sends OSC 7501 text (`status_report`). In the second, a program in a real bridged foot running the relay asks a question, and the notification comes down at the next prompt. libap has `set_window_status` and `status_report`, and its C ABI `pw_ap_report_status` takes OSC 7501's pairs, so a terminal written in C passes its programs' reports straight on. The viewer's C ABI reports `PwViewerEventStatus` (the most pressing record) and `PwViewerEventAlert`.
- **Bridged apps' urgency.** The bridge offers xdg-activation. A client asking to activate a window, such as a terminal's urgent bell (foot's `bell.urgent`) or a finished download, asks the host for attention to it, and the viewer marks it urgent. It never asks for focus: the host focuses a window only for a token from the user's recent input on the driving viewer. Unspent tokens are kept for a minute, at most 64 at once.
- **Left:** OSC 9;4 progress (the spec allows mapping it to the root record until a 7501 report arrives); and in foot's server mode, one process has many windows, so the relay's reports go to its newest window.

Agents can drive the session's apps through MCP (the Model Context Protocol, which coding agents already speak): `pw-mcp` is an MCP server over stdio and an app like any other.
- **Tools.** `list_windows`, `read_window` (the accessibility tree, each element with an id, name, value, state and what can be done; password fields' values hidden), `act` (click, focus or set the value of an element by id, which doesn't depend on layout), `type_text`, `press_key`, `click`, `screenshot` (PNG), `focus_window` and `close_window`. Bridged apps are included, since their trees come through the bridge.
- **Permissions.** Each tool needs the capability behind it: window control, assistive technology, input injection or screen capture. pw-mcp asks on first use, so the host's prompt asks the user, naming its app id. A grant is remembered and revocable (`hostctl grant ID CAPABILITY --revoke`). `--app-id` gives each agent an id, and so grants, of its own. The host's own windows refuse every app's control, so an agent can't answer its own prompt.
- **Setup:** `claude mcp add waymore -- pw-mcp --app-id org.waymore.claude`.
- **Left:** grants scoped to the apps an agent may touch, and for a while; an indicator while an agent is in control, with a key that revokes it all; and knowing for sure who connects (app ids are self-declared).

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
