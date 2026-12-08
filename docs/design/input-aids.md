# Input aids in the viewer SDK

Decision 18 puts input and visual aids in the viewer SDK, once, so that every viewer has them whether or not its platform does, and they behave the same everywhere. The session's accessibility settings record (v0 schema) already carries them; this note covers the input aids that act on it (built 2026-12-08). Visual aids (magnifier, colour filters, large cursors, visual alerts) and the on-screen keyboard are presenters' work and aren't built yet.

## What they do

`sdk/viewer/src/aids.rs` (`InputAids`) applies these settings to the user's input before it goes to the host. Each stage sees the one before's output:

1. **Bounce keys** (`bounce_keys_ms`): a key pressed again within that time of its release is ignored, both the press and its release.
2. **Slow keys** (`slow_keys_ms`): a press counts once the key has been held that long. A key released sooner is dropped, and repeats while it waits are dropped.
3. **Mouse keys** (`mouse_keys`): the numeric keypad moves the pointer. 1 to 9, except 5, move by direction, one step at once and then continuously after 160 ms, speeding from 1 to 10 logical pixels per 16 ms over a second. 5 clicks and + double-clicks. 0 presses the button and holds it; . releases it, and a click while held lets go first. / * and - choose the primary, middle and secondary button. These keys don't reach the app while mouse keys is on.
4. **Sticky keys** (`sticky_keys`): a modifier pressed and released alone is latched. Its press goes at once and its release waits until the next key (or click) is released, and that key carries the modifier's bit. Pressed alone again while latched, it locks, staying held across keys; a third time unlocks it. A modifier held while another key is pressed works as usual and isn't latched.
5. **Dwell click** (`dwell_click_ms`): once the pointer has moved more than 3 logical pixels and then rests for that long, it clicks the primary button there, once until it moves again.

Turning an aid off lets go of what it held: latched or locked modifiers are released, held-back presses dropped, the mouse keys' button released. Key repeat stays the platform's.

## Where it runs

The core is pure: events come in with the time in milliseconds, events to send go out, and `deadline()` says when `tick()` is next due (a slow key's time, the next mouse-keys step, a dwell click). The SDK's `Viewer` configures the aids from each `AccessibilitySettings` the host sends, and offers `input_aided(now_ms, …)`, `aids_tick` and `aids_deadline`. The viewer shell (`sdk/viewer/shell`) sends all input through `input_aided` and wakes for the deadline, so the reference viewer, `pw-viewer --local`, hostrun's viewer and the C viewer SDK all have the aids. With no aid on, input passes unchanged at no cost.

State is bounded (decision 31). At most 32 keys can be held back or have their release swallowed; past that, presses pass straight through. Bounce keys remembers the last 32 releases and forgets the oldest. Sticky state is fixed at four modifiers.

## Checked by

- Unit tests for each aid, including chords, locking and the release when sticky keys is turned off.
- A property test over random key streams with every combination of aids: every key the app sees pressed is released, nothing is released that wasn't pressed, repeats only come for keys held down, and every button press is released. It found a double press when keypad 5 clicked while keypad 0 held the button. It's run at 20,000 cases.
- `sdk/viewer/shell/tests/aids.rs`, which drives the real shell with slow keys on: a tap never reaches the host, and a held key's press arrives only after its time, from the shell's deadline. Mutation-checked: with the shell's tick removed, it fails.

## Not yet

- Visual aids and the on-screen keyboard in the reference viewer's presenter.
- Viewer-local settings: today the aids follow the session's record, which a controlling viewer sets. A device that needs aids that others in the session don't (an own-seat viewer, draft 29) would want its own.
- Mouse keys and sticky keys feedback (a sound or an on-screen indicator of latched modifiers), which presenters would show.
