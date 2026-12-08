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

## Not yet

- **Pictures still go encoded.** Frames are zstd-coded deltas copied into the socket, as on the network. Next: share each window's picture with a local viewer as memory, and apps' GPU buffers as dmabufs, passed beside messages as AP draft 2 does for apps. Damage would travel as rectangles, with nothing encoded or copied. That needs a VP schema change (buffers added and referred to by frames), the session to emit "this window's picture is in that buffer" rather than encode for such viewers, and the SDK's presenters to import the buffers.
- **Not measured against a Wayland compositor** (the Stage 3 budget), or with large, busy windows (4K video). That belongs with the shared-picture slice.
- **hostrun and the C viewer SDK** still use QUIC for local hosts. `pw_viewer.h` needs a way to attach locally.
