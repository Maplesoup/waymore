# The web viewer

Stage 4's browser viewer: a page that attaches to a session from any browser
with WebTransport and WebCodecs, with nothing to install. This note covers
how a browser reaches the host, how it proves which device it is, and how the
page is built. What the page shows (windows, chrome, input) follows the other
reference viewers.

## VP over WebTransport

A browser can't open raw QUIC; WebTransport (over HTTP/3) gives it the same
three things VP uses: a bidirectional stream, unidirectional streams both
ways, and unreliable datagrams. VP maps onto them unchanged:

| VP over QUIC | VP over WebTransport |
|---|---|
| the viewer's bidirectional stream: Hello and every message but frames | the session's first bidirectional stream |
| the viewer's first unidirectional stream: transport feedback | the session's first unidirectional stream from the viewer |
| a unidirectional stream from the host per window: its frames | the same, in the session |
| datagrams: input, the microphone, audio, frame symbols, focus moves | WebTransport datagrams (HTTP/3 datagrams, the session's id in front) |

So the host's VP server is generic over the connection (`pw_quic::VpConnection`,
implemented for a quinn connection and a WebTransport session) and the session
sees one more viewer, nothing new.

**One port.** Browsers connect to the VP port, 4433, as native viewers do. The
host's TLS offers two ALPNs: `waymore-vp` (native viewers, which now offer it:
QUIC refuses a client that offers none once the server lists any) and `h3`.
The host reads the ALPN as soon as the ClientHello arrives and hands `h3`
connections to WebTransport (wtransport, taking the connection quinn accepted:
same endpoint, same patched BBR, same limits on handshakes per address). The
CONNECT request's path must be `/vp`; anything else gets 404.

What browsers don't do: 0-RTT (the page reconnects in a full round trip; warm
reattach's tile cache still applies), and the connection's congestion
control upstream is the browser's, not ours (only input and feedback go that
way).

## The host's certificate for browsers

A page can pin a server only by certificate hash (`serverCertificateHashes`),
and only for certificates valid at most 14 days, with an ECDSA P-256 key. The
host's kept certificate is long-lived, so for browsers the host issues a
second certificate from the same key, valid from an hour ago to 13 days ahead,
picked by ALPN (`h3`) in the TLS certificate resolver. It's issued again when
fewer than 4 days are left, and its SHA-256 is written to
`$XDG_RUNTIME_DIR/post-wayland/web-cert-hash` (hex) for whatever serves the
page to this machine.

## A browser's device identity

Native devices prove their key in TLS with a client certificate. Browsers
can't present one over WebTransport, so a browser proves its key in the
CONNECT request instead:

- On first use the page makes an ECDSA P-256 key pair with WebCrypto,
  **non-extractable**, and keeps it in IndexedDB. The page can sign with it
  but nothing, the page included, can read the private key.
- It connects to `https://host:4433/vp?k=<public key>&t=<time>&s=<signature>`:
  the public key as an uncompressed point (65 bytes), the time in
  milliseconds since the Unix epoch, and an ECDSA signature (64 bytes, r‖s)
  over `"waymore web device v1\0"`, the SHA-256 of the host's certificate the
  page pinned, and the time (8 bytes, big-endian). All in hex.
- The host checks the certificate hash is one it serves (the current one, or
  the one before a reissue), the time is within 2 minutes of its own, the
  signature, and that it hasn't seen this signature before (a bounded memory
  of the last 1,024 signatures; at the limit the oldest is forgotten, which is
  safe because by then its time is outside the 2 minutes unless signatures
  arrive faster than 1,024 in 4 minutes, more than the per-address handshake
  limit allows from one address).
- The device's key, as the session knows it, is the SHA-256 of the public key
  (65 bytes). From there everything is as for native devices: pairing by
  one-time code in the Hello, roles, revocation (`pw_identity`).

Only the pinned host sees the request (it travels inside TLS), so the
signature binds the key to this host and this moment; the replay memory is
defence in depth. A request without a valid proof connects as an unknown
device, which the session refuses unless pairing is off.

## The page

Rust compiled to WebAssembly (`viewers/reference-web`, built into
`target/web` by `scripts/web.sh`), on the public viewer SDK as every
reference viewer is:

- The SDK core (`pw-viewer-sdk`) runs unchanged, and so does the viewer
  shell's work for each event (`pw_viewer_shell::Dispatch`): its runner is
  generic over a `Runtime` (a clock, timers, where to decode) and uses only
  tokio's channels and `select!`, which need no tokio runtime, so the page
  runs it on the browser's event loop with the browser's timers. Frames sent
  as datagrams are rebuilt by `pw-transport`'s `FrameReceiver`, as in the
  native client (`adapters/web`, `transport`).
- Keys are mapped as every viewer maps them (`pw_viewer_sdk::keys`).
- Lossless pictures are decompressed by a pure-Rust zstd decoder (ruzstd,
  `adapters/codec-ruzstd`);
  lossy windows' H.264 by WebCodecs' `VideoDecoder`; audio's Opus by
  opus-pure, Opus in Rust (`adapters/codec-opus-pure`), played through an
  AudioWorklet (see Audio below).
- Lossy windows (`adapters/web/src/video.rs`, `js/video.js`): WebCodecs
  answers later, so the video port's decoders may answer
  `Decoded::Later` and the SDK holds that window's frame, with the frames
  behind it (at most `ViewerLimits::frames_waiting`), until the picture comes
  back as `UiEvent::VideoDecoded`. The window keeps the picture it shows and
  nothing is acknowledged meanwhile, so the host's flow control sees the
  decoder's pace. The decoder is configured from the first key picture's SPS
  (`avc1.PPCCLL`) for low latency; pictures come back as BGRX through
  `VideoFrame.copyTo`, or a canvas where the browser can't convert. The
  port's decoders must be `Send` and a browser's aren't, so each is a number
  naming its browser half in a table the page's thread keeps. A browser
  without WebCodecs says it decodes no video (VP draft 40) and its windows
  stay lossless.
- Predictive echo (decisions 21 and 22; `adapters/web/src/echo.rs`): the
  SDK's predictors run as on native viewers; the page measures text with a
  canvas's `measureText` in the browser's fonts, draws predicted characters
  with the canvas's own text in the colours the SDK reads at the caret, and
  shows a predicted scroll's rows (`RemoteWindow::predicted_row`). See
  `docs/design/prediction.md`.
- Each remote window is a panel in the page with chrome the viewer draws
  (title, close, moved and resized by the pointer), its picture on a canvas.
- Cursors (2026-12-14; `adapters/web/src/cursor.rs`): a window's cursor is
  its canvas's CSS `cursor`. Shapes by their CSS names, which the
  protocol's are (`none` hides it); an app's picture as a PNG data URL (the
  policy's `img-src` allows `data:`) with its hotspot, at one pixel per CSS
  pixel, un-premultiplied and brought to its logical size by the SDK
  (`pw_viewer_sdk::cursor::picture`, shared with the reference viewer's
  winit cursors), shrunk to fit 128 pixels a side where it's larger, as
  browsers ignore larger cursors, and falling back to the default. In
  desktop mode the canvas has the cursor of the window under the pointer
  (`Canvas::pointer`), the default over none, as `pw-viewer --desktop`
  does. Large cursors (the setting's size; `docs/design/input-aids.md`):
  a shape is the SDK's own drawing as SVG, sharp at any size, falling back
  to its keyword; an app's picture is enlarged; at most 128 pixels. On a
  screen denser than one pixel a CSS pixel, a picture is offered twice
  through `image-set()` (where the browser takes it in cursors, asked by
  `CSS.supports`): at one pixel a CSS pixel and at the screen's density
  (an app's picture at scale 2 its own pixels on a 2x screen, the SDK's
  SVG declared at that many times its size), its hotspot in CSS pixels.
- Desktop mode (`&desktop` in the link; `adapters/web/src/desktop.rs`): the
  session as one desktop on a canvas filling the page, as `pw-viewer
  --desktop` shows it. The window manager and input are the viewer SDK's
  (`pw_viewer_sdk::canvas`: tiling while this viewer drives, workspaces,
  Super keys, mirroring the authority's layout letterboxed, the magnifier's
  view and the on-screen keyboard's keys); the page keeps each window's
  picture on a canvas of its own and draws it where the SDK places it, a new
  picture redrawing only its place, and draws the on-screen keyboard. Each
  window's tree is mirrored inside the canvas in a group named by its title,
  and the keyboard's buttons likewise; the canvas's active descendant is
  the focus of the window keys go to. Predictive echo is drawn on each
  window's own picture as in a panel, so the desktop stretches it with the
  picture into the window's place.
- Non-visual (`&nonvisual` in the link, or `hostctl pair --web
  --non-visual`; VP draft 42, `docs/design/non-visual-viewer.md`): no
  pictures, each window's panel plain in the theme's background, its tree
  mirrored as ever, for a screen reader or braille display on a poor link.
- Input's datagram copies, as natively, only while the path loses packets
  (`pw_transport::RepeatPolicy`). Browsers don't say what their
  WebTransport loses (Chromium has `getStats()` only behind its
  experimental features), so the host tells its viewers what it loses
  (`PathLoss`, VP draft 43), and the page adds its own count where the
  browser gives one.
- Full screen in desktop mode (`adapters/web/js/fullscreen.js`). Browsers
  keep some keys for themselves (Super on most systems, Ctrl+W, Ctrl+T,
  Alt+Tab) and give them to a page only while it's full screen and has
  locked the keyboard (the Keyboard Lock API, in Chromium-based browsers).
  Full screen needs a person's gesture, so it's a button's, top left (over
  the desktop's corner, a little transparent until pointed at or focused),
  first in the tab order since the canvas takes every key, Tab included.
  It makes the whole page full screen, then locks every key, then gives the
  canvas the keys; it's hidden while full screen. Locked, holding Esc
  leaves full screen (the browser says so, and the page's live region
  too); where the browser has no lock (Firefox, Safari), full screen alone,
  and Esc leaves. Screen readers' own keys are the system's, taken before
  the browser sees them, so they keep working. Leaving lets the lock go.
- Keys come from `KeyboardEvent.code` and `.key`, already W3C's (decision 23);
  shortcuts the browser keeps (Ctrl+W, Ctrl+T, Ctrl+N) need the page
  full-screen with the Keyboard Lock API, where the browser offers it.
- The keyboard's layout (2026-12-22): the page sends the Keyboard API's
  layout map (`navigator.keyboard.getLayoutMap()`, Chromium's; first
  levels only) as the device's table, so bridges type by it
  (`adapters/web/src/layout.rs`; `keyboard-and-ime.md`); what it can't
  say comes as the commits sent with every key. Browsers without the API
  send none.
- The input method (2026-12-22): a canvas isn't editable, so browsers gave
  it no composition, and Japanese, Chinese or a phone's keyboard typed
  nothing. Each window's canvas (and desktop mode's) now has an
  EditContext (Chromium's; `adapters/web/src/ime.rs`), so focus and the
  canvas's active descendant for screen readers stay as they were: its
  composition goes as the protocol's preedit, its end as the commit, text
  inserted outside one (an emoji picker, dictation) as a commit, and the
  keys it takes ("Process", or keys while composing) are sent marked
  composing and left to it. Its control bounds are the canvas's, and its
  selection bounds the app's caret (the focused text field's, which the
  session sends the driving viewer), so candidates show by the caret
  (the test's caret at (30, 40), 2 by 16, is the context's; not telling
  it fails it). In desktop mode, the focused window's caret where the
  canvas shows it (2026-12-23): beside another window, the caret is at
  (430, 40) on an 800-pixel canvas, the window tiled on its right half
  (`the_browsers_input_method_on_the_desktop_reaches_apps`, the same
  composition and keys too; without the window's place it fails). The
  context holds the focused field's text around the caret as the session
  mirrors it (2026-12-23; none for a sensitive field), so the input
  method works on it: text it replaces around the caret (a phone's
  autocorrect, a conversion redone) goes as a commit with the characters
  it deletes before and after, and existing text it takes into a
  composition (reconverting a word) is deleted from the app as the
  composition starts, then composed as preedit (`adapters/web/src/
  edit_context.rs`, pure and unit-tested; a field from the app while
  composing waits for its end). Reconverting text away from the caret
  isn't placed there: the protocol can't move the app's caret, so the
  composition shows at the caret. Headless Chromium has no input
  method, so `the_browsers_input_method_reaches_apps` fires the events
  Chromium would on the context (a composition of にほ converted to 日本,
  an emoji, a key it takes; then the app's field has 日本 before the
  caret, the context holds it, and a correction of 本 to 語 reaches the
  app as a commit of 語 deleting one character before); not marking its
  keys composing fails it, and so do not telling the context the field
  (in panels and in desktop mode, each) and dropping the deletions.
  Not yet: a real input method in a real browser, and a screen reader
  listening to an editable canvas; Firefox and Safari, without
  EditContext, keep keys only.
- A Mac's Command key (2026-12-22): in a browser on a Mac (or an iPad or
  iPhone; `navigator.platform`), Command is the session's Ctrl, so Cmd+C
  copies and Cmd+W closes as Mac users expect, and Control is the
  session's Super, so desktop mode's Super shortcuts stay in reach
  (`pw_viewer_sdk::keys::command_as_control`, as `keyboard-and-ime.md`
  plans: the two keys' codes, names and modifier bits swap). `&command=
  super` in the link leaves Command as it is, `&command=control` makes it
  Ctrl anywhere. Applied to the keys the browser reports, not to the
  on-screen keyboard's. Sticky keys sees the mapped key ("Ctrl latched").
  Tested in headless Chromium (on Linux, so off by default):
  `&command=control` turns Cmd+C and Control+Left, as a Mac's browser
  reports them, into Ctrl+C and Super+Left at the app, and without it they
  arrive as they were; each is the other's mutation. Not checked on a Mac.
- Accessibility: each window's tree is mirrored into a hidden DOM tree with
  ARIA roles, names, states and live regions, so the browser's screen reader
  (or the OS's, through the browser) reads remote apps (decision 18). The
  panels and their chrome are ordinary focusable elements.

WebTransport and WebCodecs need a secure context: the page must come from
`https://` or from `localhost`.

## Where the page comes from

Decided (2026-12-12): **the host serves the page itself**, over HTTPS on
its viewer port (TCP, beside QUIC on UDP, so it's reached and bound exactly
as the host is), with its own long-lived certificate
(`adapters/quic/src/page.rs`). The alternatives were a static page at a
public origin the project publishes (whoever controls that origin controls
the code every session runs, and the page must be told each reissued
certificate's hash) and `localhost` only through SSH port forwarding
(awkward on phones; still possible, as for development).

- **Pairing links.** `hostctl pair --web` prints
  `https://<host>:<port>/#code=<one-time code>`, and the SHA-256 fingerprint
  of the host's certificate. The address is the one given (`--address`, a
  name or address), else the one hostctl connected to unless that's this
  machine, else the one the host listens on unless that's any address,
  else this machine's name.
- **Trusting the certificate.** The browser asks once per device whether to
  trust the host's own certificate (self-signed), showing its SHA-256
  fingerprint, which `hostctl pair --web` prints to compare. WebTransport
  still pins the short-lived certificate for browsers by its hash, which
  the page asks its own origin for (`/web-cert-hash`) when it loads and
  again before every connection. That hash changes every 9 to 13 days and
  whenever the host starts (it issues a new one), and a pinned connection
  must match the certificate served now, so a page that kept the hash it
  loaded with couldn't reconnect after either; asking again, it reconnects
  by itself across both, and links and bookmarks outlive them. If the
  question fails (the host is down; the connection would fail too) the
  last hash known is tried.
- **The page's link** names nothing but the code (and `&desktop` if
  wanted): served by the host, the page attaches to the host it came from.
  The code is taken out of the address as soon as it's read, so it isn't
  kept in history or bookmarks; a device already paired is admitted
  whatever code it brings.
- **What's served.** The page's files as they were when the host started
  (`--web-page`; by default `web` beside the directory `pw-host` is in,
  which is `target/web` for a build here, else
  `/usr/share/post-wayland/web`; `off` for none), by exact path, to `GET`
  and `HEAD`; the hash; nothing else (404, 405). At most 64 files and
  64 MiB, loaded at start.
- **Headers.** A content security policy: nothing by default; scripts only
  the page's own, WebAssembly and blobs (its audio worklets); connections
  only to its own origin (WebTransport included); inline styles (its one
  `<style>`); no base, forms or framing. No referrer, no sniffing,
  revalidated on every load.
- **Limits.** TLS 1.3 only; 64 connections at once (past them a new one is
  closed); handshakes per address limited as QUIC's; 10 s to finish a
  handshake or send a request's head, 8 KiB of head, 100 requests per
  connection; `Connection: close` honoured.

For development and tests, the page is also served from `localhost`, a
secure context, with the host and hash in its link.

Decided (2026-12-11): there is no relay, rendezvous or directory service,
and hosts are never offered on the internet by default. A browser reaches
a host directly over UDP, as native viewers do: on a LAN, or over a
private network such as Tailscale or WireGuard. SSH can't carry it
(WebTransport is QUIC, which is UDP). Whatever serves the page sees only
that it was loaded: the host's address and hash in a link's fragment never
leave the browser. Its risk is that it serves the code every browser runs,
so it must be one the person trusts.

## Testing

- The page served by the host, and a pairing link
  (`a_pairing_link_opens_the_page_the_host_serves_and_pairs_the_browser`):
  over HTTPS pinned to the host's certificate, the index, the WebAssembly
  with its type, the policy, the hash browsers pin, and 404 for anything
  else (`..` included). Chromium, told to trust the host's certificate as a
  person would once, opens `https://<host>/#code=…&selftest=pair`: the page
  asks its host for the hash, attaches, pairs by the code, and P typed into
  its window reaches the app. Chromium's log must show no policy refusal.
  Checked against a policy without blobs (the audio worklet refused: the
  log check fails) and a link without its code (not admitted: no key).
  Unit tests: request lines, exact paths, headers, `Connection: close`,
  the page's limits; and hostctl's link address rule.
- Reconnecting across a new certificate
  (`a_page_the_host_served_reconnects_after_the_host_restarts_with_a_new_certificate`):
  the real `pw-host` serves the page (pairing off) and an app's red window;
  Chromium opens it and types into it. The host is killed and started
  again on the same address with the same kept key, its certificate for
  browsers new, with an app's green window: the page reconnects by itself
  and types into that. Checked against a page that never asks for the
  hash again: it never reaches the restarted host.

- VP over WebTransport, natively: a Rust WebTransport client (wtransport)
  with a browser-style key attaches to an in-process host, is admitted by its
  signed proof, gets a window's picture and sends input that reaches the app;
  bad proofs (wrong host hash, stale time, replayed signature, wrong path) are
  refused (`testkit/tests/web.rs`).
- The page itself in headless Chromium (`testkit/tests/web_page.rs`), served
  from `localhost`: it pairs its own WebCrypto key with a one-time code in
  its link, shows an app's window with its pixels exactly, and a click and a
  key made through the DOM reach the app (`web/selftest.js`, loaded only
  with `#selftest`, reports to the test's server, with the page's console,
  which the test prints if a step never comes). Chromium runs on a private
  session bus and profile, never the desktop's. The whole run takes about
  1.7 s. CI builds the page (`scripts/web.sh`) when Rust's wasm32 target and
  wasm-bindgen-cli are installed; the test skips without the page built or
  Chromium.
- Lossy windows in headless Chromium (`#selftest=lossy`): a host told
  always to send H.264 (VA-API) sends an app's two pictures, the second
  predicted from the first; WebCodecs decodes both and the canvas shows the
  app's picture within 47 dB (40 required), in its own colours. Skipped
  without a VA-API encoder. Checked against a page that says it decodes no
  video and one whose decoder never hands its picture back: both fail.
- Predictive echo in headless Chromium (`#selftest=echo`): a terminal-like
  window with a block caret. The app answers the first character typed
  (confirming the predictor) and holds the second, which the page draws at
  once as a glyph in the caret's colour with the caret a cell on; the app's
  answer then replaces it exactly. A third it takes without drawing (a
  password field): predicted, then taken away when its answer, changing only
  a status row, comes with the caret unmoved. Checked against a page that
  draws no text, one that keeps an overlay past the frame after it, and an
  SDK that doesn't redraw on a caret: each fails. The same test runs on the
  desktop's canvas (`&desktop`): the terminal tiled over the page, each of
  its pixels read from the middle of the block it's stretched to, with the
  same results; checked against a desktop that doesn't draw a window's
  place again when only its prediction changed, and against no echo drawn:
  both fail.
- Desktop mode in headless Chromium (`&desktop`, `#selftest=desktop`): an
  app's two windows, red and green, each with a button in its tree. Driven
  (the pointer on the canvas), the page is the layout's authority and tiles
  them: the left half red, the right green, each app redrawing at its tile's
  size; each tree mirrored in a group named by its window. A click on the
  right window reaches it in its own points and K follows it; Super+Left
  moves the keys to the left window (L reaches it, and no app hears
  Super+Left), the canvas's active descendant with them. Checked against a
  page that sends the canvas's events to the shell untranslated: it fails.
  Then full screen: Chromium offers both the Fullscreen API and the
  keyboard's lock; the button is named, shown and first in the tab order.
  A synthetic click is no person's gesture, so the two calls are stood in
  for (each recorded, firing `fullscreenchange` as the browser would): the
  click asks for full screen and only then the lock, the canvas has the
  keys, the button is hidden and the live region says how to leave;
  leaving unlocks, shows the button again and says so. Checked against a
  page that locks before asking for full screen (which browsers refuse):
  it fails.
- Cursors in headless Chromium (`#selftest=cursors`), in panels and on
  the desktop (`&desktop`): an app's two windows, one with its own picture
  (8 × 4 at scale 2, half-transparent red beside opaque blue) and one with
  the crosshair. In panels each canvas has its window's cursor: the
  crosshair by name, and the picture, decoded back by the page from its
  data URL, 4 × 2 with the hotspot (3, 1), straight RGBA as the app drew
  it. On the desktop, the canvas has the picture with the pointer over its
  window, the crosshair over the other, the picture again back over the
  first, and the default once the pointer leaves. Checked against panels
  that set no cursor and a desktop showing the window that set one last:
  both fail. Both run again with large cursors (the setting 48, twice the
  browser's 24): the crosshair is the SDK's SVG, decoded back 48 pixels
  with its hotspot in the middle, black outlined white with its middle
  open, falling back to `crosshair`; the picture 8 × 4, its hotspot
  (6, 2). Checked against a page that ignores the setting and a desktop
  that never takes it: both fail. Panels again with Chromium at two pixels
  a CSS pixel (`--force-device-scale-factor=2`), with and without large
  cursors: beside each picture one at 2x, twice its pixels, the app's own
  8 × 4 exactly (16 × 8 large), the crosshair's SVG at 96 with its middle
  open, the hotspot unchanged. Checked against a page that never offers
  the sharp one and one that makes it at one pixel a CSS pixel: both fail.
- The browser tests take turns with Chromium (one at a time: the page's
  audio is real time, and several browsers at once starve it); the five
  take about 5 s. Pitches (the tone the page plays, the microphone the
  app hears) are measured as the median period between rising zero
  crossings: counting crossings over time read the playout's skips after a
  stalled page as a higher pitch (515 Hz for 440 under load), where the
  median stays at 109 samples. Under heavy load (a load average of 15 to 25
  from other work) the paste shortcut's order has failed once.

## Accessibility

Each window's accessibility tree (decision 18) is mirrored into the DOM
inside its canvas, as the canvas's fallback content, which browsers give
screen readers in the canvas's place (`adapters/web/src/aria.rs`, pure, and
the screen's `accessibility_changed`):

- Each node becomes an element with ARIA's role for its AccessKit role
  (every role the Wayland bridge sends has one, or is text or a plain
  container), its name, description, states (checked, expanded, disabled,
  selected, ...) and value: a text field's text as its text, a range's as
  `aria-valuetext`. Password fields' text never enters the page.
- Elements are kept across updates and rewritten only where their nodes
  changed; nodes gone from the tree take their elements with them.
- The canvas's `aria-activedescendant` points at the app's focus, so the
  screen reader follows it while keys go to the canvas.
- A screen reader's click on a mirrored element, or its moving focus to
  one, reaches the app as the accessibility action (click, focus), as from
  any viewer.
- Apps' announcements go to two live regions, polite and assertive.
- A page can't tell whether a screen reader runs, so the page always asks
  for the trees: a few kbit/s while typing (`accessibility-over-network.md`).

The headless-Chromium test reads the mirror's roles, names and states and
the focus pointer, and presses a mirrored button, which reaches the app as
its click action.

## Menus

Menus as data (decision 26) are drawn by the page as ARIA menus
(`adapters/web/src/menus.rs`), run by the viewer SDK's `menu` module
(`sdk/viewer/src/menu.rs`, pure: which submenus are open and which item is
highlighted, and what keys and the pointer do, as WAI-ARIA's menu and
menubar patterns have them; any viewer that draws menus itself can use it):

- A window's menu bar is a `menubar` across its panel under the title, its
  items opening `menu`s beside them; a menu the app shows is a `menu` at
  its anchor. Items are `menuitem`, `menuitemcheckbox` or `menuitemradio`
  with `aria-checked`, `aria-disabled`, and `aria-haspopup` and
  `aria-expanded` for submenus; accelerators are shown beside labels.
- The highlighted item has the DOM focus, so the screen reader says each
  as it's reached. F10 on a window's canvas enters its bar (as on Windows
  and GTK), and browse mode reaches it in the DOM too.
- Arrows move and open (Left and Right along the bar from inside its
  menus), Home and End go to the ends, a letter to the next item starting
  with it, Enter or Space chooses, Escape closes a level, Tab closes all;
  separators and disabled items are passed over. The pointer opens the
  bar's menus by click and moves between them by hover while one is open.
- A choice goes to the session (`MenuBarChoice`, draft 44; `MenuChoice`)
  and the focus back to the window. A popup left by Escape, a click
  elsewhere or the focus leaving answers dismissed (item 0).
- Lists are fixed to the page, so the panel (which clips its picture)
  doesn't clip them; a submenu that won't fit to the right opens left.
- Desktop mode draws apps' menus too, at their anchors in their windows'
  places through the magnifier (the SDK canvas's `window_on_canvas`), one
  at a time; it doesn't draw menu bars yet.
- **Apps' actions** (draft 49, `docs/design/app-actions.md`), the page's
  jump list: a window whose app has actions has an Actions button in its
  title (`aria-haspopup="menu"`, hidden while it has none), opening them
  as a `menu` below it, labelled "Actions"; a choice invokes the action
  (`InvokeAction`), as Windows' tasks do, and the focus goes back to the
  window. Clicks on a title's buttons no longer start moving the window
  (the pointer's capture took them). In desktop mode the Actions button
  is the desktop's, beside Full screen, for the focused window's app (the
  SDK canvas's focus: the last clicked, or the topmost), shown while that
  app has actions.

The headless-Chromium test
(`the_pages_menus_are_aria_menus_whose_choices_reach_the_app`) reads the
bar's and menus' roles, names, states and accelerators, walks the bar by
F10 and arrows to a radio item whose choice reaches the app, and chooses
from a context menu by a click and dismisses two by Escape and by the
focus leaving, each answer the app's; and in desktop mode
(`the_desktops_context_menus_are_aria_menus_whose_choices_reach_the_app`)
the context menu likewise, at the click on the desktop's canvas.
`an_apps_actions_are_a_menu_behind_its_windows_actions_button` reads the
button's and menu's roles and labels, chooses New Window by a click, which
reaches the app with a token, and sees the button hidden when the app
takes its actions away.

## Audio

The SDK's playout (jitter buffers, concealment, slip, mixing; decision 20)
runs in the page unchanged, as cpal's callback runs it on native viewers
(`adapters/web/src/speaker.rs`, `js/speaker.js`):

- Opus is decoded by opus-pure (Rust; libopus won't build for the browser),
  checked here against the system's libopus: libopus's packets decode
  within 65 dB of libopus's own output through concealed losses, and
  libopus decodes opus-pure's packets within 139 dB of opus-pure. WebCodecs'
  `AudioDecoder` was not used: it is asynchronous and can't conceal a lost
  packet, which the playout asks for synchronously.
- An AudioWorklet plays a ring of 48 kHz stereo on the browser's audio
  thread; a task on the page's event loop keeps 20 ms queued in 10 ms
  blocks, each rendered for the instant it will be heard (now, what's
  queued ahead, the output's latency), and packets are stamped on arrival
  by the same clock.
- Browsers keep audio suspended until the person first presses something;
  the page resumes it then, and the playout drops what was late meanwhile.
- A page playing audio isn't throttled by Chrome when hidden; other
  browsers may slow its timers, and audio would then stutter.
- The microphone (draft 17), while the session asks for it (an app granted
  it listens and this viewer drives): `getUserMedia`, which the browser asks
  the person for the first time. That prompt is the device's consent, where
  native viewers need `--microphone`, having none. It runs in the output's
  audio context at 48 kHz. A second worklet cuts what it hears into 10 ms
  blocks of mono, which the page encodes with opus-pure and sends as
  `UiEvent::Microphone` (datagrams, as native viewers send them). Echo
  cancellation is asked for, since only the device can take its own
  speakers' sound out of its microphone. Noise suppression and gain control
  are left to the apps, as native viewers leave them. A block the page was
  too busy to take within 200 ms is dropped, not sent late. When the
  session stops asking, the tracks stop, so the browser's recording mark
  goes too. While it's on, the page shows "Microphone on: heard by" and the
  apps, as a status, so screen readers say it too. A capture asked for and
  stopped before the browser opened it closes as soon as it opens. If the
  browser refuses it, the same status says so and why, by the refusal's
  name: blocked (the person or a policy said no: allow it in the site's
  settings), no microphone found, or in use elsewhere. It says so until the
  session stops asking.

The headless-Chromium test plays an app's 440 Hz tone to Chromium's fake
audio device (never the desktop's: `--disable-audio-output`, and no
PulseAudio, PipeWire or ALSA for it to find) and reads what the worklet
played: half a second at 440 Hz, its level, no underruns. Then the app,
granted the microphone, opens it: Chromium's fake microphone plays a
660 Hz tone from a file the test writes (permission given by
`--use-fake-ui-for-media-stream`, where a person would answer), and the app
hears 660 Hz at its level. The page says who hears it, and after the app
closes it, hides that and has stopped the device's tracks. Never stopping
the tracks, dropping every block, never showing the status and garbling
the samples each fail it. Asked again, the page's `getUserMedia` refuses as a
browser does when the person says no (`NotAllowedError`), and the page says
the microphone is blocked, for that app, until the app stops asking. Not measured
there yet: audio's sync with pictures, which the native stack test holds
(`testkit/tests/stack.rs`); a constant error in the time a block is heard
moves the whole stream and the tone still plays.

## Clipboard

A page can't offer the device's clipboard lazily or watch it change
without a permission prompt, so the clipboard goes both ways as the web
allows (`adapters/web/src/clipboard.rs`, pure, and the screen):

- The session's clipboard, when it has text, HTML or a PNG, is read at
  once and written to the device's (`navigator.clipboard.writeText` for
  text alone, else one `ClipboardItem` of all it had): now if the page
  has focus, else when it next has.
- The device's comes with pasting: Ctrl+V (Cmd+V, matched by the key's
  position as shortcuts are; Shift+Insert) in a window is held back for the
  browser's `paste` event, which brings the device's clipboard without
  asking; its text, HTML and a PNG picture among its files (a copied
  picture comes as one) are offered to the session, then the shortcut
  goes on, so the app pastes them (the picture read from its `File`). Where the person already allowed reading the clipboard, the
  page also reads it on focus (it never asks).
- The same text isn't offered back and forth: the page remembers the text
  the device and the session last shared.
- Text, HTML and PNG images (4 MiB at most each) and files; browsers have
  no primary selection. Other image types aren't converted.
- **Files** (draft 47, `adapters/web/src/files.rs`): a paste's `File`s
  (a browser gives their contents, never their paths) are offered as the
  file list, beside `text/uri-list` for apps to ask for; an app's paste
  has the host pull them, each read the host asks answered by
  `Blob.slice`. Files (and text) dropped on a window are the device's
  drag into the session (`dragover` offering its types, `drop` keeping
  what it carried for the drag's reads); on desktop mode's canvas too,
  where the SDK's canvas gives a drag to the window under it (each window
  it enters given its types, the one it left told, the drop the window's
  it's over). The other way (draft 48), a page
  can't put files on the device's clipboard, so while the session's
  clipboard holds files the page shows a "Copied files" notice with a
  Download button, which pulls them through the SDK into the page's
  memory and saves them as one download: a file alone as itself, more as
  one ZIP (`adapters/web/src/downloads.rs`; `file-transfer.md`), in
  desktop mode too.
- The offer goes on the control stream and keys also as datagrams, so if
  the offer's packet is lost the shortcut can reach the app first and it
  pastes what the session had before; pasting again pastes the new text.

The headless-Chromium test has the app copy (the page writes its text to
the browser's clipboard, Chromium's own in headless mode, never the
desktop's) and the page paste through Ctrl+V and a paste event (the app
hears the offer before the shortcut and reads the browser's text);
`files_pasted_or_dropped_into_the_page_are_pulled_into_the_session` has
the page paste two files (one of 300 KiB) and drop one on the window, and
the app read them all from the host's transfers folder, byte for byte;
`the_pages_clipboard_carries_html_and_images_both_ways` has the app's
text, HTML and PNG written to the browser's clipboard as one item, and a
paste of all three read by the app as they were;
`an_apps_copied_files_are_downloaded_from_the_page` has the app copy a
note and a folder of 300 KiB, and the page's download, a ZIP, unzipped
by Python into the app's files, byte for byte; both also in desktop mode
(`files_pasted_or_dropped_on_the_desktop_are_pulled_into_the_session`,
`an_apps_copied_files_are_downloaded_from_the_desktop`), the drop reaching
the app only with the canvas's translation (without it, never).

## Status

Built: the transport, the device proof, the page's windows (pictures,
chrome, moving and resizing), pointer, wheel and keys, and the
accessibility mirror, audio, the microphone, the clipboard's text and
lossy windows through WebCodecs, predictive echo, desktop mode, cursors,
menus as ARIA menus, windows' icons in their titles (draft 45), apps'
actions behind an Actions button (draft 49), and the
page served by the host with pairing links, and full screen with the
keyboard locked in desktop mode (above).
