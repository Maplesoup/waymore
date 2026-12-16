# Transport, Stage 1

2026-12-01. The spike's transport work, ported into the Stage 1 structure: what it is, what it measured, and what it found.

## Shape

- **Congestion control.** BBR, with the spike's patched quinn-proto (now our fork, docs/upstream.md): it skips ProbeRTT when restarting from idle. Under random loss quinn's default NewReno shrank towards its minimum window and starved audio datagrams; with BBR, audio packets at 2% loss and 150 ms arrive at most 77 ms after their timestamp (168 ms before) with no restarts. UDP sockets ask for 4 MB buffers.
- **Input fast path.** Input goes on the control stream and also as a datagram (`ViewerDatagram`), and while the connection has lost a packet within the last 30 s, again at 8 and 24 ms (`pw_transport::RepeatPolicy`; always, before 2026-12-16, which put typing past the non-visual viewer's budget: docs/design/non-visual-viewer.md). The loss is either end's: the host tells viewers the packets it loses sending to them (`PathLoss`, VP draft 43, when they rise and at most once a second: `pw_transport::LossTeller`), since browsers can't see their own, and viewers add it to theirs. The host's focus-move datagrams are copied the same way. The session's reorder buffer applies each event once. The host forwards datagram input only after the viewer's Hello, which datagrams can overtake.
- **Frames as datagrams** (`modules/transport`, pure and sans-IO; schema `FrameSymbol`, `TransportFeedback`).
  - **Sending.** Frames up to 256 KB are cut into k source symbols plus r repair symbols, Reed-Solomon (Leopard, GF(2^16)). r is sized so that, at the measured loss, a frame needs a resend at most once in 1,000 (keyframes once in 10,000). Repairs follow their sources by 4 ms.
  - **Rebuilding.** The viewer rebuilds frames, delivers each once and in order whichever way it came, and reports frames waiting behind an earlier one, so the host doesn't resend them.
  - **Resends.** The viewer NACKs a frame that later symbols prove lost, or that has had no new symbol for 50 ms; the host resends it on the window's stream. A frame nothing acknowledges is resent after two round trips.
  - **Congestion.** Above 5% loss the path is congested, not lossy: frames go back to the stream until loss falls below 2% (spike finding 12).
  - **The erasure code** is a port, `ErasureCoder`, implemented by `adapters/fec-rs` (reed-solomon-simd, encoder and decoder reused across frames). `XorParity` is a test coder that recovers one lost symbol.
  - **Wiring.** The QUIC adapter drives the sender (host) and the receiver (viewer).
- **Rate control.**
  - **The session's flow gate.** The session encodes a viewer's frames only while the transport's flow to it is open (`Event::ViewerFlow`): bytes in flight under the congestion window and under 1.25 times the delivery rate measured from frame trains times the minimum RTT. Datagrams are paced at 1.5 times that rate.
  - **When trains form.** Only frames of 16 or more datagrams make a train (a 4K browser, video, lossy mode). Smaller frames leave the cap to the congestion window, as in the spike.
  - **The per-window limit.** It went from 3 unacknowledged frames to 16 and now only bounds memory: 3 capped frame rate at 3 / RTT, which is 20 fps at 150 ms.
- **Reattach.**
  - **0-RTT.** A reused `Client` keeps TLS session tickets, so a reconnect sends its Hello as 0-RTT data. The host serves before the handshake completes (0.5-RTT).
  - **Path memory.** The host remembers each address's RTT, congestion window and loss. A resumed connection starts from that RTT (at least 20 ms), half that window (240 KB to 4 MB) and that loss (spike finding 16).
  - **The first picture.** It is the stale picture. A following delta that changes most rows goes as a keyframe if that's smaller (already in `pw-encode`).

## Measurements

The probe runs on the host's machine, through spike-netsim. Host switches `--fec on|off` and `--rate-control on|off` are for comparisons.

**Typing, with sound (the `click` app):** 80–100 keypresses 300 ms apart. "Picture" is keypress to a decoded picture reflecting it; "sound" is keypress to the click heard through the playout.

| Path | Error correction | Picture p50 / p95 / p99 | Stalls | Sound p99 |
|---|---|---|---|---|
| 150 ms, 1% loss | off | 153.0 / 156.9 / 326.2 ms | 4 | 186.8 ms |
| 150 ms, 1% loss | on | 153.0 / 153.9 / 158.4 ms | 0 | 190.2 ms |
| 150 ms, 2% loss | off | 153.0 / 154.0 / 326.0 ms | 2 | 187.4 ms |
| 150 ms, 2% loss | on | 153.0 / 154.1 / 155.2 ms | 0 | 186.0 ms |
| 150 ms, 5% loss in bursts of 3 | off | 153.0 / 325.7 / 445.4 ms | 5 | 482.3 ms |
| 150 ms, 5% loss in bursts of 3 | on | 153.0 / 307.5 / 509.8 ms | 7 | 227.9 ms |

**Typing while foot scrolls about 60 lines a second** (through the Wayland bridge; lossless, about 2.7 Mbit/s at 60 fps): 60 keypresses 250 ms apart.

| Path | Error correction | p50 / p95 / p99 | Stalls | Frames |
|---|---|---|---|---|
| Loopback | on | 3.3 / 5.2 / 5.4 ms | 0 | 59.6 fps |
| 150 ms | on | 153.4 / 155.3 / 155.7 ms | 0 | 59.0 fps |
| 150 ms, 1% loss | off | 188.9 / 323.9 / 360.4 ms | 21 | 53.4 fps |
| 150 ms, 1% loss | on | 153.5 / 155.8 / 161.4 ms | 1 | 57.9 fps |
| 150 ms, 10 Mbit/s | on | 154.1 / 158.5 / 159.8 ms | 0 | 59.1 fps |
| 50 ms, 5 Mbit/s | on | 57.9 / 65.7 / 65.9 ms | 0 | 57.7 fps |
| 50 ms, 3 Mbit/s (89% load) | on | 177.7 / 432.8 / 607.7 ms | 25 | 46.9 fps |
| 50 ms, 2 Mbit/s (over capacity) | on | 1.7 / 2.6 / 2.6 s | 28 | 10.8 fps |

The bandwidth-limited links had a 50 ms drop-tail queue. Before the per-window limit was raised, the 150 ms / 1% row gave 232 ms p50 at 18.5 fps.

**Reattach to a foot window** (static text, a 24 KB keyframe): connect to first decoded picture, 9 attaches each, p50 (max).

| Path | Cold (new client) | Warm (0-RTT, path memory) |
|---|---|---|
| Loopback | 8.7 (10.2) ms | 6.3 (7.4) ms |
| 50 ms | 112.1 (113.2) ms | 60.2 (62.8) ms |
| 150 ms | 314.6 (316.3) ms | 163.4 (168.1) ms |
| 150 ms, 1% loss | 315.9 (320.3) ms | 168.7 (468.7) ms |

The budget is ≤ 300 ms on a LAN and ≤ 1 s at 150 ms; the spike measured 314 / 167 ms at 150 ms. Every warm attach used 0-RTT.

## Findings

1. **Error correction removes the random-loss tail, as in the spike.**
   - Picture p99 at 150 ms falls from 326 ms to 155–161 ms at 1–2% loss, with no stalls while typing.
   - Scrolling at 1% loss goes from 21 stalls to 1, at 58 fps.
   - Input copies keep the sound on time even with error correction off, since the click waits only for the input.
2. **A fixed frame count capped the frame rate.** Three unacknowledged frames per window allow 3 frames per round trip: 18.5 fps and 232 ms p50 at 150 ms. Gating on the transport's bytes in flight instead gives 58 fps at 153.5 ms.
3. **Bursts are only partly covered** (spike finding 11). 5% loss in bursts of 3 trips the 5% congestion threshold, so frames go back to the stream; a burst also takes out more symbols than a frame has repairs.
   - Spreading the input copies over 24 ms instead of 4 ms cut sound p99 from 480 to 228 ms.
   - Concealing up to 50 ms of lost audio, instead of 30, halved audio restarts (12 to 6).
4. **An acknowledgement-based rate cap made near-capacity links worse, and was dropped.**
   - **What was tried.** A BBR-style delivery estimate from acknowledged frames, used to cap bytes in flight, because small frames make no trains.
   - **What happened.** At 3 Mbit/s with a 2.7 Mbit/s workload, frames fell from 47–50 fps to 3.5 fps and typing rose from 70–178 ms to 900 ms p50.
   - **Why.** Holding a frame holds the app's frame callbacks through the bridge. While held, foot scrolls past a whole screen, so its next frame is all new text (60–100 KB, a keyframe). That frame takes 300–700 ms on the link, during which the cap holds everything else, and the spiral continues.
   - **Conclusion.** Near capacity, lossless frames must give way to lossy ones (spike finding 64, the lossy slice), not to a tighter cap.
5. **Over capacity, lossless frames queue.** At 2 Mbit/s, typing during scrolling takes 1.6–1.7 s, with or without rate control. This is the case the `auto` codec's switch to H.264 is for (next slice).
6. **spike-netsim serves one client** and sends the host's packets to whoever sent last. A straggler from a closing connection steals a new connection's handshake: 1.25 s and 2.76 s attaches, which are QUIC's handshake timeouts. Connecting directly showed none in 48 attaches. The probe now closes each connection and waits before reattaching. A netsim that keeps a mapping per client would remove the trap.

## Still to come

- **Lossy video:** H.264 on VA-API, the `auto` switch when frames arrive late, and the lossless refresh in bands (spike findings 53–65).
- **Viewer reconnect:** the reference viewer reconnecting by itself while keeping its windows, which needs the session records.
- **Identity:** path memory keyed by device instead of address.
- **Careful resume:** confirm the remembered RTT before trusting it.
- **Burst-tolerant repairs:** spreading or interleaving repair symbols across frames.
- **quinn:** datagrams and stream data scheduled together. quinn sends every queued datagram before any stream data, so a resend can wait behind a datagram backlog (spike finding 14).
- **Allocation (done, 2026-12-02):** the frame path allocates nothing per frame at either end. The sender carves symbols from `pw-arena`, a few chunks each reused once its datagrams are gone, and queues them in a heap rather than a map. The receiver keeps each window's frames in a ring of slots, and rebuilds frames in arena memory. `testkit/tests/allocations.rs` holds it there.
