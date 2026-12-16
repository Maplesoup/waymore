# The non-visual viewer

2026-12-16. Stage 4's non-visual viewer (docs/plan.md, decision 18): accessibility trees, input and audio with no video, for screen-reader and braille users on poor links. Budget: at most 20 kbit/s while typing.

## Shape

- **VP draft 42.** A viewer's Hello says `non_visual`. The host then:
  - sends it no frames, and no other pictures of windows: no shared slots, no apps' buffers passed, whatever else its Hello offered;
  - sends it every window's whole tree as it's greeted, and every change after, whether or not it says its screen reader runs (`ScreenReader` can't turn trees off for it);
  - takes each window's newest commit for it at most every 16.7 ms (`NON_VISUAL_PACE_US`, a 60 Hz display's frame), so apps keep drawing as if it showed their windows: toolkits that wait for their frame callbacks before laying out would otherwise stop, and their trees with them. Nothing is copied or encoded for it; a whole-buffer commit stays in the app's buffer. A commit sooner than the pace waits for a wake-up, and the newest one then is taken.
  - Windows it says it can't show (`WindowShown`) go idle, as for any viewer. Beside visual viewers it changes nothing for them: they get their frames, and apps' buffers pass to one that takes them as if it were alone.
  - It drives like any viewer: its input, sizes and focus reach apps, and it plays the session's audio while in use.
- **The viewer SDK** (`Viewer::set_non_visual`) says so in every Hello, and gives each window a plain picture at its size in the theme's background (dark, else light by the theme's scheme, unless the theme sets a background), repainted when the platform resizes the window or the theme changes. A presenter needs no changes: it shows native windows as ever, which the device's screen reader reads through their mirrored trees (AccessKit) and which take keys, the pointer and focus.
- **The reference viewer:** `pw-viewer --non-visual`.
- **The fast path's copies** (see below): input and focus moves are copied as datagrams only while the path loses packets, for every viewer.

## The budget, and the fast path's copies

The test (`testkit/tests/stack.rs`, `a_non_visual_viewer_follows_typing_within_its_budget`): a libap app with a dialog's controls and a text field, in an 800×600 window, typed into through the real host over QUIC on loopback, 20 keys at 6.7 a second, each held 70 ms. For each key the app does what a toolkit does: the field's value and caret and its text run change in its tree, its caret moves (the text field, for predictive echo and input methods), and it redraws the character. Every UDP byte the viewer's connection carries is counted, QUIC's own included, each way.

At first the non-visual viewer received 15.7 kbit/s and sent 20.3: no frames, but past the budget upstream. Most of what it sent was the fast path: each input event on the stream and as a datagram, and again as datagrams 8 and 24 ms later (spike finding 2), each copy a packet of its own with an acknowledgement coming back. The spike chose three copies to remove typing stalls under random loss, at about 20 kbit/s.

Decided (2026-12-16): copies only where loss calls for them. Input still goes on the stream and as a datagram at once (one packet); the copies at 8 and 24 ms go only while the connection has lost a packet within the last 30 s (`pw_transport::RepeatPolicy`, `REPEAT_AFTER_LOSS_US`, from quinn's lost-packet count). A connection starts clean. At 1% random loss a typist's own packets show a loss every few seconds, so copies stay on; the price is that the first loss on a path that was clean costs one event a resend, about a round trip.

| Typing at 6.7 keys/s, kbit/s received / sent | Copies always | Copies after loss |
|---|---|---|
| Non-visual viewer | 15.7 / 20.3 | 11.6 / 11.0 |
| A viewer showing the window (and its screen reader running) | 45.3 / 27.7 | 40.5 / 17.3 |

The test fails past 20 kbit/s either way, with any frame sent to the non-visual viewer, or with the app's commits not taken. Its run takes 7 s.

What adaptive copies cost under loss, measured as `docs/design/transport.md` measures typing (the `click` app in `pw-host`, `pw-probe` through spike-netsim at 150 ms, 100 keypresses 300 ms apart, release builds of this change and of the commit before it, alternated; a stall is a picture later than p50 + 50 ms):

| Path | Copies | Runs | Stalls | Picture p99 | Max |
|---|---|---|---|---|---|
| 1% loss | always | 3 | 0, 0, 0 | 154.3 / 154.7 / 155.0 ms | 154.7 / 158.7 / 169.2 ms |
| 1% loss | after loss | 3 | 0, 0, 0 | 156.4 / 157.4 / 160.8 ms | 162.4 / 168.3 / 166.1 ms |
| 5% loss in bursts of 3 | always | 2 | 7, 5 | 330.0 / 323.0 ms | 512.9 / 510.5 ms |
| 5% loss in bursts of 3 | after loss | 2 | 3, 1 | 323.9 / 180.4 ms | 334.1 / 326.2 ms |

No stalls at 1% either way; the tail grows by a few milliseconds. With bursts, stalls are mostly pictures lost on the way down, which copies of input don't help, and the runs vary; adaptive copies did no worse. The datagram sent at once with the stream's copy leaves in a packet of its own, so even a connection that hasn't lost anything yet has two chances per event.

## Tests

- **Session** (`modules/session/src/tests.rs`): a non-visual viewer gets trees from the start and after its "screen reader" stops, and no picture of any kind although its Hello offered to take every kind, with no picture read for it; commits taken at most once a pace, the newest at the wake-up, hidden windows idle; a visual viewer beside it gets its frames.
- **Conformance** (`testkit/src/conformance.rs`): the same, as every host must.
- **SDK:** the Hello, plain pictures at the window's size and scale, following resizes and the theme.
- **Transport:** `RepeatPolicy` unit-tested and proptested against its rule.
- **End to end:** the budget test above.

Mutation-checked: frames sent to non-visual viewers, trees only on asking, no pace, and commits never taken each fail the session tests and conformance (the pace only the session's).

## Left

- The web page and the C viewer SDK don't offer it yet (`Viewer::set_non_visual` is there for both to call).
- The web page's fast path still copies input always (WebTransport's loss counts are in an async `getStats`).
- A person using it with Orca and a braille display.
- Windows are plain: a low-vision user who reads some of the screen gets nothing from the pictures. Showing the focused node's text large would be the viewer's to draw from the tree.
