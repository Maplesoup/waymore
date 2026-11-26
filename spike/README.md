# Stage 0 spike (throwaway)

This code exists to answer one question: **does remote GUI with per-window encoding feel good enough over a realistic network?** None of it carries into Stage 1. See "Stage 0" in `../docs/plan.md`.

## What's here

| Crate | Role |
| --- | --- |
| `host` | Headless Smithay compositor. Captures each toplevel's shm buffer on commit and serves it over QUIC (quinn), one stream per window. Requests server-side decorations, since viewers draw chrome. |
| `viewer` | Connects, decodes, and either opens one native window per remote window (winit + softbuffer) or runs headless. Includes a typing-latency probe and a frame dumper. |
| `proto` | Spike wire format (length-prefixed postcard over QUIC) and the software codec: zstd keyframes plus zstd of XOR deltas. |
| `netsim` | Unprivileged UDP delay/loss proxy, for testing network conditions without root. |
| `scripts/netem.sh` | Kernel netem setup in a network namespace (needs root). |

## Run it

```sh
cargo build --release

# Host: headless compositor with foot inside
./target/release/spike-host -- foot

# Viewer, windowed (in another terminal; opens a native window on your desktop)
./target/release/spike-viewer

# Viewer, headless: 100 scripted keypresses, report input-to-frame latency
./target/release/spike-viewer --headless --probe 100

# With 150 ms RTT and 1% loss, no root needed
./target/release/spike-netsim --listen 127.0.0.1:4434 --rtt-ms 150 --loss-pct 1 &
./target/release/spike-viewer --connect 127.0.0.1:4434 --headless --probe 100

# Kernel-level emulation instead (root; prints the commands to run).
# Opens udp/4433 on the veth if ufw is active; `down` removes it again.
sudo ./scripts/netem.sh up 150 1
```

Other apps: `spike-host -- <command>`, or point any Wayland app at the socket the host prints (`WAYLAND_DISPLAY=wayland-N <app>`). Close the viewer and reconnect: the app keeps running, and its window comes back.

The probe measures **input-to-frame latency**: from sending a numbered keypress to having decoded the first frame the host committed after applying it. The host stamps each frame with the last key sequence it applied, so unrelated redraws aren't counted. That covers both network directions, the app's redraw, capture, encode and decode, but not the viewer's display scanout. "Missed" means no matching frame arrived before the next keypress.

Frame pacing: a window's frame callbacks fire when its stream takes the previous frame, so apps draw at the rate the network consumes and go idle when no viewer is attached.

## Results so far

2026-11-26, AMD Ryzen laptop (Radeon HawkPoint iGPU), host and viewer on the same machine, software codec, typing into `foot`, 60 keypresses 250 ms apart. Delay and loss added by `spike-netsim`, which keeps packets in order:

| Path | Added RTT | Loss | p50 | p95 | p99 | Missed |
| --- | --- | --- | --- | --- | --- | --- |
| Direct loopback | 0 ms | 0% | 3.0 ms | 4.4 ms | 4.6 ms | 0 |
| Proxy | 0 ms | 0% | 4.8 ms | 6.3 ms | 6.9 ms | 0 |
| Proxy | 50 ms | 1% | 55.6 ms | 57.6 ms | 188.5 ms | 0 |
| Proxy | 150 ms | 1% | 155.5 ms | 159.5 ms | 242.5 ms | 3 |

Kernel netem (`scripts/netem.sh`, network namespace + veth, same machine), same probe:

| Kernel netem RTT | Loss | p50 | p95 | p99 | Max | Missed |
| --- | --- | --- | --- | --- | --- | --- |
| 50 ms | 0% | 53.1 ms | 54.7 ms | 55.1 ms | 55.3 ms | 0 |
| 50 ms | 1% | 53.2 ms | 55.7 ms | 180.1 ms | 198.6 ms | 1 |
| 150 ms | 0% | 153.2 ms | 154.6 ms | 155.9 ms | 157.3 ms | 0 |
| 150 ms | 1% | 153.1 ms | 155.8 ms | 231.1 ms | 482.1 ms | 2 |

The kernel netem numbers match `spike-netsim`, so the unprivileged proxy is a valid stand-in.

Typing uses about 20 kbit/s. Encode is about 1.2 ms per frame and decode about 0.4–0.9 ms (1280×800, zstd level 1).

**Findings:**

1. **Overhead beyond the network round trip is about 5 ms at p50 and under 10 ms at p95**, well within the 16 ms budget.
2. **The loss tail is real, and it's the problem.** Without loss, even p99 stays within ~5 ms of the network RTT. With 1% loss, p99 jumps by roughly one extra round trip (+125 ms at 50 ms RTT, +75 ms at 150 ms) because a lost input or frame packet waits for QUIC retransmission. Kernel netem confirms it isn't a proxy artifact. Options to test: sending input events redundantly or as QUIC datagrams, shorter loss-detection timers, and forward error correction for frames.
3. Detach is immediate on a clean close; an abrupt drop is detected within the 10 s idle timeout.
4. **Hands-on with the windowed viewer (2026-11-26, one person, not blind):** `foot` on Hyprland, typing, scrolling, resizing via tiling, and detach/reattach.
   - Direct: "works quite well".
   - +50 ms / 1% loss: "some noticeable lag but working".
   - +150 ms / 1% loss: "laggy but usable".

   This is a provisional pass of the Stage 0 usability bar. The formal exit still needs a blind A/B with more than one person.

Still to do for the Stage 0 exit criteria: the blind A/B typing and scrolling test with more than one person, the VA-API hardware encoder, scrolling and video bandwidth, and reattach-to-first-frame timing.

## Known limitations (deliberate for a spike)

- **shm buffers only.** No linux-dmabuf, so GPU-rendering apps fall back to software rendering or may not start.
- **Only the root surface is captured.** Popups, menus and subsurfaces are configured, so clients don't stall, but they aren't shown.
- One viewer at a time; a new viewer replaces the old one.
- Raw evdev key codes, Linux viewers only. Stage 1 uses W3C key codes.
- No clipboard, cursor shapes, IME or scaling beyond 1:1.
- Security is only a per-run self-signed certificate that the viewer pins. There's no device authentication.

## Next steps

1. VA-API H.264/AV1 encoder (ffmpeg) alongside the zstd codec, compared on latency and bandwidth.
2. Scripted scrolling and video tests for the bandwidth budgets.
3. Redundant or datagram input, to cut the loss tail.
4. dmabuf import, so GPU apps (GTK4, Firefox) run.
5. Blind A/B sessions with the windowed viewer.
