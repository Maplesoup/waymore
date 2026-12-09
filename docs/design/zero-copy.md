# Zero copy on the local path (Stage 3)

Stage 3's performance gate: "on the local path, no CPU copy of frame data (verified with counters in the host)". It's what migration step 2 needs. A compositor that links the viewer SDK (a Hyprland plugin) shows host windows as surfaces of its own, and with zero copy it pays for them what it pays for its own clients.

## Where the copies are now (2026-12-09)

For an app's commit reaching a local viewer that takes shared pictures (VP draft 32, `docs/design/local-vp.md`):
1. **App buffer to window model.** The host reads each region's pixels from the app's shared memory (`SharedMemory::read`, mapped or `pread`) into the window's `Pixels`. GPU regions are read back on the GPU (`stage_gpu`, `glReadPixels`), then copied.
2. **Window model to the viewer's slot.** The local adapter `pwrite`s changed bands into the slot's memfd.
3. **Slot to the viewer's picture.** The viewer SDK `pread`s the changed rows.
4. The presenter's own upload.

Copies 1 and 2 are the host's. The gate needs both gone. Copy 3 and the upload are the viewer's: a GPU compositor imports the buffer and copies nothing.

## Why AP needs one thing more

A commit's regions are deltas over the previous picture, so no single app buffer need hold the whole picture. To show an app's buffer without copying it, the host must know the buffer is the picture, entire. Wayland's semantics are exactly that: a `wl_buffer` is the surface's whole content, and damage is only a hint. The bridge's buffers already are; so are SDL's GBM buffers and any double-buffered app.

Apps already treat `CommitCopied` as a buffer's release. The bridge holds each `wl_buffer` until it arrives, and SDL's GL path gives the GBM buffer back on it. So the host may hold a buffer longer without any app changing.

## AP draft 38: whole-buffer commits

`Commit.buffer` (new): the window's picture is this buffer's image, entire. It's a shared-memory buffer at `offset` with rows `stride` bytes apart, or a GPU buffer. The commit's regions then carry no pixels. They say which rectangles changed since the window's previous picture (damage), and none means all of it.

The host holds the buffer until a later commit replaces the picture and every viewer that showed this one has moved on. Then it sends `CommitCopied` for it, as now, and the app may draw into it again. An app needs two or three buffers in turn, as on Wayland. A commit with sourced regions after a whole-buffer one is fine: the host copies the held picture once and applies them.

Bounded: a window holds at most `HELD_BUFFERS` (3) whole-buffer commits: the one shown, one in flight to viewers, one waiting. Past that, a commit waits (as a commit with no free shared slot waits now), so the app gets no `FrameDone` and slows down.

### How the host holds one (slice 3's design)

- **Release order.** The bridge and SDL pair each `CommitCopied` with their oldest commit that named buffers, per window. So the host keeps that order: one `CommitCopied` per such commit, in commit order. A commit with sourced regions that arrives while a whole-buffer commit is held is copied at once, but its `CommitCopied` waits behind the held one's. `CommitCopied` needs no new field.
- **Held, copied when needed.** The windows core keeps a whole-buffer commit as the window's held picture, newer than the picture in its model, plus the damage since the model was last brought up to date. That damage is at most `HELD_DAMAGE` rectangles; past that, the whole picture. Nothing is copied at commit time; the commit is only checked (`SharedMemory::check`: the buffer holds the picture, or the GPU buffer has its size and format). The session copies the held picture into the model (`Windows::take_in`) only when something reads it: a viewer about to be sent a frame, a screenshot or colour pick, a screen capture, or the app removing the buffer. Then it releases the buffer.
- **Replaced before it was needed.** A held picture that a newer whole-buffer commit replaces before anything read it is released without being copied. Its damage carries over to the new one. Even before VP draft 38, a window that no viewer is shown (detached, hidden, or behind on acknowledgements) copies nothing for commits it skips.

## VP draft 38: buffers passed through to local viewers

- `Hello.passed_buffers`: the viewer can take apps' buffers. Honoured only where the transport says it can carry handles (`Event::ViewerShares`, as for shared pictures; QUIC never does).
- `HostMessage::PassedBuffer { window, slot, memory | gpu }`: an app's buffer, its handle beside the message, numbered by the host per window. `memory` gives size, offset and stride; `gpu` gives what AP's `GpuBuffer` does. Sent once per buffer, before the first frame that names it. `PassedBufferGone { window, slot }` when the app removes it or the window goes.
- `Frame.update = Passed { slot, rows }`: the picture is that buffer's, and `rows` changed. The viewer's acknowledgement of the frame says it has moved on from the frame before. That lets the host release the buffer the frame before named.

The viewer SDK's core gets a port for reading or importing a passed buffer (the local adapter `pread`s memory; a GPU presenter imports dmabufs). Presenters that can sample a buffer get the handle and the changed rows, not a picture.

## The session's rule

Per window, pass through when every viewer of it takes passed buffers, and when there are none (a detached window then costs nothing). Otherwise copy into the window model as now (encoders and shared-picture slots read from it), and if the window was passing through, copy the held picture in once first.

## Counters

The host counts frame bytes it copies on the CPU: reads into window models, GPU readbacks staged into host memory, and bands written into shared-picture slots. They're exposed to tests and to `hostctl` (the control channel's stats). The gate's test runs SDL's GL checkers natively against a local viewer that takes passed buffers, clicks for a while, and needs the counter at 0. The same test with a shared-picture viewer shows the copies that remain.

## Slices

1. The counters, and a test that reads them on today's local path (not zero yet). **Done (2026-12-09, VP draft 38's start):** `ControlRequest.get_stats`, answered with `HostStats { copied_into_windows, copied_into_slots }` and shown by `hostctl stats`. The windows core counts each commit's region bytes as they go into the picture; the session counts the rows it writes into slots. Against the real `pw-host`, a local viewer's 4×4 window crossed twice (`devices.rs`: 64 bytes into the window, 64 into the slot). Mutation-checked in the session's test.
2. AP draft 38: whole-buffer commits in the schema, libap (Rust and C) and conformance. **Done (2026-12-09).** On the wire, `Commit.whole` names the buffer (`WholeBuffer`: a shared buffer's offset and stride, or a GPU buffer's position), and the regions are damage with no source. The decoder gives each region its pixels' place in the buffer (`Commit::whole_regions`), so for now the windows core copies a whole-buffer commit's damage exactly as it copies regions. A window's first commit, or one that changes its size, reads all of the buffer whatever the damage. `CommitCopied` still comes at once. Holding the buffer earns nothing until something can show it uncopied, so that waits for slice 3; the protocol already allows it. libap: `Connection::commit_buffer`; in C, `pw_ap_commit_buffer`, and `pw_ap_add_buffer` to share memory, which the C ABI lacked. `pw_ap_commit_gpu`, documented as showing the buffer as the picture, now sends a whole-buffer commit, so SDL's GL path makes them already. Checked: decoder tests, a windows-core test, a conformance case against the session (the picture's colours by `PickColor`, the bytes by `GetStats`, damage past the buffer's end closing the app), the libap suite in Rust and from a C program, and SDL's GL test; each mutation-checked.
3. VP draft 38: holding whole buffers (above), passed buffers in the schema, the local adapter, the viewer SDK (and its C ABI), the session's rule.
4. Whole-buffer commits from the bridge (`wl_shm` and dmabuf buffers) and SDL's software framebuffer (its GL path makes them since slice 2).
5. The gate's test, and the numbers.
