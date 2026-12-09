# Stage 2 exit review

2026-12-09. Stage 2's exit criteria, its gates and its build list (`docs/plan.md`, "Stage 2 — Session semantics"), each with what shows it and what's left.

**Verdict: not yet exited.** Everything that can be checked on this machine passes. Three things need more than this machine:
- the external review of the crypto design, which needs a reviewer (the packet is ready: `docs/design/crypto-review.md`);
- the 72-hour soak, which needs a dedicated runner (the harness is ready and a 20-minute run is flat);
- the nightly runs of the parity suite, which also need a dedicated runner (GitHub's runners fail before the tests, below).

## Exit criteria

| Criterion | Status | Evidence |
|---|---|---|
| Chaos tests pass | Met | `testkit/tests/chaos.rs`, through the real adapters: outages of 5 s, 12 s (60 s by hand, and 1 hour is the same path), the viewer's address changing (also while frames stream), a viewer dying mid-frame, a viewer process killed mid-frame over QUIC and over the local socket. `coexisting.rs`: a bridge killed beside a native app. The app survives every case, and the next viewer gets the latest picture and working input (`docs/design/session-semantics.md`, "Chaos"). |
| Security tests pass | Met, apart from the external review | `testkit/tests/devices.rs`: an unpaired device and a wrong code are refused, a view-only device's click never reaches the app, a revoked device is cut off mid-session and its spent code can't bring it back, and a restarted host keeps its key and pairings. The auth handshake (`handshake`) and the TLS handshake under it (`tls_handshake`) are fuzz targets, run on stable in every CI run and under cargo-fuzz where nightly is installed. New on 2026-12-09, from the crypto packet's findings: early data beyond the Hello waits for the handshake (contract test), the local proof goes only to hosts on this machine, activation tokens are HMAC-SHA256 under a random key, and connections that never say Hello are closed in 10 s. |
| External review of the crypto design | Not met | Needs a person. The packet: `docs/design/crypto-review.md` (scope and threat model, every mechanism with `path:line`, 16 suspected weaknesses with what has been fixed since, 12 questions, how to run it). |
| Soak tests pass | Partly met | `testkit/tests/soak.rs`. The in-process soak (10 minutes, 150 attaches) was flat once the viewer's tile cache filled. The multi-process soak (host, bridge, GTK app, foot, headless sway, reference viewers started, typed through and killed again and again) ran 20 minutes. Memory was flat, and it found key repeat running on in the bridge's apps. Run again after the fix (20 minutes, 145 viewers), memory was flat and typing reached the entry in 141 attaches. A 40-minute run kept its logs (281 of 289; memory flat). Its misses came from the bridge dropping modifiers sent without their keys (Ctrl+A typed "a"), now fixed, and from the soak's own virtual keyboard. Under load, 52 of 52 since then (`docs/design/session-semantics.md`). The 72 hours need a dedicated runner. |
| Reattach budget | Met | Re-measured 2026-12-09 with device certificates in the handshake and the early-data gate. Release builds, foot through the bridge, `pw-probe --reattach 9` (8 attaches timed), the spike's netsim for 150 ms. Warm (0-RTT): 4.7 ms on loopback, 157.9 ms p50 (158.6 max) at 150 ms. Cold: 7.6 ms and 313.2 ms (314.8 max). Budget: 300 ms on a LAN, 1 s at 150 ms. |
| Idle-cost budget | Met | Detached, the host encodes nothing and its apps get no frame callbacks. Measured with an animating GTK 4 window through the bridge: host, bridge and app all use 0 CPU while detached (`session-semantics.md`, "Attachment states"). Hidden windows cost the same as detached ones. |
| Memory budget (flat over 72 hours) | Partly met | Over two 20-minute multi-process runs, after the first 5 minutes the fitted growth was +0.16 and +1.17 MB for the host (133.5 and 137.4 MB) and +0.01 MB for the bridge (28.8 and 28.9 MB), and their descriptors and threads didn't change. The 72-hour run is what's left. |

## Gates

**Prove it works:**
- **Chaos, security and soak tests:** above.
- **Multi-viewer scripts:** two viewers sizing windows (the driver's sizes apply, others scale), focus handoff releasing held keys and buttons, and conflicting input in arrival order. These are covered by session tests and a simulation property over 200 seeds, where nothing is left held at the app (`session-semantics.md`, "Several viewers"). Desktop-mode mirroring (draft 30) and seats of their own (draft 29) are on top.
- **The workflow parity suite v0** (`scripts/parity.sh`, `docs/design/parity.md`): every workflow with a check passes; the gaps are listed. It runs in every local CI run. **Partly met:** nightly needs a dedicated runner. GitHub's runner has failed every push since at least 2026-12-07: `audiopus_sys` builds its bundled Opus with a CMake file that CMake 4 refuses, and the runner lacks the system libraries (Opus, FFmpeg, PipeWire, Wayland, GTK) that the end-to-end tests need anyway.
- **Accessibility:** a scripted screen reader standing in for Orca, on headless sway as the guest viewer's desktop, reads a bridged GTK entry through AT-SPI, as a Wayland app and as an X11 app. It finds the window and its tree and hears focus, key echo and the caret (`coexisting.rs`, `docs/design/accessibility-over-network.md`). Audio follows the driving viewer, and a viewer attaching again gets the streams (session tests). **Still a people test:** a person listening with Orca.

**Prove it performs:**
- **Reattach, idle cost and memory:** above.
- **Network migration:** the viewer's address changing three times keeps the connection, and a click is answered each time, also while a window streams noise at 60 fps. There is no reconnect (`chaos.rs`).

## Build list

| Item | Status |
|---|---|
| Attachment states and persistence across viewer crashes and network loss | Built (VP draft 13; chaos tests) |
| Multi-viewer: per-viewer focus and seats, input conflicts, sizing | Built (session core; seats draft 29; desktop-mode mirroring draft 30) |
| Desktop mode: full screen, keyboard grab, mirrored layout, authority to the driver | Built (`pw-viewer --desktop`) |
| Theme record as session state, "follow this device" | Built (drafts 16, 27, 28) |
| Clipboard broker and capability broker | Built (`modules/clipboard`, `modules/permissions`, the prompt) |
| Device identity: keys, pairing, roles, revocation, end-to-end encryption | Built (draft 14; QUIC with TLS 1.3 end to end, no relay) |
| Connection migration | Built (QUIC migration; chaos tests) |
| Control channel and hostctl, capabilities through the broker, grants kept | Built (drafts 12, 15, 21) |
| `hostrun --ssh` | Built (`testkit/tests/remote.rs`) |
| Rootful X11 desktop mode | Built (`hostrun --x11-desktop`) |
| Accessible legacy apps (AT-SPI to AP trees) | Built (Wayland and X11 through the bridge) |
| Audio bridge and routing; microphone behind its capability | Built (`docs/design/audio.md`, draft 17) |
| Assistive technology role, grantable at setup or from the login screen | At setup (`pw-host --grant`). From the login screen waits for a login screen, which arrives with the shell (Stage 5). |

## Found and fixed while closing

- **Key repeat ran on in bridged apps.** The multi-process soak's typing failed in 59 of 136 attaches: the bridge still told apps to repeat held keys, which decision 23 forbids. The viewer SDK now repeats keys as an input aid and the bridge tells its apps not to (`docs/design/input-aids.md`).
- **Five weaknesses the crypto packet suspected**, fixed (W1, W2, W5, W7) or documented (W9, W10), listed at the head of its section 3.

## Left after exit (not exit criteria)

Tray icons and media controls from bridged apps (they need protocol, so a remote viewer can show them); Flatpak's session helper; drags on seats of their own; winit popups, the clipboard and drag and drop under X11; clicks and cursors in the nested-compositor tests (a virtual pointer).
