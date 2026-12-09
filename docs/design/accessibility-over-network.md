# Accessibility over the network

Design note, 2026-11-27. Answers the plan's open question on two screen readers and part of the Stage 0 tree-size item; touches decisions 18 and 19 and the Stage 1 schema.

## Recommendation

Stretch Chromium's and Firefox's cross-process design across the network: the viewer mirrors each remote window's tree and answers every synchronous screen-reader query from it. Actions (click, set value, select text, scroll, expand) go to the app asynchronously and return "accepted" at once. Use AccessKit's node, role and action vocabulary for the AP/VP tree schema and feed AccessKit's platform adapters on each viewer. Its `TreeUpdate` is serde-serialisable, and since January 2026 it grafts subtrees from separate producers. Don't copy its whole-node replacement onto the wire, though. Use property-level diffs, a stateful serializer per viewer on the host, and windowed text geometry, or large apps break the 20 kbit/s budget. When the driving viewer runs its own screen reader, that reader speaks and gets keys first. Host-side Orca then stays silent for that viewer and skips its key filter. Host Orca speaks only for viewers that have no screen reader of their own.

## What the mirror holds, and what round-trips

Chromium dropped proxying platform calls to the renderer (deadlocks, latency) and answers them "using solely the information in that cache". Firefox's Cache the World rewrite did the same, and got up to 20 times faster on huge tables. At 150 ms RTT, with dozens of calls per utterance, there is no alternative.

| Answered locally from the mirror | How |
|---|---|
| Role, name, description, value, states, relations, actions offered | Node properties (AccessKit `Node`) |
| Text by offset, character, word and line | `TextRun` children with `character_lengths` and `word_lengths`. Line = run. |
| Bounding box of any text range | Run bounds plus `character_positions` and `character_widths`, as Chromium does with inline text boxes |
| Text attributes, spelling errors | Font, size, weight, colours, decorations and `is_spelling_error` on runs |
| Element bounds, offscreen state | Bounds relative to an offset container, plus scroll and transform, so a scroll resends one node |
| Tables, lists, levels | Row and column counts, indices, spans and headers; position in set; level |
| Live regions | `live` politeness, atomic flag, and the diff itself as the change |
| Hit test (touch, mouse) | Answer from bounds, then ask the app for an exact hit test; later points inside the exact box reuse it (Chromium's method) |

| Round-trips to the app | Viewer behaviour |
|---|---|
| Click/invoke, focus, set value, set or replace text selection, increment/decrement, expand/collapse, scroll (by page, into view, to point), context menu, tooltips, custom actions | Return success if the node offers the action, as Chromium does. Apply focus and selection changes to the mirror optimistically and reconcile when the delta arrives. |
| Mirror tiers not yet sent (below) | Answer with what is held, and request the rest |

**AccessKit fit.** AccessKit's schema is derived from Chromium's. A `TreeUpdate` carries changed nodes, a `tree_id` and the focus. Adapters keep the whole tree (`accesskit_consumer::Tree`) and answer from it, including hit tests (`node_at_point`). `ActionRequest`s come back for the viewer to forward over VP. Nothing requires the producer to be in the same process. A maintainer points to a Unity game that sends JSON tree updates across FFI (#523), and multi-tree support (PR #655) targets separate producers. The viewer's chrome (decision 5) becomes the root tree, with the remote window grafted under it as a subtree, so IDs never collide. Gaps: no "rich text or hypertext" yet, the web adapter is only planned, AT-SPI relations such as `embeds` are missing (#778), updates replace whole nodes, and malformed updates panic.

## Two screen readers: one speaker per viewer

All the prior art runs a second reader on the remote machine. JAWS remote access needs copies on client and server, and the remote copy sends output to the local one over TCP. NVDA's RDAccess must be in NVDA "on both the client and the server" (RDP, Citrix, Horizon). Microsoft's Cloud PC guide starts Narrator inside the session. In macOS 26 Screen Sharing, VoiceOver is "temporarily enabled on the remote device" and is silent there by default, and the local VoiceOver "changes its pitch" while you're on the remote Mac. UIA Remote Operations and macOS's `NSAccessibilityRemoteUIElement` only batch or proxy calls on one machine.

Rule, per viewer:

| Driving viewer | Who speaks | Who sees keys first | Host Orca (AT role) |
|---|---|---|---|
| Device screen reader on | Device reader, from the mirror | Device reader (its OS hooks run first), then viewer, then host, then app | Muted for this viewer: its speech isn't routed here, and it doesn't pre-filter keys from this viewer |
| No device reader (thin viewer, a browser without one, bare-metal shell) | Host Orca, its speech routed to this viewer as audio (decision 20) | Host Orca via the AT role | Active |
| User opts into host Orca on a device that has a reader | Host Orca | User toggles the device reader's pass-through | Active. The viewer shows a one-node tree ("remote window, host screen reader active") so the device reader has nothing to read twice. |

The viewer reports `screen_reader: on | off | unknown` in VP attach state and updates it live. Each OS has a query: `SPI_GETSCREENREADER`, `NSWorkspace.isVoiceOverEnabled`, `UIAccessibility.isVoiceOverRunning`, `AccessibilityManager.isTouchExplorationEnabled`, and AT-SPI's `ScreenReaderEnabled`. Browsers can't detect a screen reader, so there it's a user setting. Host Orca's speech is an audio stream tagged `assistive`, so routing can drop it per viewer. Non-driving viewers' readers read their own mirrors.

**Login and prompts.** A remote viewer authenticates in its own native UI, which the device reader already handles. Host-made prompts (permission broker, lock screen, first-run) are published as trees by a host-internal AP client, with a `system` flag apps cannot set. Viewers announce them distinctly ("System: ...") so apps can't spoof them. A device reader never needs decision 19's grant, since it reads only what the viewer may already show. The pre-login grant matters only for host-side AT, such as Orca on the bare-metal shell.

## Sizes and bandwidth

There are almost no published tree sizes. We measured headless Chromium 155 with `getFullAXTree`. "Compact" is a rough binary encoding: about 15 bytes of structure per node, text stored once, one byte per character offset, then zstd. Bounds were zero-filled, so real data will compress worse, perhaps twice as large.

| Page | Nodes | Of which inline text boxes | Unique text | Compact, raw / zstd |
|---|---|---|---|---|
| Wikipedia "United States" | 52,360 | 19,173 | ~270 KB | ~1.3 MB / ~0.28 MB |
| Rust `Vec` docs | 60,111 | 30,357 | ~230 KB | ~1.4 MB / ~0.22 MB |
| Hacker News front page | 1,466 | n/a | ~4 KB | 29 KB / 6 KB |
| BBC News front page | 1,894 | n/a | ~12 KB | 49 KB / 12 KB |

Desktop apps measured over AT-SPI (`spike/scripts/a11y-measure.py`, apps running inside the spike host at 1920×1200, 2026-11-27). "JSON" is each node as JSON (role, name, description, states, bounds, full text), summed; events were counted while the spike's probe typed into the app at about 6.7 keys a second.

| App | Nodes | Text in tree | JSON | Events while typing | Mostly |
|---|---|---|---|---|---|
| LibreOffice Writer, 100 KB document | 2,147 (781 menu items: the whole menu structure is exposed) | 12 K characters (visible pages only) | 348 KB | 30/s (≈4.5 per key) | state, text, caret, selection changes |
| VS Code (Electron), 1,667-line file | 265 (editor paginated) | 45 K characters | 63 KB | 152/s (≈23 per key) | state changes (99/s) |
| Nautilus (GTK 4), folder of 2,000 files | 231 (list virtualised: visible rows only) | — | 33 KB | 50/s (typing filters the view) | children and state changes |

Desktop apps keep their trees small by exposing only what's visible (LibreOffice pages, VS Code's paginated editor, GTK 4's virtualised lists); browsers are the outlier at 50–60 K nodes. The cost to design for is churn: tens to 150 events per second while typing, most of them state changes that a per-frame, property-level diff would coalesce. VS Code's editor uses "a strategy based on text pagination" for screen readers, so only a page of the file is in the tree at once.

- **Initial load.** A large page's tree takes under 0.5 s at 10 Mbit/s but 2 to 4 minutes at 20 kbit/s.
- **Typing with whole-node updates.** AccessKit stores positions and widths as `f32`. Resending a 100-character run costs about 1.1 KB per keystroke, or about 70 kbit/s at 8 keys/s. That is 3.5 times the budget.
- **Typing with splice diffs.** About 30 bytes per keystroke plus about 50 bytes of IP, UDP and QUIC framing per packet, coalesced per frame, comes to about 6 kbit/s.
- **Speech is slow.** At 500 words a minute a reader consumes about 0.4 kbit/s of text, so prefetching for "read all" is cheap.

Mirror tiers keep large apps in budget. Chromium does the same: `AXMode` makes inline text boxes optional, loadable "on-demand, asynchronously" per node (`kLoadInlineTextBoxes`).

| Tier | Contents | When |
|---|---|---|
| Skeleton | Every node in every window: role, name, states, structure, bounds | Always |
| Focus closure | Focused node, its ancestors, siblings and the active dialog, with full properties | Pushed in the same message as every focus change |
| Text | Full text of the focused document, no per-character geometry | After focus settles |
| Geometry | Runs with per-character metrics, positions quantised to u16 in 1/8 px | Visible region plus about one screen either side, or on request |

A stateful serializer per viewer (like Chromium's `AXTreeSerializer`) knows what each mirror holds, so the focus closure costs tens of bytes and meets RTT + 50 ms. A lost packet on a reliable stream adds an RTT, so also send focus changes and announcements as duplicated datagrams, as the spike does for input.

## Spike results (2026-12-01)

Built in the Stage 1 workspace as a draft of the schema (AP/VP draft 3: `A11yTreeUpdate`, `A11yActionRequest`, nodes in AccessKit's vocabulary). The Wayland bridge reads each app's AT-SPI tree (`bridges/wayland/src/a11y.rs`); the host keeps a mirror per window and relays updates and actions; the viewer SDK keeps its own mirror and the reference viewer serves it to the platform through AccessKit (`adapters/desktop-window/src/a11y.rs`). Both mirrors check every update (`crates/a11y`). Measured with Nautilus (GTK 4, ~170 nodes) in the bridge, the probe typing into it, and a scripted screen reader (`scripts/a11y-reader.py`, an AT-SPI walk timing each query, then a click) against the viewer.

| Measure | Loopback | 150 ms RTT |
|---|---|---|
| Screen-reader queries on the viewer (role, name, states, extents, children: ~995 per walk of 168 nodes) | p50 0.055 ms, p99 0.126 ms | p50 0.066 ms, p99 0.121 ms |
| Keypress to tree update on the viewer | p50 32–34 ms, p99 68–70 ms | p50 174 ms, p99 183–189 ms |
| Keypress to picture, same runs | p50 2.4–3.0 ms, p99 28–31 ms | p50 229–234 ms, p99 475–478 ms |
| Click from the viewer's screen reader until the tree shows its effect | ~535 ms | ~569 ms |
| Tree bytes per keypress (whole-node updates) | ~2.0 KB | ~3.7 KB |
| First tree | 8.5 KB, read in 70–90 ms | same |

What it shows:

- **The mirror works.** Every query a screen reader makes is answered locally, at memory speed, whatever the RTT. No query crossed the network.
- **Trees arrive ahead of video at distance.** At 150 ms the tree update reached the viewer 55 ms before the picture at the median and ~290 ms before it at p99: updates are small and ride the control stream, untouched by frame backpressure. On loopback the tree trails the picture by ~30 ms, which is the bridge's AT-SPI round trips to a busy app.
- **Whole-node updates are too big.** 2–3.7 KB a keypress is 110–200 kbit/s at 6.7 keys/s, 5–10 times the 20 kbit/s budget. Property-level diffs with text splices (Suggested changes) are needed, as estimated above.
- **AT-SPI is a firehose with gaps.** Nautilus emits ~260 events per keystroke while filtering its list. Re-reading the window on events about unknown nodes took ~300 ms against the busy app; refreshing only nodes the tree knows (a new node always arrives through its parent's children-changed event) brought updates to 32 ms. Nodes move between parents within one batch, so the bridge repairs its model (one parent per child, no dangling children) before sending.
- **Strict validation catches real bugs, but closing the app is too harsh.** The host's check caught the bridge's reparenting bug and closed the bridge's connection, taking every window it served. A broken tree should instead reset that window's tree and ask the app for a fresh one.
- **Actions work end to end** (viewer AccessKit, VP, host, AP, bridge, AT-SPI): a click took effect and came back in ~0.5 s, dominated by the app opening its menu and the bridge's reads. GTK 4 refuses `Component.GrabFocus` on some widgets (NotSupported), so focus needs a fallback.
- **Gaps for the text tier:** only editable fields' text is sent (no runs or per-character geometry), so character and word navigation in remote text fields won't work yet. AccessKit on Linux exposes trees only while `org.a11y.Status.IsEnabled` is set (screen readers set it).
- **A client pitfall:** the bridge's AT-SPI connection stalled until its event stream was drained in its own task: zbus stops reading a connection, method replies included, when a message stream's queue is full, and the desktop's own apps keep the accessibility bus busy (`docs/upstream.md`).

Not done: a person listening with Orca. The plumbing is in place: start the host, the bridge with an accessible app, and `pw-viewer`, then Orca.

## The schema (2026-12-01, draft 4)

What the spike's findings turned into (`proto/schema/common.proto`, `crates/a11y`):

- **Property-level changes.** A node change sets only the properties that changed (a new node starts from none) and clears others by field number; values change by splices counted in Unicode scalar values. Bridges diff against what the host already has and send nothing for nodes that didn't change. A new subtree shaped exactly like one removed in the same batch takes over the removed ids (keyed diffing for toolkits that rebuild rows as new objects).
- **Text tier.** Editable fields carry their text as AccessKit text runs: one per line, at most 255 characters (AccessKit's word starts are bytes), with each character's UTF-8 length and the word starts, and a caret and selection as positions in the runs.
- **Trees only for screen readers.** A viewer says when its own screen reader starts or stops (`ScreenReader`); the host sends it whole trees when it starts and changes while it runs, and nothing otherwise, so viewers without one pay nothing. The same flag is what decision 19's one-speaker rule needs.
- **Resync instead of disconnect.** A change that doesn't hang together drops the window's tree (viewers get it empty) and asks the app for it whole (`A11yResync`).
- **Checked before AccessKit sees it.** The mirror also checks text runs (character lengths sum to the value and fall on character boundaries, word starts in order, selections inside runs), after an empty run without a value crashed AccessKit's consumer in testing.

Measured with the same probe and scripted screen reader:

| | Loopback | 150 ms RTT |
|---|---|---|
| Typing into a text view (zenity), tree bytes per keypress | 109 | 109 |
| ... at 6.7 keys/s | 5.8 kbit/s | 5.8 kbit/s |
| ... keypress to tree update, p50 / p99 | 15.9 / 19.0 ms | 166.0 / 169.9 ms |
| ... keypress to picture, p50 / p99 | 14.7 / 23.2 ms | 163.5 / 171.7 ms |
| Nautilus, a and Backspace (search opens and closes every key), bytes per keypress | 1.27–1.33 KB (was 2.0) | 3.0–3.3 KB (was 3.7) |
| Screen reader reading the remote text field (text, caret, character and word at the caret) | — | correct, 0.4 ms |

Typing text is well inside the 20 kbit/s budget, near the estimate above (~6 kbit/s). Nautilus's search pattern stays expensive because the window genuinely changes: each keystroke swaps the header bar between path and search and refilters the grid, ~16 new nodes a key; recycling matched only 1–3% of them (the old nodes leave in an earlier batch than their replacements arrive). Budget for structural churn as well as text: it's the price of an app that rebuilds its UI.

## Suggested changes

- **Decision 18.** Replace "carried ahead of video" with the mirror contract: viewers answer every synchronous platform query locally, actions are async, and trees arrive in the tiers above. Add host-made prompts as `system` trees.
- **Tree errors.** A tree update that doesn't hang together resets that window's tree and asks the app for a whole one (a resync message), rather than closing the connection (a bridge serves many windows).
- **Decision 19.** Add the one-speaker rule. The AT role's key pre-filter applies per input path, not globally, and is skipped for viewers that report an active screen reader. AT speech is a tagged audio stream.
- **Stage 1 schema:**
  - AccessKit's roles, properties and actions as the vocabulary, versioned with the protocol.
  - Property-level diffs, with splices for text and number arrays. Integer, relative coordinates (offset container, scroll, transform).
  - `a11y_subscribe(window, tier)` and `a11y_request(node, tier | text_range | hit_test)`.
  - Action requests with IDs and async results, failures included.
  - Explicit announcements (UIA notifications and their equivalents).
  - `screen_reader` in viewer attach state; `system` flag on host trees.

## Risks

| Risk | Mitigation |
|---|---|
| AccessKit lacks rich text and hypertext, which documents and browsers need | Contribute upstream and log it in `docs/upstream.md`; Stage 2 gate on a browser page |
| A malformed update panics AccessKit's consumer, and apps are untrusted | The host validates every app update. Upstream a fallible `update`. |
| AccessKit's Windows adapter is UIA-only. NVDA and JAWS read web-style documents best through IAccessible2. | Test browser content with NVDA and JAWS early |
| The browser viewer has no AccessKit adapter, and a hidden ARIA DOM can't give caret-level geometry | Build the DOM mapper ourselves; accept a weaker experience there |
| AT-SPI bridges must crawl a pull API with patchy events | Crawl the focus closure eagerly and re-crawl on focus |
| Memory for 50,000-node mirrors on phones | Tiers; evict off-screen geometry |

## Sources

- AccessKit: [repository and README](https://github.com/AccessKit/accesskit), plus `ARCHITECTURE.md` and `accesskit/src/lib.rs` at commit 0977e03 (2026-11-22); [PR #655, multiple tree support](https://github.com/AccessKit/accesskit/pull/655); [issue #523, serialisation](https://github.com/AccessKit/accesskit/issues/523); [issue #778, embeds](https://github.com/AccessKit/accesskit/issues/778); [docs.rs](https://docs.rs/accesskit/latest/accesskit/)
- Chromium: [accessibility overview](https://chromium.googlesource.com/chromium/src/+/main/docs/accessibility/overview.md); [How Chrome Accessibility Works, part 2](https://chromium.googlesource.com/chromium/src/+/main/docs/accessibility/browser/how_a11y_works_2.md) and [part 3](https://chromium.googlesource.com/chromium/src/+/main/docs/accessibility/browser/how_a11y_works_3.md); [`ax_mode.h`](https://chromium.googlesource.com/chromium/src/+/main/ui/accessibility/ax_mode.h); [`ax_enums.mojom`](https://chromium.googlesource.com/chromium/src/+/main/ui/accessibility/ax_enums.mojom); [`remote_accessibility_api.h`](https://chromium.googlesource.com/chromium/src/+/HEAD/ui/base/cocoa/remote_accessibility_api.h) (macOS's private `NSAccessibilityRemoteUIElement`, a same-machine token proxy)
- Mozilla: [Cache the World wiki](https://wiki.mozilla.org/Accessibility/CacheTheWorld); [Firefox 113 accessibility performance](https://blog.mozilla.org/accessibility/firefox-113-accessibility-performance/)
- Microsoft: [Microsoft-UI-UIAutomation (Remote Operations)](https://github.com/microsoft/Microsoft-UI-UIAutomation), which batches cross-process UIA calls on one machine; [NVDA commit on remote operations for WDAG and RAIL](https://app.semanticdiff.com/gh/nvaccess/nvda/commit/7e31f30f57bf0f0e04e7a65dec9acffb4b88ec18); [screen reader with a Cloud PC](https://support.microsoft.com/en-us/accessibility/windows/use-a-screen-reader-to-initiate-connection-to-a-cloud-pc)
- [RDAccess](https://github.com/nvdaaddons/rdAccess); [JAWS remote access setup (SAST)](https://sastltd.zohodesk.eu/portal/en/kb/articles/remote-access-information-for-jaws); [NVDA user guide](https://download.nvaccess.org/documentation/userGuide.html) (Remote Access introduction only)
- [Apple: VoiceOver with Screen Sharing](https://support.apple.com/guide/voiceover/vodff6b84a32/mac)
- Our measurement: headless Chromium (`--force-renderer-accessibility`, 1280x900), CDP `Accessibility.getFullAXTree`, 2026-11-27

## The remaining tiers (2026-12-01, draft 7)

What the rest of decision 18's tiers turned into, and what measuring them found.

- **Focus closure.** Screen-reader viewers get whole trees, so the closure of a focus move (the node, its ancestors, siblings, the dialog) is already in the mirror, or arrives in the update that carries the move. The host numbers each window's tree updates (`seq`). It also sends each focus move as a datagram (`A11yFocusChanged`: window, node, seq), repeated at 0, 8 and 24 ms like input. A viewer moves its mirror's focus at once when it holds the node and hasn't applied that update yet. Until the update itself arrives, older updates don't move focus back.
- **Geometry tier.** Per-character geometry goes only to text runs a viewer asks about (`A11yGeometry`): those in view or within a screen of it, once each. The host passes the request on to the app, checked against its tree (`A11yGeometryRequest`). The app answers with an ordinary tree update.
  - **Encoding.** Each character's start and advance, in 1/8 logical pixels from the start of the run, as u16s. Positions are left out when each character starts where the one before ends, the usual case. Widths change by splices, like values.
  - **Freshness.** Geometry belongs to the text it was measured on: a change to a run's text that doesn't also set geometry drops it.
  - **Runs follow screen lines.** AccessKit lays a run's geometry along one screen line, so a line the toolkit wraps splits into a run per screen line (`text_runs_at`).
- **Announcements** (`A11yAnnounce`, polite or assertive) go from the app to viewers whose screen reader runs. The reference viewer says them through a live region under its window node, which AccessKit turns into each platform's announcement. The bridge forwards AT-SPI's `Object:Announcement`.
- **System windows.** A client the host runs itself (`Event::SystemAppConnected`) has its windows marked `system` in `WindowAdded`, and its announcements too; nothing in AP can set it. The reference viewer titles such windows "System: …", for the title bar and screen readers alike. No host-made prompt exists yet; the permissions module brings the first.

Measured with zenity's text view (GTK 4) in the bridge, the scripted reader on the viewer (`scripts/a11y-reader.py <viewer pid> <app pid>` now compares geometry), the probe, and `lib/ap/examples/announce.rs`:

| | Result |
|---|---|
| Character-extent queries on the viewer | 0.07–0.12 ms each, answered from the mirror |
| Geometry against the app's own extents (logical px) | every character within 0.33 px (the viewer's physical pixels, rounded); still exact after typing |
| Typing at the end of short lines (tree bytes a keypress, geometry kept current) | 126 B, about 6.8 kbit/s at 6.7 keys/s |
| Typing at the end of a 200-character line the toolkit wraps | 211 B (713 B before runs followed screen lines) |
| Keypress to tree update, loopback | p50 14–20 ms, p99 16–34 ms |
| Focus moves at 150 ms RTT, 5% loss in bursts of 3 (80 Tab presses): mirror moved / stream update | p50 165.7 / 165.7 ms, p95 173 / 324 ms, p99 193 / 333 ms |
| Same, no loss, or 5% independent loss (40 presses each) | identical, p99 168 ms (no stream packet carrying a move was lost) |
| Announcements on the viewer's AT-SPI bus | each one, `object:announcement` with the app's text, politeness 1 for polite and 2 for assertive |

Findings:

1. **GTK 4's "window" coordinates start at the window geometry, not the surface.** The bridge subtracted the client-side shadow's offset from every bound, so all of them were 20 px up and left. Toolkits differ: GTK 3's frame includes the shadow. The bridge now checks the frame's extents against the picture's size when it finds a window's tree, and takes the frame's origin if they match.
2. **Toolkits put a run's trailing line break at the start of the next line.** Measured naively, it stretched a run's bounds over two lines. The break now sits, zero-width, at the end of its line.
3. **Wrapped lines broke geometry and cost.** A run spanning several screen lines had positions that restarted at each wrap. AccessKit read them wrongly (18 px off), and they couldn't be left out (713 bytes a keypress). The bridge now learns screen-line starts from the extents it measures and splits runs there. The starts move through edits, and are added or dropped as measuring finds them stale. A changed split costs one extra read of the field.
4. **One update per edit.** Measuring wanted runs after sending the text change cost a second update per keypress (177 B). Measuring inside the same flush, and keeping a run's line bounds across edits, sends one (126 B).
5. **AccessKit details.** It reads geometry only along a text direction, which AP doesn't carry yet, so runs are taken as left to right. Its AT-SPI adapter names a `Label` from its value, not its label, so a live region whose label changed announced nothing.
6. **What the datagrams buy.** On loss in bursts, a focus move's stream packet may need a resend, a round trip. The datagram copies took the tail from 333 to 193 ms at 150 ms RTT. Without loss they change nothing, and cost about 100 bytes a move.

Still to come: text direction on the wire; geometry for read-only text (only editable fields have runs); hit-testing requests; a host-made prompt through `SystemAppConnected`; and a listening test with Orca.

## The accessibility lint (2026-12-08, Stage 3)

Stage 3 asks that every first-party app pass a lint: every control has a name, a role and keyboard focus, and an app that fails doesn't ship. `pw_a11y::lint::lint` checks a window's tree as a viewer mirrors it, so it sees what assistive technology gets, whatever toolkit or language drew the window.

- **Every node** has a role. Nodes unreachable from the root never get this far: the mirror drops them.
- **Every control** has a name, a size and keyboard focus. Controls are the interactive roles (button, check box, text input, slider, list option, menu item, tab and the rest of AccessKit's) and any node with a click or set-value action, whatever its role. Keyboard focus means the focusable state plus the focus action.
  - Disabled controls need no focus, since toolkits skip them in the focus order.
  - Offscreen controls (a list scrolled past them) need no size.
- **The focus** isn't on a control that can't take it.

Where it runs: the permission prompt's end-to-end tests (`testkit/tests/prompt.rs`) lint both its dialogs, the request and the window picker, as a viewer with a screen reader receives them. A mutation check (taking the focus action off its buttons) fails them with both buttons named. `pw-prompt` is the only first-party app so far. The libap examples are test apps: `paint` and `click` publish no tree at all and would fail. Each new first-party app gets the same check in its own end-to-end test.

Not yet: a way for third-party developers to lint their windows in a running session, such as a `hostctl` command (the control channel doesn't carry trees yet); and checks the static lint can't make, such as whether Tab reaches every control in order (the prompt's tests drive its keys separately).

## A scripted screen reader on the guest viewer (2026-12-09, Stage 2)

Stage 2's accessibility criterion asks for Orca on the guest viewer's desktop to read a bridged GTK app and a bridged X11 app, with focus, text cursor and key echo working. Two tests in `testkit/tests/coexisting.rs` check it, with a scripted reader standing in for Orca (`testkit/apps/screen_reader.py`; Orca isn't installed on the machine and would need a speech synthesizer to listen to):
- **The desktop:** headless sway. Its keyboard is wtype's virtual one.
- **The buses:** the test's own bus is both the session bus and the accessibility bus, with at-spi2-registryd on it. The reader plays the accessibility bus launcher there (`org.a11y.Bus`: the bus's address, with `IsEnabled` and `ScreenReaderEnabled` true), which is how a running Orca tells apps and the viewer's AccessKit that a screen reader is on.
- **The session:** the reference viewer on sway attached to a host whose bridge runs a GTK 4 entry. The entry runs as a Wayland app, or (`GDK_BACKEND=x11`) as an X11 app through the bridge's Xwayland, which the test confirms in the bridge's log.
- **What the reader does:** it listens as Orca does, for focus, caret moves and inserted text. It finds the window on the desktop by its name and walks its tree. Sway focuses the window and wtype types "Hi".

Both pass. The reader finds the window "Entry" with its tree (the frame, the entry, the title bar's buttons), hears focus move to the frame and then the entry, hears "H" and "i" inserted with the text after each ("H", "Hi"), and hears the caret at 0, 1 and 2. Each test takes under 2 s. Mutations of the reader's focus, caret and echo lines, and running the X11 case as a Wayland app, each fail the tests. Open (2026-12-09): with the machine heavily loaded (load average above 20 on 16 cores), the X11 case sometimes loses a key between the bridge and the app. The viewer sent it, but the entry got "H" and no "i". It happens with the bridge before the modifier change too (3 suites in 6). The test now accepts a retyped "Hi" at the end of the text, as its retry intends; the lost key itself isn't explained yet.

One thing it shows: GTK 4's entry is two accessible objects (the entry and the text inside it), and both report each insertion and caret move. The viewer mirrors the app's tree as it is, so a reader hears from both; Orca speaks only for the focused one.

Still a people test: a person listening with Orca, which these tests don't replace.

## A published tree arrives intact (2026-12-09, Stage 3)

Stage 3 asks for a tree round trip: a tree an app publishes arrives intact at a viewer. `a_published_tree_arrives_intact_at_a_viewer` (`testkit/tests/stack.rs`) runs an app on libap, the host as `host/src/main.rs` wires it, and a viewer SDK over QUIC whose screen reader runs. A seeded generator makes a tree of about 75 nodes: buttons, check boxes, lists, groups, and text fields with runs and selections, in several scripts (multibyte characters, combining marks, emoji). It then changes it 40 times: labels, field text with its runs and selections, controls added and removed with all under them, focus, states and bounds. The app sends each change as the update that makes it (`pw_a11y::diff`) and keeps its own copy of the tree by the same rules. After each update the viewer's mirror must equal that copy.

Mutation-checked: labels stripped from the host's forwarded changes, focus moves dropped, and word starts cut on the wire each fail it. Two mutants survived, both equivalent:
- Dropping `removed` survives because the tree drops what becomes unreachable once the parent's new child list arrives.
- Swapping a selection's ends on the wire survives because the swap happens twice on the way (app to host, host to viewer) and cancels out.
