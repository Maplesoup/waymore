# Session semantics (Stage 2)

Stage 2's goal is the product promise: sessions survive anything short of a host reboot, several viewers attach at once, and access is secure from anywhere. Coexisting with a desktop has its own note (`coexisting.md`). This one tracks the rest of Stage 2's build list as it lands.

## hostctl and control clients (VP draft 12, 2026-12-03)

Decision 15 puts one control interface on every host: a control channel in VP, with a `hostctl` CLI on top. The channel's commands were in the session core since draft 6, but nothing used them from outside a viewer.

- **Control clients.** VP's Hello says `control_only` (draft 12). The host answers with a Welcome and then only with replies to control requests. A control client gets no windows, frames, audio or records, never drives the session (so it doesn't take audio or focus from the viewer the user is using), and anything other than a control request closes it. It counts against the viewer limit.
- **`hostctl`** (`viewers/hostctl`, a composition root: QUIC plus the schema) connects as a control client, sends one request and prints the reply:

  ```sh
  hostctl list                       # number, role, app id, size, title
  hostctl focus 3                    # on the viewer the user is driving
  hostctl close 3                    # asks the app
  hostctl kill 3                     # closes the app at once
  hostctl move 3 100 50              # in the session layout
  hostctl resize 3 1280 800
  hostctl workspace 2
  hostctl screenshot 3 shot.png
  hostctl pick 3 10 10               # RRGGBBAA
  ```

  It finds the host as viewers do (`--connect`, default the local port; `--cert`, default `$XDG_RUNTIME_DIR/post-wayland/host-cert.der`).

Checked:
- **Session test:** a control client gets only its replies, frames don't reach it, focus goes to the driving viewer, and anything else closes it.
- **Conformance case** for control clients.
- **End to end** (`testkit/tests/hostctl.rs`): a host, an app through libap and the real binary. `list` shows the window, `pick` and `screenshot` read its pixels (decoded from the PNG), `resize` reaches the app as a Configure, and an unknown window is an error.

Not yet:
- **Scripted input** (`ScriptedInput`) needs the input-injection capability, which waits for the permission broker.
- **Minting activation tokens** from hostctl (decision 28).
- **Device identity.** Anyone holding the certificate can connect as a control client until devices are paired.

## Chaos (2026-12-03)

Stage 2's chaos tests, through the real adapters: a libap app on the Unix socket, the session on its shell, and viewers over QUIC through a UDP proxy that can drop everything or give the viewer a new address (`testkit/tests/chaos.rs`). In each case the app must survive, never seeing the host go away, and a viewer must end up with the app's latest picture and working input.

| Case | What happens | Result |
| --- | --- | --- |
| The network drops for 5 s, with a click sent into the outage | QUIC rides it out (idle timeout 10 s, keepalives every 2 s). The click lands when the network returns, and the app's answer reaches the same connection. | passes |
| The network drops for 12 s (CI) or 60 s (by hand, `--ignored`) | The connection times out on both sides. The viewer attaches again, gets the window and its latest picture, and input works. The app never notices. | passes; 1 hour is the same path |
| The viewer's address changes three times (a NAT rebinding, or Wi-Fi to mobile, as the host sees it) | QUIC migrates the connection. Input and pictures carry on with no reconnect. | passes |
| A viewer dies mid-frame (it clicks, then the network to it goes silent; no close reaches the host) | Another viewer attaches straight away, while the host still holds the dead one's connection. It gets the latest picture, and its input is answered within 5 s. The dead viewer holds nothing up. | passes |
| A bridge is killed (SIGKILL) beside a native app (`coexisting.rs`) | The host removes the bridge's windows, and the native app keeps its window and keeps committing. Wayland apps die with their compositor; a restarted bridge can't adopt them. | passes |

Repeated three times in a row without a failure. Still to do from the chaos list: the viewer's own process killed mid-frame (the proxy stands in for it), an IP change while frames are in flight at volume, and a 72-hour soak.

## Several viewers: who sizes windows, and conflicting input (2026-12-03)

Several viewers could already attach at once and all see the session. Two rules were missing, both in the session core (`modules/session`):

- **The driving viewer sizes windows; the others scale.** The plan's sizing policy for per-window viewers. A viewer's `ResizeWindow` is kept for that viewer, but reaches the app only while that viewer drives, that is, the one attached or used last. The others show its pictures scaled. When another viewer takes over, by attaching or by input, its kept sizes apply, so a phone and a desktop attached at once don't fight over a window's size. The same happens when the driver leaves.
- **Handing over releases what the last driver held.** The session tracks the keys and buttons each viewer holds down (up to 32, a stated limit; presses beyond it aren't tracked). When another viewer takes over, the previous driver's held keys and buttons are released at the app first, numbered like any input, so a held Shift or a drag doesn't stick or leak into the new driver's typing. A viewer that leaves has its held input released too.

Checked:
- **Session tests:** sizes follow the driver, are applied on handoff and on the driver leaving, and are ignored from a viewer that isn't driving. Held input is released on handoff and on leaving, in order, with serials. Two viewers typing in turns reach the app once each, in arrival order. The held-input limit holds.
- **Simulation property** (200 seeds, `testkit/tests/sim.rs`): two viewers press and release keys and buttons in any interleaving, over links that reorder and duplicate input, one of them leaving midway. Nothing is left held at the app.

Still to do: per-viewer input seats (two people typing into different windows at once, each with their own focus and keyboard state, which needs seats in the bridge), and desktop mode's mirrored layout with scaling (the layout record and its single authority exist; the reference viewer's desktop mode doesn't).

## Attachment states: live, throttled, detached (VP draft 13, 2026-12-03)

- **Detached** (no viewer): the host encodes nothing. No viewer takes an app's commits, so its apps get no frame callbacks and stop drawing, as under a compositor whose output is off. Measured with an animating GTK 4 window through the bridge (release builds, CPU over 10 s):

  | | host | bridge | app |
  | --- | --- | --- | --- |
  | detached | 0 | 0 | 0 |
  | attached (the probe viewer) | 7.39 s (74% of a core: a whole 1280×800 window changing every frame, lossless) | 0.28 s | 2.54 s |
  | detached again | 0 | 0 | 0 |

- **Throttled** (some or all of a viewer's windows can't be seen): `WindowShown` (VP draft 13) says the viewer can't show a window now (minimized, on another workspace, the screen locked or off). The host sends that window no frames for that viewer and doesn't count its commits as taken by it, so an app none of whose windows any viewer shows goes idle the same way. Window 0 means every window, including ones added later: the whole viewer hidden. Shown again, the window gets its latest picture at once. The SDK keeps what it said and tells a new connection again after a reattach. The reference viewer reports xdg-shell's `suspended` state on Wayland and winit's `Occluded` elsewhere.
- **Live**: everything else, as before.

Checked:
- **Session tests:** detached means nothing encoded and no frame callbacks, and the latest picture on attaching. A hidden window gets no frames or frame callbacks, then the latest picture when shown. A throttled viewer gets nothing, even for windows added while it was throttled.
- **SDK test:** what the viewer said is told again on reattaching, and forgotten when a window goes.
- **Conformance case** for hidden windows.

Not checked here: a real desktop sending `suspended` (Hyprland on another workspace) to the reference viewer, since that would mean driving your desktop.
