# Stage 0 spike (throwaway)

This code exists to answer one question: **does remote GUI with per-window encoding feel good enough over a realistic network?** None of it carries into Stage 1. See "Stage 0" in `../docs/plan.md`.

## What's here

| Crate | Role |
| --- | --- |
| `host` | Headless Smithay compositor. Captures each toplevel's shm buffer on commit and serves it over QUIC (quinn), one stream per window. Requests server-side decorations, since viewers draw chrome. |
| `viewer` | Connects, decodes, and either opens one native window per remote window (winit + softbuffer) or runs headless. Includes a typing-latency probe and a frame dumper. |
| `proto` | Spike wire format (length-prefixed postcard over QUIC, plus datagram framing), the lossless codec (zstd keyframes plus zstd of scroll-aware XOR deltas), and `fec`: Reed-Solomon forward error correction for frames sent as datagrams (reed-solomon-simd). |
| `video` | H.264 through FFmpeg: VA-API hardware encode (host), libavcodec software decode (viewer), both with zero frame delay. `examples/roundtrip` (size, PSNR and phase timings for a still frame per QP) and `examples/scroll_step` (P-frame size against scroll distance). |
| `netsim` | Unprivileged UDP delay/loss/bandwidth proxy, for testing network conditions without root. Loss can differ per direction and come in bursts (`--burst-len`, Gilbert-Elliott); `--rate-kbps` adds a bottleneck with a drop-tail buffer. |
| `scripts/loss-matrix.sh` | Typing latency under loss, fast path off vs on, per direction (unprivileged). `CODEC=h264` for H.264. |
| `scripts/codec-bench.sh` | Bandwidth, frame rate, encode/decode time and CPU per codec, on scrolling text and real video (`NET="..."` adds netsim). |
| `scripts/scroll-latency.sh` | Typing latency while a window scrolls or plays video, over a delayed, lossy, bursty or rate-limited link: congestion controller × backpressure × FEC. |
| `scripts/reattach.sh` | Reattach to first full frame, cold (new viewer) and warm (reconnecting viewer), on an idle text window, a scrolling one, or video, at several RTTs. |
| `scripts/ab-test.sh` | Blind A/B for the Stage 0 exit criterion: typing and scrolling trials in foot under hidden conditions (local, or remote at a given RTT and loss), rated by the participant, with measured key-to-frame latency. `scripts/ab-typing.sh` is its typing task. |
| `scripts/scroll-text.sh` | The scrolling workload: about 60 varied lines a second in `foot`. |
| `scripts/static-text.sh` | The idle workload: a screenful of syntax-highlighted code in `foot`. |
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

# Reattach 20 times (headless) and report time to first full frame
./target/release/spike-viewer --reattach 20            # warm: keeps TLS tickets (0-RTT)
./target/release/spike-viewer --reattach 20 --cold     # a fresh viewer each time
./scripts/reattach.sh "0 50 150" 10                    # the matrix, idle text window
WORKLOAD=video CODECS=h264 ./scripts/reattach.sh 150   # or scroll

# Blind A/B (opens windows on this desktop; about 15 minutes per person)
./scripts/ab-test.sh alice                                         # local, lan, 50 ms and 150 ms with 1% loss
CONDITIONS="local 150 150-1" REPS=3 ./scripts/ab-test.sh bob       # fewer conditions, more repeats
CONDITIONS="local 150-1 150-1p 50-1p" ./scripts/ab-test.sh alice   # "p": with prediction (typing and scrolling)
TASKS="typing scrolling browser" ./scripts/ab-test.sh carol         # add the browser task (Chromium)

# Kernel-level emulation instead (root; prints the commands to run).
# Opens udp/4433 on the veth if ufw is active; `down` removes it again.
sudo ./scripts/netem.sh up 150 1
```

Other apps: `spike-host -- <command>`, or point any Wayland app at the socket the host prints (`WAYLAND_DISPLAY=wayland-N <app>`). Close the viewer and reconnect: the app keeps running, and its window comes back.

The probe measures **input-to-frame latency**: from sending a numbered keypress to having decoded the first frame the host committed after applying it. The host stamps each frame with the last input sequence it applied, so unrelated redraws aren't counted. That covers both network directions, the app's redraw, capture, encode and decode, but not the viewer's display scanout. Any number of keypresses can be in flight; "missed" means no matching frame arrived within 3 s of the last press.

Frame pacing: a window's frame callbacks fire when its stream takes the previous frame, so apps draw at the rate the network consumes and go idle when no viewer is attached.

**Fast path** (on by default; `--no-fast-path` on host and viewer turns it off, putting everything on reliable streams).
- *Input:* every event goes on the control stream and also twice as a QUIC datagram, 4 ms apart. The host applies each event once, in order, whichever copy arrives first.
- *Frames:* every frame up to 256 KB goes out only as datagrams, with forward error correction. The frame is cut into K equal symbols that each fit a datagram, plus R Reed-Solomon repair symbols; any K of the K+R rebuild it. Source symbols go at once, repair symbols 4 ms later (short bursts). R is the fewest (possibly none) that keeps the chance of an unrecoverable frame under `--fec-target` (default 1 in 1000), using the loss rate measured from quinn's counters: 10× stricter for keyframes, starting from an assumed 2% (or the last session's rate) and sized for between 0.01% and 5% loss.
- *Recovery:* the viewer NACKs a frame on its feedback stream as soon as it's provably lost (a later frame's repair symbol has arrived, so all of this frame's symbols were sent; 3 ms of slack for reordering), or after a round trip (at least 50 ms) without new symbols: a sender waiting on its congestion window can pause that long. The host resends it on the reliable stream, and also resends anything unacknowledged after 2×RTT + 50 ms in case every symbol was lost. The viewer reports frames that arrive behind a gap, so they aren't counted as in flight or resent.
- *Congestion:* when measured loss rises above 5% the host stops using FEC and sends frames on the reliable stream, returning below 2%. Loss that high is mostly a full bottleneck queue, where repair data makes things worse.
- Frames bigger than 256 KB (lossless video keyframes) always use the reliable stream.
- On a clean link (measured loss at the 0.01% floor), frames of 2–10 symbols get no repairs and larger ones get one. Single-symbol frames (typically a keypress's answer) always get one: they're cheap, and often nothing follows them to prove them lost. Each symbol carries the previous frame's repair count, so a frame sent without repairs is known to be lost as soon as any symbol of a later frame arrives.

**Codecs** (`--codec`, host only; the viewer follows the stream).
- `auto` (default) is `zstd`, switching a window to `h264` while the path is too slow for its lossless frames (`proto/src/lossy.rs`, finding 64).
  - *When:* only on a path whose delivery rate the host has measured (frame trains, finding 63), and only while frames are arriving late (each of the last three acknowledged more than 100 ms after a round trip, counting from when it was ready to send). Then a frame whose lossless encoding would take more than 100 ms to cross the path, counting what's already queued at the bottleneck (bytes in flight beyond rate × min RTT), goes out as an H.264 keyframe instead, and every frame after it is H.264 until the window has been still for 250 ms. The last frame then goes again losslessly, in bands of rows (`ZstdRefresh`), and once the last band is out the window is lossless again (the progressive refresh, finding 65). The 100 ms is high on purpose: lossy costs ~30 ms more per 4K frame here (encode and software decode), so it only pays when lossless is much slower.
  - *Ring layout:* hardware encoders search only a short way for motion (this machine's VCN about 32 rows), so a scroll of more than that costs a P-frame the size of a keyframe. The host tracks each frame's scroll (the lossless codec's row hashes and zones, against the previous frame) and lays the scrolling region out as a ring: a content row keeps its place in the picture while it's on screen, so a scroll only replaces the rows it brought in, at zero motion. The ring spans the first to the last row that moved (blank rows and rows where the scrollbar thumb moved fall in static zones inside a scrolled page), takes a new region only at keyframes, and turns by each frame's shift. The frame header carries the ring; the viewer rotates rows back after decoding.
  - *Progressive refresh:* each band is a lossless delta against the previous band's frame, starting from the last lossless frame (the viewer keeps its lossless decoder's picture while showing H.264). The first band's frame also moves every scroll zone by its shift, so later bands see no motion. The viewer shows only the band's rows and keeps the lossy picture elsewhere. Bands are sized to cross the path in about 16 ms, predicted from bytes per coded row (rows whose content the lossless frame doesn't hold anywhere), and each waits for the pacer to empty. A new frame waits for one band at most, goes lossy, and restarts the refresh from the top once the window is still again (`RefreshPlan`, `RefreshBands`).
  - *Rate control:* each H.264 frame's QP is the configured QP plus an offset chosen so the frame crosses the path in about 16 ms (keyframes 50 ms), predicted from bytes per changed pixel learned from the frames before (`RateControl`). The offset is applied per frame as a whole-frame region of interest, which VA-API takes in CQP mode; hardware rate control changes rate only at keyframes. It rises at once but falls by one a frame: a frame finer than its reference re-codes every block.
- `zstd` is lossless: a keyframe, then deltas against the previous frame.
  - *Scroll zones:* the host hashes every row (XXH3) and looks for a vertical scroll by matching row hashes between the two frames. It then splits the frame into zones: rows that match their shifted source scroll, rows that match themselves (a browser's toolbar, a status bar) stay put, and rows that match both or neither join the zone above.
  - *Changed rows only:* each row's reference is its source row in the previous frame, or zeros where a scroll uncovered it. Only rows whose hash differs from their reference are sent, as zstd of the row XORed with its reference, after a small layout header (zones and row runs). Scrolled content costs nothing, whatever the distance.
  - *Damage-limited capture:* frames are kept as 16-row bands shared between consecutive frames. A capture copies only the bands touching the app's reported damage, and the encoder doesn't hash or compare rows it shares with the previous frame. Compositing popups copies only the bands they cover.
- `h264` is VA-API hardware H.264 at `--h264-qp` (default 22) plus `auto`'s rate control and ring layout, High profile, no B-frames, keyframes only when a stream starts or the window size changes. BGRX is converted to NV12 with swscale on the CPU (4 slice threads), then uploaded; GPU apps' frames are converted on the GPU and aren't ring-laid (finding 50). The viewer decodes with libavcodec in software.

**Attach and reattach.**
- *0-RTT:* a viewer that connected before keeps the host's TLS session tickets and address-validation tokens. It sends its Hello as 0-RTT data in the first packet, and the host starts serving as soon as the Hello arrives, so windows go out as 0.5-RTT data. A returning viewer sees its windows one round trip sooner. Input waits for the handshake to finish, because 0-RTT data can be replayed. A newly started viewer has no ticket and takes two round trips (handshake, then Hello).
- *Path memory:* the host remembers each viewer address's last RTT, loss rate and congestion window. A new session from that address starts with that RTT (not quinn's 333 ms default), half that window (careful resume's rule, never below quinn's 240 KB default or above 4 MB), and that loss rate for sizing FEC.
- *Warm encoders:* each window's encoder outlives viewer sessions and is restarted with a keyframe on attach, so a reattach doesn't pay ~14 ms of VA-API setup again.
- *First picture:* the host sends the window's latest frame at once, even if it's stale (apps stop drawing while no viewer is attached), and the app's fresh frame follows. When most rows changed between the two, the lossless codec sends a keyframe if that's smaller than the delta.
- UDP sockets get 4 MB kernel buffers. The 208 KB default overflowed during a resumed window's opening burst.

**Predictive local echo** (`spike-viewer --predict`, mosh-style). The host implements text-input-v3 just to learn where each app's text caret is and sends it to the viewer (`HostMsg::Caret`, in physical pixels, stamped with the last input applied). When you type a printable key or Backspace, the viewer draws the predicted edit at the caret immediately, in the app's font (fontconfig's `monospace`, foot's default, sized from the cell height) and in colours taken from the frame, and the real frame replaces it a round trip later. Details:
- Each caret is applied when the frame that shows it is decoded, and snapped to the solid cursor block in that frame: the reported rectangle is rounded through logical pixels (a 10 px cell reads as 9 at 1.5×), and the block also gives the text and background colours. No block (unfocused, bar or underline cursor, a glyph under the cursor), no prediction.
- Predictions are shown only while they're being confirmed: each caret that reflects predicted keys is checked against where the prediction put it. A miss (`less`, vim's normal mode, a password prompt, key repeat) hides predictions until a later keystroke is confirmed.
- Enter, arrows, Tab and shortcuts aren't predicted; predictions resume once the caret reflects them. Nothing is predicted past the window's right edge.
- The logic is pure (`viewer/src/predict.rs`, unit-tested); drawing and snapping are in `viewer/src/echo.rs`.

**Predictive scrolling** (also `--predict`). On a wheel event the viewer shifts the shown frame at once by the distance the app will scroll, filling the uncovered rows with the background, until the real frame arrives. The distance per wheel unit is learned from the scroll the lossless codec detects (`ZstdDelta { scroll }`) in frames that reflect earlier wheel events, and predictions show only while they're being confirmed (pure logic: `ScrollPredictor` in `viewer/src/predict.rs`). `spike-viewer --probe N --probe-scroll` checks it headless; `--probe-scroll-pause-ms` adds a pause after each PageDown, so the next scroll comes during a lossy window's refresh.

**Scroll modes** (`--scroll-mode <app id>=<none|remember|beyond>`, repeatable; `--scroll-default`, default `remember`). `none` never predicts scrolling. `remember` shifts the frame at once, but only as far as rows it has already shown: as rows scroll off screen they're kept by document row (placed using the codec's scroll), so scrolling back over seen content is instant and real, while scrolling into new content (or past the start or end) isn't predicted. `beyond` needs an app that draws past the window (a scroll layer, decision 22 in the plan); no spike app can, so it behaves like `remember`. The host announces a window with its first frame, once its app id is known.

**Blind A/B** (`scripts/ab-test.sh`). Each trial opens a foot window with a task (copy a sentence, or scroll a few thousand lines of code in `less`) under a hidden condition, in a seeded random order: `local` runs foot natively on this desktop; `lan` and `<rtt>[-<loss>]` run it in spike-host and show it through spike-netsim in the windowed viewer. Remote windows are made indistinguishable except for latency:
- The host takes this Hyprland session's monitor scale (`--scale`, with `wp_fractional_scale_v1`, so foot renders at exactly 1.5× and the viewer shows those pixels 1:1), keyboard layout and options, and key repeat.
- The viewer (`--blind-app-id foot`) uses foot's app id, so the same window rules apply, plain titles and a text cursor.
- Local trials wait as long before opening as remote ones take.

After each trial the participant rates responsiveness (1–5), says whether they could work like that all day, and guesses local or remote. The viewer times every key press and scroll to the frame that shows it (`input latency:` on exit; `--exit-after-secs` ends a timed trial). The summary, printed at the end with conditions revealed, gives per task and condition the mean rating, % usable, % guessed local and the median latency, plus whether every 150 ms trial was judged usable (the exit criterion). Results go to `ab-results/<time>-<participant>.csv`.

**Congestion control and backpressure.** QUIC uses BBR by default (`--congestion cubic` for quinn's default, on host and viewer), from a patched quinn-proto (`patches/quinn-proto`, finding 60). The viewer also reports how each frame's source datagrams arrived (repair symbols, sent a few milliseconds later on purpose, are left out), and once those trains show a bottleneck, the host paces datagram frames at 1.5× its rate, writes stream frames (big frames, and every frame while FEC is paused) in 16 KB chunks paced at the rate itself, and keeps bytes in flight under 1.25× its bandwidth-delay product (findings 63 and 64). The viewer acknowledges every decoded frame on a feedback stream, and the host only takes a new frame from a window while its unacknowledged frames fit in the congestion window (`--no-backpressure` turns this off). Without it, writes return as soon as quinn has buffered the data, so on a link slower than the app, frames queue in the transport without limit instead of being skipped.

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
9. **Head-of-line blocking on large frames was the remaining loss problem** (resolved by FEC, below). At 150 ms / 1% with BBR, a busy window's stream waited on a retransmission most of the time: 14–19 stalls per 60 presses, and p95 ~300 ms against a 156 ms p50.

### Forward error correction (2026-11-27)

`scripts/scroll-latency.sh` with `WARMUP=3`, so the probe measures steady state, not session startup (see finding 13). 60 presses 250 ms apart, BBR, backpressure on. "FEC off" is `--no-fast-path`: frames and input on reliable streams only. Wire is mean kbit/s on the wire; frame gap is the worst 5-second interval's p99.

| Link | Workload | FEC | Stalls | p50 | p95 | p99 | Frame gap p99 | Wire |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 150 ms, 1% random | Scroll, zstd | off | 14 | 155.6 | 314.8 | 327.1 | 188 | 1,489 |
| 150 ms, 1% random | Scroll, zstd | **on** | **0** | 155.3 | 156.4 | 160.0 | 24 | 2,124 |
| 150 ms, 1% random | Scroll, h264 | off | 19 | 169.4 | 302.7 | 320.0 | 188 | 4,134 |
| 150 ms, 1% random | Scroll, h264 | **on** | **0** | 160.3 | 162.7 | 163.5 | 59 | 5,408 |
| 150 ms, 1% random | Video (ship-at-sea), h264 | off | 12 | 288.4 | 353.3 | 359.2 | 232 | 7,928 |
| 150 ms, 1% random | Video (ship-at-sea), h264 | **on** | 2 | 205.1 | 242.2 | 297.6 | 148 | 8,520 |
| 150 ms, 1% in bursts of 4 | Scroll, zstd | off | 4 | 155.2 | 223.8 | 284.2 | 187 | 1,487 |
| 150 ms, 1% in bursts of 4 | Scroll, zstd | on | 2 | 155.3 | 161.1 | 296.2 | 23 | 2,092 |
| 150 ms, 1% in bursts of 4 | Scroll, h264 | off | 10 | 160.8 | 325.6 | 336.1 | 170 | 4,168 |
| 150 ms, 1% in bursts of 4 | Scroll, h264 | on | 7 | 161.3 | 332.8 | 339.6 | 205 | 5,441 |
| 50 ms, 3 Mbit/s, no loss | Scroll, zstd | off | 0 | 57.7 | 64.4 | 65.5 | 20 | 1,502 |
| 50 ms, 3 Mbit/s, no loss | Scroll, zstd | on (falls back) | 0 | 57.5–57.8 | 64–65 | 65–66 | 319–398 | ~1,690 |
| No delay, no loss | Scroll, zstd | off | 0 | 5.2 | 5.7 | 5.9 | 19 | 1,519 |
| No delay, no loss | Scroll, zstd | on | 0 | 5.2 | 5.7 | 5.8 | 18 | 2,136 |

Typing alone (`scripts/loss-matrix.sh 150 1`, 200 presses) is unchanged with FEC: zero stalls in every direction, p99 ≤ 161.3 ms, 40 kbit/s on the wire while typing (21 kbit/s without the fast path).

**More findings:**

10. **FEC removes the random-loss tail for text and scrolling, and most of it for video.** At 150 ms / 1%, scrolling has zero stalls on both codecs, typing p99 is within ~8 ms of p50, and frame gaps stay at the frame interval (zstd 24 ms p99 against 188 ms). Video goes from 12 stalls to 2: its frames are ~40 KB (K≈35), so at a 1-in-1000 target a frame needs a NACK every ~40 s. It cost 15–45% more bandwidth (fewer on big frames, more on small ones), including on a clean link, because every frame got at least one repair symbol. (Since made adaptive: finding 20.)
11. **Burst loss is only partly covered.** With 1% loss in bursts of four packets, FEC halves the zstd stalls (4 → 2) but barely helps H.264 (10 → 7). A burst of four packets lasts ~4 ms at these rates and takes out more symbols of one frame than it has repairs; each such frame costs a NACK round trip (p99 ≈ p50 + RTT). Spreading repair symbols further in time, or interleaving them across frames, trades recovery latency for burst tolerance.
12. **FEC must not respond to congestion loss.** At a 3 Mbit/s bottleneck with a 50 ms drop-tail buffer, sizing repairs from measured loss spiralled: congestion drops raised the estimate, more repair data filled the link, and measured loss reached 55% with 100% overhead. Capping the sized-for loss at 5% wasn't enough, because frames that do get lost wait for their resend behind quinn's datagram queue. Falling back to the reliable stream when loss exceeds 5% fixed it (p50 58 ms, zero stalls). quinn's BBRv1 makes this worse: its congestion window settled at 78–119 KB on a path with a 20 KB bandwidth-delay product, so a shallow buffer overflows constantly.
13. **Session startup now costs the most.** In the first second, BBR is still ramping up while the opening keyframe (~70 KB H.264) goes out: frame gaps up to ~120 ms, and typing during that second can stall. Steady state after that is clean. This matters for reattach, which the Stage 0 exit criteria time. (Addressed for returning viewers below: findings 15–17.)
14. **quinn sends every queued datagram before any stream data.** A NACK resend on the stream waits for the whole datagram backlog (one took 229 ms instead of ~75 ms). Limiting our own datagram backlog fought BBR's pacing and made things worse, so the right fix is in quinn: a way to schedule stream data alongside datagrams.

### Reattach (2026-11-27)

`scripts/reattach.sh "0 50 150" 10`: one viewer attaches 10 times to a 1280×800 window, each time until the window has a decoded frame, then stays a second. "Cold" is a new viewer each time (full handshake); "warm" keeps its TLS session (0-RTT; the first attach, which has no ticket yet, is left out). The host remembers the address's path from the previous attach in both cases, except before the first one. Full frame is p50 (max) ms from starting to connect; gap is the worst gap between frames in the second after it, p50 (max) over attaches. Budget: ≤ 300 ms LAN, ≤ 1 s at 150 ms RTT.

| Window | Codec | RTT | Cold: full frame | Warm: full frame | Warm: gap after |
| --- | --- | --- | --- | --- | --- |
| Idle text (24 KB key) | zstd | 0 | 4.0 (9.7) | 3.5 (4.5) | idle |
| | | 50 | 111.7 (114.9) | 58.7 (60.6) | idle |
| | | 150 | 314.3 (316.6) | 167.4 (169.3) | idle |
| Idle text (29 KB key) | h264 | 0 | 12.0 (43.2) | 11.4 (12.9) | idle |
| | | 150 | 327.9 (356.7) | 169.8 (176.4) | idle |
| Scrolling (62 KB key) | zstd | 0 | 4.9 (9.9) | 4.1 (4.6) | 18.9 (19.1) |
| | | 50 | 117.2 (119.1) | 64.2 (65.6) | 18.9 (19.5) |
| | | 150 | 329.7 (333.9) | 175.4 (178.7) | 23.8 (28.6) |
| Scrolling (157 KB key) | h264 | 0 | 23.1 (43.7) | 21.8 (22.9) | 19.7 (21.0) |
| | | 50 | 136.0 (148.4) | 81.7 (84.2) | 19.8 (21.7) |
| | | 150 | 356.2 (377.2) | 203.5 (209.8) | 20.2 (25.2) |
| Video, 30 fps (~155 KB key) | h264 | 0 | 18.7 (52.0) | 18.8 (22.0) | 44.8 (80.2) |
| | | 50 | 128.8 (317.2) | 74.5 (81.3) | 44.8 (84.4) |
| | | 150 | 357.3 (442.7) | 210.5 (248.6) | 52.1 (356.4) |

At 150 ms with 1% random loss: idle text 315 / 168 ms (zstd) and 329 / 173 ms (H.264) cold / warm; video 416 (1,022) / 209 (238) ms, with gaps afterwards of 155 (396) ms cold and 101 (685) ms warm.

Before these changes, at 150 ms: idle text 315 ms (zstd) and 341 ms (H.264), scrolling H.264 416 ms cold and 471 ms warm with gaps of 196–280 ms after attach, video 410–457 ms. A 0-RTT attach was then slower than a cold one, because its first frames were paced as if the RTT were 333 ms.

**More findings:**

15. **Reattach is within budget everywhere, and round trips are most of it.** The worst p50 is 357 ms at 150 ms RTT for a new viewer and 211 ms for a returning one, against 1 s; on a LAN it's 4–23 ms against 300 ms. A new viewer needs two round trips before the first byte of a frame (handshake, then Hello); 0-RTT makes it one. What's left is transfer (~20 ms for a 60 KB keyframe, ~50 ms for 155 KB at 150 ms), H.264 encode (4–7 ms with a warm encoder; ~14 ms more without), and decode. The one miss is the very first attach with video under 1% loss (1,022 ms): no path memory yet, and a lost keyframe symbol costs a NACK round trip.
16. **A resumed connection must also resume its path state.** A 0-RTT attach sends its first frames before the handshake has measured the RTT, so quinn paced them at its 333 ms default; and BBR's fixed 240 KB initial window couldn't hold a 160 KB H.264 keyframe plus the frames behind it, so backpressure waited a round trip for acks. Starting from the last session's RTT and half its window (careful resume's rule) took H.264 scrolling at 150 ms from 471 to 203 ms and its worst gap after attach from ~200 to 20 ms. The real host should key this by device and validate it, as careful resume does.
17. **The first picture should be the stale one, but the next must not be a delta against it.** Apps stop drawing while detached, so the host's latest frame is old; sending it at once gives a picture in one transfer. The app's fresh frame then differs in most rows, and its XOR delta (178 KB) was nearly three times a keyframe (62 KB). Trying a keyframe whenever most rows changed fixed it. H.264 handles this itself.
18. **quinn's BBR can collapse its window for an application-limited sender.** Even without loss, once BBR believes it has reached full bandwidth it sizes the window from bandwidth samples that measure our frame rate, not the path, and drops it (seen: 830 KB → 47 KB). A frame queued behind it then trips the viewer's 50 ms "no new symbols" timer, gets NACKed and resent on the stream, which explains the occasional 250–500 ms gap after a video reattach. The fix belongs in the congestion controller; meanwhile the stuck timer could take the RTT into account.
19. **Test details that mattered.** 0-RTT failed on every third attach until sessions stayed open after their first frame: the host's new session tickets arrive at two round trips, and each 0-RTT attach uses one up (real viewers stay connected). And the 208 KB default UDP buffers overflowed during resumed bursts (kernel `RcvbufErrors`); the host, viewer and netsim now ask for 4 MB.

### Adaptive FEC and the A/B harness (2026-11-27)

20. **FEC now costs about 1% on a clean link, down from 40%.** Multi-symbol frames may go without repairs when measured loss is at the new 0.01% floor, and each symbol carries the previous frame's repair count, so a frame sent without repairs is known lost as soon as anything later arrives. Scrolling (zstd, 150 ms, no loss) settles at 1,446 kbit/s against 1,430 without FEC, after ~15 s while the estimate falls from its 2% start (reattaches start from the remembered rate). At 1% loss nothing changed: zero stalls for zstd and H.264 scrolling, typing p99 ≤ 161.5 ms in every direction. Single-symbol frames keep one repair: without it, typing at 1% loss got 4 stalls per 100 presses, because a session that started from a remembered clean path left keystroke frames unprotected until the slow-moving estimate caught up, and nothing followed a lost one to prove it lost.
21. **A round-trip stuck timer was tried and reverted.** Waiting a full RTT (instead of 50 ms) before NACKing a frame whose symbols stopped arriving was meant to spare frames queued behind a shrunken congestion window after reattach. It didn't reduce those gaps (worst 500 ms), and it added 7 stalls to H.264 scrolling at 1% loss: a frame lost beyond repair holds back the next one through backpressure, so the timer is the only way out and must stay short. The reattach gaps need the fix in quinn's BBR (finding 18).
22. **A blind test needs the remote window to match the local one in everything but latency.** On this desktop (4K at 1.5 scale, `gb` layout, 250 ms / 40 Hz repeat), the host's defaults would have given it away at a glance: text two-thirds the size, US symbols, slower key repeat, and a strip at the bottom where foot snapped an untiled window to whole character rows. The host now takes scale (with fractional scaling, so foot renders at exactly 1.5×), keymap and repeat from the viewer's desktop and tiles its windows; the viewer copies foot's app id so window rules match. Remaining tells: the remote cursor is always a text cursor, and a window can show a black margin for a frame while a resize catches up.

### Blind A/B, first participant (2026-11-27)

`scripts/ab-test.sh` with the defaults: foot, typing (copying a sentence) and scrolling (`less` on a long file), two trials per task and condition, 16 in a random order, 12–26 s each. One participant (the project lead, who knows the system), on a 4K 1.5× display. Raw data: `ab-results/20261127-130010-chris.csv`. Rating is 1 (unusable) to 5 (like local); "usable" is "could you work like this all day?"; latency is the viewer's measured key or scroll to decoded frame, median of the trials' p50 (p95).

| Task | Condition | Ratings | Usable | Guessed local | Latency p50 (p95) |
| --- | --- | --- | --- | --- | --- |
| Typing | local | 4, 5 | 2/2 | 1/2 | — |
| | lan (proxy, no delay) | 5, 5 | 2/2 | 2/2 | 11 ms (16) |
| | 50 ms, 1% loss | 4, 4 | 2/2 | 0/2 | 63 ms (68) |
| | **150 ms, 1% loss** | **2, 3** | **0/2** | 0/2 | 162 ms (167) |
| Scrolling | local | 5, 4 | 2/2 | 2/2 | — |
| | lan | 5, 5 | 2/2 | 2/2 | 18 ms (29) |
| | 50 ms, 1% loss | 3, 4 | 2/2 | 0/2 | 67 ms (79) |
| | 150 ms, 1% loss | 3, 3 | 2/2 | 0/2 | 165 ms (172) |

**Verdict: the Stage 0 exit criterion is not met.** Scrolling at 150 ms was judged usable; typing at 150 ms was not (2 and 3 out of 5, not all-day usable). With one participant out of "everyone on the team", more runs can't change that verdict, only confirm it.

23. **Without network delay, remote is indistinguishable from local.** Through the proxy with no added delay, every trial was rated 5 and guessed local (local itself got 4–5, and one local typing trial was guessed remote). Overhead beyond the network is 11 ms for typing and 18 ms for scrolling at p50: app redraw, capture, encode, transport, decode.
24. **Every remote trial with delay was spotted, and typing degrades much faster than scrolling.** At 50 ms both are usable (typing 4/5, scrolling 3–4) but always guessed remote. At 150 ms scrolling stays usable (3/5) while typing drops to 2–3 and isn't usable. The measured latency is the RTT plus the same ~12 ms overhead, with no loss tail (p95 within 6 ms of p50), so transport work is finished here: nothing left to cut is anywhere near the ~110 ms that typing at 150 ms would need.
25. **Next, per the plan's kill-or-pivot rule: local prediction before any pivot.** The rule says to evaluate scene-level remoting only if typing at 150 ms is unusable *even with a locally drawn cursor*, which hasn't been tried. The candidate is mosh-style predictive echo: the app reports its text caret (foot already speaks `text-input-v3`, whose cursor rectangle gives the position, and the theme record gives font and size), the viewer draws each typed character at the caret at once, and the real frame replaces it a round trip later. Then repeat this test with prediction on and off.

### Blind A/B with predictive echo (2026-11-27)

Same participant, a second session: `CONDITIONS="local 150-1 150-1p 50-1p"`, 16 trials (`p` = predictive echo on). Raw data: `ab-results/20261127-133340-chris.csv`. Predicted shows keystrokes confirmed / mispredicted.

| Task | Condition | Ratings | Usable | Guessed local | Latency p50 | Predicted |
| --- | --- | --- | --- | --- | --- | --- |
| Typing | local | 4, 5 | 2/2 | 1/2 | — | — |
| | 150 ms, 1% loss | 3, 3 | 2/2 | 0/2 | 162 ms | — |
| | **150 ms, 1% loss, predicted** | **5, 5** | **2/2** | **2/2** | 162 ms | 94 / 0 |
| | 50 ms, 1% loss, predicted | 5, 5 | 2/2 | 2/2 | 61 ms | 81 / 0 |
| Scrolling | local | 5, 5 | 2/2 | 2/2 | — | — |
| | 150 ms, 1% loss | 3, 3 | 2/2 | 0/2 | 165 ms | — |
| | 150 ms, 1% loss, predicted | 4, 3 | 2/2 | 0/2 | 164 ms | 0 / 0 |
| | 50 ms, 1% loss, predicted | 4, 4 | 2/2 | 0/2 | 66 ms | 0 / 0 |

26. **With predictive echo, typing at 150 ms was rated 5/5 and taken for local, both times.** Without it, the same condition got 3 and 3 (2 and 3 in the first session). The participant guessed local for every predicted typing trial at 150 and 50 ms, more often than for local foot itself (1 of 2, in both sessions). Every timed keystroke but the first of each trial (or after an Enter) was drawn by prediction: 175 confirmed, none mispredicted. The measured frame latency is unchanged (162 ms); what changed is that the character is on screen at once.
27. **For this participant, the Stage 0 exit criterion is met, with prediction.** Typing at 150 ms (predicted) and scrolling at 150 ms are both judged usable. The kill-or-pivot rule is not triggered: no need for scene-level remoting. Still open: everyone else on the team, and the browser half of "a local terminal and browser".
28. **Prediction stayed out of the way where it can't help.** In the scrolling task (`less`, mostly the mouse wheel) it predicted nothing and mispredicted nothing. Scrolling at 150 ms stays at 3–4: the next candidate is the same idea for scrolling, shifting the current frame locally on each wheel event (the scroll-aware codec already finds the shift) until the real frame arrives.
29. **The real protocol needs the caret.** Prediction works because foot reports its text caret through text-input-v3. Stage 1's app protocol should carry the caret (rectangle and input generation) for every app that has text input, as part of its IME support, and the viewer SDK should offer predictive echo to every viewer.

### Browser in the host, and predictive scrolling (2026-11-27)

30. **Chromium runs in the host, with three fixes.** With `--ozone-platform=wayland --disable-gpu` it renders through shared memory at the session's 1.5× scale. It draws its own window shadow outside its window geometry, which a desktop never shows: the host now crops frames to the xdg window geometry (and offsets pointer positions to match), so a 1280×800 window is a 1920×1200 frame with no border. Browsers scroll by discrete wheel steps, so the host now sends `axis_value120` with each wheel event. A system policy installs the Claude in Chrome extension even into fresh profiles and opens a sign-in window on first run, so the A/B's browser runs with `--disable-extensions`. Typing in a text box measured 10 ms with no delay and 159 ms at 150 ms with 1% loss. Not shown: popups (menus, dropdowns, autocomplete), and the pointer doesn't change shape.
31. **Predictive scrolling is exact for terminals.** Against `less` in foot (`--probe-scroll`, ten notches down then ten up, repeated): 38 of 40 notches confirmed and none mispredicted at 150 ms and at 0 ms (the first two teach the distance); 78 of 80 at a notch every 40 ms with 1% loss; 57 confirmed and 2 mispredicted at one every 15 ms, faster than a real wheel spin.
32. **Chromium's smooth scrolling defeats it, safely.** A wheel notch scrolls the page over many frames, so the first frame that reflects it shows only part of the distance: 0 confirmed, 30 mispredicted, so prediction never switched on and never drew anything wrong. Predicting smooth scrolling would need the app's scroll animation, or accumulating the shift until it settles; neither is worth it in the spike.
33. **First feedback on predictive scrolling: the movement is instant but the content isn't.** Scrolling into view only moves the rows already on screen; what's coming into view doesn't exist at the viewer until the app draws it, so a strip of background shows for a round trip. Remembering rows that scroll off screen fixes scrolling back: against `less` at 150 ms with 1% loss, 4,620 remembered rows came back on screen and every one matched the app's real row exactly. New content needs the app to draw ahead, which became decision 22 in the plan (per-app scroll modes: none, remember, beyond).
34. **Browser typing at 150 ms is as slow as unpredicted terminal typing, and Chromium can report its caret.** With `--enable-wayland-ime --wayland-text-input-version=3` it uses text-input-v3, but sends its cursor rectangle only once the compositor acknowledges its commits with `done` (the host now does). Its caret is a thin bar and web text is proportional, so the terminal predictor can't place characters; predicting it needs the text style at the caret (font, size, colour), now part of decision 21.

### Blind A/B: scrolling and the browser (2026-11-27)

Same participant, third session: `CONDITIONS="local 150-1 150-1p" TASKS="scrolling browser"`, 12 trials, with remembered-row scrolling. Raw data: `ab-results/20261127-142133-chris.csv` (an earlier attempt, `20261127-135606-chris.csv`, stopped after three trials and prompted findings 33 and 34). Latency is the median of trials' p50 (p95).

| Task | Condition | Ratings | Usable | Guessed local | Latency p50 (p95) | Scroll predictions right / wrong |
| --- | --- | --- | --- | --- | --- | --- |
| Scrolling (`less`) | local | 5, 5 | 2/2 | 2/2 | — | — |
| | 150 ms, 1% loss | 4, 5 | 2/2 | 1/2 | 164 ms (171) | — |
| | 150 ms, 1% loss, predicted | 3, 4 | 2/2 | 0/2 | 164 ms (171) | 695 / 61 |
| Browser (Chromium) | local | 5, 5 | 2/2 | 2/2 | — | — |
| | 150 ms, 1% loss | 3, 4 | 2/2 | 0/2 | 164 ms (524) | — |
| | 150 ms, 1% loss, predicted | 3, 3 | 2/2 | 0/2 | 164 ms (499) | nothing predicted |

35. **The browser at 150 ms is usable, so for this participant the whole Stage 0 exit criterion is met:** typing (with predictive echo) and scrolling in the terminal, and the browser, all at 150 ms with 1% loss. Browser typing isn't predicted (finding 34), so its "predicted" condition is effectively a repeat of the plain one.
36. **Predictive scrolling didn't help, and may hurt.** Unpredicted scrolling at 150 ms got 4 and 5 (one trial taken for local); predicted got 3 and 4. Across all three sessions plain scrolling at 150 ms scored 3, 3, 3, 3, 4, 5, and nothing with prediction scored higher. In real use 8% of notches were mispredicted (61 of 756, against none in the scripted probe: real wheels spin in bursts and reach the end of the file), and the strip of background where new content will appear is visible. Two trials per cell is too few to call it worse, but there's no sign it's better: instant movement doesn't seem to matter much when scrolling, unlike typing, while visible artifacts do. Default to no prediction for apps that don't declare a mode, keep remember as opt-in, and look to beyond (app-drawn scroll layers) for a real gain. (Superseded: see finding 40 and the decision below it.)
37. **The browser's latency tail is probably a measurement artifact.** Browser trials had p95 of 400–830 ms against 171 ms for `less`, but scripted keystrokes into the same page measured 166 ms at p95. The latency metric times wheel events too, and a wheel event that changes nothing (scrolling up at the top of the page) is only "answered" by the next frame for any reason, possibly seconds later. Key and scroll latencies should be reported separately, and no-op scrolls excluded. (Done: the viewer now reports `input latency` for keys and `scroll latency` for scrolls whose answering frame scrolled, and the A/B CSV has both.)
38. **Participant feedback: scrolling up felt better than scrolling down, and prediction overscrolled past line 1 then snapped back.** Both follow from remember: scrolling back over seen content is filled from remembered rows, scrolling into new content shows a strip of background, and the viewer didn't know where the document starts. Remember now shifts only as far as there are remembered rows next to the screen: instant over seen content, no prediction into new content, nothing past the start or end. Apps reporting their scroll position and range (now in decision 22) would let viewers stop at the ends even when drawing beyond.

### Blind A/B: clamped scroll prediction (2026-11-27)

Fourth session, scrolling only: `CONDITIONS="local 150-1 150-1p" TASKS=scrolling`, 6 trials. Raw data: `ab-results/20261127-143050-chris.csv`. Scroll latency now counts only scrolls whose answering frame scrolled.

| Condition | Ratings | Usable | Guessed local | Scroll latency p50 (p95) | Predictions right / wrong |
| --- | --- | --- | --- | --- | --- |
| local | 5, 5 | 2/2 | 2/2 | — | — |
| 150 ms, 1% loss | **5, 5** | 2/2 | **2/2** | 165 ms (170) | — |
| 150 ms, 1% loss, predicted (clamped) | 4, 4 | 2/2 | 0/2 | 171 ms (416) | 506 / 17 |

39. **Plain scrolling at 150 ms was taken for local; predicted scrolling never was.** Unpredicted, both trials scored 5 and were guessed local. With clamped prediction (no gaps, no overscroll) both scored 4 and were spotted. Over the last two sessions plain scrolling at 150 ms scored 4, 5, 5, 5 (three of four taken for local) and predicted 3, 4, 4, 4 (none). A likely reason: a steady 160 ms delay is hard to notice when scrolling, but prediction makes response uneven (instant scrolling back, delayed scrolling into new content, an occasional correction), and the unevenness gives it away. Scroll prediction should be off unless an app draws beyond the window. (Superseded: see finding 40 and the decision below it.) (The predicted trials' higher latency p95 comes from faster scrolling, 15 notches a second against 12, not from prediction: the latency is measured before anything is drawn.)
40. **The artifact the participant saw was remembered rows coming back wrong, caused by a fixed prompt line and uneven wheel steps.** They noticed it when scrolling down, back up, then down again over the same section. The viewer's own check agreed: in that trial 968 of 12,012 remembered rows (8%) didn't match the app's real rows when they came back, against none in every scripted probe. The probe scrolled in identical notches (three lines each), so the band of rows leaving the bottom, which includes `less`'s fixed prompt line, always came back exactly where it left. A high-resolution wheel sends smaller, uneven steps; with those the old cache reproduced it (848 rows wrong) and the prompt band reappeared mid-text. The cache now finds the scrolling region from row fingerprints (rows that stay put, like a prompt or status bar, are never remembered or shifted) and forgets everything when a frame's content doesn't follow from the previous frame (a jump such as `G`). With uneven steps, bursts and PageDown jumps: 0 wrong. The probe now uses uneven steps. Uneven steps also confuse the scroll predictor (122 of 209 mispredicted, against 15 of 330 in the participant's trial): the app accumulates partial notches and scrolls only on whole ones, which a per-unit ratio can't model; confirmation keeps it from showing those.

**Decision (2026-11-27): apps that don't declare a scroll mode get remember**, as decision 22 in the plan says, now with the scrolling-region and jump fixes from finding 40. The predicted trials in the last two sessions ran with the prompt-line bug, so they don't settle the question; the next scrolling A/B checks remember against plain scrolling without it.

### Blind A/B: remember after the fix (2026-11-27)

Fifth session, scrolling only, same conditions as the fourth. Raw data: `ab-results/20261127-144903-chris.csv`.

| Condition | Ratings | Usable | Guessed local | Scroll latency p50 (p95) | Predictions right / wrong |
| --- | --- | --- | --- | --- | --- |
| local | 5, 5 | 2/2 | 2/2 | — | — |
| 150 ms, 1% loss | 5, 5 | 2/2 | 2/2 | 164 ms (170) | — |
| 150 ms, 1% loss, remember | 5, 5 | 2/2 | 2/2 | 167 ms (261) | 462 / 11 |

41. **With the region and jump fixes, every trial scored 5 and was taken for local, predicted or not.** The artifact from finding 40 is gone, and remember no longer gives itself away (in the previous two sessions it scored 3, 4, 4, 4 and was always spotted). 2% of notches were mispredicted, and confirmation kept those from showing. At 150 ms, scrolling with 1% loss is indistinguishable from local for this participant either way; remember earns its place by making scrolling back instant, at no visible cost, which supports keeping it as the default.
42. **Start-up gave remote windows away.** A remote window appeared showing the app's start-up size (1280×800) in the corner of its tile with black around it, then filled the tile a round trip later, after the viewer's resize reached the app. A local app never shows that: on Wayland a window appears with its first buffer, drawn at the size the compositor already offered. The viewer now presents nothing until a frame fits the window (within 2 px, for rounding at fractional scales; or after a second, as a fallback), so a remote window appears once, filled, a round trip later than it otherwise would. This relies on the compositor offering the tile size before the window appears, which Hyprland does. It then appeared filled but noticeably later than local windows. That's a real difference and stays visible: the A/B must not hide it, so local apps open as soon as Enter is pressed, with no added delay, and nothing is opened ahead of time. The harness starts the host before the prompt (a real session host is always running) with `spike-host --launch-on-attach`, so the app starts when the viewer attaches, which is when a real remote launch request would arrive; the CSV records how long each remote window took to appear (`appeared_ms`). (Briefly, local windows were delayed to match remote ones, and the remote app was started before the prompt; both were removed as masking real behaviour.)

### Stage 0 gaps: 4K, idle, migration, dragging, popups (2026-11-27)

Measured with the spike to close gaps in Stage 0's checklist (see "Still to investigate" in the plan). Loopback unless stated; scale 1.5.

| Workload | Codec | 1920×1200: fps, encode, decode, host CPU | 3840×2160: fps, encode, decode, host CPU | 4K on the wire |
| --- | --- | --- | --- | --- |
| Scrolling text | zstd | 57, 3.2 ms, 1.4 ms, 25% | 55, 10.6 ms, 5.8 ms, 78% | 3.1 Mbit/s |
| Scrolling text | H.264 | 57, 7.0 ms, 2.4 ms, 31% | 47, 20.7 ms, 8.6 ms, 82% | 2.9 Mbit/s |
| Video | H.264 | 24, 5.3 ms, 1.6 ms, 9% | 24, 21.8 ms, 9.9 ms, 44% | 4.1 Mbit/s |
| Video | zstd | 24, 16.6 ms, 2.2 ms, 44% | 6.9, 121 ms, 18 ms, 97% | 321 Mbit/s |

43. **At 4K bandwidth is fine but encode time and CPU aren't.** Scrolling and video stay at 3–4 Mbit/s, but encode takes 10–22 ms per frame (budget: 4 ms at 1080p) and scrolling uses 80% of a host core. The spike does whole-frame work for every frame: copying the buffer, hashing and XORing every row for zstd, converting colour on the CPU for H.264 (finding 6). The fixes are encoding only damaged regions (apps report damage; a terminal changes a few rows per frame) and converting colour on the GPU from a dmabuf, never touching pixels on the CPU. Budgets need a 4K row.
44. **Idle costs nothing.** An idle 4K window attached to a viewer sends no frames (0 kbit/s besides keepalives) and uses 0% host and viewer CPU; a detached session uses no measurable CPU. GPU load while encoding 4K H.264 barely moves (17% → 19% graphics-engine busy; the encoder is the separate VCN block).
45. **Connection migration works.** Switching the viewer to a new UDP socket mid-session on loopback lost nothing (60 keystrokes, worst 4.5 ms). Through netsim at 150 ms, with the host suddenly seeing a new address (`spike-netsim --rebind-after-secs`, like NAT rebinding or Wi-Fi to mobile), with and without 1% loss: no keystroke lost, one delayed by an extra round trip (305 ms) while the host validated the new path. That meets Stage 2's "no input loss, no reconnect".
46. **Dragging behaves like typing.** Dragging a selection in foot (`--probe-drag`): 7.6 ms p50 (12.5 ms p95) with no delay, and the RTT plus 7.5 ms at 150 ms with 1% loss, with no stalls in 160 moves.
47. **Glass-to-glass is the measured input-to-decode plus drawing and the compositor.** The windowed viewer's CPU conversion costs 0.8 ms per frame at 1920×1200 and 2.8 ms at 4K, then the frame waits for the desktop compositor and scanout (typically half to one and a half refreshes, 8–25 ms at 60 Hz). Confirming the total needs a photodiode or camera, as the plan's hardware lab specifies.
48. **Popups now show.** The host composites popups (menus, dropdowns) into their toplevel's frame, hit-tests the pointer against them, and dismisses them on a click outside; it also applies the positioner's constraints so they stay inside the window. A Chromium dropdown opened from the keyboard appears in place and follows the keyboard. This is a spike shortcut (the real host doesn't composite; viewers place popups), but it lets the A/B judge menus at 150 ms: the browser task now includes a dropdown and a right-click menu.
49. **Desktop apps' accessibility trees are small; their churn isn't.** Over AT-SPI (`scripts/a11y-measure.py`): LibreOffice Writer with a 100 KB document has 2,147 nodes (most of them its menu structure) and 348 KB as JSON; VS Code with a 1,667-line file has 265 nodes and 63 KB (its editor is paginated for screen readers); Nautilus with 2,000 files has 231 nodes (GTK 4 virtualises lists). While typing they emit 30, 152 and 50 accessibility events a second. Browsers are the large case (50–60 K nodes, measured in `docs/design/accessibility-over-network.md`). VS Code needs `ACCESSIBILITY_ENABLED=1` to publish its tree on Linux.

### GPU apps: dmabuf, and zero-copy encoding (2026-11-27)

The host now advertises linux-dmabuf v4 with default feedback naming the render node (linear layout only, for now), so GPU-rendered apps run: mpv `--vo=gpu` and Chromium with GPU rendering both deliver every frame as a dmabuf. Two ways to get those frames to an encoder were measured on the same mpv video, at scale 1 so buffers are the full size:

| Path | Size | fps | Capture per frame | Encode per frame | Host CPU |
| --- | --- | --- | --- | --- | --- |
| CPU reads the dmabuf, then CPU colour conversion (H.264) | 1920×1200 | 23 | 35.6 ms | 8.8 ms | 77% |
| | 3840×2160 | 7.6 | 123 ms | 21.6 ms | 104% |
| **Zero-copy: VA-API maps the dmabuf, GPU converts to NV12, hardware encodes (H.264)** | 1920×1200 | 24 | **0.25 ms** | 8.4 ms (on the GPU) | **2%** |
| | 3840×2160 | 24 | **0.27 ms** | 13.9 ms (on the GPU) | **3%** |
| VA-API download for the lossless codec | 1920×1200 | 24 | 6.1 ms | — | — |
| | 3840×2160 | 7 | 15.6 ms | — | — |

50. **GPU apps need zero-copy encoding, and it works.** Reading a GPU-written buffer with the CPU is slow: dmabufs map uncached, so reads crawl at 100–300 MB/s and 4K video drops to 7.6 fps on a full core. Mapping the dmabuf as a VA-API surface and converting colour with the GPU (`scale_vaapi`, BGRX to NV12) captures in a quarter of a millisecond and takes host CPU from 77–104% to 2–3%, with 4K at full frame rate (`spike-video::GpuPipeline`). The VCN still takes 14 ms to encode a 4K frame, over the proposed 8 ms budget; that's the encoder's own time with `async_depth=1`, and needs measuring on other GPUs before the budget is fixed. FFmpeg's `h264_vaapi` wouldn't take RGB input on this GPU ("No usable encoding profile found"), hence the separate GPU conversion. The host holds each dmabuf until the surface's next commit, since the GPU reads it after capture returns.
51. **For the lossless codec, download through VA-API rather than mapping.** VA-API's copy is 3–8× faster than the CPU reading the buffer (6 ms against 18 ms at 1920×1200; 16 ms against 122 ms at 4K), but still too slow for 4K at 60 fps. Text in GPU apps wants either damage-limited downloads (only the changed rows) or a lossless codec that runs on the GPU. Spike limitations: only linear dmabufs are offered (apps render linear, a little slower; tiled modifiers need the import to declare them), and GPU frames aren't cropped to the window geometry or drawn under popups.

### Blind A/B: menus (2026-11-30)

Same participant, fourth session: `CONDITIONS="local 150-1 150-1p" TASKS=browser`, 6 trials. The browser task now has a dropdown and a right-click menu (finding 48), drawn as pixels by the app with a round trip per open and per highlight. Raw data: `ab-results/20261130-073247-chris.csv`. Latency is the median of trials' p50 (p95); window appeared 921–1,000 ms after start for remote trials.

| Condition | Ratings | Usable | Guessed local | Key latency p50 (p95) | Scroll latency p50 (p95) | Scroll predictions right / wrong |
| --- | --- | --- | --- | --- | --- | --- |
| local | 5, 5 | 2/2 | 2/2 | — | — | — |
| 150 ms, 1% loss | 3, 4 | 2/2 | 0/2 | 166 ms (170) | 387 ms (813) | — |
| 150 ms, 1% loss, predicted | 4, 4 | 2/2 | 0/2 | 166 ms (169) | 344 ms (442) | 6 / 24 |

52. **Pixel menus at 150 ms are usable but give the delay away.** With menus added, remote browser trials still scored 3–4 and every one was identified, as in the session without menus (3, 4, 3, 3). Menus didn't make the browser worse, and nothing hid the delay either. This fits decision 26 (menus as data, drawn by the viewer); the spike can't test that, since it needs toolkit backends. Browser typing is never predicted (finding 34: Chromium reports its caret, but a bar cursor and proportional text fail the predictor's check), so the "predicted" rows only differ in scrolling.
53. **Browser scrolling took two round trips, and the codec missed a quarter of browser scrolls.** Scroll latency was 344–387 ms p50 against 165 ms for `less`. The scroll detector accepted a shift only if more rows voted for it than stayed in place. Only rows unique in the previous frame vote, but "stayed in place" counted every blank row, and line-spaced web text is mostly blank rows: a correct 42-row shift with 287 votes lost to 296 unchanged rows, and the frame went out as a near-full delta (75–220 KB). The detector now compares the shift and staying in place over every row. Chromium's scrolling stream with no added delay dropped from 34 to 18 Mbit/s; `less` is unchanged (157 ms p50 at 150 ms). A unit test covers line-spaced text.
54. **Browser scroll latency came mostly from the viewer, at the participant's real window size.** Probes at 1280×800 didn't reproduce the A/B (median 165 ms against 344–387 ms). The A/B mirrors the desktop: tiled windows of 2536×1390 at scale 1.5, i.e. 3804×2085 pixels, 7.7× as many. There each Chromium scroll frame is 100–450 KB. The viewer's one decode task did whole-frame work for every frame in turn: decoding (5–9 ms), then in the probe a remembered-rows check (8–28 ms). In the windowed viewer it was a 31 MB copy to the UI thread, which then ran the row cache on every frame, even without prediction (remember is the default mode). During a scroll burst it fell behind. Packets reached the viewer in the one-way delay (76 ms), then queued 100–260 ms before the decode task took them (`scripts/scroll-stages.py` splits a scroll's latency by stage).

    Now decoded frames wait for their consumer (the UI, or the probe's check on a thread of its own) in a newest-only slot, as the host's frame slot does for the encoder. A consumer that falls behind skips frames, and their scrolls are added together. The row cache runs only when predicting. Results at 150 ms, scale 1.5, 3804×2085: Chromium's median went from 290–355 to 201–208 ms, the RTT plus the 42–57 ms the host takes at this size with no delay; viewer queueing is now 0. `less` went from 411–552 to 229–265 ms with 1% loss, and from 490 to 193 ms without. At 1280×800 nothing changed (156 ms median; stall counts within run-to-run noise over seven paired runs).
55. **The remaining stalls are the congestion window ramping at the start of a burst.** In the first ~1.5 s of a fast scroll after a quiet spell, unacknowledged frames fill a window that's still growing (0.5–1.2 MB). Frame-ack backpressure then holds the next frame, and the app waits up to 120 ms for its frame callback. Cubic, quinn's BBRv1 and BBRv3 all show it. Path memory (finding 16) covers returning viewers; a new session's first large burst still ramps.
56. **quinn's BBRv3 rewrite (upstream PR #2481) didn't help, and slows startup.** Ported in an hour (0-RTT acceptance moved from a future returned by `into_0rtt` to `Connection::authenticated` plus a write that fails with `ZeroRttRejected`). Mixed results:
    - Chromium scrolling from session start: p95 from 370–470 to 240–280 ms.
    - `less` from session start: from 1 to 32 stalls (p95 183 → 520 ms). BBRv3 starts from a 13 KB window; quinn's BBRv1 starts from 240 KB.
    - After a 15 s quiet spell: Chromium had 15–24 stalls, against 2–4 on BBRv1.
    - At 4K, with the viewer fixed, Cubic and BBRv1 perform the same.

    The spike stays on quinn 0.11 (see `docs/upstream.md`).
57. **Open: remember mode is inconsistent for Chromium at 4K.** The probe's check found 21% of remembered rows differing from the real content before this change, and 36% after (adding up skipped frames' scrolls may contribute). Predicted browser trials may show wrong rows. Netsim was also ruled out as a source of delay: `NETSIM_LAG=1` reports each direction's worst lateness once a second, at most 4 ms at 8,000 packets a second.
58. **The host's own work at 4K was ~23 ms, not 42–57 ms.** Timing each stage on the participant's window size (Chromium at 3804×2085, 150 ms, logged per frame at trace level) put the median at 4.9 ms capture, 4.1 ms copying the frame to composite popups, 3.6 ms row hashing, 4.4 ms XOR and 5.7 ms zstd. The rest of finding 54's 42–57 ms was Chromium redrawing (13–19 ms after the input arrives) and frames waiting for room in the congestion window.
59. **Shifting the whole window turned the browser's toolbar into residual.** A 27-row scroll changed 244 rows: the toolbar (rows 0–130, full width), shifted along with the page, XORed against page content; plus the scrollbar's ends and thumb, and the new text. Frames now carry scroll zones (static rows stay put) and only the rows that differ from their reference, and rows a scroll uncovers are sent as they are rather than XORed with the old content at that position. Results, 4K Chromium at 150 ms:
    - Scrolls under 60 rows: 58 KB → 10 KB per frame. Longer scrolls are mostly new text (130–250 KB) and barely changed.
    - Host encode (hash, detect, XOR, zstd): ~18 ms → ~3 ms median; a frame now leaves 7–8 ms after the app commits it, down from 33 ms.
    - A unit test covers a static toolbar over a scrolling page, and a seeded test round-trips 300 random scrolls of parts of the frame, edits and replacements.
60. **The burst stalls were BBR entering ProbeRTT at the start of each burst (a quinn bug).** Tracing the congestion window showed it falling from 375–495 KB to 18 KB, with no loss, at the first frame of a scroll after a quiet spell, and staying there for 200 ms plus a round trip. quinn's BBR probes the minimum RTT when 10 s have passed since its last probe and the sender isn't app-limited, which for interactive traffic first happens at the start of a burst; it also does it at a connection's first large frame. Linux BBR skips ProbeRTT when restarting from idle (the queue drained while idle, so the first RTT sample is the minimum). The spike carries that fix in `patches/quinn-proto` (quinn's own 312 tests pass). Results against the last commit (4K Chromium at 150 ms unless noted):

    | Path | Before: p50 / p95 / stalls | After |
    |---|---|---|
    | 150 ms | 201–232 / 325–452 ms / 25–47 | 182–188 / 211–235 ms / 0–9 |
    | 150 ms, 1% loss (6 runs each, medians) | 400 / 634 ms | 295 / 484 ms |
    | `less` at 1280×800, 150 ms | 156 / 178–184 ms / 2–3 | 155 / 161 ms / 0 |
    | `less` at 1280×800, 150 ms, 1% loss | 157 / 188–334 ms / 3–41 | 155 / 162–166 ms / 0 |

    Tried and dropped: judging app-limited per packet at send time (quinn uses the connection's state when the ACK arrives). It barely changed Cubic and made BBR's tail under 1% loss worse (p95 median 634 → 1032 ms): BBR then leaves startup on its first round in loss recovery, and the recovery window applies. Earlier "window collapses with no loss" (830 KB → 47 KB, `docs/upstream.md`) were probably the same ProbeRTT entry.
61. **Damage-limited capture puts typing inside the Stage 1 encode budget at 4K.** Typing into Chromium at 3804×2085: host work per keystroke fell from 6.2 ms (2.4 ms capture, 2.4 ms composite copy, 1.5 ms encode) to 0.34 ms, copying 3 of 131 bands; latency went from 162.6 to 155.9 ms median at 150 ms. Scrolling gains less, because Chromium damages its whole viewport (123 of 131 bands copied); compositing is now free. The host also stopped leaking damage: Smithay accumulates each surface's damage until the compositor clears it, and the spike never did.
62. **quinn's BBR is wrong for bandwidth-limited links, and the ProbeRTT fix made that worse** (worked around in finding 63). On a 50 Mbit/s bottleneck (bandwidth-delay product 937 KB at 150 ms), 4K browser scrolling at the probe's pace took 408–863 ms median before the fix and 1.4–1.9 s after; Cubic took 272–296 ms. Two quinn bugs meet here. BBR's startup window grows by every acknowledged byte, because its check compares a gain (~2.9) against a byte count, and a mostly app-limited sender never leaves startup; the window reached 16 MB, frames overflowed the 50 ms bottleneck queue and went out again on the stream. Before the fix, ProbeRTT at each burst start cut that window back by accident. Bounding the startup window properly (closed upstream PR #2798: the corrected check, and app-limited bandwidth samples counted when they raise the estimate) made every path worse instead (150 ms without loss: 403–457 ms median), because quinn's per-ACK bandwidth samples underestimate a bursty sender. At 20 Mbit/s the probe's 4K scrolling (~26 Mbit/s) overloads both builds. Under 1% loss, BBR's recovery window starts from what was in flight when the loss was detected, so a 381 KB frame can wait behind a 268 KB window. The A/B's conditions have no rate limit, where the fix helps; bandwidth-limited paths need real work: a delivery-rate estimate per frame train (our frame acks carry the timestamps), then either fixing quinn's BBR or a rate-based frame-train controller (Stage 1).
63. **Frame trains measure the path, and a delivery-rate cap fixes bandwidth-limited links.** The viewer reports how each frame's datagrams arrived (count, bytes after the first, spread); a frame leaves faster than a bottleneck drains, so its spread gives the bottleneck's rate, as in Google's SQP and Tencent's Pudica. A train only counts as a measurement if it arrived below 80% of the rate it was sent at (the slower of quinn's pacer, 1.25 × window / RTT, and ours): otherwise it measured the sender, and can only raise an estimate. The estimate is the fastest of the last 8 trains of 16 or more datagrams. With one, the host keeps bytes in flight under 1.25 × rate × min RTT as well as under quinn's window, and paces each frame's datagrams at 1.5 × the rate, so a big frame doesn't overflow a shallow bottleneck queue and a faster path still shows up as faster trains. Without one (a path faster than the sender), nothing changes. Results, 4K Chromium at 150 ms, two runs each:

    | Path | Last commit | ProbeRTT fix only | With the rate cap | Cubic (stock) |
    |---|---|---|---|---|
    | No limit | 215–232 / 327–347 ms | 182–188 / 211–235 ms | 183–197 / 209–231 ms | 193–197 / 249–262 ms |
    | 1% loss | 352–525 / 503–776 ms (6 runs) | 243–454 / 338–638 ms (6 runs) | 268–354 / 344–746 ms | — |
    | 50 Mbit/s | 408–863 / 666–1277 ms | 1410–1878 / 1638–1914 ms | 342–350 / 478–615 ms | 272–296 / 669–699 ms |
    | 20 Mbit/s | 764–1136 ms median (stock quinn, new codec) | — | 692–1008 ms median | — |

    (p50 / p95.) On 50 Mbit/s the estimate came out at 6.4 MB/s against the link's 6.25, and the stream used 37–38 Mbit/s at its busiest (Cubic 40); caps of 1.5× and 2× the BDP did worse (415–527 ms median), since more queued at the bottleneck. At 20 Mbit/s the estimate was exact, but the probe's 4K scrolling sends 150–400 KB frames faster than 2.5 MB/s can carry them (a 400 KB frame alone takes 160 ms), so the browser falls behind: that needs the lossy codec with rate control (next step 1), not the transport. `less` at 1280×800 is unchanged (155 ms, no stalls; 158 ms at 20 Mbit/s). quinn's own BBR bugs (unbounded startup window, recovery window) remain, and are still worth fixing upstream; the cap only keeps them from filling the bottleneck.

64. **Lossy mode for slow paths: H.264 laid out as a ring, sized per frame, chosen from late frames.** At 20 Mbit/s the probe's 4K scrolling makes ~26 Mbit/s of lossless deltas: every new row costs ~420 bytes however the frames are cut. Five things made a lossy mode work (`proto/src/lossy.rs`):
    - *A ring layout instead of motion search.* This machine's VCN finds motion only within about 32 rows: a 4K page scrolled by 32 rows costs a 9.5 KB P-frame, by 48 rows 280 KB, nearly a keyframe (`video/examples/scroll_step`), and the probe's frames scroll 100–750 rows. Laying the scrolling region out as a ring, so content rows keep their place in the picture, turns a scroll into rows replaced in place: 300 new rows cost 44 KB at QP 22 (148 bytes a row, `examples/ring_probe`), against ~126 KB lossless and 260 KB for plain H.264. The ring has to span the whole scrolled page: blank rows and rows where the scrollbar thumb moved fall in static zones inside it, and following only the largest zone kept moving the ring and costing keyframe-sized frames. It takes a new region only at keyframes.
    - *Per-frame QP through ROI.* Mesa's VCN honours a whole-frame region of interest per frame in CQP mode (offset +30: 2 KB, −20: 255 KB, no keyframe), so rate control is ours: predict the frame from bytes per changed pixel, pick the offset that makes it cross the path in ~16 ms. The offset must fall slowly: dropping from +20 to 0 with nothing changed made a 231 KB frame, as the encoder re-coded every coarse block.
    - *Choosing lossy from late frames, not the estimate alone.* On the path with no limit the train estimate came out at 5 MB/s once (then 18, then 59) and the window went lossy, at 514–665 ms a scroll. Two causes: trains counted FEC repair symbols, which go out 4 ms after the sources on purpose (fixed: sources only), and receive-side spreading on a loaded machine (a median-gap estimator failed because packets arrive in batches). So lossy needs the last three frames to have been acknowledged more than 100 ms late as well.
    - *A high threshold.* A lossy 4K frame costs ~19 ms to encode (ring 4 ms, colour conversion 3.5 ms with 4 swscale threads, was 12; upload 2; VCN 7; motion tracking 2) and ~20 ms to decode in software, against ~5 and ~4 lossless, and the viewer's decoder tops out near 50 frames a second. At a 33 ms threshold the 50 Mbit/s path went lossy and got worse (436 ms against 342–350), and so did 1% loss (454 ms); at 100 ms both stay lossless.
    - *Pacing stream frames.* With FEC paused (measured loss over 5%), every frame goes on the stream, and quinn sends stream data at its own pacing, many times a bandwidth-limited path's rate while its BBR window is oversized (finding 62). Lossless frames and refreshes of 300–450 KB overflowed the 50 ms queue, the stream stalled a round trip on each loss, and latency jumped 250 ms at a time. Stream frames now go out in 16 KB chunks paced at the measured rate. This helps the lossless codec as much: zstd alone at 20 Mbit/s went from 692–1008 to ~400 ms median.

    4K Chromium at 150 ms (`--resize 3804x2085 --scale 1.5`, the probe scrolling every 30 ms), median / p95, two runs each; "last commit" is d983209, "zstd" this build forced lossless:

    | Path | Last commit | zstd | auto | auto went lossy |
    |---|---|---|---|---|
    | No limit | 180–182 / 204–213 ms | 180–183 / 204–214 ms | 178–180 / 204–208 ms | never |
    | 1% loss | 263–290 / 345–351 ms | 242–320 / 348–362 ms (4 runs) | 258–336 / 360–481 ms (4 runs) | never |
    | 50 Mbit/s | 371–481 / 599–674 ms | 245–250 / 306–478 ms | 243–253 / 382–468 ms | never |
    | 20 Mbit/s | 581–666 / 854–974 ms | 417–455 / 593–665 ms | 312–348 / 549–623 ms | every run |
    | 10 Mbit/s | 965–1452 / 1833–2144 ms | 604–668 / 1146–1158 ms | 267–291 / 374–474 ms | every run |

    Stream pacing alone accounts for the zstd column's gains. In steady lossy state at 20 Mbit/s a frame takes ~100 ms from send to decode (75 ms one way, 20 ms decode) and scrolls answer in 240–300 ms; the p95 is the first burst, sent before any rate is measured, which loses packets and takes about a second to drain. `less` at 1280×800 is unchanged (155–159 ms, no stalls, clean, 1% loss and 20 Mbit/s) and never goes lossy. While lossy at 10 Mbit/s (QP up to 42), old text ghosts faintly in near-blank areas until the refresh. At 1% loss auto never switched, yet three of its four runs had a higher p95 than zstd's; the logs show no difference (same resends), so that's unexplained and worth rerunning.

65. **The lossless refresh goes out in bands, so a scroll never waits behind it.** Sent as one frame, a 4K refresh was 340–600 KB: ~360 ms on a 10 Mbit/s path, during which the next scroll queued behind it. Now each band is sized to cross the path in ~16 ms, and the next band waits until the pacer has emptied, so a new frame waits for one band at most. The new frame goes lossy, and the refresh starts over once the window is still again. Two details matter for size. The first band's frame moves the lossless frame's scroll zones as well, so later bands (which would otherwise see a refresh mostly done and detect no scroll) code only rows the viewer lacks. And bands are deltas, never keyframes, because the viewer shows only the band's rows. Cutting the refresh into 10–23 bands costs 6–11% more bytes than one frame (371 KB whole against 411 KB in bands, 340 against 360, 545 against 585, 382 against 404), from separate zstd frames and band edges.

    Measured with the scroll probe pausing 400 ms after each PageDown (`--probe-scroll-pause-ms 400`), 4K Chromium at 150 ms, 10 Mbit/s, two runs each. The single-frame refresh held a whole burst of scrolls back: up to 660–710 ms, against ~225 ms for scrolls that didn't meet a refresh. In bands, refreshes were cut short after one to three bands, and the slowest scroll after a pause was 273–277 ms. The run's p95 went from 547–585 to 312–327 ms and its stalls from 43–64 to 19–28; the median was unchanged (253–281 ms). At 20 Mbit/s refreshes were too rare in these runs to compare (p95 475–597 against 483–531 ms). With the usual probe (continuous scrolling, so a window is rarely still long enough to refresh), 10 Mbit/s is unchanged within its run-to-run noise: four runs each, 266–469 / 380–1018 ms before and 273–342 / 545–827 ms after (median / p95).

## Known limitations (deliberate for a spike)

- **Linear dmabufs only.** GPU apps render linear buffers (tiled modifiers aren't offered), and GPU frames aren't cropped to the window geometry or drawn under popups.
- `wp_viewporter` is advertised (mpv needs it), but capture ignores viewports and sends the buffer as drawn.
- H.264 is 4:2:0, with colour conversion on the CPU for shared-memory apps, software decoding on the viewer (~20 ms per 4K frame), and a new encoder on every resize. Lossy mode's rate control assumes the driver honours per-frame ROI (Mesa's VCN does; others ignore it and stay at the configured QP). The first burst after attach goes out before any rate is measured, so a slow path loses packets and takes about a second to settle (the p95 in finding 64). Scroll detection is vertical only, with one moving zone per frame (no horizontal scrolling, no two panes scrolling at once). Row hashes are trusted without comparing pixels, and capture trusts the app's damage.
- Acks, NACKs and `Received` reports travel on one reliable feedback stream, so a lost feedback packet delays them by a retransmission.
- FEC assumes independent loss when sizing repairs. Repair symbols are only spread 4 ms after the sources, so longer bursts need a NACK round trip.
- **Popups are composited into their parent's frame** and kept inside it (finding 48); subsurfaces aren't shown.
- One viewer at a time; a new viewer replaces the old one.
- Raw evdev key codes, Linux viewers only. Stage 1 uses W3C key codes.
- No clipboard, cursor shapes, IME or scaling beyond 1:1.
- Security is only a per-run self-signed certificate that the viewer pins. There's no device authentication. The host serves a 0-RTT Hello before the handshake finishes; with device auth, that's only safe because a resumed session carries the earlier authentication.
- Path memory is keyed by IP address and trusted without checking that the path still matches.

## Next steps

1. Lossy mode follow-ups (findings 64–65): colour conversion on the GPU for shared-memory frames and hardware decode on the viewer (each ~20 ms at 4K now), an initial rate estimate for the first burst, and lossy for video-like content on fast paths.
2. Congestion control for bursty frames (findings 60–63): the frame-train rate cap keeps quinn's BBR from overfilling a bottleneck, but BBR's own startup and recovery windows are still wrong for a sender that idles between frames, and 1% random loss still costs 100–200 ms at the median at 4K. Next: feed the train estimate into quinn's BBR (startup bound, recovery window) and propose it upstream, or replace window-based control with a rate-based frame-train controller (Stage 1).
3. Burst-aware FEC: spread or interleave repair symbols when measured loss is bursty (finding 11).
4. quinn: stream/datagram scheduling (finding 14), BBR with shallow buffers and app-limited senders (findings 12 and 18), and careful resume in the congestion controller (finding 16), measured and taken upstream.
5. Persist TLS session tickets (and the host's ticket keys) across viewer and host restarts, so a newly started viewer also gets 0-RTT. rustls keeps them in memory only.
6. Blind A/B sessions with the windowed viewer.
