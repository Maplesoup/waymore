# Stage 1 exit review

2026-12-01. Stage 1's exit criteria, its gates and its build list (`docs/plan.md`, "Stage 1 — Foundations"), each with what shows it and what's left.

## Exit criteria

| Criterion | Status | Evidence |
|---|---|---|
| Conformance tests green | Met | `testkit/tests/conformance.rs`: 22 cases pass against the host, and between them they exercise all 98 messages of AP and VP. Coverage is recorded from the traffic itself, through the schema's descriptors. The one exception is the `symbol` datagram (frames cut into error-corrected symbols), which the transport adapter makes; its own tests and the stack test cover it. |
| Golden tests green | Met | `testkit/tests/golden.rs`: foot and zenity through the bridge, host and a viewer core match their reference pictures exactly (0 pixels differ, 3 runs of 3). References are per machine, because fonts come from the system. |
| Dependency gates enforced | Met | `cargo xtask check-arch` (layers inward, allow-listed crates in pure cores, Wayland-free gate) and `cargo deny` (licences, sources, advisories) run in `scripts/ci.sh`. |
| Stage 0 performance within the 1 ms bridge allowance | Met | Typing in foot on loopback, three alternating runs of 200 keys each. Stage 1 (out-of-process bridge): 1.8–1.9 ms median, 3.4–3.5 ms p99. Spike (monolith): 1.5 ms median, 2.9–3.2 ms p99. So +0.2–0.6 ms at p99. |

## Gates

**Prove it works:**
- **Conformance suite v0:** passes (above). v0 runs against the host's core with test ports, the layer every host must agree on; a run against a host over sockets is next.
- **Golden images:** pass (above). CI builds the bridge first so the test runs; without foot or zenity it says so and passes.
- **Fuzzing.** Four targets cover every parser of what a peer sends (all envelopes, the deframer, tree changes applied to a mirror, frames through the viewer core), in `fuzz/` for cargo-fuzz. Their bodies also run on stable in every CI run: 100,000 seeded random and mutated inputs, no panics. cargo-fuzz itself needs nightly, which this machine lacks; CI runs it when nightly is present. **Partly met:** the long fuzzing runs need a runner with nightly.
- **The cargo-deny gate:** met (above).
- **Accessibility, focus and audio in simulation** (`testkit/tests/timed.rs`). This is the real session and viewer cores on a virtual clock, over QUIC-like links, 40 seeds a path:
  - **Focus** reaches the viewer's mirror within RTT + 50 ms with nothing missed. At 150 ms RTT, p99 is 159 ms at 1% loss and 162 ms at 5% (budget 200 ms).
  - **Trees.** The viewer's tree always ends equal to the app's.
  - **Audio.** Each click's packet arrives within 9 ms of its frame at p99 (budget ±40 ms).

**Prove it performs:**
- **The Stage 0 benchmarks rerun:** typing (above). The slices also measured these at distance:
  - **Typing** at 150 ms and 1%: 161 ms p99 while a terminal scrolls at 58 fps.
  - **Reattach:** 163 ms warm, 315 ms cold. With the tile cache, a warm reattach's first picture is 1.1 KB instead of 25.8 KB.
  - **Lossy mode:** 117 / 172 ms at 3 Mbit/s.
  - **Predictive echo** at 150 ms: 57 of 60 keys shown at once, no mispredictions.
- **Perf CI.** `scripts/perf.sh` runs the in-process benchmarks (`testkit/examples/perf.rs`: encoding and applying a scrolling 1080p window, a 4K keystroke, the tile cache, tree updates). It fails on any p95 more than 5% (and 1 µs) over `perf/baseline.txt`. **Partly met:** no dedicated bare-metal runner exists yet. The baseline is this development machine's, and must be made again on the runner.

## The build list

| Item | Status |
|---|---|
| AP v0 and VP v0 schemas; Rust and C | Done. Protobuf schema (decision 30), Rust types generated with checks, C ABIs for libap and the viewer SDK through cbindgen. Pointer lock, relative motion, warp, shortcut inhibit, parent-relative children, the control channel, trees and audio on their own streams. **Left:** the escape combination in the reference viewer (it doesn't act on constraints yet); trees without video for a viewer that wants only them. |
| Session layout record | Done: workspaces, tiles, floating geometry and focus, with one authority. No viewer runs desktop mode yet (Stage 3). |
| Theme record, alpha in frames | Done: the theme on connect and change, and premultiplied BGRA in the frame format. **Left:** the alpha plane for H.264, and transparent windows in the reference viewer. |
| Text caret and predictive echo | Done. The caret is in both protocols; predictive echo is a pure SDK core with property tests for confirmation, suspension on unpredictable keys and no guessing past the window's edge. The bridge gets carets through text-input-v3, and the reference viewer draws predictions. **Left:** fonts and surrounding text from the bridge, so GUI apps' proportional text can be predicted. |
| Scroll modes | Partly done. The modes and areas are in AP and VP, and the SDK implements remember (row cache, scroll prediction). **Left:** scroll layers for beyond (no layer transport yet), and per-app overrides. |
| VP frames as commands | Done: scroll zones, changed rows, the content-addressed tile cache with host-assigned slots offered in the Hello, lossless refresh in bands, the ring layout for lossy video, damage kept across skipped frames and checked by row and tile. |
| Transport | Mostly done: the delivery-rate estimate from frame trains, pacing, quinn's BBR with the ProbeRTT fix, datagrams with FEC and NACKs, 0-RTT reattach. **Left:** the startup and recovery-window fixes in BBR and their upstream proposal, and evaluating a rate-based frame-train controller (SQP, Pudica) as a pure core. |
| Module skeleton | Done: pure cores, shells, adapters, composition roots, port fakes, contract tests, `check-arch`, property tests, simulation. The Kani proof (the input reorder buffer) runs in CI when Kani is installed; it isn't on this machine. |
| Host core with a software path | Done: shared memory, zstd lossless and software decoding, plus VA-API H.264 when there's a device. |
| The Wayland bridge as a separate process | Done: foot, Chromium and GTK apps run through it. **Left:** GPU buffers (linux-dmabuf), and mapping most v0 messages to Wayland (clipboard, popups placed by the viewer, activation, text input beyond the caret). |
| Reference viewer for Linux | Done as a first cut on the SDK: windows, input, accessibility through AccessKit, audio, predictive echo, reconnecting. **Left:** menus as data, the clipboard, constraints, desktop mode. |
| Testkit v0 | Done: an in-process host, fake app and viewers, deterministic and timed simulations, the conformance suite, golden-image diffing, fuzz targets, the perf harness, the latency and reattach probes. The netem harness is the spike's netsim proxy, reused. |

## Found while proving it

- **Tree updates cost the whole tree.** The perf harness showed applying one keystroke's change took 57 µs on a 400-node tree and 5.6 ms on a 20,000-node one, on the host and every viewer's mirror: each update cloned the tree to be able to refuse it, then checked and swept all of it. Updates are now checked and applied in proportion to what they touch, with a parent map kept beside the nodes and an undo log for refusals. They cost 0.3–1.2 µs at either size. A property test holds the incremental version to exactly the whole-tree check's verdicts and results, over 5,000 random sequences.
- **The suite's own first failures were mistakes in the cases, not the host.** Keyframes go out within a viewer's Hello; audio routing is announced when a viewer attaches; the clipboard is fetched from the app as it offers. Each case now checks what the host actually does, which the design notes describe.

## Carried into Stage 2

- **From the gates:** cargo-fuzz runs on a nightly runner; the perf gate on a dedicated bare-metal runner with its own baseline; the conformance suite run against a host over sockets.
- **From the build list:** what's marked "Left" above, chiefly scroll layers (beyond), BBR's startup and recovery windows, GPU buffers in the bridge, and the bridge and reference viewer acting on the rest of v0.
- **People tests:** a listening test with Orca, the blind A/B with the windowed viewer and more participants, and the photodiode glass-to-glass check.
