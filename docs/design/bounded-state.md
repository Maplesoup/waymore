# Bounded state

Decision 31 (2026-12-02): every collection a pure core keeps across events has a limit, set by a parameter; its storage is allocated at construction; and reaching the limit has a stated, tested rule. Kani, fuzzing and perf runs go through `scripts/capped.sh`.

The rule came from a Kani proof that never finished. CBMC, checking the input reorder buffer, grew past 7.6 GB and killed other processes on the machine. The buffer kept its waiting events in a growable map, which CBMC models byte by byte. Rebuilt as a ring of N slots (`modules/input`), the same buffer is proved for any sequence numbers in 8 s, with N = 4.

## The audit

The first audit of the pure cores (`crates/`, `modules/`, `sdk/viewer`) looked for every collection that persists across events. These were unbounded or could be grown by a peer:

| Where | What could grow | Now |
|---|---|---|
| `modules/transport` receiver | One datagram could make a viewer allocate 4 GiB (k × symbol size). Any frame number was accepted, and one huge number made each tick loop for ever. | `ReceiverLimits`: a frame's shape must be one the sender makes; frames at most 64 past the next undelivered one; 1024 windows; 64 MiB of frames being rebuilt |
| `sdk/viewer` | Picture buffers sized by any width and height a host sent; frames held for any number of unannounced windows; windows and audio streams without limit | `MAX_DIMENSION` in the protocol, checked on decode; `ViewerLimits` |
| `modules/windows` | Any number of windows per app | 256 per app (a protocol floor), 4096 in all |
| `modules/session` | Audio streams, unanswered menus, activation tokens (one input serial minted any number) | `Limits`: 64 streams per app (floor), 256 in all; 16 menus per window; 16 tokens per app |
| `crates/a11y` | Splices could grow a node's text without limit | 64 MiB per tree (`Tree::with_max_bytes`), counted incrementally |
| `modules/clipboard` | Kept copies (types × 16 MiB, outliving the app); fetches leaking past the cap through eager fetches | 32 MiB kept per selection; eager fetches count against the fetch limit |
| `proto` | Titles, app ids, MIME types and stream names capped only by the message size (256 MiB from apps); input text likewise | Names 256 B, titles 4 KiB, 64 types per offer, input text 4 KiB |
| `sdk/viewer` predictors | Pending keystrokes and wheel events while the host confirms nothing | 256; past it, the guesses are dropped as for an unpredictable key |
| `crates/audio` playout | Streams | 256 by default |
| `modules/input` | (Reorder buffer, above) | A ring of 4096 slots; a copy further ahead is dropped, since its stream copy follows |

Limits that existed but were untested now have tests: `MAX_NODES`, the audio delay ring, `LOG_LEN`, `RECENT_INPUTS`, `MAX_STORES`, the viewer's picture pool, the row cache.

Settling the reorder buffer's rule also found a bug. After a reconnect, a viewer kept numbering input from its last connection, while the host started again at 1. So its input was held until 4,096 events had piled up.

## Hot-path allocation (2026-12-02)

Measured first. `testkit/tests/allocations.rs` counts allocations per operation on each hot path, with a counting allocator, frames kept in flight and the effect list reused. `PW_ALLOC_TRACE=1` shows where each comes from. The numbers it holds:

| Path | Before | After |
|---|---|---|
| A keystroke through the session (4K window) | 9 allocations, 6.6 KB | 2, 20 B |
| A scrolling frame encoded (1080p) | 10 | 2 |
| Screens flipping, with the tile cache | 10 | 3 |
| A lossy window's refresh (1080p, per episode) | about 92 band buffers of 120 KB, thousands of map nodes | 2 per band |
| A 10 ms audio packet | 3 | 0 |
| A frame through the transport, both ends | 6 or 7 | 0 |
| A frame applied by the viewer | 1 | 0 |
| A keystroke's accessibility update, host and viewer | 11 and 9, with a copy of each touched node's text | 0 |

The fixes:
- **Pictures:** a picture's list of bands is shared, so cloning one allocates nothing, and comes from the pool like the bands.
- **The encoder:** refresh band pictures come from the encoder's pool instead of fresh buffers. The pool keeps a picture's worth of spares until the window has gone 10 s without a refresh. The refresh plan and hashes are reused.
- **Scroll detection:** the maps it built per frame are gone. Only changed rows can vote for a shift, so it looks up just their hashes, in a table it keeps. A keystroke now costs one pass instead of building a map: 4K keystrokes encode faster than before.
- **Payloads:** `crates/arena` carves payloads from a few chunks, each reused once its payloads are dropped. A plain `BytesMut` reclaims only when every payload is gone, which never happens with frames in flight. It is bounded by bytes kept. The encoder, the sender, the session's audio and the receiver use it.
- **The transport:** the sender's queue is a heap instead of a map. The receiver keeps each window's frames in rings of `frames_ahead` slots made up front, the same shape as the input reorder buffer.
- **Accessibility:** the tree copies touched nodes into reused buffers, field by field, instead of cloning them, and keeps its other working memory between updates (bounded: 64 copies). A proptest now checks that a refused update leaves the tree exactly as it was. The viewer asks for geometry by looking at the runs an update touched, not the whole tree.
- **Effects:** `Session::handle_into` and `Viewer::handle_into` append to a list the shell reuses.

What remains is by design: the lists a frame message owns, made once at their size.

## Totals across a session (2026-12-02)

Limits per item still let the session grow as items multiply: trees × 64 MiB, and encoders × viewers × windows.

| What | Grew with | Now |
|---|---|---|
| Encoders' working memory (raw and compressed rows, a keyframe candidate, the lossy picture, refresh band buffers, payload arena) | viewers × windows, each holding a picture's worth after its first keyframe (over 33 MB at 4K) | One `EncodeScratch` per session, sized by the largest frame (the session encodes one frame at a time); an encoder keeps only its pictures, which share bands with the window model, and their row hashes. The payload arena is session-wide: 16 MiB kept |
| Video encoders | windows going lossy, never let go | `Limits::video_encoders` (8). A window that would go lossy without one stays lossless; a window lossless for 10 s lets go of its encoder |
| Viewers | connections | `Limits::viewers` (32); one more is closed as it connects |
| Pictures viewers lag on | viewers × windows × 2 pictures: an encoder keeps the picture its viewer has (and a lossy window its lossless one), pinning bands the window has replaced | `Limits::lagging_bytes` (512 MiB) of such bands. Past it, encoders let go (the viewer gets a keyframe when it takes frames again): those of viewers not taking frames first, then the largest. Measuring costs one comparison for an encoder that's caught up (it shares the window's band list) |
| Accessibility trees | windows × 64 MiB | 64 MiB per app, all its windows together (stated in ap.proto as a floor), and 256 MiB in all |
| Cursor pictures (draft 9) | windows × 256 KiB, kept for viewers that attach later | `Limits::cursor_bytes` (16 MiB) kept in all; past it a picture goes to the viewers attached but isn't kept. The viewer SDK keeps none: it hands each cursor to the presenter |
| The viewer's video decoders, and its trees | windows, decoders kept for good | `ViewerLimits::video_decoders` (16; a window's goes once it's lossless again) and `ViewerLimits::a11y_bytes` (256 MiB) |

The rule for an oversized tree also fixed a loop. An update past a tree's byte limit used to drop the tree and ask the app for it whole, and the whole tree was refused again: a bridge resends at once. Now a byte refusal asks at most every 30 s (`A11Y_RESYNC_US`), and the window's changes are ignored until a whole tree that fits arrives. Structural errors still ask at once.

Lossy mode can now be driven in the session tests (the stand-in codec on a slow path), so `MAX_BANDS_AHEAD` has its test.

## The QUIC adapter (2026-12-02)

Adapters aren't under the rule, but the adapter on every frame's path was allocating per frame and per datagram, and keeping a set that only grew:
- **Frame objects** (the encoded frame message the sender cuts into datagrams) were a fresh `Vec` per frame, as big as the frame. They're encoded into a per-connection arena now, sized exactly: `Message::encode_sized` builds the wire form once and hands its length to the arena.
- **Datagrams besides frames** (audio packets, focus moves; the viewer's input) were copied into a fresh `Bytes` each. They come from small arenas.
- **Repeated datagrams** (input and focus moves go three times) spawned a task per datagram to send the later copies. One task per connection keeps the copies due.
- **Removed windows.** The client kept every removed window's id, to drop late symbols and frames for it. Window ids increase and are never reused (vp.proto), so it keeps the highest announced and the live ones instead, as the viewer SDK does: an id at or below the highest that isn't live was removed.

## The lint (2026-12-02)

`cargo xtask check-arch` parses the pure crates (with `syn`) and lists every struct field whose type holds a collection (`Vec`, `VecDeque`, maps, sets, heaps, boxed slices; references don't count) without a doc line starting `Bound:`. The schema crate is left out: its messages are bounded by the limits it states and checks on decode. Test and proof code is left out too. The lint asks only that the statement be there; review judges it.

Writing the 102 statements found one real gap: nothing limited how many apps a session takes. `Limits::apps` (256) does now; one more is closed as it connects. Checking them against the code corrected several first drafts (what the audio playout and the session do at their stream limits, the predictor's cells, the row cache's spares), which is the review the lint is for.

## Inside dependencies (2026-12-02)

Measured, then fixed at the source (`docs/upstream.md`):
- **quinn** copied every received UDP message into a fresh buffer and allocated again splitting it into packets. Our quinn fork copies them into reused chunks, bounded (16 of 256 KB).
- **quinn-proto** tracked sent packets in a `BTreeMap`, allocating nodes as packets came and went. Our quinn-proto fork keeps them in a ring indexed by packet number (they only increase).
- Together: 0.45 → 0.00 allocations per datagram through quinn, held there by `adapters/quic/tests/allocations.rs`.
- **prost** needed nothing: our hot-path messages decode without allocating, except the lists a frame owns (its conversion to our types reuses prost's buffers).

## Left

- Nothing on the list. prost's growth of repeated fields while decoding (a few small reallocations per frame) is a finding, not a patch (`docs/upstream.md`).
