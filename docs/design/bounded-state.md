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

## Left

- **`MAX_BANDS_AHEAD`** (session) has no test. The session tests have no fake video codec or slow path to drive lossy mode with.
- **Totals across a session.** Each tree is capped, but not all trees together (windows × 64 MiB). Each encoder is sized by its window, but not all encoders together (viewers × windows).
- **Adapters.** The QUIC client's set of removed window ids grows by 8 bytes per window ever closed. Adapters aren't under the rule, but a long session would notice it.
- **Hot-path allocation** the audit found, a separate cleanup:
  - per audio packet: a `Bytes` copy;
  - per frame: `Pixels` band vectors on commit and on clone, scroll detection's per-row maps, and a BTreeMap node per datagram in the sender's queue;
  - per refresh band: buffers outside the pool;
  - per accessibility update: several small maps, plus a scan of the whole tree for geometry on the viewer.
- **A lint.** `check-arch` could list collection fields in core state types without a stated limit, as a prompt for review. It isn't written: it would need an annotation on each of about 100 fields first.
