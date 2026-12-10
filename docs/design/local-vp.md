# Local VP

Decision 9 says viewers on the host's own machine get VP without the network's costs: no QUIC, no TLS, no erasure coding, and eventually no encoding. The plan moved this transport into Stage 3 so a compositor can integrate as a viewer (migration step 2) before the shell exists. This note covers what's built and what's left.

## The first slice: VP on a Unix socket (2026-12-08)

`adapters/vp-local` (`pw-vp-local`) implements `pw_session::ports::ViewerPort` on a Unix socket, and provides the client. The host listens at `$XDG_RUNTIME_DIR/post-wayland/viewer.sock` by default, beside the app socket (`pw-host --local-viewers PATH`, or `off`). The reference viewer attaches there with `pw-viewer --local` (`--local-socket PATH` for another).

- **The same messages.** VP is unchanged; only the transport differs. The viewer sends length-delimited `ViewerMessage`s. The host sends each message after a tag byte (0 a `HostMessage`, 1 a `HostDatagram`), length-delimited. Audio packets that go as QUIC datagrams on the network go in order with everything else here, since nothing is lost on a local socket.
- **Who may connect.** Only processes of the host's own user: the kernel's peer credentials are checked on accept, and the socket's directory is private to the user. Another user's connection is closed before the session hears of it.
- **The device.** A local connection has no certificate. Its device key is derived from the user id, so the session's identity treats it like any device: admitted by the local proof in its Hello, as a controlling device, or refused if it has no proof. The kernel's word plus the proof is what QUIC's certificate plus the proof gives a local QUIC viewer. Since every local connection of the user has the same key, once one has paired by the proof, later ones are admitted as that paired device without it (crypto review W9): the kernel's word alone then. That is the stated threat model (same-user processes are trusted, and can read the proof anyway), not a separate check.
- **One session, two transports.** Local viewers' numbers have a high bit set (`SECOND_PORT`), so `pw_session::ports::Joined` sends each viewer's messages through the right adapter. The session core doesn't know which transport a viewer uses. There's no flow gating or path report: frames are still limited by the session's own unacknowledged-frame cap.
- **Measured** (release, this machine, `pw-probe --local` against `pw-probe` over QUIC on loopback, typing into the `click` example's 320×200 window, 200 keys, two runs each). Keypress to decoded picture: local p50 0.5 ms, p95 0.8, p99 1.0 to 1.1. QUIC p50 0.5 to 0.6, p95 0.9 to 1.0, p99 1.2 to 1.3. For a small window the transport is a small share; the session's own work dominates. Shared pictures (below) matter for large, busy windows' CPU and copies more than for keypress latency.
- **Tested.** The adapter meets the viewer port's contract test (`testkit/tests/contracts.rs`). End to end, the real `pw-host` with identity on admits a local viewer with the proof, which sees a libap app's window and clicks into it, and refuses one without the proof (`testkit/tests/devices.rs`).

**hostrun and the C viewer SDK** (2026-12-08). hostrun starts its viewer with `--local` when the host serves a local socket, and over QUIC on loopback otherwise. The C viewer SDK has `pw_viewer_connect_local(socket_path, name)`, with NULL for the default path; it's admitted by the local proof and reconnects as `pw_viewer_connect` does. A test in `sdk/viewer/capi/tests/local.rs` attaches through the C ABI, sees a libap app's window and picture, and clicks into it.

## The second slice: shared pictures (VP draft 32, built 2026-12-08)

For a viewer on the local socket, the host stops encoding. Each window's picture goes to the viewer in shared memory that the host writes and the viewer reads, and frames say which rows changed.

**The protocol.**
- `Frame.update` has `SharedPicture { slot, rows }`: the whole picture is in the viewer's slot `slot` for the window, packed at the frame's size, and only `rows` differ from the window's previous frame. After a new size every row is listed.
- `HostMessage.SharedSlot { window, slot, size }`: this slot's memory, at least `size` bytes, comes beside the message. The protocol only numbers slots (rule 2); the descriptor travels beside the message, as AP draft 2 does for apps' buffers. A slot that grows comes again.
- A viewer asks with `Hello.shared_pictures`. The session honours it only when the transport reports `Event::ViewerShares(viewer)`. The local adapter does; QUIC never does, so a viewer over the network never gets a `SharedPicture`.

**The session core** keeps, per sharing viewer and window, three slots (`vp::SHARED_SLOTS`, a fixed array). Each slot holds the picture it last got (a `Pixels` clone, sharing its bands), the frame that put it there, and its memory's size. For each new commit the session:
1. picks a slot whose frame the viewer has acknowledged; with none free, the commit waits (it isn't taken, so the app isn't told `FrameDone`);
2. sends a `SharedSlot` first if the slot's memory is too small, growing in 1 MiB steps so a window being resized doesn't get new memory every frame;
3. emits `Effect::SharePicture` with the rows that differ from the slot's old picture, then the `Frame` with the rows that differ from the previous frame.

Rows are found by band identity (`Pixels::changed_since`, one pointer comparison per 16-row band, no pixels read), so bands the app didn't redraw are neither written nor copied. Nothing is encoded: no zstd, XOR, tile cache or lossy mode for these viewers.

**The adapter.** `ViewerPort::share_picture` defaults to doing nothing. The local adapter makes a sealed memfd for each `SharedSlot` (it can't shrink or grow), passes it with `SCM_RIGHTS`, and writes the changed bands with `pwrite`: one call per band, and nothing mapped, so no `unsafe`. Slots go with their window's `WindowRemoved` or with the connection.

**The viewer.** The SDK's `SharedSlots` port (the local adapter's `LocalSlots`) reads with `pread`. `HostChannels.shared` hands it to the core for each connection, and the Hello asks for shared pictures only when it's set. The core copies the frame's rows from the slot into its picture, so presenters are unchanged, and acknowledges the frame, which frees the slot. The C viewer SDK's `pw_viewer_connect_local` and `pw-viewer --local` take shared pictures this way.

Copies per frame: app to window model (as before), window model to slot (changed bands), slot to the viewer's picture (changed rows), then the texture upload (as before). This removes the XOR, zstd compress and decompress, and the socket copy.

**Checked by:**
- session tests: slot choice, reuse once acknowledged, rows by band, growth, and none for a transport that can't carry memory;
- a conformance case;
- the adapter's test that memory crosses the socket and only the shared rows are written;
- the SDK's test of copying rows from slots;
- end to end, `devices.rs` against the real `pw-host`: a local viewer gets every frame as a shared picture, with the app's pixels. Mutation-checked: with sharing turned off in the session, the test fails.

**Still to measure:** host and viewer CPU for a 4K window changing every frame, local shared against local encoded and against a Wayland compositor (the Stage 3 budget). That needs the bare-metal runner.

**Since (draft 38, 2026-12-10):** apps' own buffers are passed through to viewers that take them, so for an app making whole-buffer commits the host copies nothing on this path (`docs/design/zero-copy.md`). Memory buffers are read by the viewer SDK. GPU buffers go to viewers whose presenter imports their format and layout, as a compositor does: the SDK tells the presenter of each buffer, and the presenter takes its dmabufs from the transport and shows pictures in them as they are. The C SDK's `pw_viewer_connect_local_importing` gives them to C. Shared pictures remain for commits with regions and for mixed viewers. Passed buffers go only to viewers that take shared pictures too, since a shared picture following a passed one is sent whole.

## Not yet

- **The reference viewer imports no GPU buffers.** It draws on the CPU, so it takes memory buffers only. A compositor (a Hyprland plugin, migration step 2) is what GPU buffers are for.
- **Not measured against a Wayland compositor** (the Stage 3 budget), or with large, busy windows (4K video). That belongs with the shared-picture slice.

