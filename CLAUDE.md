# post-wayland

Working name (no codename yet) for a persistent, reattachable GUI session system written in Rust. Think tmux/Rex for graphical apps: apps run in an always-on **session host**; any number of **viewers** (Linux shell, Windows, macOS, browser, mobile) attach and detach, locally or over the internet. The end goal is a Linux desktop with **no Wayland in its core**, reached in stages.

Status: **Stage 1 in progress: slices 1 (walking skeleton) and 2 (Wayland bridge) done** (see `README.md` for how to run and check it). foot and Chromium run through `bridges/wayland`, a separate process speaking AP. Pixels cross in shared memory (AP draft 2: buffers' descriptors beside messages; the host maps sealed buffers, else `pread`s, straight into its window model; the bridge passes clients' shm pools through, via a Smithay patch), so the bridge adds ~0.03 ms per commit over the spike's single copy and typing is within the plan's 1 ms allowance. Hot paths reuse buffers (bounded pools, arenas, reused encode buffers): steady state allocates nothing large; keep it that way. Accessibility: decision 18's mirror works (screen-reader queries answered locally at 0.06 ms p50 at 150 ms RTT); the schema (draft 4) has property-level changes with splices, text runs with caret and selection, trees only for viewers whose screen reader runs, and resync instead of disconnect; typing costs 5.8 kbit/s (see `docs/design/accessibility-over-network.md`). Audio (decision 20, AP draft 5): apps' streams are cut into 10 ms Opus packets sent as QUIC datagrams to the driving viewer (and any that ask), played by the viewer SDK's pure playout through cpal; keypress to sound is within the 40 ms budget beyond RTT, sync within ±40 ms (see `docs/design/audio.md`). Transport (the spike's, ported): patched BBR, input copies as datagrams, frames as Reed-Solomon-coded datagrams with NACK resends from a pure `modules/transport` (erasure code a port, `adapters/fec-rs`), flow gating on bytes in flight, 0-RTT reattach with path memory; at 150 ms / 1% loss typing p99 is 161 ms while a terminal scrolls at 58 fps, reattach 163 ms warm (see `docs/design/transport.md`). Lossy mode (the spike's, ported): `auto` switches a window to VA-API H.264 (ring layout, per-frame QP; `adapters/codec-ffmpeg`, the one crate allowed `unsafe`) while frames are late on a slow path, refreshes losslessly in bands once still, and returns early when lossless fits; at 3 Mbit/s typing while scrolling is 117 / 172 ms against 323 / 402 lossless (see `docs/design/lossy.md`). A libap app's window reaches the reference viewer over QUIC and input comes back, through the real structure: protobuf schema (decision 30), pure module cores, tokio shells, adapters, composition roots, testkit (fakes, contract tests, deterministic simulation) and CI gates (`scripts/ci.sh`, `cargo xtask check-arch`). The rest of the v0 schema is in (AP/VP draft 6): child windows and popups with positioners, menus as data, text field and caret, scroll areas, pointer constraints, keys per decision 23 with input-method text, theme and accessibility settings, the clipboard broker (`modules/clipboard`), activation tokens, capabilities (refused until the permissions module), the layout record with one authority and the control channel; the bridge and reference viewer don't act on most of it yet. The remaining accessibility tiers are in (draft 7): focus moves as repeated datagrams (tail 333 → 193 ms at 150 ms with bursty loss), per-character geometry on request (1/8 px, widths splices, runs per screen line; within 0.33 px of the app's own, 126 B a keypress), announcements through a live region, and a `system` flag for host-run clients' windows. Predictive echo and remember scrolling are a pure SDK core (`sdk/viewer/src/predict.rs`), fed by text-input-v3 carets from the bridge and drawn by the reference viewer (foot at 150 ms: 57 of 60 keys shown at once, no mispredictions at up to 2% loss; 900 of 900 remembered rows exact), and the viewer reconnects by itself (`run_reconnecting`). Next: VP frames as commands, C bindings and the conformance suite. Stage 0 (throwaway, in `spike/`; see `spike/README.md`) remains for its blind A/B and measurements; its exit criterion is met for one participant. Working: Smithay headless host, per-window lossless scroll-aware codec and VA-API H.264, quinn QUIC with BBR, frame-ack backpressure, Reed-Solomon FEC on datagram frames with NACK resends (and duplicated input datagrams), 0-RTT reattach with remembered path state and warm encoders (reattach within budget: ≤ 23 ms LAN, ≤ 211 ms warm / 357 ms cold at 150 ms RTT), winit viewer, latency and reattach probes, blind A/B harness, netsim proxy with loss, burst loss and bandwidth limits. Blind A/B (one participant so far): no-delay remote indistinguishable from local; scrolling usable at 150 ms; typing at 150 ms not usable without help, but **with mosh-style predictive echo (`--predict`) rated 5/5 and taken for local**, and the browser at 150 ms usable too, so the Stage 0 exit criterion is met for that participant (others still to run). Scrolling at 150 ms is indistinguishable from local with or without predictive scrolling (remember, the default for apps that don't declare a scroll mode). GPU apps run on linux-dmabuf with zero-copy VA-API encoding (4K at 3% host CPU). Pre-Stage-1 investigations are done except a photodiode glass-to-glass check; results are in decisions 23–29 and `docs/design/`. The blind A/B of pixel menus at 150 ms: usable but always identified (supports menus as data); browser scrolling at the participant's 4K window size takes 182–188 ms median at 150 ms RTT (scroll zones, changed rows only, damage-limited capture, and a patched quinn-proto whose BBR no longer enters ProbeRTT at every burst; spike findings 53–61). On bandwidth-limited links a delivery-rate estimate from frame trains caps bytes in flight and paces frames (finding 63), and `auto` (the default codec) switches a window to H.264 laid out as a ring buffer, with per-frame QP, while frames arrive late on a slow path (20 Mbit/s: 312–348 ms median, 10 Mbit/s: 267–291; finding 64), returning through a lossless refresh sent in bands so scrolls never wait behind it (finding 65). Next: GPU colour conversion/hardware decode for lossy mode, quinn BBR fixes upstream (startup and recovery windows), adaptive FEC overhead, blind A/B with the windowed viewer.

## Read these first

- `docs/plan.md` — architecture, components, key decisions, 8 stages with test and performance gates, budgets, risks, migration path. Snapshot of the canonical plan doc.
- `docs/design-notes.md` — the reasoning behind the plan: Wayland research, design principles, app protocol sketch, cross-platform approach, Rust crate choices, shared SDK offerings.
- Canonical plan (live, editable): https://claude.ai/artifact/WfgAcWSuvadFPsQriV9wTC. It's a Claude Docs doc, so read or edit it with the Claude Docs connector tools, not web fetch. If it and `docs/plan.md` disagree, the live doc wins; refresh the snapshot.

## Non-negotiable design rules

1. **Hosts implement 100% of the core; apps use any subset.** No per-feature protocol extensions. The whole protocol is versioned as a unit, with a conformance suite.
2. **Apps never see the transport.** No file descriptors, paths or platform types in the protocol. Keys are W3C `KeyboardEvent.code`, clipboard is MIME types, geometry is logical pixels plus scale.
3. **Legacy is wrapped by a bridge, never added to the core.** Bridges are out-of-process clients of the app protocol (AP). The host core contains no Wayland or X11 code.
4. **Spec first.** The protocol is a language-neutral schema; Rust and C bindings are generated from it. The app library and SDKs expose a stable C ABI (cbindgen).
5. Apps always connect to a host on the same machine. Remoting is host↔viewer only. The host does not composite; viewers do, and viewers draw window chrome.
6. Our reference viewers are built only on the public viewer SDK.
7. **Ports and adapters, as a modular monolith.** Each component is one process of modules. A module exposes ports (traits plus plain data types) and keeps its internals private; other modules use only those ports. Technology (quinn, FFmpeg/VA-API, Smithay, DRM, portals, storage) lives in adapters that implement ports; module cores never depend on technology crates. Each binary's main is the composition root and holds no logic. Every outbound port has a testkit fake and a contract test for its adapters. CI checks dependency direction.
8. **Business logic is pure (sans-IO, like quinn-proto).** Module cores are deterministic state machines and functions: events, time and random seeds come in as values; new state and effects (send, encode, store) go out as data. No I/O, clocks, randomness, threads, async runtimes or globals in a core; a thin module shell executes effects through ports. Every core gets property tests (proptest), critical invariants get Kani proofs, and multi-module scenarios run in deterministic simulation. CI blocks tokio, rand, technology crates and `std::{time,fs,net,thread}` in cores. See "Code structure" in `docs/plan.md`. (The Stage 0 spike is exempt.)
9. **Accessibility is a key goal, not a feature.** Every component must work with assistive technology from the first screen (login, lock, permission prompts) to remote sessions on every viewer. Accessibility trees and audio are core protocol data; assistive tools get a core role; input and visual aids live once in the viewer SDK; every stage has accessibility exit criteria. See decisions 18 to 20 in `docs/plan.md`.

## Dependencies are not black boxes

Assume any integrated component that isn't bespoke to this project (Smithay, quinn, encoders/decoders, wgpu, AccessKit, libinput, PipeWire, etc.) may have improvements or optimisations we can make. In practice:

- Profile through dependencies, not just our own code. Tracing spans and Tracy captures should cover their hot paths too.
- When a dependency is the bottleneck or missing something, fix it at the source rather than working around it: carry the change as a fork via `[patch.crates-io]` (pinned git rev), and open an upstream PR.
- Log every finding, patch and upstream PR in `docs/upstream.md` (what, why, measured gain, upstream status), so forks never become silent permanent divergence.
- Prefer upstreaming over long-lived forks; a fork is a temporary carrying cost, not an architecture.

## Wayland-free gate

No crate in `host/`, `proto/`, `sdk/` (and later the shell kit and default-install viewers) may depend on `wayland-*` crates or Smithay's Wayland frontend. Enforce with a `cargo-deny` ban from Stage 1 onward. The Wayland bridge and the Linux guest viewer are the only exceptions.

## Workspace layout

Existing: `proto/`, `crates/{frame,keymap,a11y,audio}`, `modules/{windows,input,encode,transport,clipboard,session}` (pure) with `modules/session/shell` (the session's tokio shell), `sdk/viewer` (pure) with `sdk/viewer/shell`, `adapters/{ap-socket,quic,codec-zstd,codec-opus,codec-ffmpeg,audio-cpal,fec-rs,winit-window}`, `lib/ap`, `bridges/wayland`, `host/`, `viewers/reference-linux`, `testkit/` (with `testkit/probe`), `xtask/`. A crate's layer comes from its path (`cargo xtask check-arch`); `*/shell` crates are module shells (sans-IO runners), not the shell kit. Planned:

```
proto/            schema + codegen (AP and VP are ports too)
modules/          domain modules: each crate exposes ports (traits + types), internals private, no technology crates
                  session, windows, input, layout, theme, clipboard, permissions, identity, encode, transport
adapters/         port implementations per technology: quic (quinn), codec-{zstd,vaapi,nvenc,videotoolbox},
                  drm, libinput, portals, storage
host/             composition root: wires modules to adapters, no logic (Wayland bridge is a separate process)
lib/              libap: app library (Rust core, C ABI)
sdk/viewer/       viewer SDK (Rust + C ABI): its own modules and ports, per-OS adapters
sdk/shell/        shell kit for bare-metal Linux viewers
crates/           shared pure crates: keymap, clipmap, a11y-wire
bridges/          wayland, x11, windows, macos (out-of-process AP clients)
viewers/          reference-{linux,windows,macos,web}
testkit/          headless host, port fakes, contract tests, netem harness, golden images, conformance
```

## The user's preferences

- Keep integration dead simple. Legacy should die or be wrapped in a translation layer rather than grow the protocol or base system.
- The aim is to remove Wayland completely, while giving Hyprland and other compositors a smooth, reversible migration path (see "Migration path" in the plan).
- Build in Rust. Test with VMs for cross-OS and multi-machine work, but most testing should run in fast layers that need no VM.

## Environment

Developer machine: Arch Linux (Omarchy, Hyprland desktop), cargo 1.99. macOS testing requires Apple hardware (Tart VMs). Performance numbers only count from bare-metal runners, never shared CI VMs.
