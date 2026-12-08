# Local VP

Decision 9 says viewers on the host's own machine get VP without the network's costs: no QUIC, no TLS, no erasure coding, and eventually no encoding. The plan moved this transport into Stage 3 so a compositor can integrate as a viewer (migration step 2) before the shell exists. This note covers what's built and what's left.

## The first slice: VP on a Unix socket (2026-12-08)

`adapters/vp-local` (`pw-vp-local`) implements `pw_session::ports::ViewerPort` on a Unix socket, and provides the client. The host listens at `$XDG_RUNTIME_DIR/post-wayland/viewer.sock` by default, beside the app socket (`pw-host --local-viewers PATH`, or `off`). The reference viewer attaches there with `pw-viewer --local` (`--local-socket PATH` for another).

- **The same messages.** VP is unchanged; only the transport differs. The viewer sends length-delimited `ViewerMessage`s. The host sends each message after a tag byte (0 a `HostMessage`, 1 a `HostDatagram`), length-delimited. Audio packets that go as QUIC datagrams on the network go in order with everything else here, since nothing is lost on a local socket.
- **Who may connect.** Only processes of the host's own user: the kernel's peer credentials are checked on accept, and the socket's directory is private to the user. Another user's connection is closed before the session hears of it.
- **The device.** A local connection has no certificate. Its device key is derived from the user id, so the session's identity treats it like any device: admitted by the local proof in its Hello, as a controlling device, or refused if it has no proof. The kernel's word plus the proof is what QUIC's certificate plus the proof gives a local QUIC viewer.
- **One session, two transports.** Local viewers' numbers have a high bit set (`SECOND_PORT`), so `pw_session::ports::Joined` sends each viewer's messages through the right adapter. The session core doesn't know which transport a viewer uses. There's no flow gating or path report: frames are still limited by the session's own unacknowledged-frame cap.
- **Measured** (release, this machine, `pw-probe --local` against `pw-probe` over QUIC on loopback, typing into the `click` example's 320×200 window, 200 keys, two runs each). Keypress to decoded picture: local p50 0.5 ms, p95 0.8, p99 1.0 to 1.1. QUIC p50 0.5 to 0.6, p95 0.9 to 1.0, p99 1.2 to 1.3. For a small window the transport is a small share; the session's own work dominates. Shared pictures (below) matter for large, busy windows' CPU and copies more than for keypress latency.
- **Tested.** The adapter meets the viewer port's contract test (`testkit/tests/contracts.rs`). End to end, the real `pw-host` with identity on admits a local viewer with the proof, which sees a libap app's window and clicks into it, and refuses one without the proof (`testkit/tests/devices.rs`).

**hostrun and the C viewer SDK** (2026-12-08). hostrun starts its viewer with `--local` when the host serves a local socket, and over QUIC on loopback otherwise. The C viewer SDK has `pw_viewer_connect_local(socket_path, name)`, with NULL for the default path; it's admitted by the local proof and reconnects as `pw_viewer_connect` does. A test in `sdk/viewer/capi/tests/local.rs` attaches through the C ABI, sees a libap app's window and picture, and clicks into it.

## The second slice: shared pictures (design, 2026-12-08)

For a viewer on the local socket, the host stops encoding. Each window's picture goes to the viewer in shared memory that the host writes and the viewer reads, and frames say which rows changed.

**VP draft 32.**
- `Frame.update` gains `SharedPicture { uint32 slot; repeated RowRange rows; }`: the picture is in the viewer's shared slot `slot` for this window, packed BGRX at the frame's size, and only `rows` changed since that slot last held a picture.
- `HostMessage` gains `SharedSlot { uint64 window; uint32 slot; uint64 size; }`: this slot's memory (at least `size` bytes) comes beside the message. The descriptor travels beside the message on the Unix socket, as AP draft 2 does for apps' buffers; the protocol only numbers slots (rule 2). A slot that's resized comes again.
- A viewer asks with `Hello.shared_pictures`. The session honours it only when the transport says the viewer can take memory: the local adapter reports `Event::ViewerShares(viewer)`, and the network never does. So a viewer over QUIC never gets a `SharedPicture`.

**The session core** (pure) keeps, per local viewer and window, a ring of three slots. Bound: 3 per viewer-window, within the viewer and window limits. Each slot remembers the picture it last held (a `Pixels` clone, which shares its bands) and the frame that wrote it. When a window has a new commit, the session:
1. picks a slot whose frame the viewer has acknowledged, and sends nothing if none is free (as with `MAX_UNACKED`);
2. finds the changed rows by comparing band identity with that slot's old picture (`Pixels::shares_row`): rows the app never re-sent share their band and aren't copied;
3. emits `Effect::SharePicture { viewer, window, slot, pixels, rows }` and then the `Frame`.

Nothing is encoded, and there's no zstd, XOR, tile cache or lossy mode for these viewers.

**The port.** `ViewerPort::share_picture(viewer, window, slot, &Pixels, rows)`, defaulting to unsupported. The local adapter keeps a memfd per slot (sealed against shrinking, mapped once), copies the changed rows into it, and passes the descriptor with `SharedSlot` the first time and after a resize. That's one copy of the damage, from the window model into the slot.

**The viewer SDK.** A `SharedMemory`-like port maps slots read-only. The core copies the frame's changed rows from the slot into its picture, so presenters are unchanged, and acknowledges the frame, which frees the slot. Copies per frame: app to window model (as today), window model to slot (damage only), slot to the viewer's picture (damage only), then the texture upload (as today). Compared with now, this removes the XOR, zstd compress and decompress, and the socket copy.

**Checked by:**
- session tests for slot choice, freeing on ack, damage by band identity, resizing, and never sharing with a QUIC viewer;
- a conformance case;
- the viewer port's contract test, with memory, on the local adapter;
- end to end, the reference viewer on `--local` showing an app's window without a byte of zstd;
- measurement: host and viewer CPU for a 4K window that changes every frame, local shared against local encoded and against a Wayland compositor (the Stage 3 budget).

**Later:** true zero copy, passing apps' own buffers and dmabufs through to the viewer, needs buffer release in AP (the viewer would hold the app's buffer). That's the slice after.

## Not yet

- **Pictures still go encoded.** Frames are zstd-coded deltas copied into the socket, as on the network. Next: share each window's picture with a local viewer as memory, and apps' GPU buffers as dmabufs, passed beside messages as AP draft 2 does for apps. Damage would travel as rectangles, with nothing encoded or copied. That needs a VP schema change (buffers added and referred to by frames), the session to emit "this window's picture is in that buffer" rather than encode for such viewers, and the SDK's presenters to import the buffers.
- **Not measured against a Wayland compositor** (the Stage 3 budget), or with large, busy windows (4K video). That belongs with the shared-picture slice.

