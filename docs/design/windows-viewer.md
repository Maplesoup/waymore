# The Windows viewer

Stage 4's Windows viewer: `pw-viewer-windows` (`viewers/reference-windows`),
each remote window a native window on the Windows desktop, or (`--desktop`)
the whole session as one full-screen desktop. Like the Linux viewer it is a
composition root only, on the public viewer SDK: the viewer shell, QUIC, and
the desktop window adapter's winit backend (`adapters/desktop-window`), which
the Linux viewer uses on X11 and is now built for Windows too. What differs
is what Windows has and what it lacks.

## What it is built from

| | Linux viewer | Windows viewer |
|---|---|---|
| windows | Wayland (sctk) or winit on X11 | winit (Win32), drawn by softbuffer |
| lossless pictures | zstd (C) | ruzstd (pure Rust, as the web page) |
| lossy pictures | FFmpeg's H.264 (VA-API, else software) | Media Foundation's H.264 decoder (`adapters/codec-mf`) |
| audio | libopus | opus-pure, played and recorded through cpal (WASAPI) |
| reaching the host | QUIC, or its Unix socket | QUIC |
| the device's certificate | `~/.config/post-wayland` | `%APPDATA%\post-wayland` |
| light or dark | the settings portal | Windows', through winit (`ThemeChanged`) |
| notifications | the desktop's service | Windows' toasts (`windows_notify.rs`) |

The adapter's Linux-only parts (the Wayland backend, the X11 window manager
and clipboard, D-Bus) are compiled only on Linux and the BSDs; CI's portable
job builds and tests the adapter and the viewer on Windows and macOS.

## Windows' own behaviour

- **Popups and dialogs are owned windows** (`with_owner_window`): kept above
  the window they belong to, minimised with it, and off the taskbar.
  Tooltips (popups without a grab) are shown without taking the keys.
- **The clipboard**, both ways (`windows_clipboard.rs`, on clipboard-win):
  text (`text/plain;charset=utf-8` and `CF_UNICODETEXT`), rich text
  (`text/html` and "HTML Format", its fragment, the header written and
  read by clipboard-win) and images (`image/png` and the "PNG" format
  browsers and Snipping Tool put there, else the bitmap, converted by
  `clip_image.rs`: 24- and 32-bit, either way up, opaque when its alpha is
  all 0 or all 255; the session's images go as PNG and as a bitmap, for
  programs that take only bitmaps, such as Paint). A listener
  (`AddClipboardFormatListener`, on a thread of its own) hears every
  change and offers the host the types it has; the host's reads are
  answered from the clipboard as it is then. Changes within 30 ms are one:
  a program's copy may change it a format at a time, and each was offered.
  The session's types are read from the host as soon as they're offered
  and put on Windows' clipboard together, rather than rendered when
  something pastes: Windows' delayed rendering answers on a window's
  thread, which would wait on the network. The change this makes is known
  by the clipboard's sequence number and not offered back. Seen both ways
  in the VM (`windows-vm.sh clip`, at the clipboard example): HTML and its
  text, and a 4 by 2 image as a bitmap and as a PNG, pixel for pixel,
  alpha too where Windows keeps it (a bitmap has none). Files copied in
  Explorer (`CF_HDROP`) are offered as their contents (draft 47,
  `docs/design/file-transfer.md`: pulled into the session when an app
  pastes them) and their `file:///C:/...` paths (seen in the VM,
  `windows-vm.sh clip files`: a note and a folder of 1 MiB pasted in the
  session, equal byte for byte). The other way (draft 48), an app's copied
  files go on Windows' clipboard as `CF_HDROP` by delayed rendering,
  pulled into the viewer's transfers folder only when pasted
  (`windows_render.rs`; seen in the VM: `session "examples/clipboard
  @files"`, then `clip dump`, the pasted files' SHA-256s the session's).
  Windows has no primary
  selection, so the session's stays in the session (decision 27): the
  broker passes it between apps whatever the viewer has, so selecting in
  one session window and middle-clicking in another pastes, and the viewer
  never puts it on Windows' clipboard.
- **Drag and drop** (draft 33, `windows_drag.rs`), both ways, by OLE on
  the event loop's thread: text as `CF_UNICODETEXT`, HTML as "HTML
  Format" (`cf_html.rs`) and files (`CF_HDROP`): in, as their contents
  (draft 47) and as `text/uri-list` of `file:///C:/...` URIs; out, the
  session's pulled into the viewer's transfers folder first (draft 48). A
  session app's drag has its text, HTML and files read from the host
  first, as the clipboard's are (Windows
  asks a drag's data on a window's thread, which mustn't wait on the
  network), then runs as Windows' own (`SHDoDragDrop`: the shell's data
  object, drop source, cursors and drag image), and ends as Windows says:
  dropped (copy or move), cancelled (Escape, or nowhere that takes it),
  or on a session window, whose app ends it. Each window is a drop target
  of ours rather than winit's (which takes files only): a Windows
  program's drag over one is the window's `DragOver` with the types it
  has, and Windows is answered with the app's `DragStatus`, which the
  presenter keeps where the targets read it, since a session drag runs in
  Windows' modal loop, where the backend's commands wait. A drop's data is
  taken at the drop, for the host's reads after. Seen in the VM
  (`windows-vm.sh drag`, a WinForms window that drags and takes drops, at
  the drag example): the session's text and HTML dropped on it, its text
  and a file dropped in the session (the file's contents pulled into the
  session, draft 47), a session drag cancelled with Escape
  (0) and one dropped on its own window. The session's drag icon is the
  drag's picture: the app's icon at the window's density
  (`pw_viewer_sdk::cursor::picture_at`), given the shell's drag helper
  (`IDragSourceHelper::InitializeFromBitmap`) as straight BGRA, since
  the shell premultiplies it (given premultiplied pixels, translucent
  ones came out multiplied twice). The shell draws a drag's picture only
  over windows whose drop targets use its drop helper
  (`IDropTargetHelper`), as Explorer's do; the viewer's do now, so the
  session's icon and Windows programs' pictures (Explorer's of a file)
  show over the session's windows, where before neither did. Seen in the
  VM (the drag example's icon, an orange disc translucent inside a solid
  ring): over the desktop and over its own window, each pixel the icon
  over what's under it at the shell's 75% (the ring 213, 140, 65 over the
  desktop's 131, 172, 200; inside, at alpha 160, 182, 152, 115); and
  Explorer's picture of a folder over a session window. Over Windows
  Terminal, which doesn't use the helper, no program's picture shows.
  In desktop mode the canvas's window is the drop
  target: the SDK's canvas gives the drag to the window under it, and
  Windows is answered with that window's app's status (desktop mode's
  presenter passes it on as the canvas's while the drag is over it). Seen
  in the VM (`--desktop`, the drag example filling the canvas): a file
  and text dragged from `drag.ps1`'s window dropped on it, the file's
  contents pulled into the session and the text read, Windows told each
  was copied.
- **The input method** (decision 23): windows allow the IME, its composition
  goes to the app as preedit and its result as a commit, and keys it uses
  are marked composing, typing nothing. This is the winit backend's, so X11
  gains it too. Not yet tried with a real CJK input method.
- **Keys, checked by tables** (`testkit/vm/windows/keys.txt`, typed by
  scan code as a keyboard sends them, at the keys example, by
  `windows-vm.sh keys`): letters, digits and punctuation with and without
  Shift, editing, arrow and function keys, shortcuts with Control and Alt,
  the keypad with Num Lock on and off, Caps Lock, and keys after F10
  (Windows' menu key); 71 rows, all as an app should get them. Its first
  run found, beyond its own harness's lock keys:
  - shortcuts typed their letter (Ctrl+C typed "c" as well as being the
    shortcut), since winit's `text` ignores Control, on every platform
    (the Linux viewer on X11 too): the text is now winit's
    `text_with_all_modifiers()`, Ctrl+C a control character, which isn't
    text, and Alt alone types nothing (but on macOS, where Option types;
    Control and Alt together are Windows' AltGr, which types);
  - the space bar's key was "Space", where W3C's is " ";
  - Ctrl+Alt+A's key was "Unidentified" (the US layout gives nothing
    there): it is now the key without modifiers, "a", as browsers have it;
  - punctuation's shortcut key was the shifted character (Shift+Minus gave
    "_", where Shift+A gave "a"): the SDK gives every viewer the US
    layout's unshifted character for punctuation's codes too.

  And on other layouts (`keys-de.txt`, German: QWERTZ, umlauts, AltGr's
  @ € { \ | ~, the circumflex and acute as dead keys, a dead key before a
  space or a letter it doesn't combine with; `keys-fr.txt`, French:
  AZERTY, the digit row shifted, AltGr, circumflex and diaeresis), the
  layout switched for the window by the harness (`layout KLID`): 32 and 20
  rows, all as expected, and the viewer's keyboard layout table each run
  hears is its layout's (`table` rows; decision 23, `windows_layout.rs`,
  read by `ToUnicodeEx` and told when the layout changes). A dead key's
  press is "Dead" and types nothing; the next key's is the composed
  character ("â"). AltGr reaches the app
  with no modifiers (Windows presses Control with it, but winit takes the
  pair as AltGr): it is a level of its own, as on Linux, and can't be
  taken for Ctrl+Alt's shortcuts, though browsers on Windows report it as
  Control and Alt. Two things beside the tables: Super's key was "Super",
  where W3C's is "Meta" (on X11 too), and Meta's keys typed their
  letters, as Control's had; neither does now.
- **The keyboard grab** (`windows_grab.rs`): the keys Windows keeps for
  itself (the Windows keys, alone and with others; Alt+Tab, Alt+Escape,
  Alt+F4; Ctrl+Escape) go to the session while a window that grabs is in
  front: desktop mode's canvas, and windows whose apps asked for the
  desktop's shortcuts (keyboard-shortcuts-inhibit on Wayland, Keyboard
  Lock in the web page). A low-level keyboard hook (`WH_KEYBOARD_LL`), on
  a thread of its own so it always answers in time, takes them before
  Windows acts on them and hands them to winit's loop. Nothing pressed
  with Control and Alt both held is taken (Ctrl+Alt+Delete and
  Ctrl+Alt+Tab stay Windows'), and a taken key's release is taken
  wherever the keys are by then, so nothing sticks. Found on the way: the
  process's own hook was never called for keys to its windows while winit
  had raw keyboard input registered for device events (a bare Win32
  window in the same process, or winit's with device events off, and the
  hook was called), so the winit backend turns device events off on
  Windows; nothing used them. Checked by a table (`keys-grab.txt`: 9
  rows, all reaching the keys example, which asks for the grab; no Start
  menu, Run dialog or switcher, and the window not closed) and by QEMU's
  hardware Windows key, which reached the app with the Start menu shut.
- **Windows' icons** (draft 45, `docs/design/window-icons.md`): each
  window's small icon (title bar) and big icon (taskbar, Alt+Tab) are its
  app's, the pictures nearest 16 and 32 logical pixels at its scale.
  Checked in the VM (`scripts/windows-vm.sh icon Menus`, the menus example,
  whose icon is a colour per size): `WM_GETICON` gives its 16-pixel red
  and 32-pixel blue, as the title bar and taskbar show.
- **Grouped on the taskbar by app** (`windows_taskbar.rs`): each window's
  AppUserModelID is `Waymore.<its app id>` (set through its property store
  before it shows), so each remote app has a taskbar button of its own,
  with its icon, rather than all sharing the viewer's. Windows without an
  app id stay in the viewer's group. Checked in the VM with the menus and
  paint examples: `scripts/windows-vm.sh icon` reads each window's group
  (`Waymore.org.post-wayland.Menus`, `...Paint`), and the taskbar shows
  two buttons.
- **Apps' actions are their jump lists' tasks** (draft 49,
  `docs/design/app-actions.md`): right-clicking a remote app's taskbar
  button shows its actions ("New Window"); a task runs the viewer again
  with `--action APP ACTION`, which hands it to the viewer already
  running over a named pipe (or attaches and invokes it if none is), and
  the window the action raises comes forward. Seen in the VM with the
  actions example: both tasks listed under "Tasks", each clicked reaching
  the app, its window raised above the console in front. In desktop mode
  the one window's jump list has every app's actions, titled with their
  apps' names ("Actions: Take a Note"), and the action's window comes
  forward on the canvas, its workspace shown; seen in the VM.
- **Menus as data are Windows' own** (decision 26, `windows_menu.rs`): a
  window's menu bar (`SetMenuBar`) is its native menu bar, and a menu its
  app shows (`ShowMenu`: a context menu, a dropdown) a native popup menu
  below its anchor, so both open at once at any round trip, and the
  keyboard (Alt, F10, arrows, Enter, Escape) and screen readers work them
  as any program's (UI Automation reads an "Application" menu bar with the
  app's menus). Accelerators show right-aligned, `&` stays a character,
  checks and radio items are marked, disabled items greyed. A popup runs
  in Windows' own modal loop and answers with the choice or a dismissal; a
  menu bar's choices reach the app through AP/VP draft 44
  (`MenuBarChoice` from the driving viewer, checked against the bar,
  `MenuBarChosen` to apps speaking draft 44 or later only), since before
  it nothing carried them. The window keeps its client area's size as a
  bar comes or goes. Seen in the VM with the menus example (`cargo run -p
  pw-libap --example menus` in the session): File > Open and Edit > Zoom >
  Small chosen from the bar by keyboard, Cut and Copy from the context
  menu, and a context menu dismissed with Escape, each reaching the app.
  The web page draws them as ARIA menus (`web-viewer.md`); the Linux
  viewer doesn't draw them yet and answers an app's menu as dismissed, so
  the app isn't left waiting (`on_sway_an_apps_menu_is_answered_though_not_drawn`).
- **Text without a key**: Windows' `VK_PACKET` (typing tools, remote
  desktops sending Unicode) has no physical key; its text is committed on
  its own.
- **Screen readers** read the session's windows through UI Automation:
  AccessKit's Windows adapter, as accesskit_winit gives it to every
  backend. A screen reader's first question switches the viewer's screen
  reader mode on, so the host starts sending the window's tree; the
  window's announcements are a live region whose changes UI Automation
  raises (`LiveRegionChanged`), which Narrator and NVDA speak. Found here:
  apps' labels were read as nothing, since AccessKit names a label by its
  value (on AT-SPI too) and AP's name is its label; the window adapter now
  gives a label its name as its value.
- **Notifications are toasts** (`windows_notify.rs`, WinRT through the
  `windows` crate, no `unsafe`): apps' notifications and windows' alerts,
  with the app's id as the attribution, under the viewer's own app id
  (`Waymore.Viewer`), which it registers in
  `HKCU\Software\Classes\AppUserModelId` (an unpackaged program's toasts
  show only under one Windows knows). Clicking one, on its banner or in
  the notification centre, answers it; closing its banner dismisses it and
  takes it out of the centre too (Windows keeps it there otherwise); one
  that times out into the centre stays up at the host. The toasts' own
  events carry the answers, so they reach the session while the viewer
  runs; leftovers from an earlier run are cleared at start, since the host
  shows what's still up on the driving viewer again. `--no-notifications`
  leaves them at the host.
- **Fonts** for predictive echo: no fontconfig, so a generic family maps to
  Windows' fonts (monospace to Consolas, serif to Times New Roman, else
  Segoe UI). Apps' fonts are the session machine's, as in the browser.
- **Lossy pictures** are decoded by Microsoft's H.264 decoder, a Media
  Foundation transform (`adapters/codec-mf`), driven synchronously in
  low-latency mode so each access unit's picture comes straight out, as the
  port asks. Its NV12 is converted to BGRX in pure Rust by the matrix the
  host's encoder declares (BT.601, limited range), so lossy windows look as
  they do on Linux. It is COM, so the crate allows `unsafe` (2026-12-17),
  in `mf.rs` alone. COM's threads: the crate keeps the process's
  multithreaded apartment (`CoIncrementMTAUsage`) and joins no thread to
  it, since joining winit's thread first made OLE (drag and drop) panic;
  the decoder works from either kind. Without Media Foundation (Windows'
  N editions without the Media Feature Pack) the Hello says no lossy
  frames and the host keeps the windows lossless.
- **Winsock**: our UDP socket is made with rustix, which (unlike std) needs
  Winsock started; a viewer whose first socket was ours failed with 10093.
  `pw_quic` starts it once.

## Testing it in a VM

`scripts/windows-vm.sh` runs Windows 11 Enterprise (evaluation) in KVM through
dockur/windows, listening only on this machine. Beside building and CI's
checks there, it drives the viewer end to end:

```sh
scripts/windows-vm.sh session examples/paint examples/clipboard   # a host and apps the VM reaches
scripts/windows-vm.sh session --codec h264 examples/paint          # its windows always lossy
scripts/windows-vm.sh cargo build --release -p pw-viewer-windows
scripts/windows-vm.sh desktop 'C:\src\waymore\target\release\pw-viewer-windows.exe --connect 172.30.0.1:4434 --fingerprint …'
scripts/windows-vm.sh input "move 300 300" "down" "move 500 400" "up" "text Hello" "copy some text"
scripts/windows-vm.sh shot screen.png
scripts/windows-vm.sh golden Pattern                               # the window against the host's picture
scripts/windows-vm.sh scale 125                                    # the display's scale, live
```

- **The session** runs in a container on the VM's own network (Docker's
  `--network container:`), at the VM's gateway address: nothing on this
  machine is opened, and its firewall (which drops containers' traffic to it)
  stays as it is. The host admits any device, since only the VM reaches it.
  It is given the GPU's render node, for its VA-API encoder.
- **Programs on the VM's desktop** run as a scheduled task in the signed-in
  session (`/it`); an SSH session has no desktop.
- **Input** is Windows' own `SendInput` (`testkit/vm/windows/input.ps1`), as
  a user's mouse and keys come (a `right` step for a right click). Steps
  for an open menu go in the same run as the steps that opened it:
  starting another run takes the focus, and Windows closes the menu. QEMU's monitor can't place the pointer: its
  `mouse_move` is relative, went to the PS/2 mouse, and parked the pointer
  in the corner, where clicks show the desktop.
- **Screenshots** are QEMU's picture of the display, through its monitor.
- **Golden images** (`golden WINDOW`): the session window titled WINDOW
  as the viewer shows it, cut from QEMU's picture at its client area
  (`testkit/vm/windows/rect.ps1` finds it and brings it to the front),
  against the host's own picture of it (`hostctl screenshot`), pixel for
  pixel; it fails on any difference or a size the host doesn't have.
  `examples/pattern` (libap) is made for it: every pixel a function of
  where it is (1-pixel checkers, a 1-pixel grid every 16, gradients and a
  blue stepping every 4), drawn again at whatever size it's given, so an
  offset, a scaling, filtering or a colour change shows.
- **The display's scale** (`scale PERCENT`, `testkit/vm/windows/scale.ps1`),
  set live as Settings sets it (`SystemParametersInfo`'s undocumented DPI
  override, in steps of 25% from the recommended), so running windows are
  sent `WM_DPICHANGED`. Windows keeps the screen's logical size from
  shrinking too far: at the VM's 1280 by 800, 125% is the most it gives
  (150% asked, 125% given). The scripts that place or measure (`input`,
  `golden`'s `rect.ps1`) are per-monitor DPI aware, so their pixels are
  the screen's at any scale.
- **Windows' clipboard** (`clip`: set text, HTML, a bitmap or a PNG
  there, or read what's there).
- **Keys by scan code** (`press`, `release`, `tap`, `lock` and `layout`
  steps; `keys [TABLE [WINDOW]]` runs a table, US by default, and checks
  what the keys example printed). Scripts and their steps are copied in
  by `scp`: piped into PowerShell over SSH, one upload in five never
  ended (2026-12-18), which was the input script's old hang.
- **What a screen reader sees** (`uia WINDOW [MS]`,
  `testkit/vm/windows/uia.ps1`): a UI Automation client on the desktop, as
  Narrator and NVDA are, prints the window's tree (raw view) and the
  live-region changes heard in MS milliseconds.
- **The clock**: Windows reads QEMU's clock (UTC) as local time, and its
  default zone (Pacific) put it 8 hours ahead, so every build's outputs were
  newer than any source synced and nothing rebuilt. The VM's zone is UTC.

What was seen this way, at a 6.4 ms round trip: windows shown with
Windows' frames, drawing with the mouse, keys and typed text (accented and
symbols), the clipboard both ways (text with accents and ✓), the viewer
restarted and the session as it was, and desktop mode tiling two windows.
The pattern, lossless, pixel for pixel the host's at 320 by 200 and
maximised at 1280 by 729 (96 dpi); against a `--codec h264` session the
same check fails, 62,009 of its 64,000 pixels off by up to 175. Scaled
(draft 35): switched live to 125% with the viewer running, the window
grew to 400 by 250 and the app drew at 1.25, the viewer showing its
picture pixel for pixel (and maximised, 1280 by 711), and back at 100%
likewise; a viewer started at 125% too. A viewer started at 125% after
the window was maximised at 100% first showed it at the session's size,
1024 by 569 logical, partly off the screen and under the taskbar; now a
new window not wholly inside its monitor's work area is shrunk to fit,
frame and all, and centred, as Windows does with a remembered placement
(`adapters/desktop-window/src/fit.rs`; the work area `GetMonitorInfoW`'s,
elsewhere 90% of the monitor), and the app is told its new size: 1261
by 693 at (9, 38), pixel for pixel the host's, then back at 100%
1009 by 554, likewise.
With `--codec h264`: drawing on lossy pictures, 99.3% of pixels within 3
levels of the host's own picture (`hostctl screenshot`) and a uniform
−0.85 from limited range's rounding, and the window maximised to 1280 by
727 (a new decoder, its height padded to whole macroblocks by the
decoder). `adapters/codec-mf/tests/decode.rs` decodes two pictures the
host's encoder made, on Windows, in CI's portable job. Read through UI
Automation, the announce example's window (`uia Announcer 4500`):

```
Window "Announcer" focused
  TitleBar "Announcer"
    ...
  Window "Announcer"
    Text "Press any key"
  Text "Tick 82"
live: Tick 82
live: Tick 83
live: Tick 84
```

Notifications, with the notify example (`session examples/notify`; the
session lets it notify): its toast shown as Windows' own; clicked on the
banner and in the notification centre (after it timed out there), both
reaching the app as clicked; closed with the banner's X, reaching it as
dismissed and gone from the centre; a restarted viewer clearing the last
run's from the centre.

## Not yet

- Lossy pictures decode in software: the decoder could use the GPU
  (DXVA, through a Direct3D 11 device manager) and hand the presenter a
  texture; neither is measured yet.
- A notification cleared from inside the notification centre: Windows
  isn't known to tell a running program, so it may stay up at the host
  until its app closes it (not seen either way).
- Screen readers by ear: Narrator and NVDA speaking the windows (a UI
  Automation client reads them; nobody has listened), and actions from
  them (Invoke, focus, values) on a richer app than the examples, such as
  a GTK app through the bridge.
- The plan's checks: the UX
  checklist (Alt-Tab, snapping, multiple monitors and scales), and latency
  on real hardware.
