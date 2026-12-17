# Predictive echo and scrolling, Stage 1

2026-12-01. The spike's predictive local echo and remember scrolling (Stage 0 findings, decisions 21 and 22), ported into the viewer SDK. Also a viewer that reconnects by itself.

## Shape

- **The core** (`sdk/viewer/src/predict.rs`, pure, with property tests).
  - **Text.** Typed characters are drawn at the app's caret at once. Each caret the app reports is judged once the frame showing it is on screen: does it sit where the prediction put it? Predictions show only while recent ones were confirmed (mosh's rule).
  - **Measuring.** Proportional text is measured through a port, `TextMeasure`. A terminal names no font, so each character advances one caret width: its cell.
  - **What's predictable.** Inserts come from the viewer's text commits (decision 23). Backspace is predicted; any other key, shortcut or input-method edit stops predictions until the caret reflects it.
  - **Scrolling.** The rows moved per unit of wheel movement are learned from the scrolls the codec finds, and shown only while confirmed.
  - **Remembered rows.** A row cache keeps rows that scrolled out of the scrolling region by document row, so a predicted scroll back over them shows real content. It takes the region from the delta's zones and changed rows: the moving zone, plus the rows its shift exposes. It forgets everything on a jump, keyframe, lossy picture or resize. Row buffers are reused, and the cache is capped at 4 screens and 32 MB a window.
- **In the viewer core.**
  - **Feeding the predictors.** Each window's predictors are fed by `input()`, by text-field carets (applied when a picture reflects their input), and by deltas: rows leaving are copied before the delta is applied in place.
  - **Output.** The core gives `text_prediction` and `scroll_prediction` per window, plus `remembered_row` and `predicted_row` (a picture row as a predicted scroll shows it). A scroll area that declares `none` switches scroll prediction off; no declaration means remember (decision 22). `predict::overlay_colours` is the rule for the overlay's colours, which both viewers use.
  - **Redraw on a caret.** A caret that changes what's predicted without a frame asks for the window to be drawn again (`Effect::Present`). An app's frame usually comes before its caret, so before this (2026-12-12) a confirmed or missed prediction stayed drawn over the app's own text until its next frame: indefinitely for a miss the app draws nothing for, such as a password field.
- **Bridge.** A minimal text-input-v3 server, ported from the spike, learns each app's cursor rectangle and sends it as the window's text field (caret only: no surrounding text or font yet).
- **Reference viewer** (`adapters/desktop-window/src/echo.rs`).
  - **Glyphs.** Fonts are found through fontconfig by the caret's font name, or monospace sized to the caret for terminals, and rasterised with fontdue. The same cache is the core's `TextMeasure`.
  - **Colours** are read from the drawn picture at the caret: a block caret is in the text colour, the background beside it.
  - **Scroll.** A predicted scroll shifts the region's rows and fills uncovered ones from the remembered rows sent with the present.
  - **Redraw.** The shell redraws when input changes a prediction, without waiting for a frame.
- **Web viewer** (`adapters/web/src/echo.rs`). Text is measured by a canvas's `measureText` in the browser's fonts and drawn with the canvas's own text over the picture: the app's family, or monospace sized so a line fills the caret. A predicted scroll's rows are composed from `predicted_row`. While anything is predicted, and once after, the picture is drawn whole, so the next picture takes the overlay away. Tested in headless Chromium (`docs/design/web-viewer.md`).
- **Desktop mode** (2026-12-12). The web page draws a window's prediction on the window's own picture, as a panel does, and the desktop stretches the picture into the window's place, so the echo is drawn at the picture's resolution (checked by the echo test on the desktop's canvas). `pw-viewer --desktop` instead gives the backend the prediction moved and stretched to the window's place (`TextOverlay::placed`), drawn over the composed canvas at its resolution like a window's own; only the window keys go to has one. A predicted scroll there shifts the window's rows as its picture is composed into the canvas, by the same rule and with the same rows uncovered as a window of its own (`Scroll`, shared with the windowed painter), so it's stretched with the picture; checked against the composed canvas, recomposed in the window's place and whole, and failing with the scroll ignored; and on headless sway, a wheel turned over an app that answers late (`docs/design/coexisting.md`): the scroll on the screen within about 120 ms, equal to what the app draws 3 s later.
- **Reconnecting** (`pw_viewer_shell::run_reconnecting`).
  - **Windows stay.** When the connection drops, the viewer keeps its windows on screen and connects again: at once, then doubling from 100 ms to at most 2 s (`reconnect_delay`), with one QUIC client so reconnects resume with 0-RTT and path memory. Only a connection the host welcomed starts the count again (2026-12-17): one the host closes before welcoming the viewer (it speaks another draft, or has all the viewers it takes) counts as a failed attempt. Before, such a connection was made again at once, as fast as the host could refuse it, until the host's limit on connection attempts refused even those (seen when a Windows viewer met a host a draft behind; `sdk/viewer/shell/tests/reconnect.rs`).
  - **Re-announcement.** The core keeps the windows as stale until the host announces them again. Those it doesn't announce go once the theme arrives, since the host sends every window and then the session records.
  - **State resent.** A running screen reader and the audio preference are sent again on each connection (`greeting`).

## Measurements

foot through the bridge, typing "hello world this is predictive echo " (150 ms between keys) or wheel-scrolling its scrollback, through spike-netsim at 150 ms RTT; the probe runs the SDK core's predictors and counts.

| | Shown at once | Confirmed / mispredicted | Picture p50 / p99 |
|---|---|---|---|
| Typing, 150 ms (3 runs of 60 keys) | 57 of 60 each | 59 / 0 | 153.6 / 154.7 ms |
| Typing, 150 ms, 1% loss (2 runs) | 57 of 60 | 58 / 0 | 153.7 / 158–163 ms |
| Typing, 150 ms, 2% loss (100 keys) | 97 of 100 | 98 / 0 | 154.2 / 164 ms |
| Wheel, 20 notches up then 20 down | 20 of 40 (every notch down) | 39 / 0 | 155 / 158 ms |
| Remembered rows that came back into view | | 900 matched exactly, 0 didn't | |

- **Typing.** The first three keystrokes of a session build trust: one is confirmed a round trip after it's typed. Every later keystroke shows at once.
- **Scrolling up** into scrollback the viewer had never shown isn't predicted: with no range declared, remember mode shifts only as far as rows it has seen. Scrolling back down is predicted, every notch.
- **The drawing**, checked in a test that renders it: "hey" after a terminal's block caret, in the frame's colours.
- **Reconnecting**, with the path cut through netsim for 14 s:
  - noticing the cut takes the 10 s idle timeout;
  - the viewer was attached again 0.11 s after the path came back, resuming with path memory;
  - its window was reused, not duplicated.

## Findings

1. **A bridge's caret can be ahead of what the app has drawn.**
   - **The problem.** The bridge stamps each caret with the last input it passed to the app, and Wayland has no per-key acknowledgement. Under loss, recovered input arrives in bursts, so a caret reflecting key N carried N+1. That cost 4 mispredictions in 60 keys at 1% loss.
   - **The fix.** A caret that matches the position after the first n of the edits it claims to reflect (n ≥ 1) now confirms those n, and the rest stay pending. A caret that matches none is still a miss, so a password field still switches predictions off.
   - **Effect.** No mispredictions at 1–2% loss.
2. **The codec's zones aren't the scrolling region.**
   - **The problem.** A moving zone holds only rows that moved; the rows a scroll exposes go in a zone of their own. Zone edges are also fuzzy at blank rows: scrolling up gave rows 48–797, scrolling down 0–760. Taking the moving zone as the region reset the cache at every change of direction, so nothing was remembered.
   - **First fix.** The region is the moving zone plus the exposed rows next to it, and a region mostly overlapping the last one grows into it instead of resetting.
   - **Second problem and fix.** Extending by the whole shift took in foot's bottom padding (38 mismatched rows of 900). The exposed rows are now the changed rows next to the zone: 900 of 900 matched.
3. **Predictions need the right inputs.**
   - **Backspace at the start of a field** does nothing. A predictor that knows the text before the caret predicts that. Without surrounding text (terminals) it moves back a cell.
   - **Decision 23's text commits** make the inserts exact for any layout. Printable keys themselves are ignored, since their text follows as a commit.

## Still to come

- **Fonts and surrounding text from the bridge.** text-input-v3 gives no font, and the bridge sends no surrounding text yet. So GUI apps' carets are predicted with the caret width, which confirmation switches off for proportional text. Through AT-SPI, the bridge could read the caret's font and colour, and the text around it.
- **Font files** sent to viewers for predictive echo (decision 12's freely licensed fonts).
- **Beyond scrolling** (decision 22): no app sends a scroll layer yet.
- **A faster way to notice a dead path** than the 10 s idle timeout, when the viewer itself sees its network change.
- **The blind A/B** with the windowed viewer.
