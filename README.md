# waymore

Waymore (a working name; the code and crates still say post-wayland and `pw-`) is a persistent, reattachable GUI session system written in Rust: tmux/Rex for graphical apps, with a staged path to a Linux desktop that has no Wayland in its core.

- Architecture and staged plan: `docs/plan.md` (live copy: https://claude.ai/artifact/WfgAcWSuvadFPsQriV9wTC)
- Stage 0 spike (throwaway, its own workspace): `spike/README.md`

Status: **Stage 1 done** (`docs/design/stage1-exit.md`). A native app (libap) or any Wayland app (through the Wayland bridge, a separate process) draws windows; pixels reach the host through shared memory, which copies them once into its window model, then encodes them losslessly per viewer and sends them over QUIC; the reference viewer shows each as a native window and sends input back. Steady state allocates nothing large. Accessibility trees flow from apps, through the bridge's AT-SPI reader, as property-level changes with text runs, to viewers whose screen reader is running, which serve them to it through AccessKit. Apps' audio reaches the viewer the user is driving as Opus over QUIC datagrams, played in step with its timestamps. Frames and input survive packet loss without resend round trips (error-corrected datagrams), a returning viewer reattaches with 0-RTT, and on a path too slow for lossless frames a window switches to H.264 until it's still, then refreshes losslessly. The real module structure (pure cores, thin shells, adapters, composition roots) is in place with its CI gates. The whole v0 protocol is in place (menus, text fields, clipboard, layout, control channel, the accessibility tiers, the tile cache), with predictive echo and remembered scrolling in the viewer SDK, a viewer that reconnects by itself, and C ABIs for libap and the SDK. Stage 1's proof is in: the conformance suite, golden images, timed simulation, fuzzing and the perf gate. Stage 2 has begun with coexisting with a desktop: windows' own app ids for window rules, cursors, and `hostrun`; popups and dialogs as windows of their own; the clipboard both ways; and GPU buffers, read by the host on the GPU (`docs/design/coexisting.md`).

## Run it

```sh
cargo run --release --bin pw-host                      # the host: apps on a Unix socket, viewers on QUIC (127.0.0.1:4433)
cargo run --release --bin pw-bridge-wayland -- foot    # Wayland apps, through the bridge (any command after --)
cargo run --release -p pw-libap --example paint        # or a native app: drag to paint, keys 1-5 pick a colour, C clears
cargo run --release -p pw-libap --example click        # a native app with sound: flashes and clicks on every key
cargo run --release -p pw-libap --example clipboard    # a native app showing the session's clipboard; C, H and I copy text, HTML and a PNG
cargo run --release --bin pw-viewer                    # a viewer: each remote window as a native window
```

Or, on a desktop such as Hyprland, let `hostrun` start what isn't running (the host, a bridge on `WAYLAND_DISPLAY=waymore-0`, a viewer) and run the app inside the host. Its window appears as an ordinary window, with its own app id for window rules, and outlives the viewer and the compositor:

```sh
cargo build --release && target/release/hostrun foot   # logs in $XDG_RUNTIME_DIR/post-wayland/
target/release/hostrun --x11-desktop -- startxfce4     # a whole X11 desktop as one window
target/release/hostrun --ssh me@box -- foot            # foot on box's host, a viewer here
target/release/pw-viewer --desktop                     # the whole session as one full-screen desktop
target/release/pw-viewer --local                       # the host on this machine, over its Unix socket (no QUIC)
```

`hostctl` controls the session's windows from a terminal (`hostctl list`, `focus`, `close`, `kill`, `move`, `resize`, `workspace`, `screenshot`, `pick`; see `docs/design/session-semantics.md`). Only paired devices attach: your own on the host's machine pair themselves; for another machine, run `hostctl pair` (add `--view-only` for a device that only watches) and start that machine's viewer with `--pair CODE`. `hostctl devices` lists them and `hostctl revoke ID` unpairs one. Apps asking for a capability wait for `hostctl grant APP CAPABILITY` (`hostctl permissions` shows what's waiting); grants are remembered. `hostctl theme` prints the session's theme and `hostctl theme set color-scheme=dark accent=#7aa2f7 ...` changes it for every app and viewer (bridged apps read it through the settings portal), so a desktop's theme switcher can call it.

The bridge offers apps a keyboard layout (`--kb-layout`, default `us`) and an output scale (`--scale`); match them to the viewer's desktop. Chromium needs `--ozone-platform=wayland`. Where the host can read GPU buffers (a render node with EGL dmabuf import), the bridge offers linux-dmabuf and GPU-rendered apps (Chromium, GTK 4) keep the GPU on; `pw-host --gpu-buffers off` makes them share memory instead.

Quit the viewer and start it again: the app keeps running and the window comes back. If the connection drops, the viewer keeps its windows and reconnects by itself. Typing and wheel scrolling show at once where the app's caret and scrolling allow (predictive echo, decisions 21 and 22). Several viewers can attach at once. Bridged apps' sound comes along too: the bridge runs a PipeWire of its own for the apps it and `hostrun` start, so their audio goes to the session, not this machine's speakers (`pw-bridge-wayland --audio off` leaves it out). Audio plays on the viewer last attached or used; `pw-viewer --audio always` plays it regardless, `--audio off` never. When an app asks for a capability (the microphone, screen capture and so on), the host's prompt shows the request as a window marked system, with Allow and Don't allow; `hostctl permissions` and `hostctl grant` do the same from a terminal. An app can hear the microphone of the viewer you're driving once its app id is granted it, and only if that viewer runs with `--microphone`; the viewer logs while it captures. For comparisons, `pw-host --fec off` sends every frame on its stream, `--rate-control off` leaves bytes in flight to the congestion window alone, and `--codec zstd` or `--codec h264` forces lossless or lossy (the default, `auto`, switches by the path; lossy needs a VA-API device on the host).

For a viewer on another machine, start the host with `--listen 0.0.0.0:4433`, run `hostctl pair` there, and run the command it prints on the other machine (`pw-viewer --connect HOST:4433 --fingerprint … --pair CODE`). The code pairs that device once; the fingerprint is the host's own key, kept across restarts and remembered by the viewer, so later `pw-viewer --connect HOST:4433` is enough. Only paired devices can attach. `hostrun --ssh user@HOST -- app` does all of this over SSH; the host there listens only on the address SSH arrived on and refuses a public one unless `--allow-public`, so reach it over a LAN or a private network such as Tailscale (the session is QUIC, UDP, which SSH doesn't carry). It checks QUIC gets there before starting the viewer, and says what's in the way if not; `pw-viewer --connect HOST:4433 --check` runs the same check by itself.

On Windows: build `pw-viewer-windows` there (`cargo build --release -p pw-viewer-windows`, with MSVC's Build Tools), pair it as any other machine's viewer (`pw-viewer-windows --connect HOST:4433 --fingerprint … --pair CODE`), and the session's windows are Windows' windows, with Windows' clipboard (text, HTML and images), input method and notifications; `--desktop` shows the whole session full screen. Lossy windows are decoded by Windows' own H.264 decoder (Media Foundation). See `docs/design/windows-viewer.md`; `scripts/windows-vm.sh` tries it in a Windows VM against a session here.

In a browser: build the page once (`scripts/web.sh`, which needs Rust's wasm32 target and wasm-bindgen-cli), start the host listening where the browser can reach it, and run `hostctl pair --web` there. It prints a link, `https://HOST:4433/#code=…`; open it on the device (add `&desktop` for the whole session as one desktop; its Full screen button, top left, also gives the session keys the browser otherwise keeps, such as Super and Ctrl+W, in Chromium-based browsers, until you hold Esc). The host serves the page itself, so the browser asks once whether to trust the host's certificate: compare the fingerprint `hostctl` printed. The link pairs that browser once; afterwards `https://HOST:4433/` is enough. See `docs/design/web-viewer.md`.

## Check it

```sh
scripts/ci.sh            # format, clippy, tests, architecture rules, cargo-deny (and Kani if installed)
.github/ci/local.sh      # scripts/ci.sh as GitHub runs it: in an archlinux container, on the working tree (--keep-going: every test)
scripts/windows-vm.sh    # a Windows 11 VM (KVM, through dockur/windows): start, tools, portable (CI's Windows checks there), ssh, stop
cargo xtask check-arch   # the ports-and-adapters layer rules and the Wayland-free gate alone
cargo run --release --bin pw-probe                            # type into the first window, report input-to-picture latency
cargo run --release --bin pw-probe -- --audio --count 60 --interval-ms 300   # with the click app: keypress to sound, and its sync with the picture
cargo run --release --bin pw-probe -- --reattach 10 [--cold]  # attach repeatedly: time to the first picture, with 0-RTT unless --cold
cargo run --release -p pw-testkit --example bridge_cost       # what a commit costs inline, by pread and mapped, with allocations
cargo test --release -p pw-testkit --test allocations -- --nocapture  # allocations per operation on each hot path (PW_ALLOC_TRACE=1: where from)
cargo run --release -p pw-testkit --example lossy_scroll -- 96 # what lossy frames of a scrolling window cost, ring layout against plain
scripts/a11y-reader.py <viewer pid> [<app pid>]             # a scripted screen reader: times queries on the viewer's mirror, a click, text; with the app's pid, compares character geometry
cargo run --release -p pw-libap --example announce          # an app that announces to screen readers (polite ticks, assertive keys)
cargo run --release --bin pw-probe -- --focus               # presses Tab: times focus moves by datagram against the stream
cargo run --release --bin pw-probe -- --text "hello world" # types; also reports predictive echo (shown at once, confirmed, mispredicted)
cargo run --release --bin pw-probe -- --wheel               # scrolls; reports scroll predictions and remembered rows
```


### Proof

```sh
scripts/ci.sh                                               # everything below except perf, plus fmt, clippy, check-arch, cargo-deny, the C ABIs
cargo test -p pw-testkit --test conformance -- --nocapture  # the conformance suite: every AP and VP message
cargo test -p pw-testkit --test golden -- --nocapture       # golden images (build the bridge first; PW_UPDATE_GOLDEN=1 rewrites them)
cargo test -p pw-testkit --test timed -- --nocapture        # accessibility, focus and audio in timed simulation
scripts/parity.sh                                           # the workflow parity suite: X11 workflows through the bridge, and the gaps
cargo test -p pw-testkit --test fuzz_smoke                  # the fuzz targets on stable; cargo +nightly fuzz run messages in fuzz/ for the real thing
scripts/perf.sh                                             # the perf gate against perf/baseline.txt (--update on the perf runner)
```

### In C

libap and the viewer SDK have C ABIs (`lib/ap/include/pw_ap.h`, `sdk/viewer/capi/include/pw_viewer.h`, generated by cbindgen):

```sh
cargo build -p pw-libap -p pw-viewer-capi
cc -std=c11 -I lib/ap/include lib/ap/examples/hello.c target/debug/libpw_libap.a -lpthread -ldl -lm -o hello
cc -std=c11 -D_POSIX_C_SOURCE=200809L -I sdk/viewer/capi/include sdk/viewer/capi/examples/tour.c target/debug/libpw_viewer_capi.so -o tour
./hello &                                                   # an app in C
LD_LIBRARY_PATH=target/debug ./tour 127.0.0.1:4433 $XDG_RUNTIME_DIR/post-wayland/host-cert.der   # a viewer in C
```

## Layout

| Path | Layer | What |
|---|---|---|
| `proto/` | pure | AP and VP: the protobuf schema (`schema/*.proto`), generated wire types, idiomatic Rust types (`docs/design/schema-format.md`) |
| `crates/frame` | pure | Pictures as shared bands of rows; the lossless delta (scroll zones, changed rows) both ends compute |
| `crates/keymap` | pure | W3C key codes to and from Linux evdev codes |
| `crates/a11y` | pure | Accessibility tree mirror: applies and checks updates, snapshots for newcomers |
| `crates/audio` | pure | Audio: 10 ms framing on the host; the viewer's jitter buffer, concealment, re-timing and mixing; the codec port |
| `modules/windows`, `input`, `encode`, `session` | pure | Host modules. `session` is the host's core state machine: apps, viewers, frame flow, input routing |
| `modules/transport` | pure | Frames over a lossy path: FEC for frames as datagrams, NACK resends, in-order delivery, loss and delivery-rate estimates |
| `modules/session/shell` | shell | Runs the session core on tokio |
| `sdk/viewer` | pure | Viewer SDK core: the session mirror and decoding |
| `sdk/viewer/shell` | shell | Runs the viewer core on tokio |
| `adapters/ap-socket`, `quic`, `codec-zstd`, `desktop-window` | adapter | Unix-socket AP server, VP over quinn, zstd, native windows on a desktop (directly on Wayland: popups and dialogs as the desktop's own; winit and softbuffer elsewhere) |
| `adapters/codec-opus`, `audio-cpal` | adapter | Opus through the system's libopus; audio output through cpal (ALSA, so PipeWire) |
| `adapters/fec-rs` | adapter | The transport's erasure code on reed-solomon-simd |
| `adapters/codec-ffmpeg` | adapter | H.264 through the system's FFmpeg: VA-API encoding, VA-API or software decoding |
| `adapters/codec-mf` | adapter | H.264 decoding on Windows, through Media Foundation |
| `lib/ap` | library | libap, the app library (C ABI later in Stage 1) |
| `bridges/wayland` | bridge | The Wayland bridge: a headless Smithay compositor in its own process, an AP client through libap; runs Xwayland and a PipeWire of its own for X11 apps and apps' sound |
| `host/`, `viewers/reference-linux`, `viewers/reference-windows` | root | Composition roots: wiring only |
| `testkit/` | testkit | Port fakes, fake app and viewer, deterministic simulation; contract and end-to-end tests; `testkit/probe` (`pw-probe`), the latency probe |
| `xtask/` | tool | `cargo xtask check-arch` |
| `tools/hostrun` | tool | `hostrun`: runs an app in the host, starting the host, a bridge and a viewer if needed |
| `apps/prompt` | app | `pw-prompt`: the permission prompt, a system client the host runs (Allow or Don't allow for apps' capability requests) |

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
