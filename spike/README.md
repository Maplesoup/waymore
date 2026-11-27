# Stage 0 spike (throwaway)

This code exists to answer one question: **does remote GUI with per-window encoding feel good enough over a realistic network?** None of it carries into Stage 1. See "Stage 0" in `../docs/plan.md`.

## What's here

| Crate | Role |
| --- | --- |
| `host` | Headless Smithay compositor. Captures each toplevel's shm buffer on commit and serves it over QUIC (quinn), one stream per window. Requests server-side decorations, since viewers draw chrome. |
| `viewer` | Connects, decodes, and either opens one native window per remote window (winit + softbuffer) or runs headless. Includes a typing-latency probe and a frame dumper. |
| `proto` | Spike wire format (length-prefixed postcard over QUIC, plus datagram framing) and the lossless codec: zstd keyframes plus zstd of scroll-aware XOR deltas. |
| `video` | H.264 through FFmpeg: VA-API hardware encode (host), libavcodec software decode (viewer), both with zero frame delay. `examples/roundtrip` (size, PSNR and phase timings for a still frame per QP) and `examples/scroll_step` (P-frame size against scroll distance). |
| `netsim` | Unprivileged UDP delay/loss/bandwidth proxy, for testing network conditions without root. Loss can differ per direction; `--rate-kbps` adds a bottleneck with a drop-tail buffer. |
| `scripts/loss-matrix.sh` | Typing latency under loss, fast path off vs on, per direction (unprivileged). `CODEC=h264` for H.264. |
| `scripts/codec-bench.sh` | Bandwidth, frame rate, encode/decode time and CPU per codec, on scrolling text and real video (`NET="..."` adds netsim). |
| `scripts/scroll-latency.sh` | Typing latency while a window scrolls, over a delayed, lossy or rate-limited link: congestion controller × backpressure. |
| `scripts/scroll-text.sh` | The scrolling workload: about 60 varied lines a second in `foot`. |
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

# Hardware H.264 instead of lossless zstd (VA-API; needs FFmpeg with h264_vaapi)
./target/release/spike-host --codec h264 --h264-qp 22 -- foot

# Video inside the host (mpv's shm output), and the codec comparison
./target/release/spike-host --codec h264 -- mpv --vo=wlshm --loop=inf some-video.mp4
./scripts/codec-bench.sh 15 22                     # scroll and video, zstd vs h264
RATE=3000 ./scripts/scroll-latency.sh 50 0 zstd    # typing while scrolling over a 3 Mbit/s link

# Kernel-level emulation instead (root; prints the commands to run).
# Opens udp/4433 on the veth if ufw is active; `down` removes it again.
sudo ./scripts/netem.sh up 150 1
```

Other apps: `spike-host -- <command>`, or point any Wayland app at the socket the host prints (`WAYLAND_DISPLAY=wayland-N <app>`). Close the viewer and reconnect: the app keeps running, and its window comes back.

The probe measures **input-to-frame latency**: from sending a numbered keypress to having decoded the first frame the host committed after applying it. The host stamps each frame with the last input sequence it applied, so unrelated redraws aren't counted. That covers both network directions, the app's redraw, capture, encode and decode, but not the viewer's display scanout. Any number of keypresses can be in flight; "missed" means no matching frame arrived within 3 s of the last press.

Frame pacing: a window's frame callbacks fire when its stream takes the previous frame, so apps draw at the rate the network consumes and go idle when no viewer is attached.

**Fast path** (on by default; `--no-fast-path` on host and viewer turns it off). Every input event, and every frame small enough for one datagram (typing and cursor updates), is also sent twice as a QUIC datagram, 4 ms apart. The reliable stream still carries everything as a backstop. Receivers apply each item once, in sequence order, whichever copy arrives first; a keyframe may skip ahead. A single lost packet then costs nothing instead of a retransmission round trip.

**Codecs** (`--codec`, host only; the viewer follows the stream).
- `zstd` (default) is lossless: a keyframe, then zstd of each frame XORed with the previous one. Before the XOR, the host looks for a vertical scroll by matching row hashes between the two frames, and if one explains more rows than leaving the frame in place, it XORs against the previous frame shifted by that many rows. Scrolled content then costs nothing, whatever the distance; only new rows are sent.
- `h264` is VA-API hardware H.264, constant QP (`--h264-qp`, default 22), High profile, no B-frames, keyframes only when a stream starts or the window size changes. BGRX is converted to NV12 with swscale on the CPU, then uploaded. The viewer decodes with libavcodec in software.

**Congestion control and backpressure.** QUIC uses BBR by default (`--congestion cubic` for quinn's default, on host and viewer). The viewer acknowledges every decoded frame on a feedback stream, and the host only takes a new frame from a window while its unacknowledged frames fit in the congestion window (`--no-backpressure` turns this off). Without it, writes return as soon as quinn has buffered the data, so on a link slower than the app, frames queue in the transport without limit instead of being skipped.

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

### Codecs, scrolling and video (2026-11-27)

Loopback, 1280×800 window. Scroll is `scripts/scroll-text.sh` in `foot`. Video is mpv (shm output, scaled to the window) playing two clips that ship with Omarchy: `ship-at-sea` (busy, 24 Mbit/s source) and `tree-tops` (slow fog, 8 Mbit/s source). Means over 15 s. CPU is percent of one core. "zstd (naive)" is the codec before scroll detection.

| Workload | Codec | fps | kbit/s on the wire | Encode ms | Decode ms | Host CPU | Viewer CPU |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Scroll | zstd (naive) | 56.9 | 75,943 | 2.52 | 1.21 | 22% | 9% |
| Scroll | **zstd, scroll-aware** | 56.8 | **1,440** | 1.48 | 0.56 | 14% | 4% |
| Scroll | h264 qp22 | 56.9 | 4,185 | 3.99 | 2.58 | 16% | 15% |
| Scroll | h264 qp28 / qp34 | 56.9 | 3,173 / 2,190 | 4.0 | 2.3–2.4 | 16% | 13–14% |
| Video, ship-at-sea | zstd | 23.9 | 338,643 | 7.76 | 2.31 | 29% | 10% |
| Video, ship-at-sea | h264 qp22 | 23.9 | 8,538 | 5.27 | 4.58 | 9% | 11% |
| Video, ship-at-sea | h264 qp28 / qp34 | 23.9 | 3,542 / 1,402 | 5.3 | 3.1 / 2.3 | 9% | 8% / 6% |
| Video, tree-tops | zstd | 23.9 | 118,074 | 6.54 | 2.28 | 21% | 8% |
| Video, tree-tops | h264 qp22 | 23.9 | 767 | 5.32 | 1.74 | 9% | 4% |

Typing latency with no loss: zstd p50 2.7 ms, p99 5.3 ms; h264 p50 7.5 ms, p99 11.2 ms. With H.264, the 150 ms / 1% loss typing matrix matches zstd: zero stalls and p99 165.8 ms with the fast path, 8–12 stalls and p99 ~465 ms without.

**H.264 on a still text frame** (`examples/roundtrip`, a full screen of coloured `ls -l`, against a lossless capture):

| QP | Keyframe bytes | PSNR | Unchanged-frame bytes |
| --- | --- | --- | --- |
| 18 | 81,967 | 37.6 dB | 95 |
| 22 | 70,036 | 37.3 dB | 92 |
| 28 | 52,799 | 36.0 dB | 76 |
| 34 | 37,644 | 33.6 dB | 58 |
| zstd (lossless) | 40,894 | exact | — |

At 2× zoom, QP 22 is close to the original, coloured text is slightly soft at every QP (4:2:0 chroma), and QP 34 visibly rings. PSNR tops out around 37 dB even at QP 18, so chroma subsampling, not QP, is the limit. Encode phases per frame: BGRX→NV12 conversion on the CPU 1.5 ms, upload 0.33 ms, hardware encode 1.8 ms. Encoder setup takes 7–27 ms, paid on every window resize.

**P-frame size against scroll distance** (`examples/scroll_step`, QP 22; keyframe 70,036 bytes):

| Scroll | 0 px | 1 px | 4–16 px | 24 px | 32 px | **48 px** | 64–256 px |
| --- | --- | --- | --- | --- | --- | --- | --- |
| P-frame bytes | 1,322 | 5,014 | ~2,000 | 3,495 | 4,048 | **31,079** | 31,600–37,000 |

**Typing while scrolling** (`scripts/scroll-latency.sh`, 60 presses 250 ms apart, input-to-frame ms):

| Link | Codec | Congestion | Backpressure | fps | kbit/s | Stalls | p50 | p95 | p99 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 150 ms, 1% loss | h264 | cubic | off | 13.3 | 949 | 44 missed | 8,157 | 13,547 | 14,228 |
| 150 ms, 1% loss | h264 | cubic | on | 1.3 | 875 | 28 | 2,208 | 3,076 | 3,327 |
| 150 ms, 1% loss | h264 | bbr | off | 60.0 | 4,033 | 15 | 206 | 306 | 313 |
| 150 ms, 1% loss | h264 | bbr | on | 58.2 | 4,045 | 19 | 203 | 321 | 467 |
| 150 ms, 1% loss | zstd | cubic | off | 40.4 | 969 | 12 missed | 2,847 | 6,051 | 6,264 |
| 150 ms, 1% loss | zstd | cubic | on | 1.3 | 755 | 28 | 2,533 | 3,623 | 3,688 |
| 150 ms, 1% loss | zstd | bbr | off | 59.5 | 1,425 | 17 | 156 | 314 | 327 |
| 150 ms, 1% loss | zstd | bbr | on | 59.8 | 1,433 | 14 | 156 | 302 | 312 |
| 50 ms, 3 Mbit/s | h264 | cubic / bbr | off | ~41 | ~2,800 | 11–12 missed | ~3,200 | ~5,300 | ~5,700 |
| 50 ms, 3 Mbit/s | h264 | cubic | on | 3.8 | 2,203 | 25 | 768 | 1,046 | 1,138 |
| 50 ms, 3 Mbit/s | h264 | bbr | on | 4.9 | 2,245 | 22 | 614 | 787 | 811 |
| 50 ms, 3 Mbit/s | zstd | bbr | off / on | 60.6 | 1,450 | 2 | 58 | 65 | 109 |
| 50 ms, 1 Mbit/s | zstd | bbr | off | 36.7 | 889 | 15 missed | 4,494 | 7,145 | 7,513 |
| 50 ms, 1 Mbit/s | zstd | bbr | on | 1.9 | 777 | 26 | 2,366 | 3,118 | 3,158 |

With BBR as the default, the typing loss matrix (zstd, 150 ms / 1%) is unchanged with the fast path: zero stalls, p99 ≤ 163 ms. Without the fast path, BBR alone cuts stalls from 10–18 to 2–7.

**More findings:**

5. **Scroll-aware lossless is the right default for text, and H.264 is the right choice for video.** Matching row hashes to find the scroll, then XORing against the shifted previous frame, cuts continuous terminal scrolling from 76 Mbit/s to 1.4 Mbit/s, about a third of H.264 at QP 22. It's pixel-exact, encodes in 1.5 ms instead of 4 ms, and uses a third of the viewer CPU. For video, lossless is out of the question (118–339 Mbit/s) and H.264 needs 0.8–8.5 Mbit/s at QP 22. Content-adaptive codec choice per window (later per region) is needed, not one codec for everything.
6. **The VA-API H.264 encoder (AMD VCN) has a motion search cliff at about 32 px of vertical motion.** P-frames are 2–4 KB up to 32 px of scroll and about 31 KB (half a keyframe) from 48 px. At 60 fps a terminal scrolls one ~18 px line per frame and stays under the cliff, but as soon as frames are skipped, each frame scrolls further, gets 8× bigger, and more frames are skipped. On a 3 Mbit/s link this collapses H.264 scrolling to ~5 fps while scroll-aware zstd stays at 60 fps.
7. **Loss-based congestion control is unusable for this over lossy links.** At 150 ms RTT and 1% random loss, quinn's default (Cubic) caps throughput near 0.9 Mbit/s, the classic loss-limited ceiling, so scrolling drops to 1–13 fps. BBR keeps the full rate. BBR is now the default; quinn's BBR is marked experimental, so it needs more evaluation (fairness, burst loss).
8. **Without backpressure, a link slower than the app queues frames without limit.** "Latest frame only" pacing didn't work, because a write returns as soon as quinn buffers it (our send window is 128 MB). Typing behind a scroll took 3–8 s and kept growing. Acknowledged-frame backpressure bounds it (H.264 at 3 Mbit/s: p50 3.2 s → 0.6 s) but is not sufficient: when demand exceeds capacity, frames must also get smaller (rate control, or sending damaged regions with the area around the cursor first), not just less frequent.
9. **Head-of-line blocking on large frames is the remaining loss problem.** At 150 ms / 1% with BBR, a busy window's stream waits on a retransmission most of the time: 14–19 stalls per 60 presses, and p95 ~300 ms against a 156 ms p50. Scroll frames (~3 KB) and video frames are too big for the duplicate-datagram fast path; forward error correction on datagrams for all frames is the next thing to try.

Still to do for the Stage 0 exit criteria: the blind A/B typing and scrolling test with more than one person, reattach-to-first-frame timing, and loss recovery for large frames (finding 9).

## Known limitations (deliberate for a spike)

- **shm buffers only.** No linux-dmabuf, so GPU-rendering apps fall back to software rendering or may not start.
- `wp_viewporter` is advertised (mpv needs it), but capture ignores viewports and sends the buffer as drawn.
- H.264 is constant QP only (no rate control), 4:2:0, with colour conversion on the CPU, and a new encoder on every resize. Scroll detection is whole-window and vertical only.
- Backpressure acks travel on one reliable stream, so a lost ack delays the host by a retransmission.
- **Only the root surface is captured.** Popups, menus and subsurfaces are configured, so clients don't stall, but they aren't shown.
- One viewer at a time; a new viewer replaces the old one.
- Raw evdev key codes, Linux viewers only. Stage 1 uses W3C key codes.
- No clipboard, cursor shapes, IME or scaling beyond 1:1.
- Security is only a per-run self-signed certificate that the viewer pins. There's no device authentication.

## Next steps

1. Forward error correction on datagrams for all frames, to remove head-of-line stalls on large frames (finding 9), plus burst loss (a Gilbert-Elliott mode in `spike-netsim`).
2. Automatic codec choice per window: scroll-aware zstd while the content is text-like, H.264 when it's video-like (judged from delta size), with rate control from the congestion window when demand exceeds capacity.
3. GPU colour conversion (encode from RGB surfaces, or VA-API VPP) to cut 1.5 ms from H.264 encode, then dmabuf import so GPU apps (GTK4, Firefox) run and capture becomes zero-copy.
4. Adaptive fast path: duplicate only when loss is observed, to recover the 3× bandwidth on clean links.
5. Blind A/B sessions with the windowed viewer.
