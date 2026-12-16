# Stage 3 exit review

2026-12-11. This review covers Stage 3's exit criteria, gates and build list (`docs/plan.md`, "Stage 3 — Native app protocol"). For each it gives what shows it and what's left.

**Verdict: the exit criteria are met.**
- Conformance and ABI checks are green.
- Native beats or matches bridged on every metric, for SDL and for winit.
- libap v1 is frozen.

Two build items aren't done, and the plan should decide whether they are carried:
- **The Hyprland plugin prototype.** It needs a Hyprland to load into. Headless Hyprland doesn't run here, and the developer's own desktop is off limits to tests.
- **A first-party terminal or demo app.** The prompt and the MCP server are first-party; the project's choice is to adopt terminals, not build one.

One gate needs a person: Orca, listened to.

## Exit criteria

| Criterion | Status | Evidence |
|---|---|---|
| Conformance checks green | Met | The libap suite, `testkit/tests/libap.rs` (`docs/design/libap-conformance.md`), runs against a scripted host on a real socket. It covers every call and every host message, field for field; 27 cases past the protocol's limits; connecting to no host, a closing host, another draft or a silent host; garbage from the host; a host that goes away (sticky, every call an error); a C app getting an error, not SIGPIPE; and whole-buffer commits from C. Coverage is read from the traffic through the schema's descriptors. The AP/VP suite from Stage 1 (`conformance.rs`) still exercises all messages. |
| ABI checks green | Met | `cargo xtask check-abi` in every CI run has three parts. `cargo-semver-checks` runs on pw-libap against 1.0.0 (rev 5f720f2). The C headers are diffed against `pw_ap.abi` and `pw_viewer.abi`: only additions pass, and a struct that starts with a caller-set `size` may grow at its end. `cargo xtask check-schema` holds the schema to additions with `buf breaking`. The header diff and the schema check have tests of the breaks they must find (`xtask`). |
| Native beats or matches bridged on every metric | Met | `testkit/tests/toolkits.rs`, `native_beats_bridged`. It runs the same app natively and through the Wayland bridge, with the same clicks, and asserts on each metric: latency within a tenth, app and host CPU within a quarter (noise), resident memory no more, bytes within a twentieth. Medians, debug builds, this machine: **SDL**: click to picture 1.28 against 2.10 ms; app CPU 4.8 against 57.6 ms; resident 7.4 against 134 MB; host 87 against 151 ms; bytes 4,022 against 4,016 (`backends/sdl/README.md`). **winit**: 1.52 against 4.77 ms; 13 against 163 ms; 5.1 against 66 MB; 121 against 162 ms; 4,021 against 4,020 (`backends/winit/README.md`). |
| libap v1 frozen | Met | Frozen 2026-12-10 (`docs/design/c-abi.md`, "libap 1, frozen"). ABI 1 and crate 1.0.0 are recorded as released. Events and errors are non-exhaustive. The structs the libraries fill start with `size` and grow at their end. |

## Gates

**Prove it works:**
- **Conformance extended to libap; ABI checks:** above.
- **The same SDL and winit apps natively and through the bridge, identical golden images:** met.
  - SDL's checkers give pixel-identical pictures natively and bridged (`an_sdl_app_runs_natively_on_the_host_and_matches_itself_through_the_bridge`).
  - pw-winit's checkers match SDL's pixel for pixel, and match themselves through the bridge on real winit 0.31 (`testkit/winit-twin`; `a_winit_app_runs_natively_on_the_host_and_matches_itself_through_the_bridge`).
- **An accessibility tree round trip:** met. `a_published_tree_arrives_intact_at_a_viewer` (`stack.rs`) checks a tree published through libap against the viewer's copy, node for node. pw-winit's AccessKit trees reach the viewer too (`a_winit_apps_accesskit_tree_theme_cursor_and_text_field_reach_the_viewer`).
- **Screen-reader scripts:** partly met.
  - A scripted screen reader standing in for Orca, on headless sway, reads and answers the permission prompt, the one first-party app with windows (`on_sway_a_scripted_screen_reader_answers_the_permission_prompt`).
  - It also reads bridged GTK and X11 apps (Stage 2).
  - The prompt passes the accessibility lint in its tests; an app that fails doesn't ship.
  - **Still a people test:** a person listening with Orca. Orca isn't installed here, and listening needs a speech synthesizer.

**Prove it performs:**
- **Native against bridged:** above.
- **Zero copy on the local path:** met (`docs/design/zero-copy.md`, AP/VP draft 38).
  - Apps commit whole buffers, and the host holds each until it's needed.
  - Local viewers that import them are passed the apps' own buffers.
  - The host counts every byte it copies (`hostctl stats`).
  - The gate's test reads 0 bytes copied: SDL's GL checkers to a viewer importing their GBM buffers (`an_sdl_apps_gpu_pictures_reach_a_compositor_uncopied`, `devices.rs`).
- **Where the numbers come from:** the developer's machine, bare metal, but shared with other work. The tests assert each comparison with a margin for noise, and the gate's comparisons hold under load: both paths run at once and are measured in turns, a row of ten clicks each, five times over, so the machine's load weighs on both alike (the host's CPU counted on each rig's own threads). Measured one after the other, as they were until 2026-12-16, the comparisons failed 6 runs in 8 with every core busy, and now and then in CI: native's host CPU or latency measured while the machine was busier than for bridged. The figures above should be measured again on a dedicated runner before they're quoted as performance.

## Build list

| Item | Status |
|---|---|
| libap, C ABI and Rust crate | Built and frozen at 1.0.0 (`lib/ap`, `lib/ap/include/pw_ap.h`) |
| SDL backend | Built (`backends/sdl`: video, OpenGL ES through EGL on GBM, audio and recording, clipboard, drops, cursors, text input) |
| winit backend | Built (`backends/winit`, pw-winit: winit-core 0.31's traits, no fork; clipboard and drag and drop, AccessKit, theme, cursors, text field) |
| Accessibility via AccessKit, published with `publish_a11y` | Built (`pw_winit::a11y::Adapter`, accesskit_winit's API) |
| Two or three first-party native apps | Partly built. There are two: the permission prompt (`apps/prompt`), which has windows, and the MCP server (`apps/mcp`), which drives apps through their trees. No terminal: the project adopts terminals and their standards rather than building one. The libap, SDL and winit test apps dogfood the API's other parts. |
| Local VP transport, no encoding | Built (`adapters/vp-local`: shared pictures, draft 32; apps' own buffers passed to importing viewers, draft 38; C: `pw_viewer_connect_local_importing`) |
| Guest viewer and portal backend hardened for migration step 2 | Built since the review (2026-12-11). The portal backend for apps outside the host, `xdg-desktop-portal-waymore` (`bridges/portal`, AP draft 39), offers the session's windows in the host's prompt and hands "something on the desktop" to the desktop's own backend (`docs/design/portal-backend.md`). The guest viewer is Stage 2's faithful one (`docs/design/coexisting.md`). |
| Hyprland plugin prototype | Not done. Blocked on a Hyprland to test in. Its foundations are built: zero copy through the C viewer SDK, which is the route the plan names for C++ compositors. |
| Audio in libap, with SDL and winit audio backends | Built. SDL's audio driver; for winit, which has no audio, pw-cpal, a cpal host (`backends/cpal`). Both play to the driving viewer and record its microphone (`docs/design/audio.md`, "Native apps' audio"). |
| Accessibility lint for every first-party app | Built (`pw_a11y::lint`, run on the prompt's windows in its tests) |

## Found and fixed while closing

- **The libap suite's finds:**
  - libap sent messages past the protocol's limits, which cost apps their connection (24 of 27 cases);
  - C apps were killed by SIGPIPE;
  - `Disconnected` wasn't sticky.
- **SDL polled every millisecond while waiting**, which made native clicks slower than bridged. It now blocks on libap and is woken with `pw_ap_wake`.
- **The winit checkers hid the difference they measured.** They tested every pixel against every click, which took most of a click's time on both paths. They now draw each square's first row and copy it down.

## Elsewhere

- **GitHub's CI:** it has failed every push since 2026-12-07, before the tests, as the Stage 2 review says (CMake 4 and the bundled Opus; missing system libraries). Local CI (`scripts/ci.sh`) runs every gate. Nightly runs need a dedicated runner.
- **Stage 2's remaining items still stand:** the external crypto review, the 72-hour soak and nightly parity runs.
