# Protocol questions settled before the Stage 1 schema

Design note, 2026-11-27. Covers the questions in `docs/plan.md`'s Stage 0 "Still to investigate" list that the other notes in this directory don't: one window at several viewer scales, screen sharing, popups and menus, the clipboard, focus stealing, a budget for launching apps remotely, and what 4K means for encoding. Each section gives a recommendation first, then the reasoning, with Stage 0 measurements from `spike/README.md` where they exist.

## One window, several viewer scales

**Recommendation: the app renders at the scale of the viewer the user is driving. Other viewers resample the frame, and the host downscales on the GPU before encoding for viewers at a lower scale.**

A window is one app instance, rendered once. When a 3× phone and a 1× monitor are both attached, the options are:

| Option | Sharp where | Cost | Problem |
| --- | --- | --- | --- |
| Highest scale of any attached viewer | Everywhere | 9× the pixels for the 1× viewer if the phone is merely attached | A passive phone in a pocket makes every frame 9× bigger |
| **Scale of the driving viewer** | For the person using it | Resampling on the others | Passive viewers may upscale (blurry) until they drive |
| Lowest scale | Nowhere on dense screens | Least | Blurry for most people |

The driving viewer already sets window sizes (decision 11), so it sets the scale too: one rule for both. A handover between viewers changes scale only after the new viewer has driven for a moment (say 2 s), so a stray tap doesn't make the app re-render. The host encodes per window per viewer (Components table), so a 1× viewer of a 3× window gets a GPU-downscaled stream, not the 3× pixels.

The magnifier (decision 18) asks for a higher scale only on the driving viewer; elsewhere it zooms the frame it has. A non-driving viewer's magnifier is blurrier, which is acceptable for a viewer nobody is typing on.

## Screen sharing in a host that doesn't composite

**Recommendation: capture offers windows, and a "session screen" that the host composites from the session layout record only while a capture is granted. Decision 2 becomes: the host never composites for display, but may compose a capture-only screen.**

Zoom, OBS, browsers and screenshot tools ask for "the screen". The host has none, and the options are:

| Option | Works with no viewer attached | Shows only session content | Matches what the user sees |
| --- | --- | --- | --- |
| Windows only | Yes | Yes | No "whole screen" choice at all; many apps expect one |
| Ask the driving viewer to composite and send back | No | No: a per-window viewer's screen includes local apps, which would leak into the session | Exactly |
| **Host composites from the layout record** | Yes | Yes | Yes for desktop mode; an approximation for per-window viewers (the session's own layout, not the viewer's) |

Capture must work when nobody is attached (recording a headless session, a stream that runs overnight) and must never include a viewer device's local apps, so the host does it. The compositor is a host module that runs only while a `screen_capture` grant is active; it reuses the encoder's GPU path and costs nothing otherwise. Per-window capture remains the default choice in the portal picker, since it's exact in every mode.

## Popups and menus

**Recommendation: two paths. Menus that are data (menu bars, context menus, simple dropdowns) travel as structured menus that the viewer draws natively and instantly. Everything else is a pixel popup that the viewer places, using positioner rules from the app.**

A menu at 150 ms RTT opens a round trip after the click, and every highlight change as the pointer moves is another round trip. Unlike typing, there's nothing to predict in pixels. But most menus are data: GTK and Qt build them from menu models, Electron from templates, and decision 4 already has apps send "actions" for viewer chrome. If AP carries menus as data (items, labels, icons, accelerators, checks, submenus, enabled state), the viewer shows a native menu immediately and sends only the chosen item. macOS's menu bar and DBusMenu already work this way. Toolkit backends (Stage 6) provide it for most apps; bridged apps keep pixel popups.

Pixel popups (custom dropdowns, autocompletion lists, tooltips, popovers) are placed by the viewer, because only it knows where the screen edges and other windows are. AP carries xdg-positioner-style rules relative to the parent (anchor rectangle, gravity, offset, flip/slide/resize allowed), the viewer computes the position against its screen, and tells the app the final geometry so it can re-layout if resized. The spike drew popups into the parent's frame and constrained them to the parent window: enough to judge menus in the blind A/B, but popups larger than their window are cut off, which a real viewer avoids.

## The clipboard and primary selection

**Recommendation: the host's clipboard broker takes a copy of everything copied, up to a size cap, so the clipboard outlives the app that copied. Primary selection is a separate AP selection; viewers without one emulate middle-click paste inside session windows. Content marked sensitive never leaves the driving viewer.**

- **Persistence.** On Wayland the clipboard empties when the source app exits, unless a clipboard manager copied it. The broker fetches each new selection eagerly in its preferred types up to a cap (say 16 MB per type, a few types), keeps it after the app exits, and fetches larger data lazily while the source lives.
- **Primary selection** (select to copy, middle-click to paste) is a second selection with the same broker. Linux viewers map it to their own primary selection; Windows, macOS and phones have none, so the viewer SDK offers middle-click paste between session windows only.
- **Across devices.** The session clipboard syncs to the driving viewer's device clipboard. Types marked sensitive (password managers already set `x-kde-passwordManagerHint`) stay in the session and are never synced to devices or kept after the app exits.
- **Clipboard managers** get a `clipboard_history` capability (decision 8), rather than reading every selection by being focused.

## Focus stealing

**Recommendation: activation tokens, as xdg-activation does. A window may take focus only with a token minted from a recent user input on the driving viewer (or passed from another app that had one); otherwise it's marked as demanding attention and the viewer flashes or badges it.**

Without a rule, a slow-starting app grabs the keyboard mid-sentence; with Wayland's strict rule, apps launched from a terminal never get focus. Tokens minted by input and handed through launches (the host can pass one to apps it starts, and `hostctl` can mint one) give the launched app focus and nothing else. Tokens from a non-driving viewer's input are valid only for windows that viewer shows.

## A budget for launching apps remotely

**Recommendation: launching an app on the host should take at most two round trips plus 100 ms longer than starting it locally, from the request to its first full frame.**

In the blind A/B, foot launched on attach appeared 507 ms and 745 ms after Enter at 150 ms RTT (the larger one included a viewer start-up delay since fixed), against about 150 ms for foot to start locally. That's about 360 ms over local, roughly two round trips plus 60 ms: connect or request (one round trip), then the resize round trip before the window may show (finding 42). Requesting the viewer's window size with the launch would remove the second round trip.

## What 4K means for encoding

**Recommendation: encode only damaged regions, convert colour on the GPU from a dmabuf, and add 4K rows to the budgets.**

At 3840×2160 the spike's bandwidth was fine (3–4 Mbit/s scrolling, 4 Mbit/s video) but encode took 10–22 ms per frame and scrolling used 80% of a host core (finding 43). The work is whole-frame: copying the buffer, hashing and XORing every row (zstd), converting colour on the CPU (H.264). Apps already report damage (a terminal changes a few rows per frame), so AP frames carry damage rectangles and the lossless codec touches only those rows. For video codecs, GPU colour conversion from the app's dmabuf removes the CPU copy and conversion. Proposed budget rows: encode ≤ 4 ms p95 at 1080p and ≤ 8 ms at 4K for a full-frame change, ≤ 2 ms for a typical damaged update at either size; bandwidth at 4K: scrolling ≤ 8 Mbit/s, video ≤ 15 Mbit/s.
