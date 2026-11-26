# Stage 0 spike (throwaway)

This code exists to answer one question: **does remote GUI with per-window encoding feel good enough over a realistic network?** None of it carries into Stage 1. See "Stage 0" in `../docs/plan.md`.

## What's here

| Crate | Role |
| --- | --- |
| `host` | Headless Smithay compositor. Captures each toplevel's shm buffer on commit and serves it over QUIC (quinn), one stream per window. Requests server-side decorations, since viewers draw chrome. |
| `viewer` | Connects, decodes, and either opens one native window per remote window (winit + softbuffer) or runs headless. Includes a typing-latency probe and a frame dumper. |
| `proto` | Spike wire format (length-prefixed postcard over QUIC, plus datagram framing) and the software codec: zstd keyframes plus zstd of XOR deltas. |
| `netsim` | Unprivileged UDP delay/loss proxy, for testing network conditions without root. Loss can differ per direction. |
| `scripts/loss-matrix.sh` | Typing latency under loss, fast path off vs on, per direction (unprivileged). |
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

# Fast path off vs on, loss per direction: 50 ms RTT, 2% loss, 200 presses 150 ms apart
./scripts/loss-matrix.sh 50 2 200 150

# Kernel-level emulation instead (root; prints the commands to run).
# Opens udp/4433 on the veth if ufw is active; `down` removes it again.
sudo ./scripts/netem.sh up 150 1
```

Other apps: `spike-host -- <command>`, or point any Wayland app at the socket the host prints (`WAYLAND_DISPLAY=wayland-N <app>`). Close the viewer and reconnect: the app keeps running, and its window comes back.

The probe measures **input-to-frame latency**: from sending a numbered keypress to having decoded the first frame the host committed after applying it. The host stamps each frame with the last input sequence it applied, so unrelated redraws aren't counted. That covers both network directions, the app's redraw, capture, encode and decode, but not the viewer's display scanout. Any number of keypresses can be in flight; "missed" means no matching frame arrived within 3 s of the last press.

Frame pacing: a window's frame callbacks fire when its stream takes the previous frame, so apps draw at the rate the network consumes and go idle when no viewer is attached.

**Fast path** (on by default; `--no-fast-path` on host and viewer turns it off). Every input event, and every frame small enough for one datagram (typing and cursor updates), is also sent twice as a QUIC datagram, 4 ms apart. The reliable stream still carries everything as a backstop. Receivers apply each item once, in sequence order, whichever copy arrives first; a keyframe may skip ahead. A single lost packet then costs nothing instead of a retransmission round trip.

## Results so far

2026-11-26, AMD Ryzen laptop (Radeon HawkPoint iGPU), host and viewer on the same machine, software codec, typing into `foot`. Delay and loss added by `spike-netsim`, which keeps packets in order.

### Before the fast path

60 keypresses 250 ms apart:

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

These runs **understate the tail**: this earlier probe tracked one keypress at a time, so a recovery slower than the 250 ms gap was counted as "missed" rather than timed. The matrix below uses the improved probe.

### Fast path off vs on (`scripts/loss-matrix.sh`)

The probe tracks every keypress in flight, so slow recoveries are always timed (never "missed"), whatever the gap between presses. 200 keypresses 150 ms apart, about normal typing speed. "Stalls" are samples more than 50 ms over the median. All times in ms. Loss is random, not bursty.

50 ms RTT, 2% loss:

| Loss on | Fast path | Stalls | p50 | p95 | p99 | Max |
| --- | --- | --- | --- | --- | --- | --- |
| Input only | off | 3 | 55.7 | 58.0 | 186.6 | 189.2 |
| Frames only | off | 10 | 56.0 | 63.9 | 192.8 | 193.0 |
| Both | off | 14 | 55.8 | 187.9 | 190.9 | 284.6 |
| Input only | on | 0 | 55.7 | 60.8 | 63.2 | 64.6 |
| Frames only | on | 0 | 55.2 | 57.4 | 60.3 | 60.8 |
| Both | on | 0 | 55.1 | 58.9 | 60.3 | 62.3 |

150 ms RTT, 1% loss:

| Loss on | Fast path | Stalls | p50 | p95 | p99 | Max |
| --- | --- | --- | --- | --- | --- | --- |
| Input only | off | 12 | 155.1 | 306.3 | 457.9 | 459.2 |
| Frames only | off | 10 | 155.2 | 161.1 | 458.6 | 459.1 |
| Both | off | 18 | 156.0 | 311.8 | 459.4 | 462.6 |
| Input only | on | 0 | 155.7 | 162.1 | 163.8 | 165.1 |
| Frames only | on | 0 | 156.3 | 159.8 | 161.2 | 161.9 |
| Both | on | 0 | 154.5 | 156.4 | 159.7 | 160.7 |

Bandwidth while typing (no loss): 14 kbit/s on the wire with the fast path off, 41 kbit/s with it on (payload 12 kbit/s either way). Encode is about 1 ms per frame and decode about 0.3–0.9 ms (1280×800, zstd level 1).

**Findings:**

1. **Overhead beyond the network round trip is about 5 ms at p50 and under 10 ms at p95**, well within the 16 ms budget.
2. **Packet loss caused the whole tail, and the fast path removes it.** Without loss, even p99 stays within ~5 ms of the network RTT. Without the fast path, a lost packet waits for QUIC loss detection plus a resend, and at typing speed it also holds up the keypresses queued behind it on the reliable stream (head-of-line blocking): at 150 ms RTT and 1% loss, 18 of 200 presses stall, p95 is ~310 ms and p99 ~460 ms. With the fast path, there are zero stalls in either direction at 1–2% loss, and p99 stays within ~10 ms of the RTT. Only random loss has been tested; the 4 ms duplicate spacing is meant for short bursts, which `spike-netsim` can't produce yet. It costs about 3× the bandwidth for small updates (41 kbit/s while typing, inside the 50 kbit/s budget). Large frames (keyframes, scrolling) still use only the reliable stream.
3. Detach is immediate on a clean close; an abrupt drop is detected within the 10 s idle timeout.
4. **Hands-on with the windowed viewer (2026-11-26, one person, not blind):** `foot` on Hyprland, typing, scrolling, resizing via tiling, and detach/reattach.
   - Direct: "works quite well".
   - +50 ms / 1% loss: "some noticeable lag but working".
   - +150 ms / 1% loss: "laggy but usable".

   This is a provisional pass of the Stage 0 usability bar. The formal exit still needs a blind A/B with more than one person.

Still to do for the Stage 0 exit criteria: the blind A/B typing and scrolling test with more than one person, the VA-API hardware encoder, scrolling and video bandwidth, and reattach-to-first-frame timing. Loss on large frames (scrolling, video) is not yet covered by the fast path.

## Known limitations (deliberate for a spike)

- **shm buffers only.** No linux-dmabuf, so GPU-rendering apps fall back to software rendering or may not start.
- **Only the root surface is captured.** Popups, menus and subsurfaces are configured, so clients don't stall, but they aren't shown.
- One viewer at a time; a new viewer replaces the old one.
- Raw evdev key codes, Linux viewers only. Stage 1 uses W3C key codes.
- No clipboard, cursor shapes, IME or scaling beyond 1:1.
- Security is only a per-run self-signed certificate that the viewer pins. There's no device authentication.

## Next steps

1. VA-API H.264/AV1 encoder (ffmpeg) alongside the zstd codec, compared on latency and bandwidth.
2. Scripted scrolling and video tests for the bandwidth budgets, including loss on large frames (forward error correction is the candidate there) and burst loss (a Gilbert-Elliott mode in `spike-netsim`).
3. Adaptive fast path: duplicate only when loss is observed, to recover the 3× bandwidth on clean links.
4. dmabuf import, so GPU apps (GTK4, Firefox) run.
5. Blind A/B sessions with the windowed viewer.
