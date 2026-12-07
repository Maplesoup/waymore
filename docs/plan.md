# Post-Wayland Display Stack — Architecture & Staged Plan

> Snapshot of the canonical doc, taken 2026-11-27: https://claude.ai/artifact/WfgAcWSuvadFPsQriV9wTC (read or edit it with the Claude Docs connector). If they differ, the live doc wins. The doc's two drawn diagrams appear here as ASCII.

## Summary

We build a persistent, reattachable GUI session system in Rust that ends with a Linux desktop containing no Wayland code in its core. Apps keep running in an always-on **session host**; any number of **viewers** (desktop, laptop, phone, browser, bare-metal Linux shell) attach and detach, locally or over the internet. This is tmux/Rex for graphical apps.

**Accessibility is a key goal of the system, not a feature.** Blind, low-vision, deaf and motor-impaired people must be able to use every part of it, from the login screen to a remote session on a phone, with the assistive technology they already use. Every stage has accessibility exit criteria, and assistive-technology users and developers review the spec from Stage 1 (decisions 18 to 20).

The plan has 8 stages. Each ends when its exit criteria pass, not on a date. Wayland is used early as scaffolding (Smithay, existing apps) and removed step by step: first from the host core (Stage 1), then from the local display path (Stage 5), then from the X11 path and the default install (Stage 7).

**Definition of "Wayland-free"** (all must hold, checked in CI where possible):

1. No crate in host, app library, viewer SDK or shell kit depends on any `wayland-*` crate or Smithay's Wayland frontend. Enforced by a `cargo-deny` ban.
2. A bare-metal Linux machine boots from a login manager straight into our shell viewer. No Wayland compositor runs anywhere in the stack.
3. X11 apps run through a direct X11 bridge, not through XWayland.
4. Every first-party app and the agreed top-N app corpus run natively on the app protocol.
5. The Wayland bridge is an optional, separately shipped package. Removing it breaks nothing except unported Wayland apps.

Out of scope for "Wayland-free": guest viewers running inside someone else's desktop (a viewer window inside Hyprland or GNOME is a Wayland client, in the same way the macOS viewer is a Cocoa app).

## Architecture overview

```
 Native apps                 Legacy Wayland apps          X11 apps
 (SDL, winit, GTK, Qt        (unported long tail)         (xterm, Motif, Wine games)
  via libap)                        │ Wayland                    │ X11
      │                             ▼                            ▼
      │                      Wayland bridge  [legacy]     X11 bridge  [legacy]
      │ AP (local)           Smithay, separate process    XWayland until Stage 7,
      │                      opt-in package from Stage 7  then Xvfb + XComposite
      │                             │ AP                         │ AP
      ▼                             ▼                            ▼
 ┌──────────────────────────────────────────────────────────────────────────┐
 │ SESSION HOST — always on, holds all state, encodes per window/viewer,     │
 │ never composites                                                          │
 │ [Window state] [A11y trees] [Clipboard] [Permissions] [Persistence] [Encoders] │
 └──────────────────────────────────────────────────────────────────────────┘
      │ Local VP                    │ Remote VP: QUIC, encrypted, encoded per window
      │ (GPU buffer handles)        ├──────────────┬───────────────┬──────────────┐
      ▼                             ▼              ▼               ▼              ▼
 Linux shell                  Linux guest     Windows + Mac     Browser         Mobile
 no compositor (Stage 5)      inside a        native windows    WASM, WebCodecs iOS, Android
                              desktop (St. 1) (Stage 4)         (Stage 4)       (Stage 4–6)
```

Every app reaches the host through the app protocol (AP), directly or via a bridge process; every viewer reaches it through the viewer protocol (VP), locally with GPU buffer handles or remotely over QUIC. Input, clipboard and accessibility data flow back up the same connections.

## Components

There are two protocols and seven Rust deliverables. Each deliverable is a crate group in one workspace, and our own reference viewers are built only on the public SDK.

| Component | What it does | Built on | Wayland in it? |
| --- | --- | --- | --- |
| **App protocol (AP)** | The spec apps speak to the host: about a dozen messages (windows, frames, input, attachment state, metadata, a11y, audio, clipboard, capabilities). Defined in a language-neutral schema. | Schema + codegen | Never |
| **Viewer protocol (VP)** | The spec viewers speak to the host. Two transports with identical semantics: local (socket + GPU buffer handles) and remote (QUIC + encoded streams). | Schema + codegen | Never |
| **Host** | Always-on session server. Holds window state, metadata, a11y trees, accessibility settings, clipboard, permissions and persistence. Routes each app's audio to the viewers that should play it. Arbitrates focus and input across viewers. Encodes per window, per viewer. Does not composite. | calloop, quinn, rustls, codec crate | Never (bridges are separate processes) |
| **App library (libap)** | What apps and toolkits link against. Stable C ABI via cbindgen, plus a Rust crate. Hides IPC and buffer sharing (dmabuf / D3D shared textures / IOSurface). | Rust + C ABI | Never |
| **Viewer SDK** | Everything every viewer needs: connection and auth, state mirror, hardware decode, newest-frame presentation (a stage slower than decoding skips frames, never queues them), input translation, clipboard sync, native-window-per-remote-window, a11y passthrough to the device's own screen reader, audio playback and capture, input and visual accessibility aids (decision 18). C ABI too. | winit, wgpu, AccessKit, codec crate | Never |
| **Shell kit** | For viewers that drive bare-metal Linux displays: DRM/KMS output, libinput, scene graph, damage tracking, layout primitives (tiling, floating, scrolling), lock, idle, HDR. | Smithay backend modules with its Wayland frontend feature disabled, libinput, libseat | Never |
| **Bridges** | Separate processes that look like AP clients to the host. Wayland bridge (Smithay compositor), X11 bridge, audio bridge (a PipeWire sink per session), later Windows and macOS native-app bridges. Each also translates its apps' AT-SPI accessibility trees into the AP tree format. | Smithay, xwayland-satellite (early), Xvfb + XComposite (late) | Wayland bridge only, opt-in |
| **Testkit** | Headless host, scripted fake apps and viewers, netem harness, golden-image diffing, conformance suite, perf harness. Shipped for third parties. | Rust | Never |

Shared standalone crates: `codec` (one API over NVENC, VA-API, VideoToolbox, Media Foundation, WebCodecs), `keymap` (W3C codes, xkb, Windows virtual keys, macOS key codes), `clipmap` (MIME, UTI, Windows formats), `a11y-wire` (tree diff and serialization).

## Code structure: ports and adapters

Every component is a modular monolith built in the ports-and-adapters (hexagonal) style: modules hold the logic and reach each other and the outside world only through ports, and adapters implement those ports for real technology. The host is one process made of modules. Bridges stay separate processes (decision 3); to the host, each is just another adapter behind the AP port.

| Layer | What it holds | May depend on |
| --- | --- | --- |
| Module API | Inbound ports (what the module offers), outbound ports (what it needs: clock, storage, transport, encoder), domain types | Other module APIs, std, small pure crates |
| Module core | Pure logic: state machines and functions. Takes events, the current time and random seeds as inputs; returns new state plus effects as data (send this, encode that, store this). No I/O, clocks, randomness, threads, async or globals | Its own API, other modules' APIs and pure types. Never an async runtime, std::time, std::fs, std::net or rand |
| Module shell | Runs the core: feeds it events from inbound ports and adapters, carries out its effects through outbound ports, owns its task. Thin: no decisions | Its core, outbound ports, the async runtime |
| Adapters | One port implemented for one technology: quinn transport, VA-API and zstd encoders, DRM/KMS, libinput, portals, file storage, Wayland bridge glue | The port it implements, its technology crates |
| Composition root | Each binary's main: wires cores to adapters, reads config, starts up. No logic | Everything |

First cut of host modules: session and attachment, window model, input arbitration, layout record, theme record, clipboard broker, permissions, device identity, encode pipeline, viewer transport.

- **No reaching inside.** A module names only other modules' APIs, never their internals or any adapter. CI enforces it: a dependency check on `cargo metadata` fails the build on any core-to-adapter or core-to-internals edge, and `cargo-deny` bans technology crates (quinn, FFmpeg, Smithay, `wayland-*`) from module cores. This extends the Wayland-free gate.
- **Pure cores (sans-IO).** quinn-proto is the model: its protocol logic is a state machine that never touches a socket or a clock, and a thin layer around it does the I/O. Cores are deterministic, so the same inputs give the same outputs and every bug replays exactly. CI enforces it: `cargo-deny` lets only shells and adapters depend on tokio, rand and technology crates, and clippy's `disallowed-methods` blocks `std::time`, `std::fs`, `std::net` and `std::thread` in cores.
- **Bounded state** (decision 31). Every collection a core keeps across events has a limit. The limit is a parameter (a const generic or a constructor argument), so production picks a large value and tests and proofs a small one. Storage is allocated when the core is built, not per event. What happens at the limit (drop the oldest, refuse, resync, disconnect) is a deliberate decision, written beside the limit and tested. This keeps memory and latency predictable, keeps hot paths from allocating, and keeps cores small enough for proofs to check: most bugs show at small sizes (a ring of 4 wraps, fills and empties like a ring of 4,096), but only if the size can be made small. `cargo xtask check-arch` asks every collection field of a core's structs for a `Bound:` doc line saying what limits it and what happens there; review judges the statement.
- **Proved in isolation.** Every core gets unit and property-based tests (proptest) for its invariants. The tool fits the input space: a small, listable one gets an exhaustive test; a large or unbounded one gets proptest or fuzzing; a critical invariant over symbolic inputs gets a bounded proof with Kani, on a small instance of bounded code. The critical ones: input applied exactly once and in order (the reorder buffer, proved), FEC frame assembly, permission checks, layout record merges. Deterministic simulation runs many cores together in one thread with fake time, network and apps, so multi-viewer and reattach scenarios run thousands of seeds per minute. Parsers and decoders are fuzzed. Proofs, fuzzing and perf runs always run under a memory cap (`scripts/capped.sh`), so a tool that blows up kills only itself.
- **In-process calls.** Modules talk through trait calls, or typed message channels where a module owns a task. No shared mutable state between modules.
- **Free on hot paths.** Pixel work (capture, colour conversion, encode) lives in adapters; cores only decide which frame, which codec and how much FEC. Ports on the frame path use generics, so they compile to direct calls; trait objects elsewhere.
- **Fakes for every port.** Cores need no fakes: they are tested with plain values. Each outbound port has an in-memory fake in the testkit for testing shells and whole hosts with no network, GPU or display. Each port also has a contract test that every adapter for it must pass.
- **Viewers too.** The viewer SDK's ports (decode, present, input source, clipboard, platform window) have per-OS adapters; that is how one SDK serves Linux, Windows, macOS and the browser.

The Stage 0 spike is throwaway and exempt.

## Key architecture decisions

These decisions are fixed from Stage 1. Changing one later means a new protocol version.

| # | Decision | Why |
| --- | --- | --- |
| 1 | Apps always connect to a host on the **same machine**. Remoting happens only between host and viewer. | Zero-copy locally, one place for encoding, no X11-style network transparency in the app API. |
| 2 | The host **does not composite**. Viewers composite their own layout. The one exception: while a screen-capture grant is active, the host composes a capture-only session screen (decision 25). | Each viewer has a different screen, DPI and input. The host stays small and stable. |
| 3 | **Bridges are out-of-process AP clients.** | The host core never contains Wayland or X11 code, and a bridge crash never takes the host down. |
| 4 | **Viewers draw window chrome.** Apps send title, icon, actions, and menus as data where they can (decision 26). | Native-looking chrome on every OS, and the client-side vs server-side decoration debate disappears. |
| 5 | **Per-window encoding**, not whole-desktop. | Viewers can rearrange windows, and each window gets the right codec (lossless for text, video codecs for motion). |
| 6 | **Whole-protocol versioning**, no extensions. Hosts implement 100% of a version; apps use any subset. | Prevents Wayland-style fragmentation. |
| 7 | **No file descriptors, paths or platform types in the protocol.** Keys are the W3C code plus the layout-resolved key, with text and composition as separate events from the viewer's own input method (decision 23); clipboard is MIME types; geometry is logical pixels plus scale. | OS-neutral from day one. |
| 8 | **Capabilities are a fixed list per version** (screen capture, global shortcut, notify, file pick, input injection, window control, assistive technology (decision 19), microphone, clipboard history). Grants are per app, remembered and revocable, with a visible indicator while in use. | Stops the capability mechanism becoming an extension system. |
| 9 | **Local VP passes GPU buffer handles; remote VP encodes.** Same messages either way. | Local performance must match a Wayland compositor (see budgets). |
| 10 | **Spec first.** The schema is the source of truth; Rust and C bindings are generated. | Third parties can implement either side without reading our code. |
| 11 | **Two viewer modes over one session layout.** Per-window mode shows each remote window as a native window under the local window manager. Desktop mode runs full-screen (or as the display server on bare Linux) and mirrors a session layout record: workspaces, window membership, a tile tree with relative splits, floating geometry in logical pixels, and focus. One viewer at a time is the layout authority (in Stage 6, Hyprland as a viewer publishes its own layout); the others mirror it. The host stores the record but still does not composite. | Desktop mode works on machines with no compositor (bare Linux, browser, phone) and gives the same desktop everywhere; per-window mode mixes remote apps with local ones. Both keep per-window encoding, so windows on hidden workspaces can be paused and cost nothing. |
| 12 | **One theme record per session, readable by every app and viewer.** It holds mode (light/dark, contrast, reduced motion, text scale), colour roles (background, surface, foreground, muted, accent, border, selection, link, status colours, 16 terminal colours, cursor), fonts by role (interface, document, monospace: family, size, weight, grayscale antialiasing by default), shape (corner radius, border width, density, gaps) and assets (icon and cursor theme, background image). Apps get it on connect and a change event on every switch; each uses any subset or none, and its own settings always win. Fonts are named, never shipped by the theme: the host makes sure they're installed. VP may send freely licensed font files (OFL, Apache, Ubuntu Font Licence, Bitstream Vera, GPL with font exception) to viewers for predictive echo (decision 21); any other font is substituted on the viewer, never sent. The theme is session-wide; a viewer may opt in to pushing its device's light/dark setting when it becomes the active viewer. | One place to set colours and fonts for the whole system, applied live, without forcing any app. Colour roles rather than a fixed palette let each app map the theme onto its own UI. Legacy apps get it through adapters, so the core doesn't grow. |
| 13 | **Ports and adapters, as a modular monolith.** Each component is one process made of modules. A module exposes ports (Rust traits plus plain data types) and hides everything else; adapters implement ports for one technology; each binary's main only wires modules to adapters. Module logic is pure, with no side effects; a thin shell around each core does the I/O. See Code structure. | Modules can be understood, replaced and tested against fakes on their own. Technology choices (quinn, VA-API, Smithay) stay swappable and out of the core. One process keeps the local path fast: no IPC between modules. Pure cores can be tested and proved in isolation, and every bug replays exactly. |
| 14 | **Gate power, never forbid it.** Everything X11 allowed and Wayland refused (synthetic input, controlling other apps' windows, reading the screen or other apps' accessibility trees, global shortcuts) is possible, behind a capability the user grants once per app (decision 8). | Missing X11-era tools were a top reason people stayed on X11. Automation, assistive technology and power-user scripts need these abilities; the danger is unconsented use, not the ability itself. |
| 15 | **One control interface on every host.** VP carries a control channel, with a hostctl CLI on top: list, focus, move, resize, close and force-quit windows; workspaces; screenshots; colour pick; scripted input (with the capability). Same commands on every host and viewer. | Replaces xdotool, wmctrl and xkill, and avoids per-compositor IPC (hyprctl, swaymsg) that scripts cannot share. |
| 16 | **Child windows may ask for a position relative to their parent,** in logical pixels. Floating layouts honour it by default; tiling layouts and viewers may override it. Absolute screen positions stay out of the protocol. | Multi-window apps (KiCad, GIMP, CAD, audio tools) broke on Wayland without it. A position relative to the parent means the same thing on every viewer; an absolute one does not. |
| 17 | **Protocol versions ship on a fixed cadence** (every 6 months), from proposals decided within 60 days. Experiments go into a preview version that only development builds accept. | With no extensions, a new version is the only way to add a feature, so versions must arrive predictably. Slow consensus is what pushed people to fork Xorg and to write compositor-private Wayland protocols. |
| 18 | **Accessibility is a core goal with its own gates.** Everything works with assistive technology from the first screen: login, lock, permission prompts and first-run setup. Accessibility trees are core data. Each viewer mirrors every remote tree and answers every synchronous screen-reader query from its mirror, never over the network; actions (click, set value, select, scroll) go to the app asynchronously. Trees use AccessKit's vocabulary, travel as property-level diffs in tiers (skeleton, focus closure, text, per-character geometry for the visible region) ahead of video, and a viewer may subscribe to them alone. Host-made prompts carry a system flag apps can't set. Accessibility settings (input aids, cursor size, magnifier, colour filters, visual alerts for sounds) are session state like the theme record, so they follow the user to every viewer. Input aids (sticky, slow and bounce keys, mouse keys, dwell click, key repeat, on-screen keyboard) and visual aids (magnifier that follows focus and the text cursor, colour filters, large cursors) are built once in the viewer SDK. | Wayland lost screen-reader, on-screen-keyboard and magnifier users for years because accessibility was retrofitted per desktop; GNOME's fix (Newton) is still unmerged. Remote desktops send only pixels, so blind users run a second screen reader on the remote machine. Our viewers already receive the tree, so the device's own screen reader can read remote apps natively. |
| 19 | **Assistive technology is a core role.** One grant gives an assistive tool every app's tree, focus and text-cursor events, first look at key events with the right to consume them, and actions on any app (focus, click, set value, scroll). Screen readers, voice control, switch access and eye tracking use it the same way on every host. It can be granted at setup or before login without a visual prompt. One speaker per viewer: when the driving viewer's own screen reader is on, it speaks and sees keys first, and host-side assistive tools stay silent for that viewer and skip its keys; their speech is an audio stream tagged assistive. | A screen reader must hear keys first and act on other apps; Wayland's security model blocked both, so Orca stayed unreliable. A blind user cannot answer a prompt their screen reader cannot read. |
| 20 | **Audio is core.** Apps send audio streams through AP; the host routes them to viewers (PCM locally, Opus over QUIC remotely), timestamped against the window's frames for sync. By default audio plays on the viewer the user is driving; others stay muted unless they opt in. Microphone input is a capability. Legacy apps reach the host through an audio bridge: a per-session PipeWire sink that maps each stream to its app. | Sound cues and speech are accessibility needs, and calls, video and games need audio too. A session that keeps running with no viewer must keep its audio routable on reattach. |
| 21 | **Predictive local echo is a core viewer feature.** AP carries each app's text caret (its rectangle, the last input it reflects, and the text style at the caret: font, size, weight and colour) wherever the app has text input, so proportional text in GUI apps and browsers can be predicted, not just terminal cells; it is the same caret the magnifier and screen readers follow (decisions 18 and 19). The viewer SDK draws typed characters at the caret at once, in the app's font and colours, and lets the real frame replace them a round trip later. Predictions show only while they're being confirmed (mosh's rule), so password fields, vim's normal mode and pagers switch them off by themselves. Wheel scrolling is predicted the same way: the viewer shifts the shown frame by a distance learned from the scrolls the codec detects, and apps that smooth-scroll switch it off. | Stage 0 showed transport work can't fix typing at 150 ms: latency was the RTT plus 12 ms, and typing was rated 2 to 3 of 5. With predictive echo the same condition was rated 5 of 5 and taken for local, with no mispredictions. |
| 22 | **Each scrollable area declares how it may be scrolled ahead of the app.** One of three: none (the viewer never predicts: games, maps, custom animation); remember (content moves rigidly, so the viewer may shift it at once and refill uncovered rows from rows it has already shown); or beyond (the app sends a scroll layer that extends past the window, and the viewer scrolls real content locally while the app catches up, as browser and mobile compositors do). Each area also reports its scroll position and range (what a scrollbar shows), so predictions stop at the start and end of the content instead of overscrolling and snapping back. Without a range, remember only shifts as far as rows it has already shown, so it never shows a gap or runs past line 1. An app that declares nothing gets remember with confirmation, which switches itself off for apps that smooth-scroll. Users can override the mode per app. | Predicting a scroll shows the movement at once but not the content scrolled into view, which only the app can draw: a round trip of blank rows at 150 ms. Remembered rows fix scrolling back (in Stage 0, 4,620 remembered rows matched the app's real rows exactly); only a layer the app draws ahead fixes new content. Apps differ in what they can promise, so they say. |
| 23 | **The viewer device owns the keyboard.** Its OS applies the layout, dead keys, compose and input method. Viewers send key events (W3C code, layout-resolved key, a Latin shortcut key, modifiers, a composing flag) and text events (commits, preedit, edits counted in Unicode scalar values against a revision). Apps take text only from commits and match shortcuts on key, then shortcut key. The focused text field (purpose, caret, up to about 1,000 characters of surrounding text each side, none for sensitive fields) is mirrored to the driving viewer, so phone keyboards and candidate windows work locally. The host holds no keymap; bridges compile the viewer's optional layout table into an XKB keymap. Key repeat comes only from the viewer. See docs/design/keyboard-and-ime.md. | Phone keyboards send no key events, browsers can't read the layout, a host keymap must be matched by hand and fights between viewers, and a host input method costs a round trip per keystroke. Wayland's competing text-input versions are the lesson: text is core from v0. Predictive echo becomes exact for any layout, compose and CJK. |
| 24 | **A window renders at the driving viewer's scale.** Other viewers resample; the host downscales on the GPU before encoding for viewers at a lower scale. A handover changes scale only after the new viewer has driven for about 2 s. The magnifier's request for a higher scale applies only on the driving viewer. | One app instance renders once. Rendering at the highest attached scale would make a pocketed 3× phone cost a 1× monitor 9× the pixels; the driving viewer already sets window sizes (decision 11), so one rule covers both. |
| 25 | **Screen capture offers windows and a capture-only session screen.** While a screen-capture grant is active, a host module composes a session screen from the session layout record (decision 11); per-window capture stays the default. Nothing is composed otherwise. | Zoom, OBS and browsers ask for "the screen". Capture must work with no viewer attached and must never include a viewer device's own apps, so the driving viewer can't provide it. |
| 26 | **Menus travel as data; other popups are placed by the viewer.** Menu bars, context menus and simple dropdowns are sent as structured menus (items, labels, icons, accelerators, checks, submenus) that the viewer draws natively and instantly, returning only the chosen item. Other popups are pixel windows with positioner rules (anchor, gravity, offset, flip/slide/resize allowed) that the viewer resolves against its screen, telling the app the final geometry. | A pixel menu at 150 ms opens a round trip late and every highlight change is another round trip, with nothing to predict. GTK, Qt and Electron already build menus from models, as macOS's menu bar and DBusMenu use. Only the viewer knows its screen edges. |
| 27 | **The clipboard outlives its app.** The host's broker copies each selection eagerly (up to about 16 MB per type), keeps it after the app exits, and fetches larger data lazily. Primary selection is a second selection; viewers without one emulate middle-click paste between session windows. The session clipboard syncs to the driving viewer's device; types marked sensitive never leave the session. Clipboard managers use the clipboard-history capability. | On Wayland the clipboard empties when the source app quits unless a manager copied it. Password managers already mark sensitive content. |
| 28 | **Focus moves only with an activation token.** Tokens are minted from recent user input on the driving viewer and passed through launches (the host hands one to apps it starts; hostctl can mint one). Without a token a window is marked as demanding attention instead of taking focus. | Without a rule, a slow-starting app grabs the keyboard mid-sentence; with Wayland's strict rule, apps launched from a terminal never get focus. Tokens give the launched app focus and nothing else. |
| 29 | **AV1 is the software codec; H.264 and HEVC come only from OS or hardware codecs.** Host: SVT-AV1 low-delay or libaom real-time with screen-content tools; viewers: dav1d. VP9 is the royalty-free fallback. The project ships no H.264 or HEVC software codec; VA-API, VideoToolbox, Media Foundation, MediaCodec and WebCodecs supply them. Text stays on the lossless codec. See docs/design/licensing-fonts-and-codecs.md. | H.264 and HEVC software codecs need patent licences; OS and hardware vendors pass usage rights to end users. AV1 is royalty-free (AOMedia licence) and decodable everywhere with dav1d. |
| 30 | **The schema is Protocol Buffers (proto3).** AP, VP and a shared package are versioned together as one protocol, its draft carried in each Hello. Rust bindings come from prost compiled by protox (no `protoc` needed), with `bytes` fields decoded as slices of the received buffer so pixels aren't copied; module cores use hand-written idiomatic types validated on decode. C uses protobuf-c or nanopb. Byte streams carry messages length-delimited. See docs/design/schema-format.md. | Measured on the slice 1 messages: 81 bytes of frame overhead and 26-byte pointer events against FlatBuffers' 208 and 96, which matters on 20 kbit/s accessibility and input budgets; FlatBuffers' zero-copy reads buy little when the large data is opaque pixels. Every viewer platform has a protobuf generator, and the descriptor set drives docs, compatibility checks and the conformance suite, so a custom schema language would cost a generator per language for control we already get. |
| 31 | **Bounded state.** Every collection a pure core keeps across events has a limit, set by a parameter; storage is allocated at construction; reaching the limit has a stated, tested rule. Verification and analysis tools run under a memory cap. See Code structure. | Unbounded state is where leaks, allocation on hot paths and latency spikes come from, and it is what made the first Kani proof of the reorder buffer exhaust the machine (CBMC modelling a growable map: 7.6 GB and unfinished after 10 minutes). As a 4-slot ring, the same buffer is proved for any sequence numbers in 8 s. Deciding the rule at each limit also finds bugs: settling the reorder buffer's showed a reconnecting viewer kept numbering input from its last connection while the host started again at 1, so its input was held for a gap that never filled until 4,096 events had piled up. |

## Roadmap overview

Wayland footprint per layer (● present, ◯ removed at this stage, · already gone):

| Stage | Delivers | Host core | Local display | X11 path | Default install |
| --- | --- | --- | --- | --- | --- |
| 0 — Spike | Prove remote GUI feels good at 150 ms RTT | ● | ● | ● | ● |
| **1 — Foundations** | Specs, host core, Wayland bridge as separate process | **◯** | ● | ● | ● |
| 2 — Session semantics | Persistence, multi-viewer, device security | · | ● | ● | ● |
| 3 — Native app protocol | libap with C ABI; SDL and winit backends; local VP | · | ● | ● | ● |
| 4 — Cross-platform viewers | Windows, macOS and browser viewers | · | ● | ● | ● |
| **5 — Local path and shell** | Boot into our shell on bare metal; parity with Hyprland | · | **◯** | ● | ● |
| 6 — Ecosystem | GTK, Qt, Chromium, Flutter backends; 90% corpus native | · | · | ● | ● |
| **7 — Wayland removal** | Direct X11 bridge; Wayland bridge becomes opt-in | · | · | **◯** | **◯** |

Wayland is removed at three points: from the host core in Stage 1, from the local display path in Stage 5, and from the X11 path and default install in Stage 7. Stages 2 to 4 and 6 add capability without changing the footprint.

## Migration path for existing compositors

Hyprland, sway, niri, KDE and GNOME keep working unchanged on day one. Each compositor can move over in four optional steps, and users can move one app at a time, in either direction.

**The main lever is `WAYLAND_DISPLAY`.** The Wayland bridge exposes an ordinary Wayland socket. Launch an app with `WAYLAND_DISPLAY` pointing at it (wrapped as `hostrun firefox`, or a per-app toggle in desktop entries) and the app runs inside the host instead of the compositor. Remove the variable to move it back. The app itself never knows.

| Step | What the compositor changes | What users get | Available from |
| --- | --- | --- | --- |
| 1. Coexist | **Nothing.** Our guest viewer is a normal Wayland client and shows each host window as its own toplevel. | Opted-in apps survive compositor crashes, logouts and config reloads, and are reachable from a laptop, phone or browser. Window rules, workspaces and tiling still apply. | Stage 2 |
| 2. Integrate | Links the viewer SDK, first as a Hyprland plugin we can write ourselves, later upstream. Host windows become first-class surfaces via local VP, zero-copy. | No guest-viewer hop: native latency, and animations and effects on host windows. | Stage 3 |
| 3. Become a viewer | Hands its app-facing Wayland server to our bridge. Keeps its layout engine, config, keybinds, animations, IPC (`hyprctl`) and renderer backend. Keeps a small shell-only Wayland server for bars, launchers and lock screens. | Every app is persistent and remote-reachable by default. The compositor drops its portal backend, XWayland and clipboard code. | Stage 6 |
| 4. Go native (optional) | Replaces shell-only Wayland clients (waybar, launchers, lock) with the shell kit's widget API, and optionally adopts shell kit backends. | A Wayland-free desktop that still looks and behaves like Hyprland. | Stage 7 |

**What we must ship for this to feel seamless:**

1. **A faithful guest viewer.** `app_id`, title, dialog parents, popup positioning, fractional scale, input methods and cursor shapes must match running the app directly, because Hyprland window rules match on class and title.
2. **Clipboard and drag-and-drop across the boundary** between apps running directly in the compositor and apps in the host.
3. **A portal backend** (`xdg-desktop-portal-<ours>`) that serves screen sharing, screenshots and global shortcuts through host capabilities, so legacy apps work whichever side they run on.
4. **Reversibility everywhere:** per-app opt-in and opt-out, a global toggle, and uninstalling the host returns a plain Hyprland setup.
5. **Two SDK routes:** Rust for Smithay-based compositors (niri, COSMIC), C ABI for C and C++ compositors (Hyprland, sway and other wlroots compositors, KWin, Mutter).

**X11 desktops get the same path.** Xfce, MATE, Cinnamon and X11 window managers (i3, openbox, awesome, dwm) are where people held out longest against Wayland, so they get two routes that need no porting. The guest viewer runs as an ordinary X11 client (winit's X11 backend), so steps 1 and 2 work on an X11 desktop. The X11 bridge also has a rootful mode that runs a whole X desktop as one host window, as Wayback and xpra's desktop mode do, so an existing desktop gains persistence and remote access on day one. Nested-desktop CI covers Xfce and i3 alongside the Wayland compositors.

**How the bridge maps common Wayland protocols:**

| Wayland protocol | In the new model |
| --- | --- |
| xdg-shell (toplevels, popups) | Windows and popups |
| linux-dmabuf, wl_shm | Frame submit |
| xdg-decoration | Viewer-drawn chrome |
| fractional-scale, viewporter | Scale in configure events |
| text-input, input-method | Text input events |
| Data device, primary selection | Clipboard broker |
| Screencopy, screencast portal | `screen_capture` capability |
| Global shortcuts portal | `global_shortcut` capability |
| xdg-session-management | Host persistence |
| idle-inhibit | Window metadata hint |
| foreign-toplevel (taskbars) | Viewer API (the viewer already knows every window) |
| layer-shell (bars, launchers) | Stays with the compositor in steps 1–3; shell kit widget API in step 4 |

**Testing the migration:**

- **Nested compositor CI:** Hyprland, sway, niri, KDE and GNOME run headless or nested, each with the guest viewer. Scripts check window-rule matching, popup placement, input methods, clipboard and drag-and-drop in both directions, and portal screen sharing.
- **Compositor crash test:** kill the compositor; host apps survive and reappear when it restarts.
- **Round-trip test:** move an app into the host and back; window rules and app state are preserved.
- **Version matrix:** pin and test the last two releases of each compositor, since Hyprland in particular moves fast.
- **Performance:** step 1 adds at most 2 ms p99 locally over running the app directly; step 2 must meet the 0.5 ms local budget.

**Plan change:** step 2 needs local VP before the shell exists, so the local VP transport moves from Stage 5 to Stage 3. Start talking to compositor maintainers at Stage 1 by sharing the draft specs, but don't depend on them: the guest viewer and a Hyprland plugin need no upstream approval.

## Lessons from the Wayland transition

People did not stay on X11 because of Wayland's core design. They stayed, or moved to XLibre, Wayback and Phoenix, because tools and desktops they relied on broke or vanished, and because distributions pushed them before the replacement was ready. Each lesson below is now a change in this plan.

| What kept people off Wayland | Lesson | What we do | Where |
| --- | --- | --- | --- |
| Xfce, MATE, Cinnamon and X11 window managers (i3, openbox, dwm, xmonad) had no Wayland session for years, because every window manager had to become a whole compositor | Moving a desktop over must be cheap, or it won't happen | Guest viewer runs on X11 desktops too; rootful X11 desktop mode runs a whole X desktop as one host window; a tiling window manager on the shell kit is a small program, not a compositor | Migration path, Stages 2 and 5 |
| xdotool, xkill, wmctrl, colour pickers and global hotkeys were refused on security grounds, then rebuilt per compositor (hyprctl, swaymsg) | Gate power, never forbid it; one interface, not one per compositor | Capabilities for input injection, window control and reading other apps' accessibility trees, granted once per app; one `hostctl` control interface on every host | Decisions 8, 14, 15; Stage 2 |
| Apps could not place dialogs and tool windows; KiCad tells Linux users to run X11 | Multi-window apps need parent-relative placement | Child windows may ask for a position relative to their parent | Decision 16, Stage 1 |
| Games, VM and remote-desktop clients needed pointer lock, relative motion and keyboard grabs, which arrived late as optional protocols | What games and VMs need is core from v0 | Pointer lock, relative motion, pointer warp and shortcut inhibit in AP v0, active only while focused, with a viewer escape combo | Stage 1 |
| `ssh -X host app` is one command with no setup | Remote must be as easy as `ssh -X` | `hostrun --ssh user@box app`: SSH authenticates and bootstraps, then QUIC carries the session | Stage 2 |
| Old GPUs, VMs and NVIDIA were rough, so X11 stayed the safe fallback | Never require a GPU feature to get a picture | A software path end to end (shared-memory buffers, software encode and decode); an old GPU and a VM in the lab | Stages 1 and 5 |
| Screen sharing broke per compositor portal backend (Zoom, Slack, OBS) | One implementation, not one per desktop | Already covered: one host, one portal backend (Migration path, item 3) | — |
| GNOME and Kubuntu dropped X11 sessions before parity; XLibre forked in protest | Never remove a path before people's workflows work on the new one | A workflow parity suite gates Stage 7; legacy bridges retire on evidence, never on a schedule; every step stays reversible | Testing strategy, Stage 7 |
| Window positioning ("zones") took 2+ years and 620+ comments; people forked or wrote private protocols instead | No extensions only works if versions arrive on time | A fixed protocol release cadence, time-boxed proposals, preview versions for experiments | Decision 17 |
| Screen readers, on-screen keyboards, sticky keys and magnifiers broke or stalled for years; GNOME's Newton fix is still unmerged | Accessibility cannot be retrofitted per desktop | Accessibility is a key goal: trees and audio in v0, an assistive technology role, aids built once in the viewer SDK, accessibility gates in every stage | Summary, decisions 18 to 20, Stages 1 to 6 |

Sources: [Hackaday: Wayland will never be ready for every X11 user](https://hackaday.com/2025/07/28/wayland-will-never-be-ready-for-every-x11-user), [It's FOSS: projects keeping X11 alive](https://itsfoss.com/projects-keeping-x11-alive/), [The Register: GhostBSD adopts XLibre](https://www.theregister.com/2026/02/24/ghostbsd_plans_to_adopt_xlibre/), [Alpine wiki: Wayback](https://wiki.alpinelinux.org/wiki/Wayback), [Hackaday: window positioning](https://hackaday.com/2025/11/11/waylands-never-ending-opposition-to-multi-window-positioning/).

## Stage 0 — Spike (throwaway)

**Goal:** prove that remote GUI with per-window encoding feels good enough over a realistic network before anything else is built. All code here is thrown away.

**Build:** a single process. Smithay headless compositor, per-window hardware encode, quinn QUIC, and a winit viewer on Linux. No protocol spec, no auth.

**Prove it works:**

- `foot`, `gtk4-demo`, Firefox and a 1080p video render correctly in the viewer.
- Keyboard, mouse and scroll input reach the right window.
- Kill the viewer and reconnect: apps are still running and the picture returns.

**Prove it performs** (on LAN, and in netem namespaces at 50 ms and 150 ms RTT with 1% loss):

- Glass-to-glass latency for typing, scrolling and dragging (see Performance budgets for method).
- Bandwidth while idle, typing, scrolling text, and playing video.
- Host CPU and GPU per window, and encode time per frame.

**Exit criteria:** typing and scrolling at 150 ms RTT are judged usable by everyone on the team in a blind A/B against a local terminal and browser. All measurements are recorded as the baselines that set the final budgets.

**Kill or pivot:** if typing at 150 ms is unusable even with a locally drawn cursor, stop and evaluate scene-level remoting (text and layout sent to the viewer) before Stage 1.

**Wayland status:** fully dependent (Smithay compositor, Wayland apps only).

**Results so far (2026-11-27, one participant, blind A/B in foot):** remote with no added delay was indistinguishable from local (all 5 of 5, all guessed local), with 11 to 18 ms added beyond the network. At 150 ms RTT and 1% loss, scrolling was usable (3 of 5) but typing was not (2 to 3 of 5): latency was the RTT plus 12 ms with no loss tail, so no transport work could close the gap. With predictive local echo (decision 21) typing at 150 ms was rated 5 of 5 and guessed local in every trial, with 175 keystrokes predicted and none wrong. The exit criterion is met for this participant; the rest of the team and the browser half are still to run. The kill-or-pivot rule is not triggered.

**Browser at the participant's window size (2026-11-30):** with menus added, the browser at 150 ms stayed usable (3–4) but was always identified. Its scrolling took 344–387 ms at the median. Most of that came from the spike, not the network. At the real window size (3804×2085 at scale 1.5) each scroll frame is 100–450 KB. The codec missed a quarter of scrolls in line-spaced text, and the viewer did whole-frame work for every frame in turn, so frames queued 100–260 ms after arriving. With both fixed, 4K scrolling at 150 ms takes the RTT plus the host's 42–57 ms at 4K (201–208 ms median). The rest is the congestion window ramping at the start of a burst. Viewers now present the newest frame and skip the rest (Viewer SDK component), and encoding only damaged rows is the next host cost to cut (spike findings 53–57).

**Host work and burst stalls at 4K (2026-11-30):** timing each host stage at the participant's window size showed ~23 ms of host work per frame, with the rest of the earlier 42–57 ms being Chromium redrawing and frames waiting for room in the congestion window. Three changes followed. The lossless codec now sends scroll zones (a browser's toolbar no longer shifts with the page) and only rows that differ from their reference, so small scrolls cost 10 KB instead of 58 KB and encoding takes ~3 ms. Capture copies only damaged 16-row bands and shares the rest with the previous frame, so a keystroke at 4K costs the host 0.34 ms instead of 6.2 ms, inside the 2 ms budget. The burst stalls were a quinn bug: BBR entered ProbeRTT (a 4-packet window) at the first frame of every burst; with Linux's idle-restart rule, 4K browser scrolling at 150 ms takes 182–188 ms median and 211–235 ms p95 (was 201–232 and 325–452), and `less` with 1% loss no longer stalls. The fix exposed a second quinn bug on bandwidth-limited links (BBR's startup window grows without bound for a bursty sender: 1.4–1.9 s at 50 Mbit/s). The viewer now reports each frame's datagram train, the host estimates the bottleneck's rate from trains that arrived slower than they were sent, and keeps bytes in flight under 1.25 × that rate × min RTT while pacing frames at 1.5 × the rate: 342–350 ms median at 50 Mbit/s, with clean paths unchanged. At 20 Mbit/s the estimate is exact but 4K browser frames outrun the link. A lossy mode fixes that (spike finding 64): a window switches to H.264 while its frames arrive late and the measured rate can't carry its lossless frames, and returns after 250 ms still with a lossless refresh sent in bands of rows sized to the path, so a scroll waits for one band, not the whole refresh (finding 65: p95 at 10 Mbit/s 312–327 ms, was 547–585). Hardware encoders search only ~32 rows for motion, so the host lays the scrolling region out as a ring buffer (content rows keep their place in the picture; a scroll replaces only its new rows), and sizes each frame with a per-frame QP offset through VA-API's region of interest. 4K browser scrolling at 150 ms: 20 Mbit/s 312–348 ms median (was 581–666), 10 Mbit/s 267–291 ms (was 965–1452); clean, 1% loss and 50 Mbit/s paths stay lossless. Pacing stream frames through the rate estimate also took 50 Mbit/s to 243–253 ms.

**Still to investigate before the Stage 1 schema** (the key decisions freeze at Stage 1, so these are cheapest to settle now):

- [x] GPU-rendered apps: dmabuf import and zero-copy hardware encode; gtk4-demo and Firefox with GPU rendering (the spike only took shared-memory frames).

  Done: GPU apps (mpv, Chromium) run on linux-dmabuf; zero-copy VA-API import and GPU colour conversion capture a 4K frame in 0.27 ms at 3% host CPU, against 123 ms and a full core reading with the CPU. The VCN takes 14 ms to encode a 4K frame, over the proposed 8 ms budget: measure other GPUs before fixing it. Firefox and gtk4-demo weren't installed; Chromium stood in.
- [x] 4K: encode time and bandwidth for 3840×2160 windows (every Stage 0 number is at 1920×1200).

  Done: bandwidth fine (3–4 Mbit/s), encode 10–22 ms; damaged-region encoding and GPU colour conversion needed; 4K budget rows added.
- [ ] Glass-to-glass latency (to the pixel on screen, not to decode) and dragging (selections, sliders, drag-and-drop).

  Partly done: dragging is the RTT plus 7.5 ms with no stalls; glass-to-glass is input-to-decode plus 1–3 ms drawing plus the compositor, which needs the hardware lab's photodiode to confirm.
- [x] Host CPU and GPU per window, and idle bandwidth; then revise the performance budgets from the Stage 0 baselines.

  Done: idle costs nothing; scrolling at 4K uses 80% of a host core; budgets extended with the Stage 0 baselines.
- [x] Popups and menus: shown in the spike at all, positioned by the viewer at screen edges, and judged in the blind A/B at 150 ms.

  Done: the spike shows popups (drawn into the parent's frame); decision 26 settles placement and menus as data. In the blind A/B (one participant), the browser with pixel menus at 150 ms was usable (3–4) but always identified, as without menus, which supports menus as data. It also found a scroll-detection bug (fixed) and stalls in browser scrolling still to investigate (spike findings 52–54).
- [x] Accessibility trees for real apps (Chromium, an IDE, LibreOffice): nodes, bytes and updates per second while typing and scrolling; what a screen reader asks synchronously that the viewer's mirror must answer.

  Done: browsers 50–60 K nodes; desktop apps 231–2,147 nodes but 30–150 events a second while typing; decision 18 now specifies the mirror, tiers and diffs.
- [x] Network migration: an IP change mid-session with no reconnect and no lost input.

  Done: no input lost at 150 ms with 1% loss; one input delayed by a round trip.
- [x] Design write-ups: keyboard layouts and input methods; fonts on the viewer for predictive echo; one window at several viewer scales; screen sharing in a host that doesn't composite; popup positioning; two screen readers at once; clipboard that outlives its app; focus stealing; primary selection; codec licensing for the software path; a budget for launching an app remotely.

  Done: docs/design (four notes) and decisions 23 to 29; budget rows for launch, 4K and migration.

## Stage 1 — Foundations

**Goal:** the real architecture, with Wayland pushed out of the host core on day one.

**Build:**

- AP v0 and VP v0 schemas, plus codegen for Rust and C. AP v0 carries pointer lock, relative pointer motion, pointer warp and keyboard-shortcut inhibit (each active only while the window has focus, with a viewer escape combo) and parent-relative placement for child windows (decision 16). VP v0 carries the control channel (decision 15). Both carry accessibility trees and audio from v0 (decisions 18 and 20): tree deltas and audio travel on their own streams ahead of video, and a viewer may subscribe to trees alone.
- Session layout record in VP v0 (decision 11): workspaces, window membership, tile tree, floating geometry and focus, stored by the host, read and written by viewers. Apps never see it. Viewers in per-window mode may ignore it, but the schema carries it from the start so desktop mode isn't a retrofit.
- Theme record in AP v0 (decision 12), delivered on connect with change events. The VP frame format carries an alpha channel, so viewers can show transparent windows and blur behind them (H.264 needs a separately encoded alpha plane). Both are costly to add later.
- Text caret in AP v0 and VP v0 (decision 21): rectangle plus the input it reflects, for every app with text input. The viewer SDK's first cut includes predictive local echo, as a pure core with property tests (confirmation, suspension on unpredictable keys, no guessing past line ends).
- Scroll modes in AP v0 (decision 22): none, remember and beyond per scrollable area, with scroll layers that extend past the window for beyond. The viewer SDK implements remember (row cache) and layer scrolling; users can override the mode per app.
- VP v0 frame updates are commands, not only codec payloads: scroll and move zones, damage-bounded changed rows or tiles, references to content-addressed tiles in a viewer cache whose slots the host assigns (viewers offer what they hold on reattach), and lossless refresh of lossy regions once they stop changing. Lossy video frames carry a row layout (the spike's ring buffer for scrolled regions, finding 64), so encoders without long motion search still code a scroll as its new rows. The host keeps each window's damage across frames it skips and checks it tile by tile, because apps over-report it. Spike findings 58–61 and the compression research (reports/Remote GUI compression techniques.md) are the basis.
- Transport: congestion control that suits bursty frames. A delivery-rate estimate per frame train (built in the spike: the viewer reports each frame's arrival spread; it caps bytes in flight and paces frames), quinn's BBR fixed with it (ProbeRTT on restarting from idle, done in the spike; unbounded startup window; recovery window for senders idle between frames) and proposed upstream, plus a pacing rate the controller can set. A rate-based frame-train controller (Google's SQP, Tencent's Pudica) is evaluated as a pure core against that, on lossy and bandwidth-limited paths as well as clean ones (spike findings 60 and 62).
- Module skeleton for the host and the viewer SDK before features land: module APIs, adapters, composition roots, port fakes and contract tests, the CI dependency and purity checks, and the property-test, Kani and simulation harnesses (decision 13).
- Host core: window model, AP server, VP server (remote transport only), per-window encoder pipeline, including a software path that needs no GPU features (shared-memory buffers, software encode and decode).
- **Wayland bridge as a separate process** that speaks AP to the host. Existing Wayland apps run through it.
- Reference windowed viewer for Linux (a guest window on an existing desktop), built on a first cut of the viewer SDK.
- Testkit v0: headless host, fake app, fake viewer, netem harness, golden-image diffing, CI perf harness.

**Prove it works:**

- Conformance suite v0 passes against the host: every AP and VP message, every state transition.
- Golden-image tests: a fixed set of Wayland apps rendered through bridge, host and fake viewer match reference screenshots.
- Protocol parsers fuzzed with `cargo-fuzz` in CI.
- `cargo-deny` gate: no `wayland-*` crate in `host/`, `proto/` or `sdk/`.
- Accessibility trees and focus events from a fake app reach a fake viewer within the accessibility budget, and audio arrives in sync with its window's frames.

**Prove it performs:**

- Re-run the Stage 0 benchmarks. The out-of-process bridge adds at most 1 ms p99 over the Stage 0 monolith.
- Perf CI on dedicated bare-metal runners; any p95 regression over 5% fails the build.

**Exit criteria:** conformance and golden tests are green, the dependency gates are enforced (`cargo xtask check-arch` for the layer rules and the Wayland-free gate, `cargo-deny` for licences, sources and advisories), and Stage 0 performance is matched within the 1 ms bridge allowance.

**Wayland status:** removed from host core. Still used by the bridge and by the guest viewer.

**Progress: slice 1, walking skeleton (2026-12-01).** A native app draws a window through libap; the host keeps it, encodes it per viewer with the lossless scroll-zone codec and zstd, and sends it over QUIC; the reference viewer shows it as a native window (winit, softbuffer) and sends input back, applied exactly once and in order. Windows outlive viewers, and several viewers can attach at once. Built in the real structure: the AP/VP schema in protobuf (decision 30), pure cores for the window model, input, encoding, the session and the viewer SDK, tokio shells, adapters (Unix-socket AP, VP over quinn, zstd, winit), composition roots with no logic, and a testkit with port fakes, contract tests for both adapters, an end-to-end test through them, and deterministic simulation (the session core, a fake app and fake viewers over seeded links that reorder and duplicate input; four properties over 200 seeds each). CI (`scripts/ci.sh`) runs format, clippy, tests, `cargo xtask check-arch` (layers inward, allow-listed crates in cores, no Wayland outside the guest viewer), cargo-deny and the Kani proof of the input reorder buffer. The simulation found a real ordering bug on its first run: frames, on their own streams, can overtake the Welcome. Slice 1 leaves out the Wayland bridge, accessibility trees and audio, lossy video, FEC, rate control and 0-RTT reattach, the session records, C bindings and the conformance suite; those are the next slices, in that order.

**Progress: slice 2, the Wayland bridge (2026-12-01).** `bridges/wayland` runs Wayland apps in a separate process that speaks AP through libap: a headless Smithay compositor (shared-memory buffers) that turns each toplevel into an AP window, sends only the damaged rectangles cropped to the window geometry, draws popups in, maps AP input to the seat (W3C codes to evdev through `crates/keymap`), reports the last input applied with each commit, and fires frame callbacks on the host's FrameDone. foot and Chromium run through it. Typing in foot on loopback, keypress to decoded picture, three alternating runs of 200 keys with the same method on both: Stage 1 1.5 ms median and 2.4, 2.9 and 5.2 ms p99 (that run had a 10 ms outlier); the spike 1.3–1.4 ms and 2.3–2.4 ms. So the bridge is within the 1 ms allowance at the median and in two of three runs at p99. The process boundary itself (`testkit/examples/bridge_cost`: pack, encode, socket, decode, apply) costs 0.02–0.09 ms for a keystroke, but 3.0 ms median (12.7 ms p99) for a quarter of a 4K window and 13.7 ms (60 ms p99) for a whole one: every changed byte is copied four times, into fresh allocations. Scrolling at 4K was therefore over budget until frames crossed in shared memory, the risk table's mitigation (done next, below). Also left for later: GPU buffers (linux-dmabuf), text input (`zwp_text_input_v3`, so Text events reach Wayland apps), subsurfaces, key repeat from the viewer (decision 23; apps still repeat keys themselves), and viewers sending their keyboard layout.

**Progress: shared-memory frame path (2026-12-01).** Pixels no longer cross the AP socket. AP draft 2 adds `AddBuffer` (a shared-memory handle travels beside the message, on Unix a file descriptor in `SCM_RIGHTS`, never in it: decision 7), regions that name rectangles of a shared buffer, and `CommitCopied` once the host has copied them. The host's window model reads the named rectangles through a port straight into its band buffers: from a mapping when the app sealed the buffer against shrinking, else with `pread`, so a buffer that shrinks is a protocol error, never a crash. The Wayland bridge copies nothing: it passes each client's shm pool descriptor (a small Smithay patch, `docs/upstream.md`) and holds a buffer until it is no longer the latest on its surface and every commit naming it is copied, as Weston does. foot and Chromium seal their pools, so both take the mapped path. Steady state allocates nothing large: band buffers and viewer pictures are recycled from bounded pools, encoders carve payloads from a reused arena, messages are encoded into reused buffers, compression writes into caller-supplied buffers, and the viewer applies a delta in place once the presenter has let go of the picture. Per commit (`testkit/examples/bridge_cost`, p50): a whole 4K window 11.6 ms inline against 2.0 ms mapped (the one copy into the window model the spike also made; the boundary adds ~0.03 ms) and 5.0 ms with `pread`; a quarter of the rows 2.4 against 0.4 ms; a keystroke 0.03 ms either way; allocation 31 MB against 1 KB. Typing in foot through the bridge, three alternating runs of 200 keys: 1.5 ms median and 2.2–3.4 ms p99, against the spike's 1.3–1.4 and 1.8–2.8 ms, now within the 1 ms allowance in every run.

**Progress: accessibility spike (2026-12-01).** The mirror design of decision 18 works end to end, as a draft of the schema (AP/VP draft 3: tree updates with nodes whole in AccessKit's vocabulary, ids removed, root and focus; action requests). The Wayland bridge reads each app's AT-SPI tree; the host mirrors it per window for viewers that attach later and relays updates and actions; the viewer mirrors it and serves it to the platform's screen reader through AccessKit; both mirrors refuse updates that don't hang together. With Nautilus in the bridge: a scripted screen reader's ~995 queries on the viewer took 0.06 ms at the median and 0.13 ms at p99 at 150 ms RTT, exactly as on loopback, so no query crosses the network; at 150 ms tree updates arrived before pictures (174 against 229–234 ms median, 183–189 against 475 ms p99); a click from the viewer's screen reader took effect and came back in ~0.5 s. Findings for the Stage 1 schema (details in `docs/design/accessibility-over-network.md`): whole-node updates cost 2–3.7 KB a keypress, 5–10 times the 20 kbit/s budget, so property-level diffs are needed; AT-SPI sends ~260 events a keystroke from a filtering list, so bridges refresh only nodes they know and repair reparenting before sending; a broken tree should reset that window's tree and ask for a fresh one rather than close the connection (a bridge serves many windows); text needs its own tier (runs, caret, per-character geometry) before character navigation works in remote fields. A listening test with Orca is still to do.

**Progress: the accessibility schema (2026-12-01, draft 4).** Tree changes are property-level (properties set and cleared, value splices), bridges diff against what the host already has, and re-created subtrees keep their ids. Editable text travels as AccessKit text runs with character lengths, word starts, caret and selection, so a screen reader on the viewer reads a remote field by character and word from its mirror (checked at 150 ms RTT: correct text, caret, character and word in 0.4 ms). Trees go only to viewers whose own screen reader is running (`ScreenReader`, also decision 19's signal), and a tree that doesn't hang together is dropped and asked for again (`A11yResync`) instead of closing the connection. Mirrors also check text runs before AccessKit sees them. Typing into a text view costs 109 bytes a keypress, 5.8 kbit/s at 6.7 keys/s, inside the 20 kbit/s budget, with tree updates keeping pace with pictures (16 against 15 ms on loopback, 166 against 164 ms at 150 ms). Apps that rebuild their UI per keystroke still cost more (Nautilus's search toggling: 1.3–3.3 KB a key). Still to come: the focus-closure and per-character geometry tiers, announcements, the `system` flag for host-made prompts, and a listening test with Orca.

**Progress: audio (2026-12-01, draft 5).** Apps open audio streams over AP and send f32 samples stamped with when they should be heard on the host's monotonic clock (pictures can carry the same clock). The session cuts them into 10 ms frames, encodes each once with Opus (system libopus) and sends it as a QUIC datagram to the viewers that play audio: the one the user is driving (last attached or used) and any that asked to always play it; every viewer hears of every stream, and with no one listening nothing is encoded. The viewer SDK's pure playout plays each stream at its timestamp plus the largest recent delay, device latency and a 3 ms margin, sample-continuously with Opus concealment and quick re-timing; a cpal adapter plays it (PipeWire through ALSA), allocating nothing per packet or buffer. Measured with a click app and the probe's simulated 10 ms device: keypress to sound 34.7 ms p95 beyond the RTT on loopback and 35.6 ms at 150 ms (budget 40), the system's own share about 5 ms; sound trails the stamped picture by 27–32 ms (budget ±40), because pictures still show on arrival; mono costs 64 kbit/s. Under 2% random loss quinn's default NewReno starves the datagrams (packets up to 168 ms late, restarts); quinn's BBR fixed it in a trial (69 ms at most), so it lands with the spike's patched BBR in the transport slice. Still to come: pictures held until their timestamp, the PipeWire audio bridge (Stage 2), microphone capture, and screen-reader speech as an assistive stream. See `docs/design/audio.md`.

**Progress: the transport slice (2026-12-01).** The spike's transport is in the Stage 1 structure. BBR with the spike's patched quinn-proto replaces NewReno, which starved audio under random loss (now 77 ms at most, against 168). Input also goes as datagrams, three copies over 24 ms. Frames up to 256 KB go as datagrams with Reed-Solomon repairs sized from measured loss, rebuilt, ordered and NACKed by a pure transport module (`modules/transport`, the erasure code a port with a reed-solomon-simd adapter), falling back to streams when loss says congestion. The session gates frames on the transport's flow (bytes in flight against the congestion window and the train-measured delivery rate), and the per-window frame limit, which capped frame rate at 3 per round trip, became a memory bound. Reattach uses 0-RTT and remembered path state. Measured at 150 ms: typing's picture p99 falls from 326 to 155–161 ms at 1–2% loss with no stalls; typing while a terminal scrolls at 60 fps holds 153.5 ms p50 and 161 ms p99 at 1% loss (21 stalls to 1); reattach takes 315 ms cold and 163 ms warm (budget 1 s), 112 and 60 ms at 50 ms. An acknowledgement-based rate cap for small frames was tried and dropped: near capacity it starves frame-callback-paced apps into keyframe-sized frames. Near and over capacity, lossless frames still queue (3 Mbit/s: 433 ms p95; 2 Mbit/s: 1.7 s), which the lossy slice addresses. Still to come: lossy video, a viewer that reconnects by itself (with the session records), path memory by device, and burst-tolerant repairs. See `docs/design/transport.md`.

**Progress: lossy video (2026-12-01).** The spike's lossy mode is in the Stage 1 structure. Windows stay lossless until frames arrive late on a path too slow for them; then frames go out as VA-API H.264 (the system's FFmpeg behind a video codec port), a scrolling region laid out as a ring so a scroll replaces rows in place, each frame's quantiser picked to cross the path in ~16 ms. Once the window is still, its last picture goes again losslessly in 16 ms bands that the viewer patches into the lossless picture it kept, ending with the exact picture; a lossy window whose frames are on time again returns to lossless as soon as lossless fits. Viewers decode through VA-API, falling back to libavcodec. Small frames make no frame trains, so the transport now also measures stream frames' trains and, while frames are late, the acknowledgement rate (the bottleneck's service rate). Typing while a terminal scrolls 60 lines a second: at 3 Mbit/s 117 / 172 ms (p50 / p95) at 37 fps against 323 / 402 ms at 9.5 fps lossless; at 2 Mbit/s 340 / 426 ms against 442–604 ms p50; at 5 Mbit/s, and at 150 ms with or without loss, it stays lossless at lossless latency. Still to come: GPU colour conversion and GPU frames, an initial rate for the first burst, lossy for video-like content on fast paths, and a blind check of lossy text. See `docs/design/lossy.md`.

**Progress: the rest of the v0 schema (2026-12-01, draft 6).** AP and VP now carry everything the key decisions fix for v0, each with session behaviour and tests:
- **Windows** (decisions 16 and 26): child windows with a role, a parent and an offset; popups placed by the viewer from positioner rules.
- **Menus as data:** menu bars per window, and menus shown on the driving viewer and answered only by it.
- **Text and keys** (decisions 21 and 23): the focused text field and its caret, mirrored to the driving viewer; keys with a Latin shortcut key and a composing flag; input-method commits and preedit made against a field revision.
- **Scrolling and pointer** (decision 22): scroll areas with their mode, position and range; pointer lock, confinement, relative motion, warps and shortcut inhibit.
- **Session records** (decisions 12 and 18): the theme and accessibility settings, sent on connect and on change, and the driving viewer's keyboard layout passed to apps.
- **Clipboard** (decision 27): a broker module (`modules/clipboard`) that copies selections eagerly so they outlive their app, syncs with the driving viewer's device, and keeps sensitive types in.
- **Focus and capabilities** (decisions 28 and 8): activation tokens that are unguessable, single-use and expiring, minted only from recent input on the driving viewer; the fixed capability list, refused until the permissions module exists.
- **Layout and control** (decisions 11 and 15): the layout record with one authority, kept consistent as windows go; the control channel (list, focus, close, force-quit, move, resize, workspaces, screenshot, colour pick, scripted input).
- **Alpha** in the frame format.

The Wayland bridge doesn't map the new messages to Wayland yet (clipboard, text input, popups placed by the viewer, activation), and the reference viewer doesn't act on most of them: those are bridge and viewer slices.

**Progress: the remaining accessibility tiers (2026-12-01, AP/VP draft 7).**
- **Focus.** Focus moves also go as repeated datagrams numbered by tree update, so a lost packet doesn't hold a screen reader's response back. At 150 ms RTT with bursty 5% loss, the tail fell from 333 to 193 ms.
- **Geometry.** Per-character geometry is sent for the text runs a viewer asks about (in view or within a screen), in 1/8 px. Positions are left out when they follow from widths, widths change by splices, and runs split at the toolkit's screen-line wraps. The viewer's extents match the app's to within 0.33 px; typing costs 126 bytes a keypress with geometry kept current, 211 in a long wrapped line.
- **Announcements** reach screen readers on the viewer as each platform's announcement, polite or assertive.
- **System windows.** Windows of host-run clients are marked `system`, which apps can't set, and viewers title them "System: …".

Measuring also found that every bound the bridge sent for GTK 4 apps was 20 px off (it subtracted the shadow from coordinates that already exclude it); the bridge now calibrates per toolkit. Details in `docs/design/accessibility-over-network.md`. Still to come: text direction on the wire, read-only text, hit testing, the first host-made prompt, and a listening test with Orca.

**Progress: predictive echo, remembered scrolling and reconnecting (2026-12-01).**
- **Prediction core.** The spike's predictive echo and remember scrolling are a pure core in the viewer SDK, with property tests: an app that echoes exactly is always confirmed, and remembered rows always equal the real ones. Proportional text is measured through a port. Scrolling is learned from the codec's scrolls. A row cache, read from each delta's zones, refills uncovered rows.
- **Bridge and reference viewer.** The bridge learns apps' carets through text-input-v3. The reference viewer draws predicted characters with fontdue in the frame's colours, and shifts scrolled regions at once.
- **Measured** with foot at 150 ms RTT: 57 of 60 keystrokes shown at once with no mispredictions, at up to 2% loss too. Every wheel notch back over seen rows was predicted, and all 900 remembered rows that came back matched exactly.
- **Reconnecting.** The viewer reconnects by itself (0.11 s after a 14 s outage ended, with 0-RTT and path memory), keeping its windows on screen meanwhile.

Details in `docs/design/prediction.md`. Still to come: fonts and surrounding text from the bridge, so GUI apps' proportional text can be predicted; font files sent to viewers; beyond scrolling.

**Progress: frames as commands, the tile cache (2026-12-01, VP draft 8).** Deltas now also refer to content-addressed 64-pixel tiles the viewer kept, and tell it which new ones to keep. The host assigns the slots, so it knows what each viewer holds; viewers offer their cache in the Hello, so even the first frames after a reattach use it. A window's first frame to a viewer with a cache is a blank delta made of the tiles it holds. Damage is checked tile by tile, on top of the row hashes that already covered damage across skipped frames. A warm reattach's first picture fell from 25.8 KB to 1.1 KB (352 → 65 ms at 3 Mbit/s), and content flipping between two screens from 1,252 to 129 kbit/s. Scrolling gains nothing from tiles; the viewer's row cache covers it. See `docs/design/tile-cache.md`.

**Progress: C bindings (2026-12-01).** libap and the viewer SDK have stable C ABIs, with headers generated by cbindgen and kept current by tests.
- **libap** (`lib/ap/include/pw_ap.h`): connect, windows, commits with damage, events with input (keys, text, pointer, scroll), announcements and the caret for predictive echo.
- **The viewer SDK** (`sdk/viewer/capi`, `pw_viewer.h`): attach to a host and reconnect by itself, take window, picture and announcement events, read pictures, and send input, all over the SDK's core, shell and QUIC transport.
- **Checked.** A C app and a C viewer work end to end: the viewer typed into the app and got the pictures back. CI compiles both C examples, and both headers as C11 and C++17, with every warning an error.
- **Not carried yet:** accessibility trees, menus, the clipboard and shared buffers; those are in the Rust APIs.

**Progress: proof and the exit review (2026-12-01).** Stage 1's exit criteria are met (`docs/design/stage1-exit.md`):
- **Conformance.** The suite's 22 cases pass against the host and exercise all 98 AP and VP messages; coverage is recorded from real traffic through the schema's descriptors.
- **Golden images.** foot and zenity through the bridge match their references exactly.
- **Dependency gates** are enforced.
- **Bridge allowance.** Typing on loopback is within 1 ms of the spike's monolith at p99 (+0.2–0.6 ms).
- **Simulation.** A timed simulation of the real cores holds focus within RTT + 50 ms even at 5% loss, keeps viewers' trees equal to apps', and keeps each click within 9 ms of its frame.
- **Fuzzing.** Fuzz targets cover every parser (cargo-fuzz in `fuzz/`, and 100,000 inputs on stable in every CI run).
- **Perf harness.** `scripts/perf.sh` fails on a p95 regression over 5% against a baseline. Its first finding: tree updates cloned and checked the whole tree (5.6 ms a keystroke at 20,000 nodes). They now cost in proportion to what they touch (0.3–1.2 µs at any size), held to the old verdicts by a property test.
- **Carried into Stage 2:** cargo-fuzz and perf runs on dedicated runners; scroll layers for beyond; BBR's startup and recovery windows; GPU buffers in the bridge; the bridge and reference viewer acting on the rest of v0; and the people tests (Orca listening, the blind A/B with more participants, glass-to-glass).

## Stage 2 — Session semantics

**Goal:** the product promise. Sessions survive anything short of a host reboot, several viewers can attach at once, and access is secure from anywhere.

**Build:**

- Attachment states (live, throttled, detached) and session persistence across viewer crashes and network loss.
- Multi-viewer: per-viewer focus and input seats, input-conflict rules, sizing policy: desktop-mode viewers mirror the session layout and the active viewer sets window sizes (others scale); per-window viewers keep independent layouts.
- Desktop mode in the reference windowed viewer: full-screen, keyboard grab so desktop shortcuts reach the session, mirrors the session layout. Layout authority passes to whichever viewer the user is actively driving.
- Theme record stored and synced as session state, like the layout record, with an opt-in "follow this device" for light/dark.
- Clipboard broker and capability/permission broker.
- Device identity: per-device keys, pairing, view-only vs control roles, revocation, end-to-end encryption.
- Connection migration: survive IP changes (Wi-Fi to mobile) without a visible reconnect.
- Control channel and the hostctl CLI (decision 15), with the new capabilities (input injection, window control, assistive technology, microphone) wired to the permission broker. Grants persist per app.
- One-command remote: hostrun --ssh user@box app starts or reuses the host on box, launches the app there and attaches a local viewer. SSH carries authentication and key exchange, then QUIC carries the session; no pairing step.
- Rootful X11 desktop mode: a whole X desktop (Xfce, MATE, i3) runs as one host window, through rootful Xwayland in the Wayland bridge until Stage 7's direct X11 bridge replaces it.
- Accessible legacy apps: the Wayland and X11 bridges translate each app's AT-SPI tree into the AP tree format, so bridged apps are as accessible as native ones, locally and remotely.
- Audio bridge and routing (decision 20): a per-session PipeWire sink maps legacy streams to their apps; audio follows the viewer the user is driving and resumes on reattach. Microphone capture behind its capability.
- Assistive technology role in the permission broker (decision 19), grantable at setup or from the login screen without a visual prompt. Accessibility settings stored as session state alongside the theme record.

**Prove it works:**

- **Chaos tests:** kill the viewer mid-frame, kill a bridge, drop the network for 5 s / 60 s / 1 h, change IP mid-session. Apps must survive every case.
- **Multi-viewer scripts:** two viewers at different sizes typing into the same session, focus handoff, conflicting input.
- **Security:** unpaired device rejected, revoked key rejected mid-session, view-only device cannot inject input. Fuzz the auth handshake. External review of the crypto design before Stage 2 exits.
- **Soak:** 72-hour session with scripted activity and repeated attach/detach.
- Workflow parity suite v0 runs nightly through the bridges (see Testing strategy), so gaps show up years before Stage 7 depends on them.
- Accessibility: Orca on the guest viewer's desktop reads a bridged GTK app and a bridged X11 app, with focus, text cursor and key echo working; audio survives reattach and moves with the active viewer.

**Prove it performs:**

- Reattach to first full frame: within the budget on LAN and at 150 ms RTT.
- Detached session costs near-zero host CPU and no encoding.
- Memory over the 72-hour soak is flat (no growth trend).
- Network migration causes no input loss and no reconnect dialog.

**Exit criteria:** all chaos, security and soak tests pass, and the reattach, idle-cost and memory budgets are met.

**Wayland status:** unchanged from Stage 1.

**Progress: coexisting with a desktop, first slice (2026-12-03, AP/VP draft 9).** Stage 2 starts with migration step 1 (coexist), so the host can be used under an unchanged desktop:
- **App ids.** Windows carry their own app id, so the desktop's window rules match a bridged or web app as if it ran there. The bridge passes each toplevel's own.
- **Cursors.** Per window: a CSS cursor keyword (Wayland's cursor-shape-v1 set) or the app's own picture. The host keeps each window's latest for viewers that attach later, pictures within a limit.
- **`hostrun foot`** starts the host, a bridge on a fixed socket and a viewer if they aren't running, then runs the app inside the host.
- **Checked:** tests at every layer and a conformance case; the launcher end to end; and once on a real Hyprland, where the viewer's window had class `foot` and foot's text cursor came through.

**Second slice: popups and dialogs as windows (2026-12-03).** The bridge sends popups as AP windows of their own (parent, xdg-positioner's rules, grab) and dialogs as children; the SDK resolves positioners for viewers that place popups themselves; the reference viewer shows them on a Wayland desktop as its own `xdg_popup`s and child toplevels (a new smithay-client-toolkit backend; winit can do neither), so menus are no longer clipped at their window's edge. Popups that move (AP/VP draft 10): an app may give an open popup new placement rules (`SetPositioner`, `WindowPositioner`), as GTK does when a popover's window is resized or its content grows; viewers place it again. Checked end to end through the real viewer onto a stand-in desktop, and once on a real Hyprland, which placed the popup exactly where its rules said.

**Third slice: the clipboard across the boundary (2026-12-03).** The bridge connects Wayland's clipboard and primary selection to the host's broker, and the reference viewer connects the session's to the Wayland desktop's, both ways (the session's selection set while the viewer has the keyboard; its own never echoed). Checked with a GTK app through the bridge, and through the viewer onto a stand-in desktop, both ways.

**Fourth slice: GPU buffers (2026-12-03, AP draft 11).** Apps share GPU memory with the host the way they share memory: an `AddBuffer` describes a GPU buffer (size, format, layout, planes) with its dmabuf descriptors beside it, regions name rectangles of it, and the Welcome lists the formats and layouts the host reads. The host imports a buffer through EGL on the render node and reads each damaged rectangle with `glReadPixels`, so the GPU detiles and the CPU gets only what changed. The bridge offers linux-dmabuf only when the host reads GPU buffers, and passes clients' dmabufs through untouched. A whole 4K picture reads in 3.2 ms (123 ms reading a mapped dmabuf with the CPU; 2.0 ms from shared memory), a line of text in 0.09 ms; a tiled GTK 4 window at 1280×800 in 0.42 ms at p50. Checked at every layer, with a conformance case, on the real GPU, and end to end with GTK 4's GL renderer through the bridge, pixel-exact. Left: zero-copy encoding of GPU buffers, the render node passed beside the Welcome on multi-GPU machines, and the C ABI.

**Fifth slice: bridged apps as apps of their own (2026-12-03).** Each Wayland client is now its own AP app (its own connection, named by its app id), so legacy apps get their own identity, limits and grants, and the host closing one disconnects only that client. The seat's clipboard stays on the bridge's own connection. Checked with two GTK clients on one bridge.

**Sixth slice: X11 desktops as one window (2026-12-03).** Rootful Xwayland is an ordinary client of the bridge, so the rootful X11 desktop mode needed only `hostrun --x11-desktop -- startxfce4`: Xwayland on a free display, the command on it. Checked with a GTK app on its X11 backend.

**Seventh slice: X11 apps as windows of their own (2026-12-03).** The bridge runs rootless Xwayland with Smithay's X11 window manager: managed X11 windows become toplevels (dialogs when transient), override-redirect menus become popups anchored where they put themselves, and each X11 process is an app of its own at the host. hostrun gives apps the bridge's `DISPLAY`. Checked with a GTK app on its X11 backend. Left: the X11 clipboard, cursors and scaling.

Details in `docs/design/coexisting.md`. Next, in order: nested-compositor CI.

**Progress: hostctl (2026-12-03, VP draft 12).** Decision 15's CLI: a Hello may say `control_only`, and such a client gets only replies to control requests (no windows, frames or audio, never driving). `hostctl` lists, focuses, closes, kills, moves and resizes windows, switches workspaces, takes screenshots and picks colours. Checked by a session test, a conformance case and end to end with the real binary. Details in `docs/design/session-semantics.md`.

**Progress: chaos tests (2026-12-03).** Through the real adapters and a UDP proxy: a 5 s outage is ridden out on the same connection; 12 s (60 s by hand) ends in a reattach with the app untouched; the viewer's address changing keeps the connection (QUIC migration); a viewer dying mid-frame doesn't hold up the next; killing a bridge takes only its windows. Details in `docs/design/session-semantics.md`.

**Progress: several viewers (2026-12-03).** The driving viewer sizes windows and the others scale, each viewer's sizes applying when it takes over; handing over releases at the app whatever the last driver held down. Checked by session tests and a simulation property (nothing sticks, 200 seeds). Details in `docs/design/session-semantics.md`.

**Progress: attachment states (2026-12-03, VP draft 13).** Detached sessions encode nothing and their apps go idle (no frame callbacks): host, bridge and an animating app all at 0 CPU, against 74% of a core for the host while attached. A viewer can say it can't show some or all windows (`WindowShown`; the reference viewer reports xdg-shell's suspended state and winit's occlusion), and those get no frames until shown. Details in `docs/design/session-semantics.md`.

**Progress: device identity (2026-12-03, VP draft 14).** Viewer devices present certificates of their own; only paired ones attach. This user's own devices on the host's machine pair themselves with a local proof (so `hostrun` needs no step); others pair once with a one-time code from `hostctl pair` (80 bits, 5 minutes, voided by guessing), as control or view-only. View-only devices see everything and can do nothing; `hostctl revoke` ends a device's connections at once; pairings persist through a device-store port. 0-RTT reattach is unaffected. The auth handshake is a fuzz target. The design is written up for the external review. Details in `docs/design/session-semantics.md`.

**Progress: the capability broker (2026-12-03, VP draft 15).** Per-app grants, remembered (a host-store port and file) and revocable, pending requests answered when a controlling device decides, and an audit log (`modules/permissions`); `hostctl permissions`, `grant`, `deny`. Left: the prompt on the driving viewer, the in-use indicator, and the features that use capabilities. Details in `docs/design/session-semantics.md`.

**Progress: one-command remote (2026-12-03).** `hostrun --ssh me@box -- app`: SSH runs hostrun on box (its host started listening on the network, the bridge, the app detached) and brings back the host's port, certificate and local proof; the viewer here attaches with them, its device paired there as control by the proof, with no pairing step. Checked end to end with a stand-in ssh. Details in `docs/design/session-semantics.md`.

**Progress: records as session state (2026-12-03, VP draft 16).** The theme record and accessibility settings are kept across host restarts (the host store). A theme can follow the device: viewers report their light or dark preference (the reference viewer from the desktop portal), and the driving viewer's wins. Details in `docs/design/session-semantics.md`.

**Progress: desktop mode (2026-12-03).** `pw-viewer --desktop` shows the whole session in one full-screen window laid out by the session layout (a pure scene in the viewer SDK; a composing presenter and an input translator over the existing backends), and is the layout's authority while you drive it, tiling new windows. Checked end to end on the stand-in desktop. Left: more window management, the canvas's tree checked with Orca. Per-window mode's windows also paint only their frames' damage now. Damage to the backend's surface came after (only the changed region painted and damaged). The canvas's accessibility came after (each window's tree grafted where it's drawn, actions back to it). Super+1–9 and Super+Shift+1–9 (workspaces), Super+drag and Super+right-drag (float, move, resize) came after. The keyboard grab came next (2026-12-04, keyboard-shortcuts-inhibit on Wayland desktops), then damage-limited composing (a small window's new picture: 84 µs at 4K, the whole canvas 13 ms). Details in `docs/design/session-semantics.md`.

**Progress: a soak harness (2026-12-03).** `testkit/tests/soak.rs` (by hand): an app redrawing at 60 fps, a viewer attaching, typing and detaching again and again, memory sampled. Ten minutes and 150 attaches: the only growth is the tile cache filling to its bound and glibc's per-thread arenas (with one arena, flat after the first minute). The 72-hour run is for a dedicated runner. Details in `docs/design/session-semantics.md`.

**Progress: the audio bridge (2026-12-04).** The Wayland bridge runs a PipeWire of its own (native and PulseAudio protocols, no devices, a timer-driven graph and a silent sink), as it runs its own Xwayland. Apps it or `hostrun` launch play to it, never to the desktop's speakers. The bridge acts as its session manager: it gives streams ports, links each to a capture stream of its own and to the sink, and sends what it hears on the AP connection of the app whose process plays it (or the nearest ancestor that's an app, so a browser's helper counts as the browser), tied to that app's window. A process that's no app plays as a sound-only app. Checked end to end: a GTK app's helper process and a PulseAudio player, each decoded at its own pitch at the viewer. Left: latency through the bridge, microphones, ALSA and JACK apps. Details in `docs/design/audio.md`.

**Progress: a stable host key (2026-12-04).** The host keeps its key across restarts (in its state directory), so devices that trust it keep trusting it. Devices on other machines trust it by fingerprint, shown by `hostctl pair` with the command to run there, and remembered by address. Checked end to end with the real host restarted: same certificate, the paired device welcomed again, a wrong fingerprint refused. Connection attempts are limited per address too (a bucket of 20, one more a second; not loopback). Details in `docs/design/session-semantics.md`.

**Progress: the microphone (2026-12-04, AP/VP draft 17).** Apps granted the microphone open streams; while any is open, the driving viewer is asked to capture (and told which apps listen, for its indicator), sends 10 ms Opus datagrams, and every open stream hears them decoded once. Revoking the grant ends the streams; view-only devices are never asked. The reference viewer captures only with `--microphone`. Legacy apps record from a source in the bridge's PipeWire fed by the session. Checked by session tests, a conformance case, a libap app over QUIC and Opus, and `pw-record` and `parecord` through the bridge, each hearing the viewer's 440 Hz. Left: a drawn indicator and the grant prompt, the C ABIs, echo cancellation. Details in `docs/design/audio.md`.

**Progress: the permission prompt (2026-12-04, AP draft 18).** The host runs `pw-prompt` as a system client (known by its process, its windows marked system). System clients hear the capability requests waiting for a decision and send the user's decision, which goes the way a controlling device's does; no other app may. The prompt shows the oldest request with "Don't allow" (focused first) and "Allow", keyboard-driven, and its tree is an alert dialog with two pressable buttons, each request announced. Checked end to end: Allow pressed through the tree grants the microphone; Escape refuses the next request. `pw-host --grant APP_ID=CAPABILITY` grants at setup (a screen reader's assistive-technology role needs no visual prompt). Left: granting from a login screen. Details in `docs/design/session-semantics.md`.

**Progress: the workflow parity suite v0 (2026-12-04).** `scripts/parity.sh` runs the workflows people cite for staying on X11 through the real bridge and prints a table. 13 pass: xdotool-style scripts (new: `hostctl type`, `key`, `click`), force-quit, colour pick and screenshots, a bridged app's tree read by a screen reader, multi-window apps, X11 apps and rootful desktops, the clipboard, sound and the microphone, SSH remote, desktop mode's keyboard grab, and permission prompts. Gaps at first: global hotkeys, screen sharing, pointer lock and a VM client's keyboard grab. A VM client's keyboard grab and pointer lock were two more, closed after. The bridge passes clients' grabs and pointer constraints to the host, and relative motion back. The viewer grabs the desktop's shortcuts, or locks its pointer, for that window. Global shortcuts came next (AP draft 19): apps granted them register key combinations that reach them from any session window. Screen capture followed (AP draft 20): the app asks, the user picks a window in the host's prompt, and the app gets its pictures. Then the control channel for apps (AP draft 21): apps send hostctl's commands, each behind its capability (window control, input injection, screen capture), so xdotool and wmctrl work as apps; and assistive technology as an app (AP draft 22): an app granted it watches every window's tree and acts on its nodes, so a screen reader can run in the session; and notifications (AP/VP draft 23): an app granted notify shows them on the driving device, through the desktop's own notification service in the reference viewer, and hears clicks and dismissals; and window status (AP/VP draft 24): OSC 7501's program status records, carried exactly (from libap apps, and from programs in bridged terminals through `pw-status-relay`, a pass-through between the terminal and the shell), stored and forwarded by the host, and shown by viewers: the reference viewer marks the window's title and, while the user is elsewhere, tells them through a notification when a program starts waiting on them, finishes or fails. Agents drive apps through MCP (`pw-mcp`): the accessibility tree, input, screenshots and window control, each behind the capability the user grants in the host's prompt, which no app can operate; grants have a scope (draft 25), the apps they reach and for how long. Bridged apps get a session bus of the bridge's own, on which the bridge answers notifications and the global-shortcuts, screen-cast and notification portals (a shared window's pictures are a video source in the bridge's PipeWire) and forwards the desktop's services. Gap left: shortcuts outside the session. Left: a dedicated nightly runner, and the real apps (KiCad, GIMP, Zoom, OBS). Details in `docs/design/parity.md`.

## Stage 3 — Native app protocol

**Goal:** apps can skip Wayland entirely and talk to the host directly, and doing so is at least as fast as the bridge.

**Build:**

- libap: the app library with a stable C ABI (cbindgen) and a Rust crate.
- Toolkit backends for **SDL** and **winit** (both Rust-reachable, together covering many games and Rust apps).
- Accessibility via AccessKit, published with `publish_a11y`.
- Two or three first-party native apps (for example a terminal and a demo app) to dogfood the API.
- **Local VP transport** (Unix socket plus dmabuf handles, no encoding), moved here from Stage 5 so compositors can integrate early (see Migration path).
- Guest viewer and portal backend hardened for migration step 2, plus a Hyprland plugin prototype.
- Theme adapters for legacy apps, generated from the theme record: portal Settings (colour scheme, accent), gsettings fonts and GTK CSS; a Qt/KDE colour scheme; config files for terminals and CLI tools (foot, kitty, alacritty, btop, nvim). Base16 import and export, so existing theme collections carry over.
- Audio in libap, with SDL and winit audio backends.
- Accessibility lint in CI for every first-party app: every control has a name, a role and keyboard focus. An app that fails does not ship.

**Prove it works:**

- Conformance suite extended to libap: every message, every error path.
- The same SDL and winit test apps run both natively and through the Wayland bridge, with identical golden images.
- ABI checks: `cargo-semver-checks` on the Rust crate and an ABI diff on the C header in CI. Any unplanned break fails the build.
- An accessibility tree round-trip test: a published tree arrives intact at a fake viewer.
- Screen-reader scripts: Orca, driven through the assistive technology role, reads and operates every first-party app end to end.

**Prove it performs:**

- Native vs bridged, side by side, for the same app: latency, host CPU, memory and bandwidth. Native must be equal or better on every metric.
- Zero-copy check: on the local path, no CPU copy of frame data (verified with counters in the host).

**Exit criteria:** conformance and ABI checks are green, native beats or matches bridged on every metric, and libap v1 is frozen.

**Wayland status:** native apps carry zero Wayland. Legacy apps still use the bridge.

## Stage 4 — Cross-platform viewers

**Goal:** reach a Linux session from Windows, macOS and a browser, with every remote window behaving like a native one.

**Build:**

- Viewer SDK v1 with platform layers for Windows (windows-rs) and macOS (objc2).
- Reference viewers for Windows, macOS and web (Rust to WASM for logic, WebTransport and WebCodecs for transport and decode).
- Native window per remote window, viewer-drawn native chrome, `actions` metadata mapped to the macOS menu bar and Windows jump lists.
- Input mapping (Cmd/Ctrl, Option/Alt, input methods) and clipboard type mapping via the `keymap` and `clipmap` crates.
- Mobile viewers (iOS, Android) may start here or slip to Stage 6.
- Screen-reader passthrough on every viewer: remote windows expose their trees through UI Automation (NVDA, Narrator, JAWS), the macOS and iOS accessibility APIs (VoiceOver), Android's (TalkBack) and, in the browser, a hidden DOM tree with ARIA roles. The device's own screen reader reads remote apps; no second screen reader on the host.
- A non-visual viewer: accessibility trees, input and audio with no video, for screen-reader and braille users on poor links.
- Input and visual aids in the viewer SDK (decision 18): sticky, slow and bounce keys, mouse keys, dwell click, key repeat, on-screen keyboard; magnifier that follows focus and the text cursor and asks the app for a higher scale so zoomed text stays sharp; colour filters, large cursors and visual alerts for sounds.

**Prove it works:**

- **VM matrix in CI:** Windows 11 VMs and macOS VMs (Tart on Apple Silicon), each running the viewer against a Linux host, driven by scripted golden-image tests.
- **Input mapping tables:** every shortcut and modifier combination is tested per OS against expected key events at the app.
- **Clipboard round-trips:** text, rich text, images and files in both directions on each OS.
- **Manual UX checklist per OS:** Alt-Tab, Mission Control, snapping, taskbar or Dock, multi-monitor, scaling.
- Screen-reader checklist per OS, run by screen-reader users: NVDA, Narrator, VoiceOver, TalkBack, Orca and a browser screen reader each read and operate the reference app set through the viewer, at LAN and at 150 ms RTT.

**Prove it performs:**

- Decode latency per platform hardware decoder (VideoToolbox, Media Foundation, WebCodecs) within the decode budget, on real hardware rather than VMs.
- Glass-to-glass latency from each OS to the same Linux host matches the Linux viewer within 2 ms.

**Exit criteria:** VM matrix green, UX checklist signed off per OS, latency parity with the Linux viewer, and the screen-reader checklist passes on every OS.

**Wayland status:** unchanged. Windows, macOS and web viewers contain no Wayland.

## Stage 5 — Local path and bare-metal shell

**Goal:** a Linux machine boots straight into our own shell viewer, with no Wayland compositor anywhere, and it is as fast as the best Wayland compositors on the same hardware.

**Build:**

- Local VP transport (built in Stage 3) tuned for the shell's frame path: direct scanout, no copies.
- Shell kit v1: DRM/KMS output, libinput, libseat, scene graph, damage tracking, direct scanout, VRR, HDR and color management, multi-monitor with mixed DPI and refresh rates, lock screen, idle and power.
- Reference shell viewer with tiling and floating layouts, launchable from a login manager session entry. Desktop mode is its default: it renders the session layout and draws its own bar and launcher from session state (workspace names, window titles), so a machine with nothing but the viewer installed gets the whole desktop.
- The shell viewer draws chrome, background, bar, launcher and lock screen from the theme record, and restyles live when it changes.
- Window managers as small programs: the shell kit's layout API lets a tiling window manager be written in under 1,000 lines of Rust or C, with an i3-style manager as the shipped example. Config importers bring keybindings and window rules over from i3, sway and Hyprland.
- Accessible from power-on: the login greeter, lock screen and first-run setup work with a screen reader, which starts before login from a documented shortcut. Orca runs on the bare-metal shell through the assistive technology role; magnifier and colour filters run in the shell's renderer.

**Prove it works:**

- Hardware lab (Intel, AMD and NVIDIA GPUs; laptop and desktop): boot, hotplug monitors, suspend and resume, lock and unlock, mixed-DPI multi-monitor, fullscreen games with direct scanout.
- NixOS VM tests for session startup and login-manager integration.
- Daily-driver gate: the team uses the shell as their main desktop for 4 weeks, with bugs triaged weekly.
- Software path: the shell runs on an old GPU without modern buffer modifiers and in a VM with virtio-gpu or llvmpipe, slower but fully working.
- The example i3-style window manager stays under 1,000 lines and passes conformance.
- The daily-driver gate includes at least one screen-reader user and one low-vision user, from login to shutdown.

**Prove it performs** (compared against sway, niri and Hyprland on the same machines):

- Input-to-photon latency: software measurement (evdev event timestamp to KMS page-flip timestamp) on every CI run, validated monthly with a photodiode or high-speed camera.
- Frame pacing jitter at 60, 144 and 240 Hz.
- Direct scanout engages for fullscreen games and video.
- Laptop power: idle and 1080p video playback watts.
- The extra host hop (app to host to viewer) adds at most 0.5 ms p99.

**Exit criteria:** the hardware lab matrix passes, performance parity is met on every metric, and the team daily-drives it for 4 weeks.

**Wayland status:** removed from the local display path. Only legacy apps still touch Wayland, inside the bridge process.

## Stage 6 — Ecosystem and toolkit migration

**Goal:** most real apps run natively, so the Wayland bridge becomes a fallback rather than the main path.

**Build:**

- Toolkit backends for **GTK**, **Qt**, **Chromium/Electron** and **Flutter**, written against the C ABI and offered upstream.
- Toolkit backends map the theme record onto GTK and Qt themes natively, replacing the Stage 3 adapters for apps on those backends.
- Viewer SDK and shell kit 1.0 with stable C ABIs, documentation and examples.
- Public conformance suite and testkit that third-party viewers, hosts and backends can run in their own CI.
- An agreed **app corpus**: the top 100 Linux desktop apps (browsers, editors, office, chat, creative, games).
- Toolkit backends carry GTK's and Qt's accessibility straight into the AP tree (no AT-SPI hop) and route audio through libap. Corpus accessibility checks gate an app's native status.
- Toolkit backends declare scroll modes and send scroll layers (beyond) for their scroll views; Chromium already renders tiles beyond the viewport for its own compositor scrolling. They also report the text style at the caret (decision 21).

**Prove it works:**

- Nightly corpus run: each app launched natively and through the bridge, scripted interactions, golden images and accessibility checks. A dashboard tracks native status per app.
- At least one third-party viewer or shell built only from the public SDK passes conformance.

**Prove it performs:**

- Per-toolkit native vs bridged comparison on the same metrics as Stage 3. Native must be equal or better.
- Electron and Chromium video playback uses compressed passthrough or hardware encode, within the video bandwidth budget.

**Exit criteria:** at least 90% of the corpus runs natively, every first-party app is native, and the SDKs are at 1.0.

**Wayland status:** the bridge serves only the unported long tail.

## Stage 7 — Wayland removal

**Goal:** meet every point of the "Wayland-free" definition in the Summary.

**Build:**

1. **Direct X11 bridge.** Replace the XWayland path with an xpra-style bridge: a headless X server (Xvfb or Xorg with a dummy driver), per-window capture via XComposite and XDamage, input via XTest. X11 apps no longer need Wayland.
2. **Bridge split.** Move the Wayland bridge to its own package and repository. It is not installed by default; the host offers to install it the first time an unported Wayland app is launched.
3. **Repository-wide gate.** Extend the `cargo-deny` ban to every default-install crate, including the shell kit and reference viewers (except the guest viewer for foreign desktops).
4. **Optional retirement.** Hand the Wayland bridge to community maintenance only when field data shows near-zero use, with at least a year's notice: retirement follows evidence, never a schedule. The X11 bridge is never retired; Wine and old X11 apps will outlive this plan.

**Prove it works:**

- X11 golden-image suite (xterm, classic GTK2 and Motif apps, Wine games) passes through the direct bridge with results matching the old XWayland path.
- A clean install with no Wayland bridge passes the full corpus run for every native app and every X11 app.
- A dependency audit of the default install image finds no Wayland libraries.

**Prove it performs:**

- Direct X11 bridge vs old XWayland path: latency, CPU and bandwidth equal or better.
- Full performance suite re-run on the Wayland-free install with no regressions against Stage 5 and 6 results.

**Exit criteria:** every point of the Wayland-free definition holds and is checked automatically in CI, and the workflow parity suite passes on the Wayland-free install.

**Wayland status:** none in the default install. Optional bridge package only.

## Testing strategy

Most bugs are caught in the fast layers. VMs and real hardware cover only what the lower layers cannot. Performance numbers come only from dedicated bare-metal runners, never shared CI VMs.

| Layer | What it catches | Runs where | When | From stage |
| --- | --- | --- | --- | --- |
| Unit + protocol tests | Logic, state machines, message encoding | Any CI runner | Every commit | 1 |
| Conformance suite | Any host, viewer or library not implementing 100% of the spec | Any CI runner | Every commit | 1 |
| Fuzzing (`cargo-fuzz`) | Parser crashes, malformed messages, auth handshake bugs | CI, plus continuous fuzzing | Nightly | 1 |
| Headless integration + golden images | Rendering regressions through bridge, host and viewer | Container, software rendering | Every commit | 1 |
| Network conditions (netem namespaces) | Latency, loss, bandwidth caps, IP changes | Linux CI runner | Every commit (short), nightly (full) | 1 |
| Chaos + soak | Persistence under crashes; leaks over 72 hours | Dedicated runner | Nightly (chaos), weekly (soak) | 2 |
| Dependency gate (`cargo-deny`) | Wayland creeping back into core crates | Any CI runner | Every commit | 1 |
| ABI + semver checks | Unplanned breaks in libap and SDK ABIs | Any CI runner | Every commit | 3 |
| VM matrix (Windows, macOS, NixOS multi-machine) | OS integration, input and clipboard mapping, login and session startup | Windows VMs, Tart on Apple Silicon, NixOS VM tests | Nightly | 4 |
| Hardware lab | GPU paths, hardware codecs, scanout, VRR, HDR, power, real latency | Physical Intel, AMD, NVIDIA and Apple machines | Nightly perf, weekly full matrix | 0 (manual), 5 (automated) |
| App corpus | Real-world compatibility, native vs bridged status | Dedicated runner | Nightly | 6 |
| Manual UX checklists + daily driving | Things automation misses: feel, polish, workflow breakage | People | Per release | 4 |
| Workflow parity suite | Workflows people cite for staying on X11: xdotool-style scripts, force-quit, global hotkeys, colour pick, screenshots, screen sharing in Zoom, Slack and OBS, multi-window apps (KiCad, GIMP), pointer lock in Wine games, keyboard grab in VM clients, screen readers, one-command SSH remote, X11 desktops in rootful mode | Dedicated runner | Nightly | 2 |
| Accessibility | Unnamed or unfocusable controls (tree lint), screen-reader regressions (scripted Orca on Linux; NVDA, Narrator and VoiceOver in the VM matrix), key pre-filter for assistive tools, magnifier tracking, accessible login and prompts | Any CI runner (lint), VM matrix (scripts), people (checklists) | Every commit (lint), nightly (scripts), per release (screen-reader users) | 1 |

**Regression rule:** a p95 performance regression over 5% on any budgeted metric fails the build on the perf runners.

## Performance budgets

These are proposed starting targets, not measurements. Stage 0 records real baselines, and the budgets are revised once at Stage 0 exit and then frozen. Local targets are relative to the best Wayland compositor on the same hardware, so they stay meaningful as hardware changes.

| Metric | Budget (initial) | How measured | First gated |
| --- | --- | --- | --- |
| Local input-to-photon, added vs sway/niri/Hyprland | ≤ 0.5 ms p99 | evdev timestamp to KMS page-flip timestamp; monthly photodiode check | Stage 5 |
| Local frame pacing jitter | ≤ 1 ms p99 at 60/144/240 Hz | Page-flip timestamps over 10-minute runs | Stage 5 |
| Host hop overhead (local) | ≤ 0.5 ms p99 | Tracing spans: app commit to viewer receive | Stage 5 |
| Bridge overhead vs monolith | ≤ 1 ms p99 | Same app, Stage 0 vs Stage 1 build | Stage 1 |
| Remote overhead beyond network RTT | ≤ 16 ms p95 at 60 Hz | Glass-to-glass: scripted keypress to pixel change detected at viewer, minus measured RTT | Stage 1 |
| Encode time per frame (hardware) | ≤ 4 ms p95 at 1080p | Encoder tracing spans | Stage 1 |
| Decode time per frame (hardware) | ≤ 3 ms p95 at 1080p | Viewer tracing spans, per platform | Stage 4 |
| Bandwidth: idle | ~0 (keepalives only) | Byte counters per stream | Stage 1 |
| Bandwidth: typing in a terminal | ≤ 50 kbit/s | Byte counters, scripted typing | Stage 1 |
| Bandwidth: scrolling text, 1080p | ≤ 5 Mbit/s | Byte counters, scripted scroll | Stage 1 |
| Bandwidth: 1080p60 video | ≤ 8 Mbit/s | Byte counters, reference clip | Stage 1 |
| Reattach to first full frame | ≤ 300 ms LAN, ≤ 1 s at 150 ms RTT | Timestamp from connect to first complete frame | Stage 2 |
| Detached session host CPU | < 1% of one core | Process CPU sampling | Stage 2 |
| Memory growth over 72 h soak | No upward trend | RSS sampled every minute, linear fit | Stage 2 |
| Native vs bridged app | Equal or better on every metric | Same app, both paths, side by side | Stage 3 |
| Laptop power, added vs reference compositor | ≤ 5% idle and video playback | Battery discharge rate or RAPL | Stage 5 |
| Focus change to the screen reader's event at the viewer | ≤ 10 ms p95 local; ≤ RTT + 50 ms p95 remote | Tracing spans: app tree update to platform accessibility event | Stage 2 |
| Bandwidth: non-visual viewer while typing | ≤ 20 kbit/s | Byte counters, scripted typing | Stage 4 |
| Audio latency added beyond network RTT | ≤ 40 ms p95 | Loopback click test: app emits a tone, viewer timestamps it, minus RTT | Stage 2 |
| Audio and video sync | Within ±40 ms | Reference clip with flash and beep, measured at the viewer | Stage 2 |
| Encode time at 4K, full-frame change | ≤ 8 ms p95 | Encoder tracing spans | Stage 1 |
| Encode time, damaged update (typing, scrolling), 1080p or 4K | ≤ 2 ms p95 | Encoder spans, scripted typing and scrolling | Stage 1 |
| Bandwidth: scrolling text at 4K | ≤ 8 Mbit/s | Byte counters, scripted scroll | Stage 1 |
| Bandwidth: video at 4K | ≤ 15 Mbit/s | Byte counters, reference clip | Stage 1 |
| Predicted keystroke on screen | ≤ 1 frame after the key, at any RTT | Viewer spans: key event to present | Stage 1 |
| Remote app launch, added over starting it locally | ≤ 2 RTT + 100 ms | Launch request to first full frame, minus the app's local start-up | Stage 2 |
| Network migration (IP change) | No lost input; at most one input delayed by one RTT | Chaos test: netem or netsim rebinds the viewer's address mid-session | Stage 2 |

**Stage 0 baselines (spike, 2026-11-27):** remote overhead beyond the RTT 11 ms typing and 18 ms scrolling (p50); typing 40 kbit/s; scrolling text 1.4–3 Mbit/s at 1920×1200 and 3.1 Mbit/s at 4K; 1080p video 0.8–8.5 Mbit/s (H.264 QP 22) and 4.1 Mbit/s at 4K; idle 0 kbit/s and 0% CPU attached or detached; reattach 4–23 ms LAN, 167–211 ms warm and 314–357 ms cold at 150 ms; encode 3–7 ms at 1920×1200 but 10–22 ms at 4K (the reason for the 4K and damaged-update rows); migration lost no input. The full tables are in spike/README.md.

Tooling: `tracing` spans on every frame-path hop, Tracy for profiling, Criterion for micro-benchmarks (codecs, serialization), and a results store that plots every metric per commit.

## Risks, kill criteria and open questions

| Risk | Stage | Signal | Response |
| --- | --- | --- | --- |
| Remote typing latency is unacceptable | 0 | Blind A/B fails at 150 ms RTT | Predictive local echo first (decision 21; in Stage 0 it took typing at 150 ms from 2–3 to 5 of 5). Evaluate scene-level remoting (text and layout to the viewer) only if apps without a text caret stay unusable |
| Out-of-process bridge costs too much | 1 | Over 1 ms p99 added | Shared-memory ring for the frame path; last resort, an in-process bridge behind a feature flag |
| Module boundaries in the wrong place, or ports that cost too much | 1 | Most changes touch several modules, or frame-path benchmarks regress | Static dispatch on hot paths; ports only at module edges, not around every type; review boundaries at the end of Stages 1 and 2 |
| Multi-viewer sizing feels wrong | 2 | Users fight over window size | Per-window viewers stay independent; desktop-mode viewers mirror, with the active viewer setting sizes and the others scaling (decision 11) |
| Desktop shortcuts captured by the client OS | 4 | Super combos don't reach the session in desktop mode on macOS or Windows | Full-screen keyboard grab; a remappable session modifier; document the OS combos that can't be grabbed |
| Crypto or auth design flaw | 2 | External review findings | Block Stage 2 exit until fixed; prefer established designs (Noise, TLS 1.3 with raw public keys) |
| Local path cannot match Wayland compositors | 5 | Parity budgets missed | Merge host and local viewer into one process for the local case, keeping crash isolation for bridges |
| NVIDIA driver quirks | 5 | Lab failures on NVIDIA only | Dedicated NVIDIA lab machines from Stage 0; track driver versions |
| Toolkits will not accept backends upstream | 6 | Upstream declines | Maintain backends out of tree; the bridge covers the gap |
| Corpus stalls below 90% native | 6 | Dashboard flat for two months | Keep the Wayland bridge in the default install longer; Stage 7 step 2 waits |
| Small desktops and window managers don't move over | 5 | No third-party window manager on the shell kit by Stage 6 | Rootful X11 desktop mode and the guest viewer on X11 cover them meanwhile; port one popular X11 window manager ourselves |
| Forced-migration backlash, or a fork | 7 | Users or distributions keep the Wayland bridge or their old desktop by choice; public pushback | Removal waits for the workflow parity suite and field data; every step stays reversible; bridges never retire on a schedule |
| Spec process stalls | 1 onward | A proposal past its 60-day limit, or a missed cadence release | The spec owner decides at the deadline; the release ships with what is ready (decision 17) |
| Powerful capabilities abused | 2 | Malware uses a granted input-injection or window-control capability | Per-app grants, a visible indicator while in use, one-click revoke, an audit log in hostctl; view-only devices can never grant |
| Assistive-tool developers don't adopt the assistive technology role | 2 | Orca or voice-control tools need custom glue nobody writes | We write the Orca adapter ourselves (an AT-SPI facade over the role) and contribute to AccessKit; remote passthrough uses each OS's own accessibility API, so local screen readers need no changes |
| Accessibility trees too heavy remotely | 2 | Browsers or IDEs blow the accessibility budget | Send subtrees on demand around focus, prioritise tree streams over video, compress diffs |
| Audio drift or echo in calls | 2 | Sync out of budget; echo when speaker and microphone are on the same device | Timestamp audio against frames on the host clock; echo cancellation in the viewer SDK |

**Open questions**

- [ ] Is compressed video passthrough a core AP payload type in v1, or deferred to v2?
- [ ] Does the low-latency / direct-scanout flag belong in AP v1?
- [x] Multi-viewer default: mirror or independent layouts?

  Answered 2026-11-27: both, by viewer mode. Desktop-mode viewers mirror the session layout; per-window viewers keep independent layouts (decision 11).
- [ ] Product codename and license (permissive for SDKs and libap is strongly advised to drive adoption).
- [ ] Telemetry for the corpus dashboard: local-only lab data, or opt-in field data?
- [ ] Hardware lab budget and location (minimum: one Intel, one AMD, one NVIDIA machine, one Apple Silicon Mac).
- [ ] App-specific theme keys: a namespaced section (btop.\*, nvim.\*) that hosts pass through uninterpreted and only the named app reads (recommended), or colour roles only?
- [ ] Who owns the spec and decides proposals at the deadline (decision 17): a small core team, a foundation, or one maintainer?
- [ ] Is camera input a capability in v1, alongside the microphone (video calls in remote sessions need it)?
- [ ] Which assistive-technology users and developers (Orca, NVDA, AccessKit maintainers) review the Stage 1 spec, and how are they paid for their time?
- [x] Keyboard layouts and input methods: who applies the layout (viewer or host), two viewers with different layouts, where CJK composition and phone keyboards (autocorrect, suggestions) run, and how that meets predictive echo and the screen reader's first look at keys?

  Answered 2026-11-27: decision 23 (the viewer device owns the keyboard; docs/design/keyboard-and-ime.md).
- [x] Fonts for predictive echo: decision 12 says fonts are named, never shipped, but a viewer without the app's exact font can't predict seamlessly. Does VP carry font files to viewers (cached by hash), and what do font licences allow?

  Answered 2026-11-27: decision 12 (freely licensed fonts may be sent for prediction; others are substituted; docs/design/licensing-fonts-and-codecs.md).
- [x] One window, several viewer scales: what scale does the app render at when a 3× phone and a 1× monitor are attached, and how does the magnifier's request for a higher scale fit?

  Answered 2026-11-27: decision 24 (the driving viewer's scale).
- [x] Screen sharing in a host that doesn't composite: when an app asks for the whole screen, does the host composite a virtual desktop only for capture, ask the active viewer, or offer windows only?

  Answered 2026-11-27: decision 25 (windows, plus a capture-only session screen).
- [x] Two screen readers at once (Orca on the host, VoiceOver on the viewer device): who speaks and who gets keys first?

  Answered 2026-11-27: decision 19 (one speaker per viewer; docs/design/accessibility-over-network.md).
- [x] Codec for the software path: H.264 needs patent licensing for software encoders and decoders; is AV1 (royalty-free) the software default?

  Answered 2026-11-27: decision 29 (AV1 in software; H.264 and HEVC only from OS or hardware codecs).
