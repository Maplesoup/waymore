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

## Left

- **`MAX_BANDS_AHEAD`** (session) has no test. The session tests have no fake video codec or slow path to drive lossy mode with.
- **Totals across a session.** Each tree is capped, but not all trees together (windows × 64 MiB). Each encoder is sized by its window, but not all encoders together (viewers × windows).
- **Adapters.** The QUIC client's set of removed window ids grows by 8 bytes per window ever closed. The QUIC adapter allocates per datagram, and prost per message decoded. Adapters aren't under the rule, but a long session would notice the first.
- **A lint.** `check-arch` could list collection fields in core state types without a stated limit, as a prompt for review. It isn't written: it would need an annotation on each of about 100 fields first.
