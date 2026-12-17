# Lossy mode, Stage 1

2026-12-01. The spike's lossy mode (findings 64 and 65), ported into the Stage 1 structure: what it is, what it measured, and what the port found.

## Shape

- **Codec choice per window and viewer** (`pw-encode`, pure). Windows are lossless by default. The `auto` mode (the host default; `--codec zstd|h264` forces either) works like this:
  - **Going lossy.** A frame goes lossy only when frames are arriving late (the last three each acknowledged more than 100 ms after a round trip) and its lossless encoding can't cross the path within 100 ms at the measured rate, counting what's queued. Then it goes out as an H.264 IDR picture, and the window stays lossy.
  - **The refresh.** Once the window has been still for 250 ms, its last picture goes again losslessly, in bands of rows sized to cross the path in 16 ms each, one every 16 ms, at most four unacknowledged. A new frame meanwhile goes lossy and restarts the refresh.
  - **Coming back early.** A lossy window whose frames are on time again goes back to lossless as soon as a lossless frame fits the measured rate, without waiting to be still.
- **Lossy pictures** (`pw-frame::video`).
  - **The ring.** A scrolling region is laid out as a ring, so a scroll replaces rows in place at zero motion instead of moving them past the hardware encoder's short motion search.
  - **Quality per frame.** The quantiser is raised per frame (up to +20) so a frame crosses the path in ~16 ms, and lowered by at most one a frame.
  - **Ports.** The codec is a port (`VideoEncoder`, `VideoDecoder`, `VideoCodec`); `FakeVideo` is a lossy stand-in for tests.
- **Protocol.** `LossyFrame` (an access unit, its IDR flag and the ring) and `RefreshBand` (a lossless delta against the picture the viewer kept, and which rows of it to show) join `Keyframe` and `Delta`.
- **Only to viewers that decode it** (VP draft 40, 2026-12-12). A viewer's Hello says whether it decodes lossy frames (`lossy_frames`; the SDK sets it from its video codec, so one built with `NoVideo`, such as the web viewer until WebCodecs, says no). The session codes that viewer's windows losslessly whatever the mode. Before this, a slow path sent H.264 to any viewer, and one without a decoder failed on it and stopped.
- **Viewer** (SDK core). While a window is lossy, the viewer keeps its last lossless picture. Bands patch that picture and show their rows over the lossy one; the band that reaches the last row ends the refresh, leaving the exact picture. Lossy frames decode through the port, then rotate out of the ring.
- **Adapter** (`adapters/codec-ffmpeg`, the system's FFmpeg).
  - **Encoding:** VA-API H.264 at constant QP, with the per-frame offset as a whole-frame region of interest.
  - **Decoding:** VA-API through libavcodec's hwaccel, falling back to libavcodec's software decoder.
  - **Colours:** swscale converts BGRX with BT.601's matrix at limited range, and the encoder says so in the stream's VUI (with sRGB's primaries and transfer). Before it did (2026-12-12), FFmpeg's decoder guessed BT.601 and matched, but browsers guess BT.709 and showed every colour shifted (R 96, G 20 came back 102, 27): 26 dB against 47 dB after.
- **Decoders that answer later** (2026-12-12; the browser's WebCodecs). A decoder may answer `Decoded::Later`; the SDK then keeps the window's picture, holds that frame and those behind it (`ViewerLimits::frames_waiting`, past which is an error), acknowledges none of them, and goes on when the picture comes (`Viewer::video_decoded`, `UiEvent::VideoDecoded` through the shell). A picture for a window gone or reattached is dropped.
  - **Safety:** it allows `unsafe`, for FFmpeg's C API.
- **Adapter on Windows** (`adapters/codec-mf`, 2026-12-17): decoding only, by Media Foundation's H.264 decoder in low-latency mode, its NV12 converted by the same BT.601 limited-range matrix; `unsafe` allowed for COM. See `docs/design/windows-viewer.md`.
- **Session.**
  - **Time.** It takes the time with each event (`handle_at`) and asks its shell to wake it when a band is due (`Effect::WakeAt`).
  - **Path state.** It keeps each viewer's path state from the transport (`Event::ViewerPath`: rate, queued bytes, late).
- **Transport.**
  - **Lateness and queued bytes:** the sender reports frames arriving late and the bytes queued beyond rate × min RTT.
  - **Pacing:** stream frames are paced at the measured rate in 16 KB pieces.
  - **Stream trains:** stream frames give train measurements too.
  - **A rate for small frames:** the acknowledgement rate while frames are late (see findings).

## Measurements

The method is the transport note's: typing into foot while it scrolls about 60 lines a second (through the Wayland bridge), 60 keypresses 250 ms apart, through spike-netsim with a 50 ms drop-tail queue on the limited links. Times are keypress to a decoded picture reflecting it, p50 / p95.

| Link | Lossless (`--codec zstd`) | `auto` | `auto` went lossy |
|---|---|---|---|
| 50 ms, 2 Mbit/s | 511 / 678 ms, 5.8 fps (442–604 ms p50 across runs) | 340 / 426 ms, 8.7 fps | 161 of 182 frames |
| 50 ms, 3 Mbit/s | 323 / 402 ms, 9.5 fps | 117 / 172 ms, 36.6 fps | 748 of 766 frames |
| 50 ms, 5 Mbit/s | 58 / 66 ms, 58 fps | 57.5 / 64.1 ms, 57.6 fps | 1 frame (the first burst), then lossless |
| 150 ms, no limit | 153 / 155 ms | 153 / 155 ms | never |
| 150 ms, 1% loss | 154 / 156 ms | 153 / 182 ms | never |
| 50 ms, 3 Mbit/s, scrolling in 2 s bursts | — | 57 / 397 ms | once; refreshed in 10 bands, then lossless |

- **The ring** (`cargo run -p pw-testkit --example lossy_scroll -- <rows>`): synthetic text scrolling 96 rows a frame costs 89 KB a frame laid out as a ring, against 478 KB plain (the encoder's motion search gives up). At 16 rows, within its search, the two match. Real text is far smaller than this noisy test pattern.
- **Tests and contracts.**
  - **Encoder tests:** auto's switch, the banded refresh, a new frame restarting it, and the return to lossless.
  - **SDK test:** host encoder against viewer core, lossless then lossy then bands, ending with the exact picture.
  - **Video codec contract:** fake and FFmpeg, even and odd sizes, IDR and predicted pictures, picture quality, an unchanged picture tiny, a raised QP smaller.
  - **Transport tests:** lateness, queued bytes and stream pacing.
  - **Real decoding:** the probe decoded every lossy frame through the SDK on VA-API.

## Findings

1. **Lossy needs a rate, and small frames don't make trains.**
   - **The obstacle.** The spike measured the rate from frame trains (16 or more datagrams), which 4K frames always make. A terminal's frames are 5 KB. The first keyframe's train overflowed the 2 Mbit/s queue and needed a resend, and congestion loss then paused FEC, so nothing ever measured the path and `auto` never switched.
   - **Two fixes.** Stream frames now report trains too, since the bottleneck spreads stream data the same way. While frames are late the bottleneck has a queue, so the acknowledgement rate over at least 250 ms is its service rate; that serves the codec choice, the frame sizing and, kept for 10 s, the in-flight cap.
   - **Effect.** At 3 Mbit/s the cap alone took the tail from 711 to 186 ms.
2. **Train samples must expire.** One early low sample (150 KB/s on a 250 KB/s link), never renewed because lossy frames are too small to make trains, capped bytes in flight at about 11 KB for good. Samples now count for 10 s.
3. **A window shouldn't stay lossy because of a transient.**
   - **The trap.** A session's first burst on a 5 Mbit/s link made frames late, the window went lossy, and continuous scrolling never let it be still for the refresh: 95 / 131 ms against 58 / 66 lossless.
   - **The fix.** A lossy window whose frames are on time tries lossless (a millisecond or two of zstd) and goes back when that fits the measured rate. It's judged on the rate, not lateness alone, so 3 Mbit/s, where only lossy fits, doesn't flap.
4. **2 Mbit/s is too narrow even lossy for this workload.** Sixty lines a second is about 2.5 screens of new text a second. Lossy frames came out at 20–24 KB even at QP 42 (+20), so frames go about one per round trip (~9 fps): 340 ms against 442–604 lossless. Higher QP offsets or 4:4:4-aware text coding would trade more quality.
5. **The video contract found an odd-size bug in the ported encoder.** The colour converter scaled 321×201 to 322×202 instead of padding: 9.5 dB. Odd pictures are now padded by repeating the last column and row.
6. **Picture buffers.**
   - **When a window goes lossy,** the viewer copies its lossless picture once.
   - **Refresh bands** reuse everything: the plan, the row hashes, and band buffers from the encoder's pool. The pool keeps a picture's worth of buffers until the window has gone 10 s without a refresh. Each band's message owns two small lists.
   - **Steady lossy frames** allocate nothing beyond FFmpeg's own packet handling.

## Still to come

- **GPU colour conversion** for shared-memory frames, so the CPU's BGRX→NV12 conversion goes.
- **GPU frames.** GPU apps' dmabufs encode with zero copies in the spike; the bridge doesn't offer linux-dmabuf yet.
- **An initial rate** for the first burst after attach (spike next step 1), from path memory.
- **Lossy for video-like content on fast paths:** a window whose frames are photographic costs more lossless than lossy even when the path is fast.
- **Viewer cost.** The viewer converts NV12 to BGRX on the CPU after downloading the surface; presenting NV12 directly (wgpu) would save that.
- **A blind check** of lossy text quality and refresh ghosting at 2–3 Mbit/s.
