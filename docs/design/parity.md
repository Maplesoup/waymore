# The workflow parity suite (v0, 2026-12-04)

Stage 2 asks for the workflow parity suite to run nightly through the bridges, so gaps show up years before Stage 7 depends on them. The workflows are the ones people cite for staying on X11 (the plan's Testing strategy). `scripts/parity.sh` builds what it needs, runs each workflow's end-to-end check through the real Wayland bridge with real apps, and prints a table. It exits non-zero only if a workflow that has a check fails; a gap isn't a failure.

| Workflow | Status | Checked by |
| --- | --- | --- |
| xdotool-style scripts | pass | `parity`: `hostctl type`, `key` (with a modifier held) and `click` into a bridged GTK entry |
| force-quit | pass | `parity`: `hostctl kill` ends a bridged app at once |
| colour pick, screenshots | pass | `parity`: `hostctl pick` and `screenshot` read a bridged GTK window's colour |
| screen readers (bridged app) | pass | `parity`: a viewer whose screen reader runs gets the GTK entry's tree, its text input included |
| multi-window apps | pass | `coexisting`: popups and dialogs as windows of their parent, and on the desktop as its own |
| X11 apps, X11 desktops (rootful) | pass | `coexisting` |
| the clipboard both ways | pass | `coexisting` |
| app sound and the microphone | pass | `coexisting` |
| one-command SSH remote | pass | `remote` |
| keyboard grab (desktop mode) | pass | `coexisting`: the viewer grabs, and the bridge it runs under passes the grab to its host |
| pointer lock in games | pass | `coexisting`: an app's lock reaches the desktop, goes active when the desktop locks it, and relative motion comes back |
| keyboard grab in VM clients | pass | `coexisting`: an app's grab reaches the viewer, which grabs the desktop's shortcuts for that window |
| permission prompts | pass | `prompt` |
| global hotkeys (native apps, in the session) | pass | `stack`: an app granted them registers Ctrl+Alt+K; pressed in another app's window, it reaches the app and not the window |
| global hotkeys (bridged apps, outside the session) | gap | Bridged apps ask the desktop portal (GlobalShortcuts); the bridge offers none, and the viewer doesn't register them on its desktop. |
| screen sharing (Zoom, Slack, OBS) | gap | screen-capture is in the broker; there's no capture path or portal yet. |

xdotool-style scripts are new with the suite. `hostctl type WINDOW TEXT` sends a key press and release per character, as typed on a US keyboard (Shift for capitals and symbols; a character no key types is refused). `hostctl key WINDOW CODE --with control,shift` presses a key with modifiers held, and `hostctl click WINDOW X Y` moves, presses and releases. The session already accepted scripted input from devices that control it; view-only devices can't send it.

A VM client's keyboard grab closed a gap the suite found: the bridge now passes a client's keyboard-shortcuts-inhibit to the host as the window's `InhibitShortcuts`. That includes one asked for before the window first shows, which the bridge remembers. The reference viewer then grabs the desktop's shortcuts for that window on Wayland desktops; winit has no grab.

Pointer lock closed another gap. The bridge offers pointer-constraints and relative-pointer to its clients: a lock or confinement goes to the host as the window's `PointerConstraint`, and it goes active when the host says the viewer has locked it. Relative motion from the host reaches the client, moving the pointer into the window first if it isn't there. The reference viewer locks or confines the pointer for a window whose app asks, on Wayland desktops. It tells the session when the desktop has done so, and sends unaccelerated relative motion while the lock holds. Checked through the stand-in desktop, which runs the whole chain both ways. A Wine game itself isn't run.

Left: a dedicated runner to run it nightly, apps people actually cite (KiCad, GIMP, Zoom, OBS, a VM client, a Wine game) in place of the small GTK and libap stand-ins, and the gaps.

Global shortcuts (AP draft 19) are in for native apps.
- **Registering.** An app granted the global-shortcut capability registers key combinations: a W3C code and the modifiers held, at most 32 per app and 256 in the session. Without the grant, or when another app already holds the combination, the shortcut is refused. Revoking the grant drops the app's shortcuts.
- **Pressing.** When the driving viewer presses one in any session window, the session sends the owner `ShortcutActivated` instead of delivering the key, and takes its release and repeats too.
- **Checked** by session tests, a conformance case and the end-to-end test above.
