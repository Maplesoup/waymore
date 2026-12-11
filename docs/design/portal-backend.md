# The portal backend for apps outside the host

2026-12-11, AP draft 39. The plan's migration path asks for "a portal backend (`xdg-desktop-portal-<ours>`) that serves screen sharing, screenshots and global shortcuts through host capabilities, so legacy apps work whichever side they run on". Inside the session the bridge already answers its apps' portals on its own bus (`docs/design/coexisting.md`). This is the other side: apps running directly on the desktop, which reach the desktop's xdg-desktop-portal. How to install it and what it serves: `bridges/portal/README.md`.

## Host windows first, then the desktop's (decided 2026-12-11)

xdg-desktop-portal gives each interface to one backend, chosen in portals.conf, and doesn't merge pickers. So a backend that takes ScreenCast over would lose the desktop's monitors and windows, unless it hands requests on. The user chose this design:

- **ScreenCast and Screenshot open the host's prompt.** It lists the session's windows, captured directly, plus **Something on the desktop**.
- **That choice passes the request to the desktop's own backend** (the next one), with the same handles, so the desktop's picker shows and its answer is the app's.
- **GlobalShortcuts stays with the desktop's backend.** On Hyprland it already fires while a session window, shown by the guest viewer, has the keys. Ours would serve it only where there's no desktop backend, which arrives with Stage 6.

The alternatives were host windows only (simpler, but nothing on the desktop could be shared while opted in) and serving only bare hosts (no use until Stage 6).

## The protocol: draft 39

The prompt is the host's, and capture goes through its broker (decision 8), so offering the desktop needs the protocol:
- `CaptureOpen.desktop`: the app can also capture from the desktop.
- `CapturePick.desktop`: the prompt shows the extra row.
- `CapturePicked.desktop`: the user picked it. A pick that didn't offer it, answered with it, is not sharing.
- `CaptureEnded.desktop`: the app captures there instead.

All four are additions. libap gains `open_capture_or_desktop` and `capture_picked_desktop`, and the fields on its non-exhaustive events, so libap stays 1.x (cargo-semver-checks passes).

**Drafts after the freeze.** The host matched each app's draft exactly, so bumping to 39 would have refused every app built against libap 1.0.0 (draft 38). Since drafts after the freeze only add, the host now takes apps speaking any draft from `OLDEST_APP_VERSION` (38) to its own, and welcomes each with the draft it spoke, which is what libap checks. Viewers still speak the host's draft exactly; the viewer SDK isn't frozen.

## How it works

`bridges/portal` is a legacy wrapper, so a bridge (decision 3). It's an AP client through libap, with zbus and PipeWire.

**A request.** Each Start or Screenshot runs in four steps:
1. It connects to the host as the app that asked.
2. It asks for the screen-capture capability; the prompt may ask the user first.
3. It opens a capture offering the desktop.
4. It waits for the user. The frontend's Close on the request cancels the wait.

**The four outcomes:**
- **A window:** for a cast, the first picture makes a source in the desktop's PipeWire, and Start answers with its node once the graph has it. Later pictures feed it until the session closes or the capture ends.
- **The desktop:** the desktop's backend is called with CreateSession (the app's session handle), SelectSources (the app's options) and Start (the app's request handle). Its Closed signal is relayed.
- **Refused:** cancelled.
- **No host:** the desktop's backend.

**The sources** are pw-cast's (`lib/cast`). The bridge's own source code moved there so both processes share it.

## Checked

`testkit/tests/portal.rs`, through the real xdg-desktop-portal 1.22, in a sandbox: a private bus, PipeWire and WirePlumber, and a fake desktop backend with Access for the Screenshot portal. The second test has no host. Session tests cover draft 39's picks and the draft range. The conformance suite and the libap suite include the new fields and calls. Mutation-checked:
- SelectSources' options not handed on;
- the desktop's screenshot refused;
- the prompt without the desktop's row;
- a closed session's source left behind;
- "the desktop" taken as a refusal.

## Findings

- **With `XDG_DESKTOP_PORTAL_DIR` set, xdg-desktop-portal reads portals.conf from that directory, not `XDG_CONFIG_HOME`.** The test puts it there.
- **The Screenshot portal needs an Access backend.** A desktop has one; the test's fake desktop provides it.
- **A backend must be on the bus when the frontend starts,** or the frontend doesn't offer its interfaces. In use, D-Bus activation covers it.

## Not yet

- **Remembered choices.** A host window's cast answers `persist_mode` 0, so the prompt asks every time, as decision 8 has it for the session's own apps. Restore data from the desktop's backend is honoured.
- **The cursor** isn't drawn into host windows' casts (cursor mode hidden only). Captures carry none.
- **Screenshots** always ask, even when the app says not interactive.
- **Nested-compositor CI** on a real desktop backend (xdg-desktop-portal-wlr on headless sway) beside the fake.
