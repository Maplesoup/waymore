# Design notes

How the plan in `plan.md` was reached, condensed from the planning conversation (November 2026). It records the reasoning, so future decisions stay consistent.

## 1. Wayland today: what it is and what people dislike

**What it is.** Wayland is a protocol (XML spec) plus a tiny IPC library (`libwayland`), hosted at gitlab.freedesktop.org/wayland. The core is deliberately minimal; real features live in `wayland-protocols` extensions (xdg-shell, linux-dmabuf, fractional-scale, color-management…). The latest release seen was 1.49 (June 2026). The **compositor** (Hyprland, KWin, Mutter, Sway, niri) is the display server, window manager and compositor in one. Clients render their own buffers and hand them over.

**Design goals.** Client isolation (no global keylogging or screen reading; capture goes through xdg-desktop-portal + PipeWire), "every frame is perfect" (no tearing), dropping X11 legacy, and modern display handling (per-monitor scale, VRR, HDR).

**Main pain points:**

1. **Fragmentation.** Essential features are optional extensions, so behaviour differs per compositor. This is the root cause we design against.
2. **No client window positioning.** It hurts multi-window apps. The "zones" protocol was merged as experimental in Feb 2026 after 2+ years and 620+ comments, and some compositor and GTK developers still refuse it.
3. **Slow, consensus-driven governance.** Session management only landed in 1.48 (April 2026).
4. **Fragile screen sharing.** Per-compositor portal backends (`-hyprland`, `-wlr`, `-gnome`, `-kde`) are a frequent breakage point. Zoom and Slack still struggle.
5. Missing X11-era tools (global hotkeys, xdotool, color pickers), NVIDIA issues, color management and HDR maturity, XWayland edge cases.

Sources: [Hackaday on window positioning](https://hackaday.com/2025/11/11/waylands-never-ending-opposition-to-multi-window-positioning/), [Phoronix: zones merged](https://phoronix.com/news/wayland-experimental-zones), [Phoronix: wayland-protocols 1.49](https://phoronix.com/news/wayland-protocols-1.49), [Phoronix: 1.48 session management](https://phoronix.com/news/Wayland-Protocols-1.48), [KDE known issues](https://community.kde.org/Plasma/Wayland_Showstoppers), [NVIDIA Wayland issues](https://download.nvidia.com/XFree86/Linux-x86_64/610.43.02/README/wayland-issues.html), [LWN discussion](https://lwn.net/Articles/1008174).

## 2. The idea: tmux/Rex for GUI

Rex (Superlogical, Mitchell Hashimoto) is a terminal multiplexer with persistent server-side sessions you reconnect to from any device. The key insight from tmux and Rex: **they didn't change the app-facing interface** (apps still use a PTY). They inserted a persistent server and gave clients a new protocol. We do the same for GUI:

- **Session host:** small, stable, always on. It owns window state and keeps apps alive with no viewer attached.
- **Viewers:** each attached device does its own layout, compositing, chrome and input. A viewer crash never kills apps.

Wayland's much-criticised "apps don't know their position" choice fits this model, because position really is a per-viewer concern.

## 3. Design principles (why the core is small *and* mandatory)

The user wants integration to be super simple, with legacy dying or wrapped in translation layers rather than growing the core. Wayland's problem wasn't a small core; it was essential features being *optional*. Hence:

1. Hosts implement 100% of the core; apps use any subset.
2. No per-feature extensions; versioned as a whole; conformance suite.
3. Apps never see the transport.
4. Legacy gets a bridge (separate sandboxed process), never a protocol feature.

## 4. App protocol sketch (about a dozen messages)

```
conn   = connect(session)
win    = create_window(conn, { title, app_id, icon, role: normal|dialog|popup, parent? })

loop:
  ev = next_event(conn)
    configure   { size, scale, input_kind: pointer|touch|keyboard }
    input       { pointer, relative_motion, key, touch, text (already-composed text from the input method) }
    attachment  { live | throttled | detached }
    close
  submit(win, frame, damage)

set_metadata(win, { title, actions, size_hints, placement_hint: near_parent|relative_to_parent{x,y}|restore|none })
pointer_lock(win, on) / pointer_warp(win, x, y) / inhibit_shortcuts(win, on)   // only while focused
publish_a11y(win, tree_delta)          // optional for apps to provide; carried ahead of video
audio_open(conn, { channels, rate }) / audio_submit(stream, pcm, frame_ts)   // synced to the window's frames
clipboard_offer(mime_types) / clipboard_request(mime_type)
request(capability)                    // screen_capture | global_shortcut | notify | file_pick
                                       // | input_injection | window_control | assistive_technology | microphone
```

Candidates that may earn a core slot (open questions): a low-latency / direct-scanout flag on `submit`, compressed-video passthrough as a frame payload, and keeping the capability list short and fixed per version.

**Most developers never touch this API.** Integration happens through toolkit backends (GTK, Qt, SDL, winit, Chromium/Electron, Flutter).

## 5. What dies

| Today | New design |
|---|---|
| Apps setting absolute window positions | Placement hints, including a position relative to the parent for dialogs and tool windows; the viewer decides |
| Client-side vs server-side decorations debate | Viewers draw chrome; apps supply title, icon, actions |
| Bars, docks, lock screens as special clients (layer-shell) | Viewer features via the shell API |
| Global keyboard grabs, xdotool, wmctrl, xkill | `request(global_shortcut)`, `input_injection`, `window_control`, `assistive_technology`; one `hostctl` CLI on every host |
| Apps reading other windows or the screen | `request(screen_capture)` only |
| Compositor-specific protocols | Gone: either core or bridge/viewer |

There are deliberately **two protocols**: a tiny, frozen app↔host one, and a richer host↔viewer one where shells and tiling live.

## 6. Windows and macOS

We can't replace DWM or WindowServer, so the system runs there as a guest:

- **Viewers (easy, highest value):** each remote window becomes a real HWND/NSWindow. Precedents: WSLg, RDP RemoteApp, Parallels Coherence, xpra seamless mode. Viewer-drawn chrome looks native, `actions` metadata can populate the macOS menu bar and Windows jump lists, and Cmd↔Ctrl is translated in the viewer.
- **Native-protocol apps (easy):** the library hides IPC and buffers: AF_UNIX or named pipes plus D3D shared textures on Windows, IOSurface on macOS.
- **Bridges for native Win/Mac apps (doable, second-class):** Windows.Graphics.Capture / SendInput / UI Automation; ScreenCaptureKit / CGEvent / AX API. Windows already keeps disconnected sessions alive. macOS needs a logged-in GUI session and permission prompts. Windows desktop editions allow one interactive session at a time; multiple users need Server + RDS licensing.
- Mobile is viewer-only. Linux stays the best host.

## 7. Rust stack

Two rules: the protocol is defined by a spec, not by Rust types; the app library and SDKs expose a C ABI.

| Need | Crate |
|---|---|
| Session host + Wayland bridge | Smithay (used by niri and COSMIC). Chosen over wlroots. |
| X11 bridge (early) | xwayland-satellite |
| Accessibility | AccessKit (maps to UIA, AX, AT-SPI); atspi crate for the bridges' AT-SPI translation |
| Audio | Opus for remote streams; pipewire-rs for the audio bridge and the Linux viewers |
| Transport | quinn (QUIC) + rustls |
| Viewer windows | winit + wgpu |
| Video | gstreamer-rs or ffmpeg bindings; VA-API, NVENC, VideoToolbox, Media Foundation |
| Platform APIs | windows-rs, objc2 |
| Event loop | calloop in the host; tokio only in a separate networking thread or process |

Awkward parts: GPU interop is unsafe FFI (keep it in one small crate); GTK and Qt backends are C/C++ against the C ABI; the web viewer is WASM plus a thin TypeScript layer; watch compile times.

**What the Rust actually builds** (a spec alone does nothing): the host (~35% of effort), viewers (~30%), transport and encoding (~15%), library and backends (~10%), bridges, codegen and conformance (~10%). These are rough planning guesses.

## 8. Build once, offer to everyone

Every Wayland compositor rewrites portals, input, output, rendering, clipboard and session handling. In this design the host is written once (ideally one shared host, boring like the kernel), so portals disappear as a concept. Customization moves to viewers. We ship:

1. **Viewer SDK** (the wlroots equivalent): connection, decode, input translation, latency tricks, OS integration, native windows. A minimal viewer should take a few hundred lines.
2. **Shell kit** for bare-metal Linux viewers: display output, scene graph, layout primitives, lock/idle/power, widget hooks (the layer-shell replacement).
3. **Standalone crates:** codec, clipmap, a11y-wire, color, keymap.
4. **Testkit** including the conformance suite, packaged for third parties.

Lessons from wlroots and Smithay: modules not a framework; swappable parts so nobody needs to fork (Hyprland replaced wlroots with its own Aquamarine backend); C ABI for the viewer SDK; reuse libinput, xkbcommon, libseat, libdisplay-info, PipeWire. Build our own reference viewers only on the public SDK.

## 9. Testing philosophy

Most bugs are caught in fast layers: protocol and conformance tests in-process, headless integration with software rendering and golden images, and netem network namespaces. VMs cover cross-OS and multi-machine work (Windows VMs, Tart on Apple Silicon for macOS, NixOS VM tests for multi-machine Linux). Real hardware (Intel, AMD, NVIDIA, Apple) is needed for GPU paths, hardware codecs, scanout and real latency. Details are in `plan.md`.

## 10. Migrating Hyprland and friends

The main lever is `WAYLAND_DISPLAY`: point an app at the bridge socket and it runs in the host, unset it and it's back in Hyprland. Compositors move over in four optional steps: coexist (guest viewer, no changes), integrate (viewer SDK as a Hyprland plugin), become a viewer (hand the app-facing Wayland server to our bridge, keep config, keybinds and IPC), go native (shell kit widgets replace layer-shell clients). Full table, requirements and tests are in `plan.md`. This moved the local VP transport from Stage 5 to Stage 3.

## 11. Lessons from the X11 holdouts (November 2026)

We looked at what people use instead of Wayland, and why. Nobody has built a mainstream alternative: the options are X11 kept alive (the **XLibre** fork of the Xorg server, adopted by Artix, PeppermintOS and GhostBSD; **Wayback**, Alpine's rootful Xwayland on a minimal compositor; **Phoenix**, a subset X server written in Zig) and **Arcan**, the only independent stack. Arcan's A12 network protocol and its bridges for legacy apps make it the closest prior art to ours.

Why people stay on X11 (forum and community sources, so anecdotal):

1. Their desktop or window manager has no mature Wayland session (Xfce, MATE, Cinnamon, i3, openbox, dwm). Wayland made every window manager a full compositor, which small projects could not afford.
2. Missing tools: xdotool, xkill, wmctrl, colour pickers, global hotkeys. Wayland refused them, then each compositor rebuilt them with its own IPC.
3. Apps that need X11: KiCad declines Wayland bug reports; multi-window apps cannot place dialogs and tool windows.
4. `ssh -X` just works.
5. Old GPUs, VMs and NVIDIA.
6. Inertia, and resentment at being pushed: GNOME and Kubuntu dropped X11 sessions before parity, and XLibre forked partly in protest.

The common thread is that Wayland's core design was rarely the problem. What broke was moving over: no cheap way to bring a desktop across, abilities forbidden instead of gated, and old paths removed before the new one worked. Plan changes (see "Lessons from the Wayland transition" in `plan.md`): decisions 14 to 17 (gate power instead of forbidding it, one control interface, parent-relative placement, a fixed protocol cadence); a wider capability list; pointer lock and shortcut inhibit in AP v0; a software path with no GPU requirement; X11 desktops on the migration path (guest viewer on X11, rootful X11 desktop mode); `hostrun --ssh`; a workflow parity suite that gates Stage 7; legacy bridges that retire on evidence, never on a schedule.

Sources: [Hackaday](https://hackaday.com/2025/07/28/wayland-will-never-be-ready-for-every-x11-user), [It's FOSS: projects keeping X11 alive](https://itsfoss.com/projects-keeping-x11-alive/), [The Register: GhostBSD and XLibre](https://www.theregister.com/2026/02/24/ghostbsd_plans_to_adopt_xlibre/), [Alpine wiki: Wayback](https://wiki.alpinelinux.org/wiki/Wayback), [Linuxiac: Phoenix](https://linuxiac.com/phoenix-emerges-as-a-modern-x-server-written-from-scratch-in-zig/), [Arcan wiki](https://www.github.com/letoram/arcan/wiki/Engine-Display-Server), [KDE on Plasma's X11 session](https://planet.kde.org/nate-graham-2025-06-21-about-plasmas-x11-session).

## 12. Accessibility and audio as key goals (November 2026)

The user set accessibility as a key goal of the whole system, not a feature. Wayland is the cautionary tale: Orca has been unreliable on Wayland for years because a screen reader must see every key first and act on other apps, and Wayland's security model blocked both. GNOME's fix, Newton, is still unmerged branches across wayland-protocols, AccessKit, Mutter, Orca and GTK. Sticky, slow and bounce keys, mouse keys, on-screen keyboards and magnifiers were lost or rebuilt per desktop. Remote desktops are worse: RDP and VNC send pixels only, so blind users run a second screen reader on the remote machine, and NVDA needs add-ons such as RDAccess to cope.

Our architecture is unusually well placed, because the host already holds every app's accessibility tree and the viewer already receives it. What follows from that (decisions 18 to 20 in `plan.md`):

1. **The device's own screen reader reads remote apps.** Viewers expose remote trees through UI Automation, the macOS and iOS accessibility APIs, Android's, and ARIA in the browser. This is a headline feature no RDP or VNC setup has.
2. **Trees are core data, ahead of video,** and a viewer can subscribe to them alone: a non-visual viewer needs a few kbit/s and can drive a braille display.
3. **Assistive technology is one core role,** not a pile of permissions: every tree, focus and text-cursor events, first look at keys with the right to consume them, and actions on any app. Grantable before login and without a visual prompt.
4. **Bridges translate AT-SPI,** so the bridged majority of apps is accessible until toolkits go native.
5. **Aids are built once in the viewer SDK** (input aids, magnifier following focus and caret, colour filters, visual alerts), and **accessibility settings are session state**, so they follow the user to every device.
6. **Accessible from power-on:** greeter, lock screen, prompts and first-run setup work with a screen reader.
7. **Gates and people:** tree lint on first-party apps, scripted screen readers in CI and the VM matrix, screen-reader checklists per OS, screen-reader and low-vision users in the daily-driver gate, and assistive-technology users and developers reviewing the spec from Stage 1.

Audio was missing from the plan entirely. It is now core (decision 20): apps send PCM through AP, the host routes it (Opus remotely) with timestamps against the window's frames, it plays on the viewer the user is driving, microphone is a capability, and legacy apps reach the host through a per-session PipeWire audio bridge. Sound cues and speech are accessibility needs as much as media.

Sources: [GNOME a11y blog: Newton](https://blogs.gnome.org/a11y/), [LWN: Newton](https://lwn.net/Articles/971541), [GNOME wiki: Accessibility + Wayland](https://wiki.gnome.org/Accessibility/Wayland), [GNOME wiki: GTK accessibility](https://wiki.gnome.org/Projects/GTK/Accessibility), [KDAB: Plasma Wayland accessibility](https://www.kdab.com/enhancing-accessibility-and-creative-tools-in-kde-plasma-wayland/), [WebAIM: RDP and VNC carry no accessibility](https://webaim.org/discussion/mail_message?id=45136), [NVDA RDAccess](https://github.com/nvdaaddons/rdAccess).

## Prior art to study

xpra (persistent X sessions), NX/NoMachine, RDP RemoteApp, Arcan and its A12 network protocol, Plan 9 rio, Mosh (predictive local echo), waypipe, WSLg, Wayback (rootful Xwayland desktops), XLibre and Phoenix (what X11 holdouts value), GNOME's Newton (Wayland-native accessibility), NVDA Remote and RDAccess (screen readers over remote desktop).
