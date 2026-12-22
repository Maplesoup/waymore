# Input aids in the viewer SDK

Decision 18 puts input and visual aids in the viewer SDK, once, so that every viewer has them whether or not its platform does, and they behave the same everywhere. The session's accessibility settings record (v0 schema) already carries them; this note covers the input aids that act on it and the colour filters (built 2026-12-08). The other visual aids (magnifier, large cursors, visual alerts) and the on-screen keyboard aren't built yet.

## What they do

`sdk/viewer/src/aids.rs` (`InputAids`) applies these settings to the user's input before it goes to the host. Each stage sees the one before's output:

1. **Bounce keys** (`bounce_keys_ms`): a key pressed again within that time of its release is ignored, both the press and its release.
2. **Slow keys** (`slow_keys_ms`): a press counts once the key has been held that long. A key released sooner is dropped, and repeats while it waits are dropped.
3. **Mouse keys** (`mouse_keys`): the numeric keypad moves the pointer. 1 to 9, except 5, move by direction, one step at once and then continuously after 160 ms, speeding from 1 to 10 logical pixels per 16 ms over a second. 5 clicks and + double-clicks. 0 presses the button and holds it; . releases it, and a click while held lets go first. / * and - choose the primary, middle and secondary button. These keys don't reach the app while mouse keys is on.
4. **Sticky keys** (`sticky_keys`): a modifier pressed and released alone is latched. Its press goes at once and its release waits until the next key (or click) is released, and that key carries the modifier's bit. Pressed alone again while latched, it locks, staying held across keys; a third time unlocks it. A modifier held while another key is pressed works as usual and isn't latched.
5. **Dwell click** (`dwell_click_ms`): once the pointer has moved more than 3 logical pixels and then rests for that long, it clicks the primary button there, once until it moves again.
6. **Key repeat** (2026-12-09; decision 23 says only the viewer repeats keys). A key other than a modifier, held past the delay, is sent again every interval, marked `repeat`, with the text its press committed. It stops when the key is released, another key is pressed (which then repeats) or the window loses the keyboard. After a stall, one repeat goes, not the ones missed. The delay and interval are the settings record's (`repeat_delay_ms`, `repeat_interval_ms`) if it sets an interval, else the platform's, else 500 ms and 33 ms. The reference viewer passes its Wayland desktop's `repeat_info` (`UiEvent::KeyRepeat`), and C viewers call `pw_viewer_key_repeat`. A desktop with repeat off turns it off. Where the platform repeats keys itself (the reference viewer's Wayland adapter times the desktop's `repeat_info` on the thread that reads the compositor's events, and winit passes the OS's), its repeats pace the SDK's. A repeat goes only on one of the platform's, when the aids' schedule says one is due, with the press's text and never the platform's own. A platform repeat proves the key is still held, which the SDK's own clock can't know when a release is waiting unread in a stalled thread. Platforms that don't repeat (C viewers that only call `pw_viewer_key_repeat`) get the SDK's own clock, and the shell lets a waiting release go before a due repeat.

Turning an aid off lets go of what it held: latched or locked modifiers are released, held-back presses dropped, the mouse keys' button released.

Why key repeat moved here: the Wayland bridge used to tell its apps to repeat held keys themselves, after 200 ms. A release that reached the app later than that made it run on. The multi-process soak found it on a loaded machine (the entry got "abccc"). At 150 ms RTT, jitter or a lost and resent release would do the same. The bridge now tells its apps not to repeat (`--repeat-rate 0` by default) and delivers each repeat as the key pressed again, which GTK, Xwayland and SDL take as a repeat. The SDK's first version timed repeats on its own clock, on the shell's thread. That clock can't know a release is waiting unread on the Wayland thread, so a stalled viewer would repeat on. Hence the pacing: the adapter's repeat timer runs on the thread that reads the compositor's events, so a release read stops it. (Not smithay-client-toolkit's own timer: in 0.19 its repeating keyboard drops presses when repeat is off; see `docs/upstream.md`. A sway test checks keys still type with repeat off.) The soak didn't show that race: its later misses, which looked like repeats ("aaaabc"), were keys lost on the way, with no repeat among them. Pacing also fixed a real doubling on winit's platforms, where the OS's repeats came with their own text beside the SDK's.

## Where it runs

The core is pure: events come in with the time in milliseconds, events to send go out, and `deadline()` says when `tick()` is next due (a slow key's time, the next mouse-keys step, a dwell click). The SDK's `Viewer` configures the aids from each `AccessibilitySettings` the host sends, and offers `input_aided(now_ms, …)`, `aids_tick` and `aids_deadline`. The viewer shell (`sdk/viewer/shell`) sends all input through `input_aided` and wakes for the deadline, so the reference viewer, `pw-viewer --local`, hostrun's viewer and the C viewer SDK all have the aids. With no aid on (key repeat off too), input passes unchanged at no cost.

State is bounded (decision 31). At most 32 keys can be held back or have their release swallowed; past that, presses pass straight through. Bounce keys remembers the last 32 releases and forgets the oldest. Sticky state is fixed at four modifiers.

## What sticky keys and mouse keys hold (2026-12-22)

A person using sticky keys needs to see which modifiers wait for the next key, and one using a screen reader to hear it; mouse keys' chosen button, and whether keypad 0 holds it down, likewise. Platforms' own aids show theirs (Windows' tray icons and sounds, GNOME's indicator), but these are the session's aids, which the device's desktop knows nothing of.

`InputAids::held` gives an `aids::Held`: the modifiers latched and locked, and, while mouse keys is on, its button and whether it's held. Two pure functions give the words:
- `Held::shown`, for what's on screen while anything is: "Shift latched", "Ctrl latched · Shift locked", "Mouse keys: secondary button held".
- `Held::told(before)`, for what the screen reader says at a change: only what the person did. "Shift latched", "Shift locked", "Shift off" (a lock tapped away), "Mouse keys: middle button", "… held", "… let go". A latched modifier let go by the key it went with isn't said: the shortcut is the news. Mouse keys turned on or off is the settings', not said here.

The viewer shell compares `Viewer::aids_held` after each input, each aids tick (slow keys accepting a modifier's press) and each host message (new settings turning an aid off), and on a change calls `Presenter::aids_held(held, before)`, then gives every window its title again, as for the microphone.
- The reference viewer's own windows (Linux and Windows) mark every title ("[Shift latched] foot") and have the screen reader say the change in the window with the keys, politely.
- Its desktop mode draws the words in the canvas's top-right corner, over the windows and unmagnified as the on-screen keyboard is, in the keyboard's latched accent, recomposing only that corner; the canvas's screen reader says the change.
- The web page shows a notice at its top left, and says the change through its polite live region (the notice isn't a live region itself, so a latch let go by its key isn't said again); desktop mode the same.

Checked by:
- Unit tests of the words and of `held` through latch, lock, a key, unlock and sticky keys turned off, and mouse keys' button chosen, held and let go. The property test over random key streams now also checks, after every event, that a modifier shown held has its press at the app and not its release, that none is both latched and locked, and that the aids turned off hold nothing.
- `sdk/viewer/shell/tests/aids.rs`: through the real shell, a presenter hears Shift latched, its latch let go unsaid, Alt locked, and Alt off when the settings turn sticky keys off, each with the windows titled again. Mutation-checked: no telling after input, and none after host messages.
- Desktop mode's unit test: the corner's panel over a window, wider for longer words and narrower again, then gone, each recomposed just there and equal to composing the whole canvas, on both of its canvases. Mutation-checked: recomposing only the new place left the wider panel's edge on the other canvas.
- `testkit/tests/web_page.rs`, in headless Chromium, windowed and in desktop mode: Shift tapped on the window is shown and said latched, A then reaches the app inside Shift's press and release, and the notice goes with nothing more said. Mutation-checked: the change not said.
- The title marks by `marked_title`'s unit test.

## Colour filters

`sdk/viewer/src/visual.rs` (`Filter`) turns the record's `color_filter` into a transform that presenters apply to pixels as they paint. Grayscale uses Rec. 709 luma, and invert takes each channel's complement. Protanopia, deuteranopia and tritanopia use daltonization (Fidaner et al.): what a viewer with that deficiency would lose is shifted into channels they see, `I + S·(I − Sim)` with Viénot-style simulation matrices in sRGB. These are approximate corrections, not simulations, and they leave greys alone. The arithmetic is fixed point, with no allocation.

Presenters hear new settings through `Presenter::settings_changed`, and the shell presents every window again after it. The reference viewer (`adapters/desktop-window`) paints through the filter in its shared `paint_rows`, so both its Wayland and winit paths apply it, and desktop mode applies it to the whole canvas. On Wayland, where only damaged rows are repainted into the kept buffer, a change of filter repaints all of it.

Checked by unit tests: grayscale, invert, and protanopia correction separating red from green in blue; a property test that greys stay grey under every filter; painting through a filter, and a damaged region repainted through it matching a whole paint (mutation-checked); and a shell test that a presenter hears the settings and windows are presented after.

## The system bell and visual alerts (draft 36)

Apps ring the system bell (a terminal's BEL, an error beep) with AP's `RingBell { window }`, 0 for no window: libap's `ring_bell`, C `pw_ap_ring_bell`. The Wayland bridge serves `xdg_system_bell_v1`, which GTK 4 and foot use, and passes each ring on for the window it names. A ring for no surface goes from the bridge's own connection. The session sends VP's `Bell { window }` to the viewers showing the window, or to every viewer for none. It drops an app's bells closer together than `BELL_INTERVAL_US` (100 ms), so a stream of BELs costs nothing.

In the viewer SDK, a bell is `Effect::Bell { window, audible, visual }`. `audible` means the session's audio plays on this viewer, and `visual` means the settings' `visual_alerts` is on. The shell calls `Presenter::bell` to ring the device's bell, and `Presenter::flash` for the window (every toplevel, for no window). `visual::Flashes` keeps flashes to three a second, WCAG 2.3.1's general flash threshold, whatever the window's size. The reference viewer rings the Wayland desktop's own `xdg_system_bell_v1` for its window; winit has no bell to ring. A flash paints the window through `visual::flashed`, which is the colour filter in use, if any, then inverted, for `FLASH_MS` (100 ms). It then paints the picture plainly again, keeping the picture until the flash ends. Desktop mode flashes the whole canvas.

Checked by:
- The conformance case "bell": a bell reaches the viewers showing the window, one too soon is dropped, a bell for no window reaches every viewer, and another app's window is refused. Mutation-checked twice: no rate limit, and no viewers for no window.
- `testkit/tests/coexisting.rs`: a GTK 4 app's beep (`testkit/apps/bell.py`) reaches the viewer through the bridge for its window. The whole way, with visual alerts on, the reference viewer rings a stand-in desktop's bell, and the desktop sees the window go dark (inverted) and light again. Each mutation-checked: the bridge not passing the ring, the viewer not flashing, the viewer not ringing.
- Unit tests: a flash inverts whatever filter is in use, within one step of rounding, across the colour cube; and flashes stay under three a second for a stream of bells.

## The magnifier

The settings record's `magnifier` (0 or 1: off) zooms the screen. `sdk/viewer/src/magnify.rs` is the pure part: a `Magnifier` holds one `View` of one screen, the screen from a point, magnified up to `MAX_ZOOM` (16). It follows whichever moved last:
- **The pointer:** followed proportionally, as GNOME does by default. The view sits so that the point under the pointer is the point it would be over unzoomed. Moving across the screen reaches all of it, and nothing jumps while the pointer moves.
- **The text caret and the accessibility focus:** pushed into view. The view moves only when they would leave it, and then far enough to keep a tenth of the view around them. Typing at the edge moves it once, not every character. Something bigger than the view shows from its top-left corner.

Zoomed text stays sharp where it can (decisions 18 and 24). The presenter asks windows for `sharp_scale`: the desktop's scale times the zoom, within the protocol's scales (`pw_proto::vp::SCALES`, now shared with the session), and within `MAX_SHARP_PIXELS` (16 Mpx a picture), past which the app's drawing and the session's memory cost more than the sharpness gains. Only the driving viewer's scale reaches apps (draft 35); other viewers zoom the pictures they get.

The reference viewer's desktop mode is the screen, so it magnifies there:
- The canvas is laid out as before, and is placed, composed and hit-tested through the view. Pointer input is mapped back through it.
- The canvas is now always composed at the desktop's scale. It used to be composed at the largest picture's scale, which would have made a magnified canvas zoom-squared times the pixels.
- Screen readers get the windows' places as shown.
- The caret comes from each window's text field, and the focus from its accessibility tree, each followed only when it moves.
- When the view moves under a resting pointer, the window now under it hears the pointer's new place, so a click goes where it shows.

On a desktop of its own (each window native), the desktop's own magnifier zooms, as it does for every other app.

Checked by:
- Unit tests of the core: the setting's range, zooming about the centre, a caret typing off the edge moving the view once and then not for the next characters, sharp scales within the protocol and the budget. Property tests: the point under the pointer is the one it would be over unzoomed, and the view stays on the screen; a caret is in view after it is shown.
- Desktop mode's unit test. Zoomed twice, tiles are asked to draw at 2. The pointer near the edge reaches the right window at the right point, and the canvas composes the view at the desktop's scale. A caret, then a focus, are pushed into view, once each. The pointer at rest hears its new place when the view moves under it. Off, windows go back to the desktop's scale. Mutation-checked seven times: no sharp scale, input not mapped, composition not magnified, composed at the windows' scale, repeated carets and focuses followed again, and the pointer not told.
- `testkit/tests/coexisting.rs`: with the session's magnifier at 2, the desktop-mode viewer on a stand-in desktop has a GTK app behind the bridge draw at 2. Mutation-checked: no sharp scale.

## Large cursors

The settings record's `cursor_size` (0: the desktop's own) sets the size cursors are shown at. A magnified screen's cursor is magnified with it. `visual::cursor_size` is the rule: the setting, else the desktop's size, times the zoom, within 8 to 256 logical pixels. It returns None when that is just the desktop's own size, unmagnified, which the desktop then draws as it likes.

`pw_viewer_sdk::cursor::sized` turns a cursor at such a size into a picture, so a viewer's picture path shows it: an app's own picture enlarged by the size over the desktop's (lowering its scale), a named shape drawn. The SDK has a set of its own (2026-12-14): every shape drawn high contrast, black with a white outline, from outlines defined once on a 32-unit grid, about a dozen designs for the 35 shapes (arrows with badges for help, progress, copy, alias, no-drop and the context menu; one double arrow turned for every resize). `cursor::svg` gives a shape as SVG, which browsers draw sharp at any size; `cursor::drawn` as pixels (anti-aliased scanlines, the outline the fill grown), for desktops without a theme.

In the reference viewer, `cursor::sized` turns a cursor at such a size into a picture, so both backends' picture paths show it:
- A named shape is drawn from the XCursor theme (`XCURSOR_THEME`), by its CSS name or its older names. It takes the theme's nearest size to the pixels wanted, and its picture's scale makes it stand for the size asked. Up to 16 drawn shapes are kept.
- An app's own picture is enlarged by the size over the desktop's (`XCURSOR_SIZE`, else 24) by lowering its scale. winit's picture path now enlarges, up to 256 pixels.
- Without a theme, or a shape the theme lacks (Windows and macOS have no XCursor themes), the SDK's drawing.

In the web viewer (`adapters/web/src/cursor.rs`), browsers can't enlarge their named cursors, so at a size of the settings' a shape is the SDK's SVG as a data URL, falling back to its keyword, and an app's picture is enlarged; the browser's own size is taken as 24. Browsers show at most 128 pixels a side, so larger sizes show at 128. Panels apply the setting; desktop mode the setting times the magnifier's zoom. Every window's cursor is redone when the setting changes.

Desktop mode applies the setting, since the canvas is the screen. On a desktop of its own, the desktop's own cursor size applies, as its magnifier does.

The Wayland bridge now reads a cursor surface's viewport. Clients size cursors with it, for fractional scales as for large cursors, and the bridge used to report such pictures at their buffer scale.

Checked by:
- Unit tests: the size rule, which is the desktop's unless set or magnified, magnified with the screen, and at most 256; a picture enlarged, hidden staying hidden, and a themed shape standing for 48 logical pixels; winit enlarging a picture.
- `testkit/tests/coexisting.rs`: with the session's cursor size at 32 and the magnifier at 2, a desktop-mode viewer on a stand-in desktop gives the canvas a picture cursor standing for 64 logical pixels. Without the setting it would be a named shape. Mutation-checked three times: desktop mode not telling the backend, cursors not sized, and the bridge ignoring the viewport (it saw 72).

## The on-screen keyboard

For people who can point but can't type on a keyboard: with a mouse, a head pointer, dwell click, or a switch scanning a screen reader's buttons. The settings record's `on_screen_keyboard` turns it on. `sdk/viewer/src/osk.rs` is the pure part: a `Keyboard` holds the US QWERTY layout (five rows of 15 units), hit-testing, and what is latched, locked and held.
- **Keys behave as a physical keyboard's:** a press when the pointer goes down on one and a release when it comes up, wherever that is. So the input aids apply to them as to real keys: slow keys wants a key held, and bounce keys drops a quick repeat. Characters come as the key and its text, as from a desktop's keyboard (decision 23), with no text when Ctrl, Alt or Super goes with them.
- **Modifiers latch,** since one pointer can't hold two keys. Shift, Ctrl, Alt or Super tapped once applies to the next key and lets go after it. Tapped again while latched it locks, and a third tap unlocks. Each key is sent inside its modifiers' presses and releases.
- **For assistive technology,** `Keyboard::tree` is a group of buttons, latched and locked modifiers checked, labels shifted with Shift. A button's click presses and releases its key.

Desktop mode shows it across the canvas's foot, as the canvas is the screen:
- Its panel is at most two-fifths of the screen. The layout gets the screen above it, and so does the magnifier.
- The pointer over the panel leaves the window it was over.
- Its keys type into the window keys go to.
- Its tree is grafted under the canvas beside the windows', so a screen reader or switch access finds its buttons.

On a desktop of its own, the desktop's keyboard (squeekboard, Maliit, GNOME's) serves.

Checked by:
- Unit tests of the core: rows fill the width, and every key is hit at its centre; a character is its key and its text; modifiers latch, lock and unlock, and Ctrl with a letter gives the shortcut and no text; the tree has a clickable, labelled button for every key, found again from its node. A property test over random presses and releases: every press is released once, and nothing is released unpressed. Mutation-checked: latches never let go, and a second tap not locking.
- Desktop mode's unit test. On, the window is tiled above an 80-pixel panel drawn over the canvas's foot. The pointer onto the keyboard leaves the window, and a press and release on A types an a into it, even when released off the panel. A button clicked by assistive technology types its key. Off, the screen is whole again. Mutation-checked four times: the screen not shortened, the panel not drawn, a release off the panel lost, and a click not released.
- `testkit/tests/coexisting.rs`: a stand-in desktop clicks H and I on a desktop-mode viewer's keyboard, and a GTK entry behind the bridge gets "hi". Mutation-checked: the keyboard taking no input, and the setting not applied.

## Checked by

- Unit tests for each aid, including chords, locking and the release when sticky keys is turned off.
- A property test over random key streams with every combination of aids: every key the app sees pressed is released, nothing is released that wasn't pressed, repeats only come for keys held down, and every button press is released. It found a double press when keypad 5 clicked while keypad 0 held the button. It's run at 20,000 cases.
- Key repeat: unit tests for the delay, interval, text, modifiers, release, another key, focus loss, a stall, the settings over the platform, the defaults and repeat off (mutation-checked, six mutants). `testkit/tests/parity.rs` (`held_keys_repeat_from_the_viewer_not_the_app`): a key held 800 ms types one character into a bridged GTK entry, and two repeats from the viewer type two more (mutation-checked: the bridge's old repeat rate, delay, or dropping repeats each fail it).
- `sdk/viewer/shell/tests/aids.rs`, which drives the real shell with slow keys on: a tap never reaches the host, and a held key's press arrives only after its time, from the shell's deadline. Mutation-checked: with the shell's tick removed, it fails.

## Not yet

- More layouts for the on-screen keyboard than US QWERTY, following the device's keyboard layout; word suggestions; scanning of its own for switch users without a screen reader.
- Animated themed cursors (the first frame is shown).
- The magnifier redraws the whole canvas when the view moves, once for each pointer motion. Coalescing to the desktop's frames would save work at high pointer rates.
- Viewer-local settings: today the aids follow the session's record, which a controlling viewer sets. A device that needs aids that others in the session don't (an own-seat viewer, draft 29) would want its own.
- Sounds for sticky keys' latches and locks, as Windows plays (the indicator and the screen reader's words are built).
- The C viewer SDK's presenters don't hear what the aids hold: its ABI has no callback for it yet (an addition, when a C viewer needs it).
