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
  WebCodecs' `AudioDecoder`, played through an AudioWorklet.
- Each remote window is a panel in the page with chrome the viewer draws
  (title, close, moved and resized by the pointer), its picture on a canvas.
  Desktop mode is the page full-screen.
- Keys come from `KeyboardEvent.code` and `.key`, already W3C's (decision 23);
  shortcuts the browser keeps (Ctrl+W, Ctrl+T, Ctrl+N) need the page
  full-screen with the Keyboard Lock API, where the browser offers it.
- Accessibility: each window's tree is mirrored into a hidden DOM tree with
  ARIA roles, names, states and live regions, so the browser's screen reader
  (or the OS's, through the browser) reads remote apps (decision 18). The
  panels and their chrome are ordinary focusable elements.

WebTransport and WebCodecs need a secure context: the page must come from
`https://` or from `localhost`.

## Where the page comes from

Open (to decide before the page is offered to anyone): a static page at a
public HTTPS origin the project publishes, given the host's address and
certificate hash in the link's fragment by `hostctl pair --web`; the host
serving the page itself over HTTPS with its own certificate (a warning to
click through once); or `localhost` only, through SSH port forwarding. The
host's certificate for browsers is reissued every 9 to 13 days, so a page
not served by the host needs to be told the next hash before then.

For development and tests, the page is served from `localhost`, which is a
secure context.

## Testing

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
  0.3 s. CI builds the page (`scripts/web.sh`) when Rust's wasm32 target and
  wasm-bindgen-cli are installed; the test skips without the page built or
  Chromium.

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

## Status

Built: the transport, the device proof, the page's windows (pictures,
chrome, moving and resizing), pointer, wheel and keys, and the
accessibility mirror (below). Next: audio, the clipboard,
lossy windows through WebCodecs, predictive echo's drawing, desktop mode,
and pairing links (`hostctl pair --web`).
