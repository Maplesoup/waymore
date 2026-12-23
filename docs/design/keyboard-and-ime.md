# Keyboard input, layouts and input methods

Design note, 2026-11-27. Answers the open question in `docs/plan.md` on keyboard layouts and input methods.

## Recommendation

The viewer device owns the keyboard. Its own OS applies the layout, dead keys, compose and the input method (IME), as it does for local apps. The viewer then sends the host two streams. Key events carry the W3C `code` (physical key) plus the layout-resolved W3C `key` value and modifiers. Text events carry committed text, preedit (text still being composed) and edits relative to the caret. The host holds no keymap and runs no IME. Apps type from text events, match shortcuts on `key` (with a Latin fallback), and use `code` only for positional input such as games. The focused text field publishes its caret, purpose and a bounded window of surrounding text through AP. The host mirrors this to the driving viewer, so phone keyboards, autocorrect and candidate windows work locally with no round trip. This combines RDP's Unicode mode with VNC's keysym-plus-keycode event, and adds a text-field mirror that neither has.

## Why the viewer, not the host

- **Phones send no key events.** Android's default soft keyboard "will never send any key event" to modern apps.
- **Browsers can't read the layout.** A web viewer gets `key` for each event. `getLayoutMap()` gives only the unmodified level, and only in Chrome.
- **Host layouts must be matched by hand.** RDP's scancode mode uses the remote session's layout, and some Mac layouts have no Windows match. NoMachine says the client layout must match the server's. A host keymap is also shared state that two viewers with different layouts would fight over.
- **A host IME costs a round trip per keystroke**, for every pinyin letter and candidate pick.

## The model

| Message | Direction | Fields |
|---|---|---|
| `key` | viewer→host→app | `code`; `key` (after modifiers, e.g. `"é"`, `"Enter"`, `"Dead"`); `shortcut_key` (the same key in the user's Latin layout); modifiers; down, up or repeat; `composing`; input sequence number |
| `text` | viewer→host→app | `commit {text, delete_before, delete_after}` or `preedit {text, cursor, segments}`, plus the field revision it was made against |
| `text_field` | app→host→driving viewer | enabled; purpose and hints (normal, terminal, password, email, number, URL; sensitive, no suggestions, multiline); the caret from decision 21; surrounding text (up to 1,024 characters each side) with selection; revision |
| `keyboard_layout` | viewer→host→app | Optional table mapping `code` to key values at four levels (none, Shift, AltGr, Shift+AltGr), with dead keys marked. Sent on attach and on change. |
| `at_keys` | host→viewer | Key combinations an assistive tool may consume (decision 19) |

Rules:

- **Offsets count Unicode scalar values**, never bytes or UTF-16 units. text-input-v3 counts bytes, and at FOSDEM 2026 IMEs and apps were shown disagreeing over how many bytes to delete in "buła".
- **Lag is normal.** Each edit names the revision it was made against. If that revision is stale, the app applies the edit relative to its current caret and publishes a new revision. text-input-v3's serial handshake "fails on lags" (FOSDEM 2026).
- **Plain typing sends a key event and a commit**, as browsers send `keydown` then `input`. Apps insert text only from commits.
- **Every physical key reaches the host**, even when the viewer's IME used it. Such keys are marked `composing`, like UI Events' `isComposing`. Apps take no text from them, but assistive tools still hear them.
- **Only the viewer generates key repeat.** A host repeating keys runs on when a key-up arrives late (xpra's `--no-keyboard-sync`). Built 2026-12-09: the viewer SDK's input aids repeat held keys at the desktop's delay and rate, and the Wayland bridge tells its apps not to repeat (`docs/design/input-aids.md`).
- **Preedit is dropped when focus moves.** If the viewer's OS commits text on blur (Korean-style input), the viewer sends that commit before the focus change.
- **The layout table is plain data** (W3C codes and strings), so rule 2 holds. Bridges compile it into XKB keymaps. Apps can use it for key labels.

## Scenarios

| Scenario | Viewer sends | Result |
|---|---|---|
| Mac with French AZERTY drives a Linux app | Key labelled A: `code KeyQ`, `key "a"`, commit `"a"` | A native app inserts "a". In the bridge, the layout table becomes an `fr` keymap, so the keycode yields `a` too. |
| GB Linux viewer and AZERTY Mac attached at once | Each event carries its own `key` and text | Native apps need no shared state. The bridge sends a new `wl_keyboard.keymap` when the viewer typing changes. |
| GB layout with a compose key; dead keys | Linux: xkbcommon compose in the viewer reads `~/.XCompose`. Multi_key, `e`, `'` (or a dead key) arrive as composing keys, then commit `"é"`. | Matches local behaviour. Mac and Windows lack compose, so the viewer SDK offers it as an opt-in input aid that follows the user. |
| Ctrl+Z on AZERTY | `code KeyW`, `key "z"`, Ctrl | Undo, on the key labelled Z, as AZERTY users expect. On a Russian layout, `key` is `"я"` and `shortcut_key` is `"z"`. Games use `code`, so WASD stays physical (ZQSD on AZERTY). |
| Cmd on a Mac viewer | Cmd sent as Ctrl, and Control as Super (a setting, on by default on a Mac) | Windows App maps common Cmd shortcuts the same way. Built 2026-12-22 (`pw_viewer_sdk::keys::command_as_control`): the web page in a Mac's browser (`&command=` to choose), and the winit backend on macOS; applied by the platform layer to the keys it reads, not to keys the viewer makes. |
| Pinyin, Japanese or Korean | Preedit as the user types, then a commit | The device's IME runs; the viewer draws preedit at the caret at once; the OS candidate window is placed from the caret rectangle. |
| Emoji picker, dictation, handwriting | Commit only | Chrome Remote Desktop's `TextEvent` is the precedent. |
| Phone soft keyboard | Edits made against the mirrored field | The viewer implements Android's `InputConnection` or iOS's `UITextInput` against its local copy; both query text around the caret on demand. Password fields send no surrounding text and turn suggestions off. |
| Browser viewer | `EditContext` where supported (not Baseline), else a hidden text field | Layout table is base level only; the bridge relies on text-input for the rest. |

## Wayland bridge mapping

| Viewer event | Wayland side |
|---|---|
| Key, not composing | `wl_keyboard.key`, through a keymap compiled from the sending viewer's layout table; its commit is dropped when the keymap yields the same text. Built 2026-12-22 for the table: the driving viewer's table (the session sends only its) is every seat's keymap, compiled by `pw_keymap::xkb_keymap` on a US layout (the printable keys it names set at up to four levels, each character xkbcommon's keysym for it, `EuroSign` rather than `U20AC`; dead keys as `dead_acute` and the like; Right Alt AltGr only when the table has third levels; letters follow Caps Lock), an empty or unusable table giving back the bridge's `--kb-layout`. A German table's Z, Shift+7 and AltGr+Q type "z/@" in a bridged GTK entry, where US typed "y" (`a_viewers_layout_table_is_the_bridges_keymap`; xkbcommon reads the compiled keymap key by key in the bridge's unit tests). Viewers' tables (2026-12-22): the SDK keeps the device's and sends it on every connection (`Viewer::keyboard_layout`, at most 128 keys of four levels); the reference viewer on a Wayland desktop reads its keymap (a real keyboard's; a virtual keyboard's keymap numbers keys its own way and says nothing of the layout) at the active layout of several, through xkbcommon, every printable key's four levels and dead keys (`adapters/desktop-window/src/layout_table.rs`; xkeyboard-config's German read and compiled back by the bridge's compiler is the same table, and us,fr's second layout is French's), sent when either changes; the web page sends the Keyboard API's layout map, first levels only (Chromium's; letters get their capitals in the bridge's keymap; headless Chromium's US reaches an app, `the_browsers_keyboard_layout_reaches_apps`). Not run on a real desktop yet (nested sway and KWin give clients only the virtual keyboard's keymap). On an X display (the winit backend), the viewer reads the display's XKB names (`_XKB_RULES_NAMES` on the root window, which setxkbmap and desktops write on Xorg) and the active group (the XKB extension's state), compiles them with xkbcommon into the same table, and tells it at start and whenever a window takes the keyboard, if it changed (`x11.rs`; on Xvfb given German's names an app hears German's table, `on_x11_the_displays_keyboard_layout_reaches_apps`; the viewer not telling fails it). It reads the names, not the server's keymap: a display whose names aren't kept (Xvfb loads no keymap as a user's process; Xwayland's may say US whatever its compositor's keymap) gives their layout. The test's Xvfb runs on a display number it checks no server holds: left to choose (`-displayfd` alone), Xvfb took :0 from a desktop's Xwayland, which keeps no lock it honours, and unlinked that display's socket. The Windows viewer reads its thread's layout by `ToUnicodeEx` (`windows_layout.rs`: each printable key by its scan code, at no modifiers, Shift, Control and Alt as AltGr, and both; dead keys by the call's answer, the keyboard's own dead-key state untouched), told at start, when a window takes the keyboard and before a key when the layout's handle changed, since Windows switches layouts per window (Win+Space, the language bar); in the VM, the keys tables' runs hear US, German (Z, AltGr+Q's @, the acute and grave dead) and French (AZERTY, AltGr+2's dead tilde), each table checking its layout's (`table` rows in `keys-de.txt` and `keys-fr.txt`). A seat of another person's has its own (draft 50, `docs/design/session-semantics.md`), compiled into its Wayland seat's keymap. A takeover's first key is typed by the new driver's table: the session ran a new driver's records (its table, its device's selections) only once the event that took over was handled, so the key went first, typed by the last driver's; now the takeover runs them at once, and a driver with no table tells apps the layout's unknown rather than leaving them the last one's (`a_new_drivers_layout_reaches_apps_before_its_first_key`). Dead keys come from viewers as composing keys and a commit, so they type through text input (next row). |
| Key, composing | Not forwarded (fcitx works the same way when it holds the keyboard) |
| A key's modifiers, with no modifier key held | Built 2026-12-09: before a press, the bridge presses the left key of each modifier the event carries that its seat doesn't hold, and lets it go at the next press without it. Wayland apps read modifiers from the keys held, and a desktop can say Ctrl is down with no Ctrl key pressed (a virtual keyboard's modifiers, as `wtype -M ctrl`; Ctrl held before the window took the keyboard). Until then Ctrl+A typed "a" (`on_sway_modifiers_without_their_keys_reach_the_app`). |
| Other commits, preedit | text-input-v3 `commit_string` or `preedit_string` if the client enabled it (GTK 3 and 4, Qt 6.7+, Chromium since 2025, winit). Built 2026-12-22, for the bridge's own seat: a key typing through the keymap what the viewer says it means (its `key`) goes as the key and the commit echoing it is dropped; a key typing something else (the device's layout not the keymap's, a composed é) or a dead key is held back, its release too, and its commit sent as the input method's; shortcuts (Ctrl, Alt or Super held) always go as keys, but AltGr's text as browsers on Windows report it (Control and Alt held with a symbol or a letter beyond ASCII, @ or ą, where Ctrl+Alt+T stays a shortcut), which always goes as the commit, since with Control held even the right keysym is a Ctrl shortcut to the client (AltGr+Q's @ in the parity test; without the rule it fails). A key sent as a key never has its commit typed too. Clients without text input (X11 apps through the bridge's Xwayland, Wayland clients that never turn it on) get commits typed by keys: each character bound to one of 32 spare keys in the seat's keymap (evdev codes 216 to 247, which no W3C code has, below X's keycode limit; `layout::with_spares` adds them to the keymap xkbcommon writes out), the keymap sent again when a character isn't bound yet, then the key pressed, as `xdotool type` and wtype do; slots are given round, the oldest bound taken at the limit, and past 32 new characters in one commit the keys so far go first, so an X client reading its keymap late may read a key by the newer binding (xdotool's race). Keys are held back for X11 apps too (a Wayland client that hasn't turned text input on gets keys as keys, its commits dropped when they echo them). In GTK's X11 entry a dead acute then E, an input method's 日本 and a commit of €é type "aé日本€éb" with keys around them (`what_the_device_composes_reaches_an_x11_app`; without spare keys, or holding keys back only for text input, it fails). Control and Alt held (a browser's AltGr on Windows is both) are let go around the spare keys and pressed again after, as `xdotool type --clearmodifiers` does, so AltGr+Q so reported types "@" in GTK's X11 entry (leaving them held fails it). Preedit goes as `preedit_string`, its cursor in bytes as v3 counts. Repeats come with their commits (the SDK paces both), so they're judged alike. A German device with no table sent types "zéöö" (its Z, dead acute then E, Ö held) in a bridged GTK entry, where the US keymap typed "y=e;", A held "aa" by its keys, and an input method's preedit then commit "日本" (`what_the_device_composes_reaches_the_app_as_text`; never holding keys back, or never dropping the echo, fails it). A commit's deletions around the caret (characters, as the protocol counts) go as v3's `delete_surrounding_text` in the bytes of the surrounding text the client last sent (kept per text input from `set_surrounding_text`, cleared when it's enabled afresh), or as Backspace and Delete keys before the text where a client sent none or takes no text input (X11 apps), at most 256 each: an input method's redone conversion turns GTK's "…日本" into "…日語" through its surrounding text, and two characters deleted then Ω turn an X11 entry's "…€éb" into "…€Ω" by keys (each path's mutation fails its test). The reference viewer on a Wayland desktop (its own backend, not winit) takes the desktop's input method through text-input-v3 (2026-12-23, `adapters/desktop-window/src/wayland/text_input.rs`): enabled on the window with the keys, as winit enables its IME everywhere, and told the session's focused field (content type from its purpose and hints, the surrounding text unless it's sensitive, within v3's 4,000 bytes keeping what's nearest the caret, and the caret's rectangle for candidates); surrounding text goes in the enabling commit even before the app has a field, since wlroots takes the enabling commit's features as all the text input will use. Its preedit goes as preedit (cursor in characters), its commits and deletions at each `done` as a commit, the deletion's bytes counted against what it was told (bytes past that a character each). On headless sway a scripted input method (`adapters/desktop-window/examples/scripted_ime.rs`, input-method-v2) composes にほ, commits 日本, and when told 日本 around the caret deletes 本 by its bytes and commits 語: a bridged GTK entry reads "日本" then "日語" (`on_sway_the_desktops_input_method_reaches_the_app`; no surrounding text in the enabling commit, ignoring deletions, or no text input each fails it). winit's viewers place their IME's candidates at the field's caret too (`set_ime_cursor_area`; untested here), but winit 0.30 has no deletions. The web page's input method (EditContext, `web-viewer.md`) holds the field's text too, so its corrections around the caret go as commits with their deletions (2026-12-23). The bridge sends the driving viewer each focused field as text-input-v3 says it (2026-12-23): the caret, the surrounding text split at the cursor into up to 1,024 characters each side, the selection's other end in characters, purpose (terminal, email, number, URL) and multiline; a password, a PIN, or hidden or sensitive text goes as a sensitive password field with no text at all (`Field::text_field`, unit-tested; in a GTK entry, 日本語 then Left then Shift+Home reach the viewer as "日本"|"語" then ""|"日本語" with the anchor 2 ahead, `a_fields_surrounding_text_reaches_the_driving_viewer`; a GTK password entry's as sensitive with no text, `a_password_fields_text_stays_in_the_app`; each fails with its path undone). Each seat has its own spare keys over its own keymap (2026-12-23), so a guest's commits for a client without text input on their seat are typed too. Other people's seats have their own text input (`docs/design/session-semantics.md`). |
| Commit, client has no text-input | A temporary keymap containing the keysym, then the key (the virtual-keyboard technique). Legacy fallback only. Not built: such clients (Xwayland's, older toolkits) get keys only, so what the device composes doesn't reach them. |

## Decisions 7, 19 and 21

**Decision 7** should read: "Keys are the W3C `code` plus the layout-resolved `key`. Text and composition are separate events from the viewer's own input method. The host holds no keymap." The protocol stays platform-neutral.

**Decision 19.** A host-side assistive tool (Orca through the AT role) gets each key event before the app and may consume it, unless it is composing (the viewer's IME already used it). Device-side tools (VoiceOver, TalkBack, NVDA) already see keys first from their own OS. Host tools publish the combinations they may consume, plus a "capture all" mode, and viewers don't predict those keys. This key filter plus text commits would also allow a host-side IME later without a new role.

**Decision 21.** Prediction becomes exact: the viewer draws the text its own OS produced instead of guessing from keycodes, so AZERTY, compose and CJK commits predict as well as ASCII. Local preedit is itself a prediction, confirmed when the frame shows the app's inline preedit. The spike's approach (host loads the viewer's XKB layout, viewer sends evdev codes) goes away.

## What others did

| System | Key model | Who applies the layout | IME |
|---|---|---|---|
| Wayland core | Evdev keycode plus one XKB keymap fd per `wl_keyboard` | Client, with the compositor's keymap | Separate protocols |
| Wayland input methods | text-input v1 (Weston, Electron), v2 (KWin, old Qt; never upstream), v3 (GTK, Mutter, sway); input-method v2 and virtual-keyboard from wlroots, absent in Mutter and KWin | n/a | Surrounding text capped at 4,000 bytes, byte offsets, sync breaks under lag; virtual keyboards must upload a keymap; per-toolkit env vars |
| RDP | Scancode, or one 16-bit Unicode unit | Remote (scancode) or client (Unicode) | Local IME needs Unicode mode; RemoteApp syncs the client's language profile and IME state with the server |
| Chrome Remote Desktop | USB HID code, plus `TextEvent` for soft keyboards | Host, which sends the client a per-key character table | Client, as text |
| Parsec SDK | USB HID usage plus modifiers, no text message | Host | None in the SDK |
| VNC (RFB) | X keysym ("a complex area"). The QEMU extension adds the XT keycode. | Client (keysym); the server fakes Shift | None |
| NoMachine | Keys | Host; client layout must match | n/a |
| xpra | The client's keymap, mirrored on the server | Both ends | "Input methods don't work by default" |
| waypipe | Proxies Wayland messages to the local compositor | Local compositor (inferred) | Local, through Wayland's protocols |

Wayland's lessons: text was bolted on as optional protocols in competing versions, a character can only be sent as a keycode plus a keymap, and the edit handshake assumes no lag. Text in core AP v0, implemented by every host (rule 1), fixes all three.

## Open risks

- Apps may match shortcuts wrongly; libap should ship one matcher (`key`, then `shortcut_key`).
- Clients without text-input (XWayland apps, Electron with only v1) depend on keymap swapping, which can race, especially with two viewers typing into one client.
- A bare-metal shell-kit viewer must host ibus or fcitx itself, as GNOME Shell does over D-Bus.
- Surrounding text crosses the network: driving viewer only, never for sensitive fields. Whether it should come from the accessibility tree's text nodes instead is undecided.
- A host AT's first look adds latency to every key; it needs a budget and a timeout.
- The Cmd-to-Ctrl default and the 1,024-character mirror need user testing.

## Sources

- text-input-unstable-v3: https://wayland.app/protocols/text-input-unstable-v3
- input-method-unstable-v2: https://wayland.app/protocols/input-method-unstable-v2
- virtual-keyboard-unstable-v1: https://wayland.app/protocols/virtual-keyboard-unstable-v1
- `wl_keyboard` in wayland.xml: https://gitlab.freedesktop.org/wayland/wayland/-/raw/main/protocol/wayland.xml
- Using Fcitx 5 on Wayland: https://fcitx-im.org/wiki/Using_Fcitx_5_on_Wayland
- dcz, "Wayland input method wrap up", FOSDEM 2026: https://archive.fosdem.org/2026/schedule/event/MVVELP-wayland_input_method_wrap_up/ (slides: https://archive.fosdem.org/2026/events/attachments/MVVELP-wayland_input_method_wrap_up/slides/267653/prez_qqcdtrx.pdf)
- sway-input(5): https://man.archlinux.org/man/sway-input.5.en
- Windows App keyboard modes and IME: https://learn.microsoft.com/en-us/windows-app/input-keyboard-mouse-touch-pen
- MS-RDPBCGR Unicode Keyboard Event: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/551b9903-8fb9-4d00-b3ac-a187431efb86
- MS-RDPBCGR Set Keyboard IME Status PDU: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/969d80fd-7ae0-4123-89a5-b5e53204d0df
- MS-RDPERP Language Profile Information PDU: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdperp/f09de18b-902c-413c-bbd7-4560a4493d2a
- Chrome Remote Desktop `event.proto` and `control.proto`: https://chromium.googlesource.com/chromium/src/+/main/remoting/proto/event.proto, https://chromium.googlesource.com/chromium/src/+/main/remoting/proto/control.proto
- Parsec SDK header (community mirror; the official repository is gone): https://github.com/MalfoyJW/parsec-sdk/blob/master/sdk/parsec.h
- RFC 6143 §7.5.4 KeyEvent: https://www.rfc-editor.org/rfc/rfc6143#section-7.5.4
- RFB community spec, QEMU Extended Key Event: https://github.com/rfbproto/rfbproto/blob/master/rfbproto.rst
- xpra keyboard docs: https://github.com/Xpra-org/xpra/blob/master/docs/Features/Keyboard.md
- waypipe(1): https://man.archlinux.org/man/extra/waypipe/waypipe.1.en
- NoMachine KB, Android keyboard layout: https://kb.nomachine.com/?p=10309
- Citrix Linux VDA dynamic keyboard layout sync: https://docs.citrix.com/en-us/linux-virtual-delivery-agent/current-release/configuration/dynamic-keyboard-layout-synchronization.html
- W3C UI Events KeyboardEvent code values: https://www.w3.org/TR/uievents-code/
- W3C UI Events: https://www.w3.org/TR/uievents/
- WICG Keyboard Map: https://wicg.github.io/keyboard-map/
- Android `InputConnection`: https://developer.android.com/reference/android/view/inputmethod/InputConnection
- Android `KeyEvent`: https://developer.android.com/reference/android/view/KeyEvent
- Apple `UITextInput`: https://developer.apple.com/documentation/uikit/uitextinput
- MDN EditContext API: https://developer.mozilla.org/en-US/docs/Web/API/EditContext_API
- xkbcommon Compose API: https://xkbcommon.org/doc/current/group__compose.html
