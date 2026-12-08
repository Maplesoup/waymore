# pw-winit: a winit backend on libap

Winit apps' windows go straight to the waymore host, with no Wayland or X11 (Stage 3, "toolkit backends"). winit 0.31 split its API into `winit-core`, a set of traits that out-of-tree backends can implement; OpenHarmony's backend works this way. pw-winit implements those traits on libap, so it needs no winit fork.

An app written against winit 0.31's `ApplicationHandler` changes one line, the one that makes its event loop:

```rust
let event_loop = pw_winit::EventLoop::new("org.example.App")?;
event_loop.run_app(app)?;
```

## What it does

- **Windows:** one AP window per winit window, with titles kept in step. Sizes go to the app in physical pixels, as winit gives them, from the viewer's logical size and scale; a change of scale comes as `ScaleFactorChanged`. The first window takes focus with the launch's activation token (`XDG_ACTIVATION_TOKEN`).
- **Pictures:** raw window handles have no way to describe a waymore window, so softbuffer and wgpu can't draw to one yet. Apps draw BGRX and call `Window::present`, reaching it with `window.cast_ref::<pw_winit::Window>()`. Each picture carries the last input serial it reflects.
- **Input:** winit's `KeyCode` is keyboard-types' W3C code, which is what waymore sends, so keys map one to one. Each key carries its logical key, text, location, repeat and the shortcut layout's key. Modifiers come as `ModifiersChanged`, and the input method's commits and preedits as `Ime`. The pointer gives entered, moved, left and buttons (W3C numbering) in physical pixels, and the wheel gives pixel deltas with winit's sign. A viewer's close comes as `CloseRequested`; the host going away ends the loop.
- **Data transfer:** winit-core 0.31's clipboard and drag and drop are the session's broker (draft 33), with MIME types as the transfer types. `pw_winit::Mime` names a MIME type, and winit's `TypeHint`s match the usual ones. `set_clipboard` offers the app's types and answers the host's reads from its `DataTransferSend`; `clipboard` is the session's latest copy, fetched from the session. The primary selection works the same way, through winit's `PrimarySelectionExt`. A drag over a window gives `DragEntered`, `DragPosition`, `DragLeft` and `DragDropped`. `set_valid_dnd_actions` is the app's feedback, and the drop is finished once the fetches the app makes while handling `DragDropped` have come (or at once if it makes none). A drop the app took no actions for comes as `DragLeft` and is finished with nothing. `start_drag`, while a button is held, starts a drag that the device runs; its end comes as `OutgoingDragDropped` or `OutgoingDragCanceled`.
- **Accessibility:** `pw_winit::a11y::Adapter` stands in for accesskit_winit's `Adapter::with_direct_handlers`, on a pw-winit window. The app gives it AccessKit `TreeUpdate`s and its `ActionHandler` gets the host's actions (focus, click, set value) as `ActionRequest`s. The host mirrors every tree (decision 18), so the adapter is always active: it asks for the initial tree when it's made, and `update_if_active` always sends. AccessKit sends whole nodes; the adapter diffs each one against a mirror of what the host has, so an update carries only the properties that changed, and the host drops nodes nothing reaches any more, as AccessKit does. AP ids are AccessKit's plus one, since AP's 0 means none. Bounds go through every ancestor's transform and from physical to logical pixels, and a new scale resends the tree. Text runs' per-character geometry goes only for the runs a viewer's screen reader asks for. The host's resync resends the whole tree. Only the root tree is sent; AccessKit subtrees aren't yet.
- **Theme:** `system_theme` and `Window::theme` are the session's colour scheme from its theme record (dark, light, or none for no preference). A change comes as `ThemeChanged` to every window the app hasn't given a theme of its own with `set_theme`. The record that comes with the host's Welcome is read before `can_create_surfaces` if it has arrived by then.
- **Cursors:** `set_cursor` with a CSS cursor name sends the matching shape, so the viewer's theme draws it. A custom cursor from `create_custom_cursor` with an RGBA image goes as the app's own picture, premultiplied BGRA at the window's scale. `set_cursor_visible(false)` hides the pointer.
- **Input method:** `request_ime_update` keeps the window's text field current: the caret's area in logical pixels (for the candidate window and predictive echo), the purpose, hints, and up to 1,024 characters each side of the caret, converted from winit's byte offsets. Passwords and hidden or sensitive text are marked sensitive, and their text never leaves the app. Disabling clears the field. `ime_capabilities` reports all three while enabled.
- **The loop** follows `ControlFlow` (`Wait`, `WaitUntil`, `Poll`), coalesces redraw requests into one `RedrawRequested` per turn, and wakes for `EventLoopProxy`. Waiting doesn't poll: libap's events arrive on a channel the loop blocks on.

`examples/checkers.rs` is the checkers test app, and `examples/transfer.rs` is the data-transfer one: the test copies, pastes, drops files and text, and moves the app's drag. In `examples/a11y.rs`, a viewer with its screen reader on reads the tree and the text run's geometry, and clicks the button through accessibility; the new label comes back. The same test sees the app's pointer cursor and its text field, and sets the theme dark then light, which the app hears. `testkit/tests/toolkits.rs` runs it on a host and checks its picture, a click, a key, text, the wheel and a close. Its picture must match SDL's checkers (on the waymore SDL driver) pixel for pixel.

## Not yet

- GPU surfaces: wgpu or GL on libap's GPU buffers, which would need a raw-window-handle variant or a wgpu surface target of our own.
- Popups and child windows, pointer grabs and relative motion, drag icons, animated cursors, AccessKit subtrees.
- Audio: winit has none. Rust apps play through cpal, so the counterpart of SDL's audio driver would be a cpal host on libap's audio streams.
- Monitors: there are none to report, because viewers have the screens.
- Running the same winit app through the Wayland bridge for a golden comparison. That needs winit 0.31 itself, and the workspace still has winit 0.30.

The checkers app's click-to-picture time, 2.2 ms median on loopback, comes from its debug build redrawing every pixel per click, not from the backend. SDL's checkers, built with -O2, takes 1.3 ms.
