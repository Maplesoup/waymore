# The tile cache: frames as commands, Stage 1

2026-12-01. The last part of VP v0's frame commands (plan, "Stage 1 — Foundations": scroll and move zones, changed rows, lossless refresh and lossy ring layout came earlier). Content a viewer has shown before comes back as references to tiles it kept, not pixels.

## Shape

- **Tiles** (`pw_frame::tiles`, pure) are 64-pixel squares on the picture's grid, full ones only. Each is named by its content: XXH3-64 over its rows, which host and viewer compute alike.
- **The host assigns the viewer's slots.**
  - **The index.** The session keeps a `TileIndex` per viewer: slot to hash, least recently used first out. So it knows exactly what the viewer's `TileStore` holds without asking.
  - **The offer.** A viewer offers its cache in its Hello (`TileCache`: its slots, and the hash in each slot it holds). Even the first frames after a reattach can then use it.
- **Deltas carry tile commands** (VP draft 8):
  - `tiles` puts the tile kept in a slot at a place;
  - `store` keeps a tile of the resulting picture in a slot;
  - `blank` makes the delta against an all-zero picture.
- **Encoding** (`pw-encode`, lossless path).
  - **Changed tiles.** After the zones and changed rows are planned, every full tile with a non-zero XOR byte is hashed: this is where damage is checked tile by tile.
  - **References and keeps.** A changed tile the viewer holds becomes a reference, and its XOR bytes are zeroed: the viewer puts the cached tile over them, so it needs nothing else. Other changed tiles that aren't one colour are kept, at most 256 a frame.
  - **Commit.** The index changes only when the frame is committed, not when a candidate is dropped for lossy video.
  - **Blank deltas.** A window's first frame to a viewer with a cache is a blank delta: a keyframe's data, minus tiles it holds, keeping new ones.
- **Viewer.** It applies the delta as before, then puts the referenced tiles in place, then keeps the new ones. The order doesn't matter to the XOR, which is zero under referenced tiles. The store survives reattaches: 2,048 slots, 32 MB, by default (`Viewer::set_tile_slots`).
- **Damage across skipped frames** needs nothing new. The window model shares undamaged bands with the previous picture, the encoder re-hashes only bands that changed, and it always diffs against the picture the viewer has. So damage from frames it skipped is still covered, checked row by row and now tile by tile.

## Measurements

foot through the bridge, the probe as the viewer, through spike-netsim.

| | No cache | 2,048 slots |
|---|---|---|
| Warm reattach, first picture's frames (foot, static text, 6 attaches) | 25,772 B | 1,071 B |
| ... time to first picture at 50 ms, 3 Mbit/s | 352 ms | 65 ms |
| ... at 150 ms, unlimited | 169 ms | 159 ms |
| foot flipping between two screens every 250 ms (stand-in for switching tabs) | 1,252 kbit/s | 129 kbit/s |
| Scrolling foot's scrollback 20 notches up and 20 down | 19 kbit/s | 20 kbit/s |

## Findings

1. **Scrolling isn't what the cache is for.**
   - **Why it misses.** New content enters at one edge and is kept there. Scrolling back, it enters at the other edge, where nothing was kept, and scroll distances rarely land on the 64-pixel grid.
   - **What helps instead.** The viewer's row cache is what helps scrolling (`docs/design/prediction.md`). The tile cache helps content that returns in place: switching back to a tab, a dialog that closes, a caret's two blink states, a reattach.
2. **The offer must come with the Hello.** Sent as a message after it, the host had already encoded the first frames as keyframes, and nothing referred to the cache again: the first measurement showed no gain.
3. **Duplicate tiles in one frame** (a pattern that repeats across columns) are kept once.

## Still to come

- **Keyframes kept in tiles.** A window resized, or a lossy window turning lossless, still sends a keyframe that keeps nothing. Blank deltas could replace those keyframes whenever the viewer has a cache.
- **Tiles for lossy windows.** Video-like content doesn't recur exactly, so these probably aren't worth it.
- **Cache sizing per device** (phones), and eviction weighted by how often a tile came back.
