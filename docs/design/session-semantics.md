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
