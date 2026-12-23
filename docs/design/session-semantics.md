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

**Activation tokens for launches** (draft 31, 2026-12-08; decision 28). The control channel's `MintActivationToken` gives a token, like the one an app gets with `RequestActivationToken`. It's minted from the driving viewer's recent input (any input in the last 10 s, rather than a numbered one), counted against a limit of its own, and good once for 30 s. `hostctl token` prints it, and `hostrun` runs `hostctl token` before it starts an app and passes the token as `XDG_ACTIVATION_TOKEN`. libap apps spend it with `activate_with_startup_token` (C: `pw_ap_activate_with_startup_token`); the `paint` example does. Without recent input it's refused, and the app's window only demands attention. Only devices that control the session may mint one; apps ask with `RequestActivationToken` from their own input instead.
- **Checked:** a session test (refused without input, minted after it, the launched app's window focused, refused once the input is too old, refused to apps), the conformance case for control clients, and end to end the real `hostctl token` minting after a viewer's input, the token focusing an app's window.
- **Wayland apps launched with the token** (2026-12-08). Smithay ignored `xdg_activation_v1.activate` with a token it didn't make, so the bridge never saw a host token. Our Smithay fork adds a hook for unknown tokens (`request_unknown_activation`, `docs/upstream.md`), and the bridge spends such a token at the host for the window, holding it until the window shows, since GTK spends `XDG_ACTIVATION_TOKEN` as it presents its first window, before it has drawn. The host alone judges it: a token it didn't mint focuses nothing. Checked by `a_wayland_app_launched_with_the_hosts_token_takes_focus` in `testkit/tests/coexisting.rs`: a GTK app launched through the bridge with a token `hostctl token` minted from a viewer's input is focused on that viewer. Mutation-checked twice (the hook ignored, the held token dropped).

Not yet:
- **Scripted input** is in: `hostctl type`, `key` and `click` (the workflow parity suite, `docs/design/parity.md`). Devices that control the session may send it; apps would need the input-injection capability, which nothing grants them a path for yet.
- **Device identity.** Anyone holding the certificate can connect as a control client until devices are paired.

## Chaos (2026-12-03)

Stage 2's chaos tests, through the real adapters: a libap app on the Unix socket, the session on its shell, and viewers over QUIC through a UDP proxy that can drop everything or give the viewer a new address (`testkit/tests/chaos.rs`). In each case the app must survive, never seeing the host go away, and a viewer must end up with the app's latest picture and working input.

| Case | What happens | Result |
| --- | --- | --- |
| The network drops for 5 s, with a click sent into the outage | QUIC rides it out (idle timeout 10 s, keepalives every 2 s). The click lands when the network returns, and the app's answer reaches the same connection. | passes |
| The network drops for 12 s (CI) or 60 s (by hand, `--ignored`) | The connection times out on both sides. The viewer attaches again, gets the window and its latest picture, and input works. The app never notices. | passes; 1 hour is the same path |
| The viewer's address changes three times (a NAT rebinding, or Wi-Fi to mobile, as the host sees it) | QUIC migrates the connection. Input and pictures carry on with no reconnect. | passes |
| A viewer dies mid-frame (it clicks, then the network to it goes silent; no close reaches the host) | Another viewer attaches straight away, while the host still holds the dead one's connection. It gets the latest picture, and its input is answered within 5 s. The dead viewer holds nothing up. | passes |
| The viewer's address changes three times while a second window streams noise at ~60 fps (320×240, nothing to compress or cache) | Each time, noise frames keep arriving and a click is answered, on the same connection. | passes (2026-12-08) |
| The viewer's own process is killed (SIGKILL) while it types and noise frames stream to it, once over QUIC and once over the local socket (`pw-probe` as the viewer process) | Nothing says goodbye. The next viewer attaches at once, gets the latest picture and drives the app within 5 s. The app never notices. | passes (2026-12-08) |
| A bridge is killed (SIGKILL) beside a native app (`coexisting.rs`) | The host removes the bridge's windows, and the native app keeps its window and keeps committing. Wayland apps die with their compositor; a restarted bridge can't adopt them. | passes |

Repeated three times in a row without a failure. Still to do from the chaos list: a 72-hour soak.

## Several viewers: who sizes windows, and conflicting input (2026-12-03)

Several viewers could already attach at once and all see the session. Two rules were missing, both in the session core (`modules/session`):

- **The driving viewer sizes windows; the others scale.** The plan's sizing policy for per-window viewers. A viewer's `ResizeWindow` is kept for that viewer, but reaches the app only while that viewer drives, that is, the one attached or used last. The others show its pictures scaled. When another viewer takes over, by attaching or by input, its kept sizes apply, so a phone and a desktop attached at once don't fight over a window's size. The same happens when the driver leaves.
- **Handing over releases what the last driver held.** The session tracks the keys and buttons each viewer holds down (up to 32, a stated limit; presses beyond it aren't tracked). When another viewer takes over, the previous driver's held keys and buttons are released at the app first, numbered like any input, so a held Shift or a drag doesn't stick or leak into the new driver's typing. A viewer that leaves has its held input released too.

Checked:
- **Session tests:** sizes follow the driver, are applied on handoff and on the driver leaving, and are ignored from a viewer that isn't driving. Held input is released on handoff and on leaving, in order, with serials. Two viewers typing in turns reach the app once each, in arrival order. The held-input limit holds.
- **Simulation property** (200 seeds, `testkit/tests/sim.rs`): two viewers press and release keys and buttons in any interleaving, over links that reorder and duplicate input, one of them leaving midway. Nothing is left held at the app.

Desktop mode's mirrored layout with scaling is in (VP draft 30, under Desktop mode below).

## Seats: two people at once (AP/VP draft 29, 2026-12-08)

The viewers above are one person's devices: whichever is used drives, and handing over lets go of what the last one held. When the other viewer is another person, each needs their own focus and keyboard.

- **Asking for one.** A viewer whose Hello says `own_seat` (the reference viewer's `--own-seat`) gets a seat of its own: the lowest number from 1 to 16 that's free. Past 16, and for view-only devices, it shares seat 0.
- **Input carries its seat.** AP's Input names it, 0 for the session's own. Apps hear the other seats, numbered and named as their viewers call themselves, in `SeatsChanged`: when one comes or goes, and after Welcome if there are any.
- **Taking nothing over.** A viewer with a seat of its own never takes the session over from the viewers sharing seat 0, so sizes, audio, the layout and the theme's device stay with them. It drives only when no viewer shares seat 0. Handing over between seat-0 viewers lets go only of seat 0's keys.
- **Leaving.** What a seat holds is let go on that seat before `SeatsChanged` says it's gone.
- **The bridge.** Each seat gets a Wayland seat of its own (`post-wayland-N`), made when the host announces it, so clients bind it before its first key. Each has its own keyboard focus, keymap state and pointer. Toplevels show as active while any seat's keyboard is in them. Seats can't be taken out of a Wayland display, so the bridge keeps at most 16 and gives a gone seat's Wayland seat to the next.
- **Clients that bind one seat.** GTK 4 binds only the first `wl_seat`, and Xwayland is one client. Such a client gets a guest's input on the bridge's own seat: the keys arrive, but modifiers are shared.
- **Each seat's keyboard layout** (draft 50, 2026-12-22). A guest's device's table (decision 23) is its seat's: `KeyboardLayoutChanged` carries the seat's number, sent to apps speaking draft 50 or later when the guest sends it and after Welcome; seat 0's stays the driving viewer's, which a guest's seat types by until theirs comes. The bridge compiles it into that Wayland seat's keymap (at most 16, as the seats; a reused seat's last person's goes). A guest whose device says German types "z" with the key US calls Y, while I type "y" with it, at once (`two_people_type_by_their_own_keyboard_layouts`; the bridge ignoring seats' layouts fails it). Clients that bind one seat type a guest's keys by seat 0's keymap.

Checked:
- **Session tests:**
  - A guest types on seat 1 while the first viewer's Shift stays held. Its size never applies, and leaving releases its held key on its seat, before the seat goes.
  - Alone, a viewer with its own seat drives; a seat-0 viewer attaching takes over without releasing the guest's keys.
  - Apps greeted later hear the seats. The 17th guest shares seat 0, and a freed number goes to the next guest.
  - A guest's layout reaches apps on its seat, and apps greeted later; an app on draft 49 hears seat 0's only.
- **Protocol:** round trips, and refusals past 16 seats, of seat 0, of a seat named twice, and of names too long.
- **Conformance case** (37 cases; 142 of 143 messages).
- **End to end** (`testkit/tests/parity.rs`, the real bridge, two viewers over QUIC):
  - Two foot terminals: I hold Shift in one while the guest, on a seat of their own, types "bb" into the other. The guest's terminal reads "bb" and mine "Aa".
  - With seats turned off in the bridge, the guest's comes out "BB", so the test catches it.
  - A guest's keys reach a GTK 4 entry through the fallback.

Not yet:
- **Pointer constraints, the clipboard and the cursor** are seat 0's. Text input is each seat's (2026-12-22): a client's text input is made for a seat and follows that seat's keyboard, so a guest's composed text and input method's commits reach the client they focus (a dead acute then E and a commit of 日 type "é日" in the guest's foot while I type "a" in mine, `a_guests_composed_text_reaches_their_seats_client`; ignoring guests' commits, or giving every text input to seat 0, fails it). Carets for predictive echo are seat 0's. Spare keys are each seat's (2026-12-23), over the seat's own keymap, emptied when its person goes: a guest's "a" then a commit of 日本 type "a日本" in their foot with its input method off (private mode 737769, so no text input) while my 語 reaches mine as text (`a_guests_text_reaches_a_client_without_text_input_by_their_spare_keys`; spare keys for seat 0 only fails it). An X11 app takes a guest's on seat 0, as it takes their keys.
- **The C viewer SDK** has no way to ask for a seat.
- **Toolkits that bind every seat:** foot does. Qt does by its design; that's not checked here.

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

## Device identity (VP draft 14, 2026-12-03)

Before this, anyone who could reach the host's port and had its certificate (which isn't secret) could attach with full control. Now only paired devices attach, each as control or view.

### Design (for the external review the plan requires before Stage 2 exits)

- **Channel.** QUIC with TLS 1.3, end to end between viewer and host (no relay). The host has a self-signed certificate, which viewers pin (`host-cert.der`, or its fingerprint), so they know they reach the right host. It was per run at first; since 2026-12-04 the host keeps its key across restarts (below).
- **Devices.** Each viewer device makes its own key pair and self-signed certificate on first use (`$XDG_CONFIG_HOME/post-wayland/device.{der,key}`, the key readable only by the user). It presents the certificate as a TLS client certificate. The host accepts any certificate the handshake proves the client holds the key for (there's nothing to chain to). It knows the device by the certificate's SHA-256 (`adapters/quic/src/device.rs`).
- **Admission** (`modules/identity`, pure). A session with an identity admits a device at its Hello only if its key is paired, or it brings one of these:
  - **The local proof:** 32 random bytes the host writes at startup to `$XDG_RUNTIME_DIR/post-wayland/local-proof` (0600, in a 0700 directory). A device that can read it runs as the same user on this machine, so it's paired as control. That keeps `hostrun` and local hostctl free of any pairing step.
  - **A pairing code** from `hostctl pair` on a device that may control the session. It's 80 bits from SHA-256 over a secret seed (from `/dev/urandom` at startup) and a counter, shown as four groups of four base32 letters. It works once, for one device, for 5 minutes, with the role it was made with.
  
  A device with no certificate, an unknown key and no credential, a wrong or expired code, or past 256 paired devices is refused, and its connection closed with the reason.
  - **Guessing:** after 5 wrong codes, every pending code is void.
  - **Timing:** codes and proofs are compared in constant time.
- **Before admission, nothing leaks.** The transport reports the device's key to the session before passing on any of its messages. That's at once for a resumed TLS session, which carries the client certificate, so 0-RTT reattach keeps working (10 of 10 reattaches with 0-RTT, 4.0 ms to the first picture with checks on against 4.3 ms off, on loopback). Otherwise it's once the handshake has proved the certificate. The session sends nothing but a refusal until the Hello is admitted. Early data can be replayed, so only its Hello is acted on before the handshake completes: anything after it (input on the stream, input and microphone datagrams) waits for that, a round trip at most (2026-12-09, crypto review W5; before that, the claim here that replayed early data is only a Hello was wrong, since a viewer could send input in it). A replayed Hello admits nothing a replay couldn't already.
- **Roles.**
  - **View:** the device gets windows, frames, audio and trees. Its input, sizes, closes, clipboard, records and layout claims are dropped. Its control requests are refused with an error, and it never drives the session.
  - **Control:** everything.
- **Revocation.** `hostctl revoke <id>` unpairs a device and closes its live connections at once. Pairings persist in `$XDG_STATE_HOME/post-wayland/devices` (0600, written whole and renamed), through the session's new device-store port and its file adapter.
- **Control clients** (hostctl) are devices too. Locally they pair by the proof; elsewhere, `hostctl --pair CODE`.
- `pw-host --devices off` turns all this off, as before draft 14. In-process test hosts leave the identity out.

### Threats this doesn't cover yet

- **A local process of the same user** can read the proof and pair itself. Same-user processes are trusted, as everywhere on Linux desktops.
- **Trust on first use.** A device on another machine trusts the host by the fingerprint typed from `hostctl pair` (below), as SSH users trust host keys. Typing it wrong, or a host whose key changed, fails the handshake.
- **Stolen devices.** No passphrase protects a device's key.
- **The C viewer SDK** presents this device's certificate and the local proof from `pw_viewer_connect`, as the reference viewer does; `pw_viewer_connect_with_code` pairs from another machine. (Only compiled and unit-tested so far; no end-to-end C run against a host that checks devices.)

### Checked

- **Identity core:** unit tests and a property test (only the pending code pairs, whatever is typed; names stay short). Codes are used once, expire, and are voided by guessing; devices are bounded; revocation is by short id.
- **Session tests:** admission, local self-pairing, a watching device that can't act, revocation ending the connection, control clients needing a device, and a session without identity behaving as before.
- **End to end** (`testkit/tests/devices.rs`, the real hostctl and QUIC devices with their own certificates):
  - hostctl pairs itself by the proof; elsewhere it's refused.
  - An unpaired device and a wrong code are refused.
  - A view-only phone paired with a code sees the window, but its click never reaches the app.
  - Revoking the phone ends its connection, and the spent code can't bring it back.
- **The auth handshake is a fuzz target** (`handshake`): a session with an identity, a device key or none, and any bytes as the first message. Nothing may panic or be admitted without the proof or the code. It runs in CI's smoke test and under cargo-fuzz.
- **So is the TLS handshake under it** (`tls_handshake`, `pw_quic::fuzz`, 2026-12-08). A real device and the host run their handshake in process on quinn-proto's endpoints, built from the same configurations the binaries use (`client::config`, `server::config`). Every datagram between them is passed, dropped, corrupted, cut, repeated, forged from the fuzzer's bytes or sent the wrong way, as the bytes say. The device presents its certificate, none, or another device's.
  - **What must hold:** nothing panics, and a host that ends up connected reads exactly the key the device presented, or none, since the session admits by that key.
  - **On stable** (`adapters/quic/tests/handshake_fuzz.rs`): untampered handshakes connect with each choice of certificate, and 300 seeded scripts run in about a second. They tamper with about 1,700 datagrams; QUIC recovers from almost all of it, and one run fails to connect.
  - **Under cargo-fuzz:** CI's fuzzing step now runs `handshake` and `tls_handshake` too; `handshake` hadn't been on its list. The fuzz crate carries the workspace's quinn fork, so the fuzzed handshake is the one that ships.
  - **Not covered:** the external review of the crypto design, which needs a person.
- **Device store:** a contract test for the fake and the file adapter.

### Connection attempts are limited per address (2026-12-04)

The host's QUIC listener gives each address a bucket of 20 handshakes, refilled at one a second, and refuses attempts beyond it before any handshake. Pairing codes are voided after a few wrong guesses anyway; this also caps the handshake work someone on the network can force. Loopback isn't limited, since it's this machine. IPv6 addresses count by their /64. At most 4096 addresses are tracked, and past that the one heard from longest ago is forgotten. Checked by unit tests (burst and refill, loopback, the /64, the bound); not end to end, which needs an address other than loopback.

### The host's own key (2026-12-04)

Until now the host made a new certificate each run, so a device on another machine had to fetch the new one after every restart.

- **Kept across restarts.** `pw-host` keeps its key pair and certificate in its state directory (`host.der`, `host.key`, 0600, beside the pairings). It still writes the certificate to `$XDG_RUNTIME_DIR/post-wayland/host-cert.der` for this machine's viewers, and logs its fingerprint at startup. In-process test hosts keep using a key for the run only.
- **Trusted by fingerprint.** A device can trust the host by its certificate's SHA-256 instead of the certificate file. The handshake then accepts that certificate only, once TLS proves the host holds its key. Fingerprints read as 64 hex digits in groups of four; dashes, colons and spaces are ignored when typed.
- **Pairing shows it.** `hostctl pair` prints the code, and on stderr the command to run on the new device: `pw-viewer --connect <this machine>:PORT --fingerprint … --pair CODE`. If the host listens only on loopback, it says how to listen on the network.
- **Remembered by address.** The viewer and hostctl keep fingerprints they were given in `hosts` in the device's directory (one line per address, at most 256). Later, `pw-viewer --connect HOST:PORT` needs nothing else. What a device trusts, in order: `--cert`, `--fingerprint`, a remembered fingerprint, this machine's host certificate.

Checked:
- **Unit tests:** fingerprints read back however they're typed; the key survives a reload (and is 0600); known hosts are kept by address and bounded.
- **End to end** (`testkit/tests/devices.rs`, the real `pw-host` and `hostctl`):
  - `hostctl pair` shows the host certificate's fingerprint.
  - A device with only that fingerprint and the code is paired.
  - A device trusting another fingerprint fails the handshake.
  - After the host restarts, its certificate is the same and the paired device is welcomed with no code.

Not yet: the C viewer SDK trusts by certificate file only.

## The capability broker (VP draft 15, 2026-12-03)

Decision 8: capabilities are a fixed list per version, and grants are per app, remembered and revocable. Until now every request was refused.

- **The broker** (`modules/permissions`, pure) keeps grants by app id, pending requests (at most 64; another drops the oldest) and an audit log (the last 256 decisions and uses).
- **Requests.** A request for a capability the app's id was granted before is answered at once, and its use is logged. Any other request waits for a device that controls the session to decide, with no answer meanwhile (AP's `RequestCapability` now says so). The answer comes when it's decided, however long that takes. A grant or revocation also reaches apps of that id that are running.
- **The control channel** (draft 15): `ListPermissions` (grants, pending requests with the app's reason, the log) and `SetPermission` (grant, or revoke and refuse). hostctl has them as `permissions`, `grant APP CAPABILITY` and `deny APP CAPABILITY`, with capabilities named `screen-capture`, `input-injection` and so on. Watching devices can't use them.
- **Grants persist** in `$XDG_STATE_HOME/post-wayland/grants`. The device-store port became a host-store port for devices and grants, and its file adapter (`adapters/device-file`) keeps both.

Not yet:
- **In-use indicators** for the capabilities nothing uses yet. The microphone's is in: the reference viewer marks every window's title while it captures.
- **Uses for the rest of the list**: file picking and clipboard history have none yet. These have uses: the microphone (draft 17), global shortcuts (draft 19), screen capture (draft 20), window control and input injection through the control channel for apps (draft 21), assistive technology, which watches and acts on every window's tree (draft 22), and notifications on the driving device (draft 23; `docs/design/parity.md`). None of them reaches the host's own windows: apps can't send input to, act on, close, move or capture the permission prompt, which would let an app grant itself anything. Since draft 25 a grant has a scope, the apps whose windows it reaches and how long it lasts, enforced by the session; since draft 26 it is for the program that asked, as the host knows it from the kernel (`docs/design/parity.md`).
- **App ids are what apps say they are** (AP's Hello; a bridged app's own app id). An app can claim another's id and inherit its grants. Stronger app identity (sandbox ids, executable paths) is for later stages; for now, grant only what's safe for anything that can claim the id.

Checked:
- **Broker unit tests:** waiting, granting, remembering across a restart, revoking and refusing, every limit, capability names.
- **Session test:** a request waits, the grant reaches the app, and the grants are stored.
- **Conformance case:** pending, granted, remembered, revoked.
- **Contract test** for the host store, the fake and the file adapter.
- **End to end with the real hostctl:** an app asks, `permissions` shows it waiting with its reason, `grant` answers it, and an unknown capability is refused.

## The permission prompt (AP draft 18, 2026-12-04)

Apps' requests no longer need hostctl: the host runs a prompt of its own, and the user answers it on whichever viewer they're using.

- **A system client.** `pw-host` runs `pw-prompt` (`apps/prompt`, an app of the project's own, which like any app may use only libap and pure crates; beside it, or on PATH; `--prompt off` leaves it out) and restarts it if it stops (at most 5 times a minute). The app socket knows it by its process: the kernel's peer credentials name the process that connected, and the host registered its child's id before telling it, over its stdin, to connect. Its connection is a system client (decision 18), so its windows are marked system and viewers can show that no app drew them.
- **What it hears.** System clients get `CapabilitiesPending`, the requests waiting for a decision (oldest first, at most 64): after their Welcome and whenever the list changes. No other app hears of another's requests.
- **What it sends.** `DecideCapability` from a system client goes the way a controlling device's `SetPermission` does: stored, the asking app answered, a revoked microphone ended. From any other app it's a protocol error, and the app is closed.
- **The prompt.** While anything waits, it shows the oldest in a 480×170 window. The window gives the app id, what the capability lets it do ("use your microphone"), the app's reason, and how many more are waiting, with two buttons: "Don't allow", which has focus first, and "Allow". Tab or the arrows move between the buttons, Enter or Space presses one, and Escape or closing the window doesn't allow. Text comes from fontconfig's sans font through fontdue.
- **Accessible.** Its tree is an alert dialog with the question and reason, and two buttons a screen reader can focus and press. Each new request is announced assertively ("Permission request: ..."), and the viewer marks it as system.

Checked:
- **Session tests:** the prompt is told on hello and when requests change, but not when nothing changed. Its decision answers the app and is stored. An app that isn't the host's own can't decide.
- **Conformance case** (system clients), covering both new messages.
- **End to end** (`testkit/tests/prompt.rs`, with the real `pw-prompt` as the host's system client): an app asks for the microphone. A viewer with a screen reader sees the prompt as a system window, its picture drawn, its dialog naming the app and capability. Pressing Allow through the tree grants it, and the app hears so. A second request, refused with Escape, reaches the app as refused, and with nothing waiting the window goes.

**Only on the viewer that answers** (2026-12-08). System clients' windows, the prompt's, go only to the viewer the user drives among those that may act. That viewer is the one sharing seat 0 used last, or with none, the guest with a seat of its own used last; never a view-only device. When another viewer takes over, by attaching or by input, or the answerer leaves, the prompt moves: the old answerer is told it's removed, and the new one is shown it with everything it has (its picture from the next frame, cursor, statuses, menus, and its tree if a screen reader runs). Another person typing on a seat of their own doesn't see what the person driving is asked. A viewer acts only on windows it was shown, so input, clicks through the tree, sizes and closes for the prompt from anyone else are dropped, without taking the session over.

The session tracks which windows each viewer has, and every per-window message (title, cursor, status, menus, scroll areas, constraints, app id, placement, trees) goes only to viewers that have the window. The prompt is the first window not every viewer has. Checked in the session's tests: the prompt moves from laptop to desk on attach and back on input, a view-only phone never gets it, the laptop's click on it is dropped, and the desk gets its tree after the laptop leaves. The prompt's end-to-end tests pass unchanged.

Not yet:
- **From the login screen** (decision 19), as there is none yet. At setup it's in: `pw-host --grant APP_ID=CAPABILITY` (repeatable) grants and stores it before anything connects, so `--grant org.gnome.Orca=assistive-technology` needs no visual prompt. That's checked end to end: `hostctl permissions` lists the grant, and again after a restart without the flag.

## One-command remote: `hostrun --ssh` (2026-12-03)

`hostrun --ssh me@box -- foot` runs foot on box's host and attaches a viewer here.

1. **SSH runs hostrun on box** (`--remote-hostrun`, default `hostrun` on its PATH). That half starts box's host if it isn't running, listening on the address SSH arrived on (`--remote-port`, default 4433), along with the bridge. It starts the app detached, so it outlives the SSH session. It prints one line back with the host's address, its certificate and its local proof.
2. **This half** keeps the certificate and proof in `$XDG_RUNTIME_DIR/post-wayland/remote/` (private) and starts the viewer with `--connect ADDR --cert … --proof-file …`.
3. **No pairing step.** SSH has already authenticated you as box's user, the same trust the local proof stands for. So the viewer's device pairs itself there as control, and QUIC carries the session from then on.

The host now writes where it listens (`host-listen`, beside its certificate). If box's host is already running but only listens on loopback, hostrun says so and how to restart it, rather than exposing it.

**Only where SSH arrived (2026-12-11).** QUIC is UDP, which SSH doesn't carry, so the viewer reaches box's host directly, as SSH reached box. The host used to listen on every address (`0.0.0.0`), so a box with a public address answered on the internet too, if only to paired devices. Now box's half reads the address SSH arrived on (`SSH_CONNECTION`) and listens only there: SSH over Tailscale, WireGuard or a LAN keeps the host on that network. If SSH arrived on a public address, it refuses before starting anything, unless `--allow-public`; private means loopback, RFC 1918, RFC 6598 (Tailscale's, though some carriers' NAT uses it too), link-local and IPv6 unique local. A host already running on every address is offered at the arrival address, one on a particular address at that one; either way the public check applies. This half connects to the address box gave, not the target's name resolved here, and refuses a loopback one unless the target is this machine (SSH through a tunnel, which QUIC can't follow). Over a jump host or a tunnel, the session can't follow SSH at all; carrying it inside SSH's own connection (local VP's socket, forwarded) is left for later.

**Checking QUIC gets there (2026-12-11).** SSH getting through says nothing about UDP, so before starting the viewer hostrun runs `pw-viewer --connect ADDR --cert … --check` (`--no-check` skips it), which anyone can run too. The check (`pw_quic::check`) runs two probes at once, within 5 seconds:

- **A version probe.** One 1,200-byte QUIC packet of a reserved version (RFC 9000 §15), sent from a connected UDP socket every 250 ms. Any QUIC endpoint answers it with its versions, so an answer means UDP gets there and back and QUIC listens. A connected socket also hears "port unreachable", which quinn's unconnected one never does.
- **The viewer's handshake.** It pins the host's certificate, presents no device (nothing is paired or admitted), and closes as soon as it completes.

What it reports:
- **reached**, with the round trip;
- **silent:** nothing came back (a firewall, a router forwarding SSH's TCP but not this UDP port, a network blocking UDP, or the machine is off). It suggests a private network such as Tailscale;
- **nothing listening:** the machine answered "port unreachable";
- **not the host:** another certificate answered;
- **stalled:** the probe was answered but the handshake never finished. The host's handshake flights are bigger than the probe's answer, so big packets from there are being lost (a small-MTU tunnel);
- **refused**, or **failed** to start.

Checked:
- `pw_quic`'s unit tests make each finding happen on loopback: a host, another certificate, a port just freed, a bound socket that never answers, and a fake that answers only the probe. They also check that quinn answers the probe.
- `testkit/tests/remote.rs`: the SSH test's check passes before it attaches, and an endpoint where nothing listens stops hostrun with the reason and `--no-check`, giving no endpoint.

The browser page can't send its own probe (WebTransport reports only failure), so it says less.

Checked (`testkit/tests/remote.rs`): a stand-in `ssh` runs the other half locally, with its own runtime and state directories and `SSH_CONNECTION` as sshd sets it. The real hostrun starts a host on a free port, listening only on the loopback address SSH "arrived" on (its `host-listen` says so), a bridge and a GTK app there. With a public arrival address it refuses, saying why and about `--allow-public`, and starts nothing. Unit tests: the arrival address (mapped IPv4, missing or scoped addresses), the endpoint for each kind of listen address, and private against public addresses. A device with its own certificate attaches with what came back, is paired there by the proof (it appears in that host's devices file), and sees the app's colour. Nothing is left running afterwards.

Not checked: real SSH to another machine (no sshd here), and NAT. The host must be reachable on its UDP port, since SSH doesn't carry the QUIC session.

## The theme and accessibility settings as session state (VP draft 16, 2026-12-03)

- **Kept.** The theme record and the accessibility settings now outlive the host. Whenever either changes, the session says so (`Effect::StoreRecords`), and the host store writes both to `$XDG_STATE_HOME/post-wayland/records` as their protobuf encodings. The host loads them at startup, so apps and viewers get them from the first Welcome.
- **Follow this device.** The theme record gains `follow_device`. Viewers report their device's light or dark preference (`DeviceAppearance`, sent after Hello, again on reattaching, and on every change). While the theme follows the device, its `dark` is the driving viewer's: set when the theme is set, when the driving viewer's preference changes, and when another viewer takes over. A device that isn't driving changes nothing.
- **The reference viewer** reads the preference from the XDG desktop portal (`org.freedesktop.appearance` `color-scheme`) and follows its `SettingChanged`. On this machine it reads dark.

Checked:
- **Session tests:** the records are kept on change and come back after a restart. A following theme takes the driving device's light or dark, follows a handoff, and ignores a device that isn't driving.
- **SDK test:** the preference is re-sent on reattaching.
- **Conformance case**, and the host-store records contract for the fake and the file adapter.
- **The portal's values** (dark, light, none, wrapped by older portals); one read-only read of this desktop's preference by hand.

## The theme set by the desktop (AP/VP draft 27, 2026-12-07)

The plan's decision 12 now says we carry the theme and don't choose it (role A: we're the layer desktops build on, not a desktop). So:

- **Who sets it.** A viewer that controls the session (as before), or an app granted the new `theme` capability: the desktop's theme switcher. It sends `SetTheme` with the whole record. Without the grant it's ignored. The prompt asks to "change your desktop's theme", and `hostctl grant APP theme` grants it.
- **The hook.** Every app and viewer gets the whole record after its Welcome and on every change (`ThemeChanged` in AP, `Theme` in VP), as before. Each uses any subset or none, and its own settings win.
- **What it holds.** Only what apps restyle themselves with, under freedesktop's appearance names where they exist:
  - `color_scheme` replaces `dark`, as an enum with freedesktop's no preference, dark and light. The old `true` has the same encoding as dark, so records kept before draft 27 still read as dark.
  - `high_contrast` is freedesktop's contrast, `reduce_motion` its reduced-motion, and `colors.accent` its accent-color.
  - Text scale and fonts stay.
- **The desktop's own settings.** Shape (corner radius, border width, density, gaps), icon and cursor themes and the background have left the record (fields 9 to 12 reserved). They're now `settings`: up to 128 entries, each a namespace, key and value (text, flag, integer or number), the shape of the settings portal's.
  - The host carries and broadcasts them and never interprets them. A desktop defines its own (`org.omarchy.theme gaps`, say) or uses ones apps already read (`org.gnome.desktop.interface icon-theme`).
  - On a set, the host keeps one entry per namespace and key (the last given, in the order given). It drops anything in `org.freedesktop.appearance`, since the typed fields are that namespace.
- **Refused on decode:**
  - an unknown colour scheme, a negative or non-finite text scale or font size, or a font name over 256 bytes;
  - more than 16 terminal colours;
  - more than 128 settings, or a namespace or key that isn't 1 to 256 bytes of ASCII letters, digits and "._-";
  - a setting with no value, text over 1024 bytes, or a non-finite number.
- **libap** has `set_theme`.
- **On the control channel (draft 28):** `GetTheme` (any app may read it; it's told the theme anyway) and `SetTheme` (whole; apps need the theme capability). Themes in control requests and replies are checked on decode like any other, and the control requests apps send are now checked as viewers' are.
- **`hostctl theme`** prints the theme as `key=value` lines, only what's set, desktop settings last as `namespace.key=value`. `hostctl theme set key=value...` changes what it names and keeps the rest (`--replace` starts from empty), and `hostctl theme unset name...` clears fields or removes settings. What it prints reads back the same.
  - A theme switcher's script can set everything at once: `hostctl theme set color-scheme=dark accent=#7aa2f7 interface-font='Inter 11' org.gnome.desktop.interface.icon-theme=Yaru-blue org.omarchy.theme.gaps=10`.
  - A setting's value is a flag (`true`, `false`), an integer, a number, or text; `text:` forces text.

- **The settings portal** (the Wayland bridge, `bridges/wayland/src/settings.rs`) answers bridged apps from the theme where it says something and from the desktop's portal elsewhere (`docs/design/parity.md`).

Checked:
- **Round trips and refusals** in `pw-proto`, including at each limit. An old record's bytes read as dark. Draft 28's control commands round-trip, and a bad theme is refused in a request, a reply, and an app's request.
- **Session tests:** a granted app's theme reaches the other app, itself and the viewer, and is kept. An ungranted one changes nothing. Duplicates and `org.freedesktop.appearance` are tidied away.
- **A conformance case** for `SetTheme`, and the records contract kept with settings.
- **Session tests on the control channel:** any app reads the theme, only a granted one sets it, and a controlling device does both.
- **`hostctl`:** unit tests for its words (edits, unsetting, read-back, refusals). End to end (`testkit/tests/hostctl.rs`), `hostctl theme set` reaches an app, and `hostctl theme` prints it back.
- **The settings portal end to end** (`coexisting`), on a private bus with a stand-in desktop portal and no GTK needed:
  - reads before and after the theme is set, `Read`'s extra wrapping, and `ReadAll` whole and by prefix;
  - `SettingChanged` both ways, the desktop's change to a key the theme says not passed on, and the desktop's values back after the theme is cleared.

Not checked: real GTK, Qt or Electron apps following it. libadwaita, Qt 6.5+ and Chromium read `color-scheme` through the portal. Unsandboxed GTK reads fonts from GSettings (dconf, forwarded to the desktop) rather than the portal.

## Desktop mode (2026-12-03)

The plan's desktop mode: the whole session as one desktop, full screen, mirroring the session layout record. Layout authority passes to whichever desktop-mode viewer the user is driving.

- **The scene** (`sdk/viewer/src/desktop.rs`, pure) places every window on one screen from the layout record, listed bottom to top:
  - The active workspace's tile tree fills the screen by its relative sizes. A missing window leaves its tile empty.
  - Floating windows go where the record says, kept on screen, the focused one on top.
  - Toplevels the layout doesn't mention float at their own size, cascading.
  - Other workspaces aren't shown.
  - Dialogs are centred over their parent, and popups go where their positioner puts them.

  `hit` finds the window under a point, in its own coordinates.
- **Authority.** A desktop-mode viewer claims the layout on every connection. While the user drives it, the session makes it the authority, and the authority follows the user from one desktop to another. Viewers that show windows natively never become it that way.
- **The window manager and input** (`sdk/viewer/src/canvas.rs`, pure; moved into the viewer SDK from the reference viewer on 2026-12-12, so every viewer's desktop mode is the same):
  - **Input.** A translator in front of the shell sends pointer events to the window under the pointer and keys to the window last clicked. The canvas shows the cursor of the window under the pointer (`Canvas::pointer`), the default over none.
  - **Sizes and hiding.** The canvas's size gives tiled windows their tiles' sizes. Hiding the canvas hides every window.
  - **Window manager.** While it's the authority, new toplevels join the active workspace's tile row, a first window-manager policy. Popups are placed by their rules and told to the host.
  - **The session's focus.** A window the session focuses (a spent activation token: an app's action invoked, a launch) takes the keys, and while it's the authority its workspace is shown and it floats above the others (`Canvas::activate`); a mirror gives it the keys only.
  - **What it asks of the viewer.** What it sends the shell it queues for the viewer to take after each call, and what needs drawing again it says: everything, a window's place, or the on-screen keyboard.
- **The reference viewer's `pw-viewer --desktop`** (`adapters/desktop-window/src/desktop_mode.rs`) works with both backends unchanged. A presenter keeps each window's latest picture, composes them into one canvas where the SDK places them, and shows it as one native window, made full screen (xdg-shell or winit).
- **The web viewer's desktop mode** (`adapters/web/src/desktop.rs`): the same, on a canvas filling the page (`docs/design/web-viewer.md`).

Checked:
- **The scene:** unit tests (splits, nested splits, floating, unplaced, dialogs, popups, workspaces, hit testing) and a property test: tiles cover the screen exactly once, whatever the sizes.
- **Session test:** authority follows the driving desktop.
- **Translator test** (now the SDK's): tiling new windows, the canvas's halves, pointer and key routing, hiding.
- **End to end** (`testkit/tests/coexisting.rs`): two GTK apps through the bridge, and the viewer in desktop mode on the stand-in desktop. The stand-in desktop has one window, the canvas, showing the app's colour. The session's layout holds both apps as tiles side by side, and the apps were resized to their tiles.

Damage to the surface (2026-12-04). Each canvas picture says what changed since the one before. The Wayland backend gathers that over pictures it hasn't drawn yet, and when it draws into the buffer it keeps, it paints and damages only that region of the surface. That buffer is free again only once the compositor is done with it, so it still holds the frame drawn last. A new buffer, or a new size or scale, is painted whole, as is anything with predictive echo drawn over it (and the paint after one, to cover it). Per-window mode does the same: the viewer SDK's pictures now carry what their frame changed. That's the rows a delta moved, changed or pasted cached tiles into, the whole width; a keyframe or video frame is all of it. Checked by an SDK test (a delta's rows, an unchanged delta's empty damage, a keyframe's whole), and the allocation test is unchanged. Checked by a paint test: the damage painted over the last frame at a fractional scale equals a whole paint. The coexisting tests pass unchanged with the real viewer drawing on the stand-in desktop.

The canvas's accessibility tree (2026-12-04). The canvas has no tree of its own, so every placed window's tree is grafted under it as an AccessKit subtree (AccessKit 0.25's grafts).
- **Where it sits.** Each graft node's transform puts the window's coordinates where the window is drawn: its place on the canvas, and the scale a tile gives its picture.
- **Focus.** The canvas's focus is the focused window's graft, so the screen reader follows the window that has the keys.
- **Actions** in a window's subtree go to that window.
- **Updates.** A window's tree update touches only its own subtree. Windows off the canvas (another workspace) lose their graft.
- **Both backends** (Wayland and winit) only pass these updates through.
- **Checked** by feeding the updates to AccessKit's own consumer:
  - A button in a window drawn at half size at (100, 50) lands at the right physical pixels.
  - Labels read through, focus is the keys' window's, and a click goes back to its window.
  - A relabel reaches the subtree alone, and a window moved off loses its graft.
- **A crash caught.** The test found that AccessKit panics when focus names a graft whose subtree isn't there yet, so focus now moves only once the subtree has been sent.

Window management (2026-12-04), while this viewer is the layout's authority. The keys and clicks it uses go no further, nor do their releases.
- **Super+1 to 9** shows that workspace, making it if it's new.
- **Super+Shift+1 to 9** sends the focused window to that workspace's tiles.
- **Super+drag** floats a toplevel and moves it.
- **Super+right-drag** resizes it, to no less than 50 pixels.
- **Super+W** asks the focused window's app to close it (draft 30).
- **Super+F** makes the focused toplevel its workspace's fullscreen window, sized to the screen and above the rest with its dialogs over it; again, back to its tile (draft 30: the workspace's `fullscreen`).
- **Super+arrows** move the focus to the nearest toplevel that way, from centre to centre.
- **Each change** is laid out at once and sent to the host as the new layout record, with the authority's screen size (draft 30).

Mirroring (VP draft 30, 2026-12-08): a desktop-mode viewer that isn't the authority lays the layout out at the authority's screen, which the record carries, and scales the whole to fit its own canvas, letterboxed and centred. Tiles keep the sizes the authority gave their windows, so pictures are scaled uniformly rather than squeezed into tiles of another shape. The pointer is mapped back to the windows' own points. A mirror asks nothing of windows: it sends no sizes or popup places. Without a screen in the record (an older authority), it lays out at its own size as before. Checked by canvas tests: the authority's 1280×800 halved onto 1000×400, its tiles placed and letterboxed, a point mapped back; the authority writing its screen and again on a resize; and the keys (focus moved right and stopping at the edge, fullscreen on and off with the resize, close).

Checked by a translator test covering each of these, and that without Super a click reaches the window.

Damage-limited composing (2026-12-04): a window's new picture recomposes only its place on the canvas, redrawing the windows that overlap it there in order. The canvas is double-buffered, so the backend can still be drawing the one shown last. The other canvas is composed next and catches up on the places it missed (more than 16 behind, it's composed whole). At 4K a 300×50 dialog's new picture costs 84 µs against 13 ms for the whole canvas (release build, in the adapter's unit test). Checked: after one window's picture and then another's, each canvas equals a full compose, with a dialog over both windows still on top.

The keyboard grab (2026-12-04): on a Wayland desktop, the full-screen canvas asks for keyboard-shortcuts-inhibit, so while it has the keyboard the desktop's own shortcuts (Super and the rest) go to the session. The desktop may keep a way out, and says when the grab is on. The bridge grants such requests from its own clients, since it has no shortcuts of its own. Checked in the desktop-mode test: the viewer asks the stand-in desktop and is granted.

Not yet:
- **More window management**: tiles resized by dragging their edges. What there is is above.
- **Two desktop viewers end to end:** mirroring is checked on the canvas, not yet with two real viewers.
- **The keyboard grab under winit** (X11, other systems): winit has none, so there the desktop's shortcuts stay the desktop's.
- **Accessibility, checked by a screen reader.** The canvas's tree is checked through AccessKit's own consumer, not yet with Orca over AT-SPI.
- **Speed, the rest.** Composing and painting scale on the CPU (nearest neighbour). The winit backend (softbuffer) still paints whole pictures.
- **On a real full-screen desktop:** not tried here, since that means taking over your screen.

## The soak (2026-12-03)

`testkit/tests/soak.rs` is an ignored test, run by hand. Everything runs in one process, through the real adapters:
- **The app:** a libap app redraws a band of a 640×400 window on every frame callback (at most 60 a second) and answers each key.
- **The host:** the session on its shell.
- **The viewer:** over QUIC, it attaches, types a key every 100 ms, and detaches, again and again.

The process's resident memory is sampled every 10 s. `PW_SOAK_SECS`, `PW_SOAK_ATTACHED_MS`, `PW_SOAK_DETACHED_MS` and `PW_SOAK_TILES` set the run.

| Run (release) | Attaches | Resident memory |
| --- | --- | --- |
| 10 min, 3 s attached / 1 s detached | 150 | 30.7 MB at 4 s, 72 MB at 60 s, then 72.5 → 77.1 MB by 600 s, rising ever more slowly |
| 3 min, 0.3 s / 0.1 s | 442 | 76.2 → 78.2 MB from 60 s to 180 s |
| the same, tile cache off | 443 | 40.9 → 43.1 MB |
| the same, tile cache off, `MALLOC_ARENA_MAX=1` | 442 | 32.9 → 33.4 → 33.5 MB: flat after the first minute |

The viewer's tile cache fills towards its bound as new content arrives: 2048 slots of 16 KB, the 35 MB between the second and third runs. The rest of the creep is glibc spreading allocations from tokio's threads over per-thread arenas: with one arena, memory is flat. Neither grows without bound.

### As separate processes, with real apps (2026-12-09)

`processes_stay_flat_over_a_long_session_with_real_apps_and_viewers` in the same file is the plan's soak as it would run on a dedicated runner. Every part is its own process:
- **The host:** `pw-host`, checking devices.
- **The apps:** the Wayland bridge running a GTK 4 entry, with foot on the bridge printing without pause.
- **The device's desktop:** headless sway.
- **The viewers:** the reference viewer on sway, started and stopped again and again. They connect alternately over local VP and QUIC, and every fourth is killed (SIGKILL) instead of stopped. While each is attached, sway's virtual keyboard (wtype) types "abc" into the entry and deletes it.

Every 10 s it samples each process's resident memory, open descriptors and threads (the bridge's children too: its bus, PipeWire, Xwayland and the app). At the end it fits a line through the samples after the first quarter. The host's and the bridge's memory may not grow by more than 5% plus 2 MB over that span, nor their descriptors or threads at all beyond a small allowance. Most viewers must show the session, and typing must reach the entry in most attaches. `PW_SOAK_SECS`, `PW_SOAK_ATTACHED_MS`, `PW_SOAK_DETACHED_MS`, `PW_SOAK_CSV` (every sample), `PW_SOAK_LOG` (the processes' log level) and `PW_SOAK_KEEP` (keep the logs) set the run. For the 72 hours: `PW_SOAK_SECS=259200 PW_SOAK_CSV=soak.csv cargo test -p pw-testkit --release --test soak processes -- --ignored --nocapture`.

A 20-minute run here (debug builds, 136 viewers):

| Process | Resident memory | Fitted growth after the first 5 min | Descriptors, threads |
| --- | --- | --- | --- |
| host | 133.5 MB (118 MB at first, 135 MB by 2.5 min) | +0.16 MB | 28, 24: unchanged |
| bridge | 28.8 MB | +0.01 MB | 78, 11: unchanged |
| the GTK app | 96.1 MB | +0.43 MB | unchanged |
| foot | 27.7 MB | +0.13 MB | unchanged |
| Xwayland, PipeWire, the bridge's bus | 65.9, 8.9, 4.3 MB | 0 | unchanged |

Memory is flat. The run also found a real fault: typing reached the entry in only 77 of 136 attaches. The entry showed "abccc": keys repeated. The bridge still told its apps to repeat held keys themselves (after 200 ms), which decision 23 rules out because a release that arrives late makes the app run on. On a loaded machine (or a link with jitter, or a release lost and resent) the release came over 200 ms after its press. Now the viewer SDK repeats keys, as an input aid (`sdk/viewer/src/aids.rs`), at the desktop's own delay and rate (the settings record's if it sets them), and the bridge tells its apps not to repeat (`docs/design/input-aids.md`). Run again after that fix (20 minutes, 145 viewers), typing reached the entry in 141. Memory was flat again: the host 137.4 MB with +1.17 MB fitted growth, the bridge 28.9 MB with +0.01 MB, and descriptors and threads unchanged everywhere. Two fixes to the test came first:
- **Focus.** It waits for foot's window as well as the entry's, and focuses the entry before every burst: foot's window mapping late had taken sway's focus, and the keys went to foot.
- **A clean entry.** Each burst starts by emptying the entry (Control+A, Backspace), so one stray burst doesn't spoil the cycles after it.

The misses are explained (2026-12-09). A 40-minute run kept its logs: 281 of 289 viewers typed through, the host's memory flat from the eighth minute (150 to 155 MB). Its misses looked like spurious repeats ("aaaabc"), but the bridge logged no repeat at all. Each chain of misses began with a burst cut short when the soak stopped its viewer, which it does on purpose. That left text in the entry, and the step meant to clear it never worked, for two reasons:
- **Ctrl+A typed "a".** `wtype -M ctrl` says Ctrl is down with no Ctrl key pressed. The viewer sent that in the key's modifiers, but the bridge plays keys into its Wayland seat by keycode and dropped them. It now presses what's missing (`docs/design/keyboard-and-ime.md`), and a sway test checks it. A user holding Ctrl before the window took the keyboard hit the same.
- **The step's keys were often lost at sway.** A new virtual keyboard's first keys can go while sway switches to its keymap. The step now waits first, as the bursts did.

On the way, a fault in the reference viewer turned up. smithay-client-toolkit 0.19's repeating keyboard drops every press when the desktop's repeat is off (`docs/upstream.md`). The adapter now times repeats itself, on its Wayland thread, and they pace the SDK's (`docs/design/input-aids.md`). Under the same load (16 busy processes, 8 minutes), the old build typed 56 of 58 through, the repeat change alone 55 of 58, and both fixes with the harness's 52 of 52.

Left:
- **The 72 hours** on a dedicated runner, through the test above.
- **Whether the host should cap malloc arenas** (or use another allocator) to keep its memory lower and steadier.
