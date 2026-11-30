# How production remote-desktop protocols compress desktop and window content (RDP, Citrix HDX Thinwire, SPICE, NoMachine NX, PCoIP, xpra)

Research date: 2026-11-30. Where possible the notes come from source code read at a specific commit:
- spice-server `3c863c1e` (2026-11-27)
- xpra `cb2cba1d` (2026-11-30)
- FreeRDP `345a9ec1` (2026-11-30)

The other sources are the Microsoft Open Specifications (pages last updated 2025-08-11), Citrix product docs (last published 2026-11-24), the Microsoft Research tech report MSR-TR-2014-31, and the 2003 NoMachine NX compression paper. Citrix and Teradici publish no internals. PCoIP claims come only from search-result snippets, because the HP Anyware and Teradici sites blocked automated fetches.

Spike numbers for comparison: at 4K (3804x2085), a browser scroll frame is 100–450 KB, and the host spends 42–57 ms on whole-frame copies, hashing, XOR and zstd.

---

## 1. How does each system classify content per region and pick a codec?

### Takeaway
Every production system classifies content from cheap signals:
- where the damage is and how often it repeats (xpra, SPICE, Citrix "adaptive display"),
- a quick per-image statistic (SPICE samples pixel pairs to measure "graduality"; xpra uses pixel count),
- hints from the app or window manager (xpra maps window class, role and title to content types; SPICE knows the X/QXL drawing operation; NX keeps text as X protocol).

None of them run expensive whole-frame analysis. Text and flat synthetic content always stays lossless. Only large, repeatedly damaged regions get promoted to a video codec, and they are demoted back once they go quiet.

### Cited Findings

**Citrix Thinwire (Selective Encoder, the default mode)**
- Selective encoding is the default. Thinwire "analyze[s] the screen contents in real-time and select[s] the best method to encode each part of the screen." The classes are:
  - Text: lossless
  - Simple images and solid colours: lossless
  - Complex or photographic images: JPEG
  - Transient content and moving images: a video codec (H.264, H.265 or AV1) in YUV 4:2:0

  — [Citrix: Thinwire Selective Encoder (published 2026-11-24)](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/graphics/thinwire/thinwire-selective-encoder)
- "Adaptive Display… identifies moving images (video, 3D in motion) and uses a video codec in the parts of the screen where the image is moving." The video codec is chosen from VDA and client capabilities: AV1 preferred, then H.265, then H.264 for legacy setups or when the VDA has no GPU. — [Citrix: Thinwire Selective Encoder](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/graphics/thinwire/thinwire-selective-encoder)
- The "Use video codec for compression" policy has four values:
  - "For actively changing regions": "the video codec is used for areas where there is constant change on the screen, other data uses still image compression and bitmap caching"
  - "For the entire screen"
  - "Do not use video codec"
  - "Use when preferred" (the default, where the system decides "based on various factors")

  — [Citrix: Graphics policy settings](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/policies/reference/ica-policy-settings/graphics-policy-settings.html)
- The Citrix Tech Zone page (seen only as a search snippet) says text is "almost always encoded in a lossless fashion using Run-Length Encoding (RLE)", and that "Optimize for 3D graphics workload" disables lossless text detection and sends text through H.264/H.265 instead. — [Citrix Tech Zone: HDX Graphics design decisions](https://docs.citrix.com/en-us/tech-zone/design/design-decisions/hdx-graphics)
- Lossless text is not compatible with NVENC or AMD hardware encoding: "If you enabled lossless text, lossless text takes priority over NVENC hardware encoding." With Intel, lossless text works only with the video codec set to "for the entire screen". — [Citrix: Graphics policy settings](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/policies/reference/ica-policy-settings/graphics-policy-settings.html)

**SPICE (spice-server): choosing a still-image codec**
- `get_compression_for_bitmap()` in `server/dcc.cpp` works as follows:
  - Bitmaps smaller than 54 bytes (`MIN_SIZE_TO_COMPRESS`) are sent raw.
  - In the default `AUTO_GLZ`/`AUTO_LZ` modes, a bitmap whose graduality level is `BITMAP_GRADUAL_HIGH` (photographic) goes to **QUIC**, SPICE's lossless predictive image codec, or to JPEG if the WAN option allows lossy.
  - Everything else (synthetic or UI content) goes to **GLZ** (LZ with a global dictionary) or LZ.
  - Palette bitmaps cannot use QUIC.

  — [spice-server dcc.cpp](https://gitlab.freedesktop.org/spice/spice/-/blob/master/server/dcc.cpp)
- The graduality classifier (`server/spice-bitmap-utils.c` and `.tmpl.c`):
  - It samples pixel pairs every 15 pixels (`SAMPLE_JUMP 15`).
  - Each pair scores +0.5 if identical, +1.0 if "contrasting" (any channel differs by 60 or more for 24/32-bit, or 8 or more for 16-bit), and −0.25 if it differs gently.
  - A mean below −0.03 means HIGH graduality (photo). A mean below 0.002 means MEDIUM. Anything else is LOW (synthetic).

  It is a very cheap "photo vs UI" test. — [spice-server spice-bitmap-utils.c](https://gitlab.freedesktop.org/spice/spice/-/blob/master/server/spice-bitmap-utils.c)
- JPEG is used only when `can_lossy` is set and WAN JPEG compression is enabled. Its default quality is 85 (`priv->encoders.jpeg_quality = 85`). — [spice-server dcc.cpp](https://gitlab.freedesktop.org/spice/spice/-/blob/master/server/dcc.cpp)

**SPICE: video stream detection** (`server/video-stream.h`, `video-stream.cpp`)
- A stream candidate is a sequence of "streamable" copy drawables with the same destination rectangle and source size:
  - The next frame must arrive within 200 ms (`RED_STREAM_DETECTION_MAX_DELTA = NSEC_PER_SEC/5`) while detecting, or within 1 s (`RED_STREAM_CONTINUOUS_MAX_DELTA`) once a stream exists.
  - A stream starts after 20 frames (`RED_STREAM_FRAMES_START_CONDITION 20`), provided at least 20% of them were "gradual", i.e. not LOW graduality (`RED_STREAM_GRADUAL_FRAMES_START_CONDITION 0.2`). The graduality filter applies only in `streaming-video=filter` mode.
  - The minimum area is 96×96 (`RED_STREAM_MIN_SIZE`).
  - The counters reset after 100 non-gradual frames (`RED_STREAM_FRAMES_RESET_CONDITION`).
  - A stream stops after 1 s with no frames (`RED_STREAM_TIMEOUT`).
  - The starting bitrate is 10 Mbps, or 2.5 Mbps on low-bandwidth links, and the stream may use 80% of channel capacity (`RED_STREAM_CHANNEL_CAPACITY 0.8`).

  — [spice-server video-stream.h](https://gitlab.freedesktop.org/spice/spice/-/blob/master/server/video-stream.h)

**xpra: video or still images, per window**
- In `get_best_encoding_video()` (`xpra/server/window/video_compress.py`):
  - Windows with a `text` content type always get non-video encodings at quality 100, unless `XPRA_TEXT_USE_VIDEO` is set. System trays always use non-video at quality 100.
  - Areas smaller than 64×64 never use video. Neither does a window resized in the last 350 ms.
  - Without a video hint, video needs damage in the last 4 s of at least 3× `videomin` pixels, where `videomin` is `min(640*480, window area)`, divided by 3 when a video hint is present.
  - It also needs last-second pixels of at least 1/8 of the 4-second total ("framerate lowered" otherwise).
  - Finally the update must exceed `MAX_NONVIDEO_PIXELS = 4096` multiplied by several factors: a speed multiplier, 3× for override-redirect windows, a discount over the first 9 frames ("the window may be temporary"), and halved if an encoder already exists.
  - A GPU encoder raises the video hint.

  — [xpra video_compress.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/video_compress.py)
- Still-image choice (`select_auto_encoding()` in `encoding_policy.py`):
  - Updates below `rgb_auto_threshold` are sent as raw RGB (lz4-compressed). `MAX_PIXELS_PREFER_RGB` defaults to 4096 pixels, and the threshold scales with bandwidth, between 1 K and 32 K pixels.
  - Otherwise: WebP if lossless or the area is ≤ 512 K pixels (`WEBP_EFFICIENCY_CUTOFF`), JPEG if lossy, then AVIF and JPH. PNG is the lossless fallback.

  — [xpra encoding_policy.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/encoding_policy.py); [xpra compress.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/compress.py)
- Content types come from configuration rules keyed on window properties. `fs/etc/xpra/content-type/{10_role,30_title,50_class,70_commands,90_fallback}.conf` map, for example, `class-instance:xterm=text`, `.*terminal.*=text`, `cheese=video`, `chromium-browser=browser`. There is also a desktop-menu category to type mapping. — [xpra content_guesser.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/content_guesser.py); [xpra Encodings.md](https://github.com/Xpra-org/xpra/blob/master/docs/Usage/Encodings.md)
- Video sub-region detection (`video_subregion.py`):
  - It scores candidate rectangles from damage events in the last 5 s (`MAX_TIME`), needing more than 20 events (`MIN_EVENTS`) and a region of at least 128×96.
  - Score = `100*inregion + max(0, inregion-0.35)*(sqrt(min(6, ratio))-1)*80`, where `inregion` is the share of damage events inside the rectangle and `ratio = inregion / (rectangle area / window area)`. The score is then multiplied by sqrt(fraction of the rectangle actually damaged). Child windows get +20.
  - Decisions: keep the current region if it scores ≥ 160. Pick a new one at ≥ 120, or ≥ 100 if nothing better exists. Try merged rectangles at ≥ 110.
  - The region is re-evaluated only after 10 new events. Video is used for it only once it has ≥ 20 events and ≥ 10 fps (`MIN_VIDEO_EVENTS`, `MIN_VIDEO_FPS`), halved for `video` content types.
  - Non-video areas outside the region get a 40% quality boost (`quality_pct = 140`).

  — [xpra video_subregion.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/video_subregion.py); [xpra video_compress.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/video_compress.py)

**RDP**
- RDP 8 introduced H.264 for "video content detected on the server" (RemoteFX Media Streaming). RDP 8.1 "mixed mode" used H.264 for images too, while text used a proprietary codec. AVC444 in RDP 10 (Windows 10 1511 / Server 2016 TP4, Nov 2015) sends the whole desktop as 4:4:4 H.264. — [Microsoft: RDP 10 AVC/H.264 improvements (2016-01-11)](https://techcommunity.microsoft.com/t5/microsoft-security-and/remote-desktop-protocol-rdp-10-avc-h-264-improvements-in-windows/ba-p/249588)
- The EGFX codec set is negotiated through capability versions 8.0 to 10.7, plus undocumented 11.x versions used by Azure. FreeRDP's headers list undocumented 11.x flags `HEVC_ENABLE` (11.2+), `AVCMM_ENABLE` (11.3/11.5) and `HEVC_I444` (11.5+). FreeRDP also defines custom AV1 and AV2 capability sets (`RDPGFX_CAPVERSION_FRDP_1/2`) with an I444 flag. — [FreeRDP include/freerdp/channels/rdpgfx.h](https://github.com/FreeRDP/FreeRDP/blob/master/include/freerdp/channels/rdpgfx.h)

**NoMachine NX (2003 design)**
- NX keeps text and vector rendering as X protocol and applies lossy JPEG only to X requests that carry real bitmap images: "NX… preserves the original X protocol to handle text and graphics rendering and uses lossy image compression only for X requests carrying actual bitmap images." The image method (JPEG, PNG, ZLIB, RDP or Tight packing) is chosen from link speed at session start. — [Pinzari, NX X Protocol Compression, D-309/03 (2003-09-26)](https://ftp.etersoft.ru/pub/Etersoft/OFFICE@Etersoft/distr/NoMachine%20NX/doc/NX-XProtocolCompression.pdf)

**PCoIP (search snippets only)**
- PCoIP "dynamically chooses the appropriate codec to apply, depending on the type of content" and differentiates text from high-resolution pictures. PCoIP Ultra uses "an expanded array of encoders… according to content characteristics", and enables GPU offload "when displays are rendering highly dynamic content". — [HP Teradici blog: importance of lossless](https://connect.teradici.com/blog/the-importance-of-lossless-support); [HP Anyware: PCoIP Ultra](https://anyware.hp.com/web-help/pcoip_client/mac/22.07/features/pcoip/ultra-common)

### Inferences
- The common recipe is threefold:
  1. Use semantic hints from the app or window manager.
  2. Find a region that keeps changing, with temporal statistics over the last few seconds (event count, fps, share of damage events in the region).
  3. Run a cheap pixel statistic per update, such as SPICE graduality or pixel count.

  All three fit naturally into our per-window, sans-IO core. The hints become AP protocol data (an app declares content kind, much as it already declares scroll mode). The temporal statistics are a pure function of the damage-event history. The pixel statistic is a pure function of a sampled tile.
- xpra's thresholds give a starting set for our policy core: about 20 events, 10 fps, a 5 s window, a 128×96 minimum, a 350 ms resize hold-off, and never video for `text`.
- Citrix's NVENC caveat (lossless text overlays cannot be combined with hardware encoding) is directly relevant to our VA-API path. Mixing lossless text tiles into a hardware-encoded surface needs per-region composition on the viewer. With per-window encoding we already have that: separate surfaces or regions per codec.

### Gaps
- Citrix publishes no algorithm for its text detection or "transient content" detection. The subpages ("How it works", "Comparing graphics modes") would not fetch, and the Tech Zone text came only from a search snippet.
- I found no primary source on PCoIP's text/image classifier, and no current NoMachine (NX 4+, H.264/VP8 era) classification details.
- Microsoft does not document how the Windows RDP server classifies regions (for example, when it uses ClearCodec, Planar, Progressive or AVC420 within one frame).

---

## 2. What caching do they use, and how much does it save?

### Takeaway
Caches keyed by hash, with the encoder managing the decoder's cache slots, appear everywhere:
- RDP EGFX: 25,600-slot bitmap cache (4,096 small), a persistent disk cache with up to 5,462 offered keys, ClearCodec glyph and V-bar caches
- SPICE: GLZ global dictionary across images, plus pixmap and palette caches
- NX: per-opcode message stores of over 3,000 messages, MD5-keyed and persistent across sessions, plus a disk image cache
- Citrix: bitmap caching for scrolling, and a persistent cache below 3 Mbps

NX documents the clearest savings: 60–80% cache hits overall, up to 100% for office graphics, with compression around 1000:1.

### Cited Findings

**RDP EGFX bitmap cache**
- Blits between surfaces and the cache are first-class commands:
  - `SurfaceToSurface` (cmd 0x0005)
  - `SurfaceToCache` (0x0006)
  - `CacheToSurface` (0x0007)
  - `EvictCacheEntry`
  - `CacheImportOffer`/`Reply` (persistent cache)

  — [MS-RDPEGFX 1.3 Overview](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/5229ee1e-1cb4-4178-9739-a36f1258b685); [MS-RDPEGFX 2.2.2.7 CACHE_TO_SURFACE](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/78c00bcd-f5cb-4c33-8d6c-f4cd50facfab)
- Cache size: 25,600 slots for the 100 MB cache, or 4,096 slots with the `RDPGFX_CAPS_FLAG_SMALL_CACHE` flag (16 MB). FreeRDP sets `MaxCacheSlots = SmallCache ? 4096 : 25600`. — [MS-RDPEGFX 3.3.1.4 Bitmap Cache](https://msdn.microsoft.com/en-us/library/hh554773.aspx); [FreeRDP rdpgfx_main.c](https://github.com/FreeRDP/FreeRDP/blob/master/channels/rdpgfx/client/rdpgfx_main.c)
- Persistent cache: at connect, the client offers cache keys (64-bit hashes) from its disk cache. FreeRDP caps the offer at 5,462 entries (`RDPGFX_CACHE_ENTRY_MAX_COUNT 5462`). The server replies with `importedEntriesCount` and slot assignments, "confirm[ing] that persistent cache metadata… was loaded into its bitmap cache". — [MS-RDPEGFX 2.2.2.17 CACHE_IMPORT_REPLY](https://msdn.microsoft.com/en-us/library/0c4d88f8-50dc-465a-ab00-88a3fe0ec3c5); [FreeRDP rdpgfx.h](https://github.com/FreeRDP/FreeRDP/blob/master/include/freerdp/channels/rdpgfx.h)

**ClearCodec caches** (lossless codec for UI and text)
- The bitstream has three optional layers:
  - a residual layer
  - a bands layer, made of horizontal bands up to 52 px high, each made of per-column "V-Bars" over a background colour
  - a subcodec layer

  Glyph caching is signalled by flags (`GLYPH_INDEX 0x01`, `GLYPH_HIT 0x02`, `CACHE_RESET 0x04`). FreeRDP sizes the caches at 4,000 glyph entries, 32,768 V-bars and 16,384 short V-bars. — [MS-RDPEGFX CLEARCODEC_BAND](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/e6f05a9f-0753-4fad-ab47-c01e2f316379); [MS-RDPEGFX CLEARCODEC_COMPOSITE_PAYLOAD](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/23253264-20f7-4a85-b6b4-023ca955cb3f); [FreeRDP libfreerdp/codec/clear.c](https://github.com/FreeRDP/FreeRDP/blob/master/libfreerdp/codec/clear.c)
- V-bar caching works because UI and text columns repeat heavily. A cached column (a vertical pixel strip) is referenced by a 15-bit index (`VBAR_CACHE_HIT`) or a 14-bit "short V-bar" index (`(vBarHeader & 0xC000) == 0x4000` means SHORT_VBAR_CACHE_HIT). — [FreeRDP clear.c](https://github.com/FreeRDP/FreeRDP/blob/master/libfreerdp/codec/clear.c)

**Legacy RDP (MS-RDPEGDI)**
- The legacy GDI orders path has bitmap caches, an offscreen bitmap cache, glyph and brush caches, and a persistent bitmap cache. — [MS-RDPEGDI 1.3.1.1 Caches](https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi/a922b0f7-7dcb-4b55-8567-be4d1038d97f); [MS-RDPBCGR Offscreen Bitmap Cache Capability Set](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/412fa921-2faa-4f1b-ab5f-242cdabc04f9)

**SPICE**
- GLZ is LZ with a dictionary shared across all images sent to one client on a display channel. The client sets the dictionary size at display init (`glz_dictionary_id`, `glz_dictionary_window_size`), up to `LZ_MAX_WINDOW_SIZE`. The dictionary is migrated with the session during live migration (`dcc_handle_migrate_glz_dictionary`). There is also a pixmap cache shared by up to 4 channel clients (`MAX_CACHE_CLIENTS 4`) and a palette cache. — [spice-server dcc.cpp](https://gitlab.freedesktop.org/spice/spice/-/blob/master/server/dcc.cpp); [spice-server pixmap-cache.h](https://gitlab.freedesktop.org/spice/spice/-/blob/master/server/pixmap-cache.h)

**NoMachine NX**
- Message stores:
  - NX keeps a per-opcode MessageStore of recent X messages. Each message splits into a fixed "identity" part and a variable data part.
  - The MD5 checksum leaves out fields likely to vary (Drawable, GC). Those fields are sent differentially through move-to-front integer caches, so a 32-bit window ID can cost 1 bit.
  - The encoder decides the decoder's cache slot ("each proxy manages the cache of its remote peer"), so no round-trips are needed. Only the encoder stores checksums.
  - Each store holds "3000 and more messages".
  - Results: "between 60% to 80% of cache hits", and for "graphic requests, images, fonts… cache hits can be 100%, allowing NX to reach compression ratios in the order of 1000:1". A PolySegment of 22 bytes encodes in 4–14 bits.

  — [Pinzari 2003, NX X Protocol Compression](https://ftp.etersoft.ru/pub/Etersoft/OFFICE@Etersoft/distr/NoMachine%20NX/doc/NX-XProtocolCompression.pdf)
- Cost: cache lookups are cheaper than compressing. "The time needed to calculate MD5 of message and send a reference… is much lower than time needed to compress the X protocol by means of… ZLIB." — [Pinzari 2003](https://ftp.etersoft.ru/pub/Etersoft/OFFICE@Etersoft/distr/NoMachine%20NX/doc/NX-XProtocolCompression.pdf)
- Images: JPEG gives about 20:1, and caching plus differential encoding about 100:1 on top, "combined… in the order of 2000:1".
- Persistence: message stores are saved to disk at session end, checksummed by both proxies, and reloaded when the caches match at reconnect. This "greatly improv[es]… the critical session start-up phase".
- Disk image cache: images larger than the split threshold are saved as `~/.nx/images/I-c/I-<checksum>`. The client side sends the checksum alongside the streamed image, and the server side aborts the transfer if it finds the image on disk. "On a 28.8Kbps modem, it can almost offer the same level of perceived compression of a fully populated memory cache."

  — [Pinzari 2003](https://ftp.etersoft.ru/pub/Etersoft/OFFICE@Etersoft/distr/NoMachine%20NX/doc/NX-XProtocolCompression.pdf)

**Citrix**
- "Image caching" caches and retrieves sections of images, making "scrolling smoother… reduc[ing] the amount of data transmitted". The docs scope this setting to legacy graphics mode only.
- "Persistent cache threshold" caches bitmaps on the client disk for reuse across sessions when bandwidth falls below 3,000,000 bps (default), also legacy mode.
- In current modes, "For actively changing regions" pairs video with "still image compression and bitmap caching" for other areas.

  — [Citrix: Graphics policy settings](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/policies/reference/ica-policy-settings/graphics-policy-settings.html); [Citrix: Caching policy settings](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/policies/reference/ica-policy-settings/graphics-policy-settings/caching-policy-settings.html)

### Inferences
- The encoder-managed slot model used by RDP EGFX and NX fits our design and our reattach story:
  - The host decides which cache slot each tile goes to, so it always knows what the viewer holds without asking.
  - A persistent viewer cache, offered as a list of 64-bit keys on (re)attach as in RDP CacheImportOffer or NX's persisted stores, makes cold reattach cheaper. This matches our "remembered path state, warm encoders" work.
- For our scroll-heavy browser case, a tile cache keyed by content hash would catch content scrolled back into view, which the scroll-shift reference alone misses. Moving windows between viewers, workspace switches, and reattach repaint would hit it too.
- ClearCodec's V-bar idea (caching individual pixel columns) is specialised to text and UI. A 64×64 or 16×16 tile hash cache is simpler and covers most of the gain. This is an inference: there is no published per-cache measurement for RDP.

### Gaps
- Microsoft publishes no hit-rate or bandwidth numbers for the EGFX bitmap cache or the ClearCodec glyph cache.
- Citrix's current cache structure and size are undocumented.
- The NX numbers come from 2003 X11 workloads. Modern NoMachine (pixel-based, H.264/VP8) caching behaviour was not verified.

---

## 3. How do progressive / build-to-lossless schemes work, and how do they decide when to refine?

### Takeaway
All of them follow the same pattern: send a fast lossy version while a region is changing, then refine to lossless once it stops.
- xpra: a refresh timer per region, 150 ms minimum, scaled by window size, quality and bandwidth.
- SPICE: the final frame of a video stream is resent losslessly when the stream detaches.
- Citrix: video on active regions; since 2503, toggled per monitor from response time and screen activity.
- PCoIP: layered refinement that never resends content, using a reversible colour transform.
- RDP: RemoteFX Progressive upgrade passes on 64×64 DWT tiles. AVC444 can also send luma first and chroma later (the LC field).

### Cited Findings

**Citrix**
- Intelligent Build to Lossless (CVAD 2503+, default when the VDA has a GPU) "uses a video codec on large, actively changing screen regions… When the screen activity ceases, it progressively refines the image until it is pixel perfect."
- The decision to engage is "based on screen activity and other factors" and made "on a per-monitor basis, allowing… a mix of Thinwire Selective Encoding and Build to Lossless all within the same session". The selective-encoder page names "response time monitoring and screen activity" as factors. Without a GPU, plain Selective Encoding is used.

  — [Citrix: Intelligent Build to Lossless](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/graphics/thinwire/intelligent-build-to-lossless); [Citrix: Thinwire Selective Encoder](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/graphics/thinwire/thinwire-selective-encoder)
- "Allow visually lossless compression" means YUV 4:4:4 with NVENC. With H.264 4:2:0 "the final image is not pixel perfect". — [Citrix: Graphics policy settings](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/policies/reference/ica-policy-settings/graphics-policy-settings.html)

**xpra**
- "Areas sent lossy are refreshed losslessly once they stop changing." The default `auto-refresh-delay` is 0.15 s, which the server raises "for large windows, low quality or speed, and limited bandwidth". — [xpra Encodings.md](https://github.com/Xpra-org/xpra/blob/master/docs/Usage/Encodings.md)
- In code (`refresh.py`):
  - `classify_refresh()` marks an update lossy if quality is below `AUTO_REFRESH_QUALITY` (100), if colourspace conversion subsampled it, or if it was scaled.
  - `get_refresh_delay()` = max(5 × batch_delay, 50 ms min, base_delay × percent/100). The initial delay is scaled by sqrt(percent × (1+congestion)).
  - Refreshes run at quality 100 and speed 50 (`AUTO_REFRESH_QUALITY`, `AUTO_REFRESH_SPEED` in `compress.py`).
  - Scroll encoding is disabled for auto-refresh passes.

  — [xpra refresh.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/refresh.py); [xpra compress.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/compress.py); [xpra video_compress.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/video_compress.py)
- Video sub-region refresh: non-video areas around a video region are refreshed after max(150 ms, auto_refresh_delay). Inside the video rectangle, if refresh regions cover at least half its pixels, the whole rectangle is refreshed at once. — [xpra video_subregion.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/video_subregion.py)

**SPICE**
- When a stream stops (1 s timeout, or the area becomes covered), `dcc_detach_stream_gracefully()` resends the last frame "losslessly, as an ordinary drawable" (`RedUpgradeItem`). The server also tracks a per-surface `lossy_region` so later operations that read lossy pixels can be handled. — [spice-server video-stream.cpp](https://gitlab.freedesktop.org/spice/spice/-/blob/master/server/video-stream.cpp); [spice-server dcc-send.cpp](https://gitlab.freedesktop.org/spice/spice/-/blob/master/server/dcc-send.cpp)

**RDP RemoteFX Progressive**
- It works on 64×64 tiles (FreeRDP uses a 64×64 DWT buffer). The first pass is `RFX_PROGRESSIVE_TILE_FIRST`. Later `RFX_PROGRESSIVE_TILE_UPGRADE` blocks (blockType 0xCCC7) carry further bits that the decoder adds to the coefficients it already holds, indexed into a progressive quant table. `progressiveQuality = 0xFF` means full quality.
- Compared with RemoteFX (MS-RDPRFX), "differencing has been removed, sub-band diffing has been added, and progressive encoding has been incorporated into the entropy encoder". The `RFX_TILE_DIFFERENCE` flag marks DWT coefficient deltas against the previous frame.

  — [MS-RDPEGFX 2.2.4.2.1.5.5 TILE_UPGRADE](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/ed6495ce-0849-4718-96f4-84596cc57969); [MS-RDPEGFX 3.2.8.1 Progressive Codec Compression](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/f8c3c134-bf99-45eb-be7e-d22c8178255f); [FreeRDP progressive.c/h](https://github.com/FreeRDP/FreeRDP/blob/master/libfreerdp/codec/progressive.c)

**RDP AVC420 and AVC444**
- AVC420 metadata: each H.264 update carries a region mask (`regionRects`) and per-rectangle `quantQualityVals`, each a QP plus a quality level. FreeRDP parses `qp = qpVal & 0x3F`, `r = bit 6`, `p = bit 7` (progressive flag) and `qualityVal`. The spec calls this metadata "purely informational". — [MS-RDPEGFX RFX_AVC420_METABLOCK](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/c4a67f2c-06a9-4ea6-b043-f708e7f57db8); [FreeRDP rdpgfx_codec.c](https://github.com/FreeRDP/FreeRDP/blob/master/channels/rdpgfx/client/rdpgfx_codec.c)
- AVC444 can refine colour later. LC = 1 means a luma-only (YUV420) frame, with "the Chroma420 frame corresponding to the updates… sent… in subsequent frames if required". LC = 2 means a chroma-only frame "combined with the decoded AVC stream from previous frames". — [MS-RDPEGFX 2.2.4.5 RFX_AVC444_BITMAP_STREAM](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/844018a5-d717-4bc9-bddb-8b4d6be5dd3f)

**PCoIP (search snippets)**
- "The lossy PCoIP codecs use a fully, reversible color space conversion with a layered design that enables an efficient build-to-lossless capability that does not require sending the content more than once." — [HP Teradici blog](https://connect.teradici.com/blog/the-importance-of-lossless-support)
- VMware Horizon docs: on a LAN, text is always lossless. If BTL is enabled and per-session bandwidth drops below 1 Mbps, PCoIP "initially displays a lossy text image and rapidly builds the image to a lossless state". Horizon 6 changed the default so BTL is disabled. — [VMware Horizon PCoIP settings](https://docs.vmware.com/en/VMware-Horizon/2206/horizon-remote-desktop-features/GUID-FB9598F4-EBBD-4CFF-B24E-CF9D18E729CD.html); [VMware blog: Horizon View 6 PCoIP bandwidth changes](https://blogs.vmware.com/euc/2014/06/vmware-horizon-view-6-pcoip-optimization-bandwidth-changes.html)

### Inferences
- For our pipeline, the cheapest build-to-lossless is SPICE/xpra style: track the lossy-region set per window, and after a quiet period (about 150 ms, scaled by bandwidth) send the lossless codec only for the damaged-while-lossy rectangles. This needs no new codec, only a region-set state machine. It is a pure core and easy to property-test: every lossy pixel is eventually covered by a lossless send once damage stops.
- PCoIP-style and Progressive-style layering never resend content. A wavelet codec is required for that, which is a much larger investment. One cheaper variant is to resend the lossless residual (source minus decoded lossy) through our XOR+zstd path, which needs the host to mirror the decoder's output. This is an inference, not something any of these systems documents.
- AVC444's LC = 1/2 shows a cheap kind of refinement with hardware codecs: send luma now and chroma once motion stops.

### Gaps
- No vendor publishes the exact refine timers or "quiet" thresholds (Citrix, PCoIP, RDP).
- No published bandwidth or latency measurements for build-to-lossless were found in primary sources.

---

## 4. How is AVC444 constructed (two 4:2:0 streams), and why did Microsoft do that rather than native 4:4:4?

### Takeaway
AVC444 packs a 4:4:4 frame into two 4:2:0 frames:
- a main view, which is an ordinary 4:2:0 frame (full Y plus subsampled U/V),
- an auxiliary "Chroma420" view, which carries the remaining 3/4 of the chroma samples in its Y, U and V planes.

Both views are encoded by one H.264 encoder as one stream and decoded by one decoder. Microsoft did this because hardware encoders and decoders almost universally support only 4:2:0. The main view stays a valid 4:2:0 picture, and the auxiliary view is geometrically consistent, so it compresses well.

### Cited Findings
- Rationale: typical AVC/H.264 shows "a halo effect" on text because of chroma loss. "Most hardware encoders and decoders don't implement" 4:4:4, and AVC444 gets 4:4:4-quality text "using 4:2:0 hardware encoders and decoders".
  - Client requirements: DirectX 11, an H.264 hardware decoder supporting Level 4.1 and BT.709 full range. Above decoder limits, the client falls back to software decode.
  - Server: any Media Foundation H.264 encoder, one hardware encoder per monitor, with software fallback.
  - Performance: "up to 50 fps" at 1440p.
  - Scope: in 2016, AVC444 applied to full-desktop sessions only, and "RemoteApp still uses proprietary codecs".

  — [Microsoft: RDP 10 AVC/H.264 improvements (2016-01-11, republished 2018)](https://techcommunity.microsoft.com/t5/microsoft-security-and/remote-desktop-protocol-rdp-10-avc-h-264-improvements-in-windows/ba-p/249588)
- Stream format: RFX_AVC444_BITMAP_STREAM is a 4-byte info word (30-bit size of bitstream 1 plus a 2-bit LC field) followed by one or two RFX_AVC420_BITMAP_STREAMs. "These bitstreams MUST be encoded using the same… encoder and decoded by a single… decoder as one stream." — [MS-RDPEGFX 2.2.4.5](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/844018a5-d717-4bc9-bddb-8b4d6be5dd3f)
- Packing (v1):
  - The areas B1–B7 form the Y, U and V planes of the main (luma) and auxiliary (chroma) views, laid out per 16×16 macroblock. In the auxiliary Y plane, B4 and B5 are interleaved "on an 8-line basis".
  - Main-view macroblocks are colour-converted as plain YUV420. Chroma-subframe macroblocks combine with "the last corresponding rectangle in a luma subframe".
  - On decode, the optional reverse anti-alias filter is skipped where it would change a value by less than a cutoff of 30.

  — [MS-RDPEGFX 3.3.8.3.2 YUV420p Stream Combination](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/8131c1bc-1af8-4907-a05a-f72f4581160f)
- AVC444v2 (`RFX_AVC444V2_BITMAP_STREAM`) has the same structure, but the auxiliary view is laid out differently. FreeRDP's encoder comment says the v2 auxiliary view "is laid out by the frame width, not by screen position". — [MS-RDPEGFX 2.2.4.6 AVC444V2](https://msdn.microsoft.com/en-us/library/3b337b87-f478-4786-a63b-97794aa72075); [FreeRDP libfreerdp/codec/h264.c](https://github.com/FreeRDP/FreeRDP/blob/master/libfreerdp/codec/h264.c)
- Underlying research: Reddy, Kanumuri, Wu, Sadhwani, Sullivan and Malvar (Microsoft), "Subband Decomposition for High-Resolution Color in HEVC and AVC 4:2:0 Video Coding Systems", MSR-TR-2014-31.
  - Motivation: "Relative to native 4:4:4 encoding, the proposed scheme provides the advantage of compatibility with the 4:2:0 video decoding process that is likely to be available in a variety of products."
  - The main view is the YUV 4:2:0 equivalent of the frame, so "systems can just display the main view". The auxiliary view has "geometric consistency across its Y, U and V components" and "motion is highly correlated across" them, so it compresses like normal video.
  - The paper also gives band-separation (wavelet) and lifting variants, which put energy in the main view so the auxiliary view can run at a lower bitrate. It proposes signalling with the H.264/HEVC frame-packing SEI.

  — [MSR-TR-2014-31 (PDF)](https://www.microsoft.com/en-us/research/wp-content/uploads/2016/02/MSR-TR-2014-31.pdf)
- FreeRDP's AVC444 encoder diffs the luma and chroma frames separately in 64×64 tiles against the previous YUV frame (`detect_changes()`). It sets LC = 0 (both views changed), 1 (luma only) or 2 (chroma only), and sends nothing when no tile changed. — [FreeRDP h264.c](https://github.com/FreeRDP/FreeRDP/blob/master/libfreerdp/codec/h264.c)
- Current status (2026): FreeRDP's headers show undocumented HEVC and HEVC_I444 flags in RDPGFX 11.2–11.5 (Azure), suggesting Microsoft is moving towards native HEVC 4:4:4 where hardware supports it. — [FreeRDP rdpgfx.h](https://github.com/FreeRDP/FreeRDP/blob/master/include/freerdp/channels/rdpgfx.h)

### Inferences
- For our VA-API path, AVC444-style packing would give 4:4:4 text with the 4:2:0 hardware that VA-API exposes on most Intel and AMD parts. The cost is one 4:2:0 encode at 2× height or double frame rate, plus a custom pack and unpack on the host and the viewer. Our viewers are our own, so no SEI or standard is needed.
- The LC = 1/2 split also gives "luma now, chroma when idle". Because the protocol is ours, an equivalent can be written into the VP schema.
- A simpler alternative for windows that are mostly text: keep the lossless tile codec for text and use 4:2:0 video only for genuinely video-like windows, as Citrix and xpra do. AVC444 matters mainly when a whole window with text runs through video, as Microsoft does for the full desktop.

### Gaps
- MSR-TR-2014-31's BD-rate tables were not extracted.
- Microsoft has published no bitrate comparison of AVC444 against AVC420 for RDP. The 2016 blog gives only the "50 fps at 1440p" figure.
- The exact B-area formulas for v2 were not retrieved: the spec section 3.3.8.3.3 is an image-only formula.

---

## 5. How do they encode scroll and window moves, and how do they batch damage and pace frames?

### Takeaway
- Moves and scrolls are sent as copy commands referencing pixels the client already has: RDP SurfaceToSurface, xpra "scroll" packets with multiple per-line-range offsets, and NX with native X CopyArea. Only the leftover lines are newly encoded.
- xpra's detector is close to ours: an xxh3 hash per row, a search range up to 1000 lines, and acceptance if at least 30% of lines match. It also only attempts scroll detection shortly after a wheel event or a recent successful scroll.
- Damage is batched with adaptive delays: xpra starts at 50 ms (range 16–500 ms), driven by weighted factors. RDP EGFX paces with frame acknowledgements (Start/End frame plus FrameAcknowledge). Our spike already has frame-ack backpressure.

### Cited Findings

**RDP**
- `RDPGFX_SURFACE_TO_SURFACE_PDU` "transfer[s] bitmaps between offscreen surfaces" (blit within or across surfaces, which covers scroll and move). `SOLIDFILL` fills rectangles. Framing uses `START_FRAME`/`END_FRAME`, and the client sends `FRAME_ACKNOWLEDGE` "to indicate to the server that a frame has been decoded". — [MS-RDPEGFX 1.3 Overview](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/5229ee1e-1cb4-4178-9739-a36f1258b685)

**xpra scroll detection** (`motion.pyx`, `video_compress.py`)
- Detection:
  - `ScrollData.update()` computes an xxh3 hash of each row of the new image (`a2[i] = xxh3(buf, row_len)`) and compares it with the previous image's row hashes (`a1`).
  - `calculate(max_distance)` finds matching offsets. `max_distance = min(1000, (100-min_percent)*h/100)`.
  - `get_best_match()` gives the dominant scroll. It is accepted if at least `SCROLL_MIN_PERCENT = 30`% of lines match.
- Encoding:
  - `get_scroll_values()` returns several scroll zones (up to 20 distances tracked) plus the non-scrolled line ranges. With more than 20 zones (or 50 when scroll is forced), xpra gives up to avoid fragmentation.
  - The client receives a list of `(x, y, w, h, 0, dy)` rectangles. They are all relative to the same reference picture and applied from a snapshot ("the client must paint them all from a snapshot taken before the first one").
  - Remaining lines are sent as ordinary rectangles, at quality 100 for `text` windows.
- When it is tried:
  - Only on images of at least 128×128 that are not video content, and never during auto-refresh.
  - When speed is ≥ 50, only within `1 + min((100-speed)/10, scroll_preference/20)` seconds of the last scroll-wheel event or the last successful scroll encode.

  — [xpra motion.pyx](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/motion.pyx); [xpra video_compress.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/video_compress.py)

**xpra damage batching** (`batch_config.py`, `batch_delay_calculator.py`, `compress.py`)
- Delay limits: `START_DELAY = 50` ms, `MIN_DELAY = 16` ms ("assume 60fps"), `MAX_DELAY = 500` ms, `MAX_EVENTS = 50`. The delay matches vrefresh when known.
- `calculate_batch_delay()` combines weighted factors into a target delay, decaying older values:
  - damage-to-ack latency
  - backlog of pixels in the packet queue
  - client decode speed
  - "soft expired" regions
  - congestion
  - focus and override-redirect status
- Region merging: with 40 or more small regions (`max_small_regions`), or when the estimated packet cost (`small_packet_cost = 1024` bytes per region) exceeds a byte threshold, xpra sends the full window or merges into a bounding box (`MERGE_REGIONS`).
- `get_target_speed()` trades encoder speed against compression. Above about 50 MPixel/s it goes to full speed, and the aim is to "spend at least as much time encoding as we spend batching".

  — [xpra batch_config.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/batch_config.py); [xpra batch_delay_calculator.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/batch_delay_calculator.py); [xpra compress.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/compress.py)

**FreeRDP damage-limited H.264**
- The encoder diffs 64×64 tiles against the previous YUV frame. Only changed tiles go into `regionRects`, and the first frame sends the full rect. — [FreeRDP h264.c detect_changes](https://github.com/FreeRDP/FreeRDP/blob/master/libfreerdp/codec/h264.c)

**NX pacing**
- NX bounds queued data: it keeps "a constant amount of data" in the TCP window and accepts only enough bytes to fill one fixed-size packet. On modem links that is 2,048 bytes, giving about 1 s action-to-response.
- Agents put bandwidth-hogging clients to sleep, using "karma" and "wakeup" messages.
- Large images are split and streamed in the background while the client sleeps until they are recomposed.
- A final zlib stage runs at level 9 on modem links down to level 1 on WAN and saves about 30%.

  — [Pinzari 2003](https://ftp.etersoft.ru/pub/Etersoft/OFFICE@Etersoft/distr/NoMachine%20NX/doc/NX-XProtocolCompression.pdf)

**Citrix (legacy)**
- "Queuing and tossing… discards queued images that another image replaces" (default on, legacy mode). — [Citrix: Graphics policy settings](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/policies/reference/ica-policy-settings/graphics-policy-settings.html)

### Inferences
- Our spike's 42–57 ms host cost comes from processing the whole 4K frame. Every system above limits work to damage instead: xpra encodes per damage rectangle, RDP uses region masks, and FreeRDP diffs 64×64 tiles.
- Hashing rows of the full window, as xpra does, still costs about 32 MB per 4K frame. xpra accepts this, but it gates detection on recent wheel events and a 128 px minimum. We could do the same and, better, use client damage rects: Smithay delivers buffer damage, so hash only rows inside the damaged band plus a sample of rows elsewhere.
- xpra's multi-zone scroll (several offsets per frame, with all rectangles relative to one snapshot) handles sticky headers and footers and nested scroll panes. Our "whole-window vertical scroll" detector does not. Adopting xpra-style per-line-range zones would cut the residual for browser pages that have fixed toolbars.
- The pattern "send copy commands, then encode leftovers as normal rectangles" maps to a VP message of shape `CopyRects` plus tile updates, instead of an XOR against a shifted frame. That avoids XOR-ing and zstd-ing the whole frame. The client already holds the old pixels.
- xpra's adaptive batch delay (16–500 ms, starting at 50 ms) and "full window when there are 40 or more small regions" are good defaults for a sans-IO batching core. Our frame-ack backpressure plays the role of RDP's FrameAcknowledge.

### Gaps
- No published measurements were found for the bandwidth or CPU benefit of scroll encoding in xpra or of SurfaceToSurface in RDP.
- I didn't check whether the Windows RDP server emits SurfaceToSurface for scrolls in practice. Desktop Window Manager composition may make it rare.

---

## 6. Per-window rather than whole-desktop encoding (RDP RAIL/RemoteApp, xpra)

### Takeaway
xpra is fully per-window. Each window has its own encoding state, batch delay, video sub-region, scroll state and refresh timers. Its content type comes from that window's class, role or title. RDP supports per-window surfaces through EGFX's MapSurfaceToWindow/MapSurfaceToScaledWindow for RemoteApp (RAIL). As of the 2016 docs, AVC444 was full-desktop only and RemoteApp used the proprietary codecs. Citrix "Seamless" sessions also lack some features, such as the Graphics Status Indicator.

### Cited Findings
- xpra's window source objects carry per-window `content_types`, `video_subregion`, `scroll_data`, batch config (`DamageBatchConfig` per `wid`) and refresh controller. `select_encoding_strategy()` and `select_auto_encoding()` take per-window state such as transparency, tray status, shape and depth. Quality, speed and auto-refresh can be controlled per window ID, e.g. `xpra control :DISPLAY auto-refresh 0.5 [WID...]`. — [xpra encoding_policy.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/encoding_policy.py); [xpra batch_config.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/batch_config.py); [xpra Encodings.md](https://github.com/Xpra-org/xpra/blob/master/docs/Usage/Encodings.md)
- xpra's batch delay calculator boosts focused windows and override-redirect windows, and is "more aggressive with unfocused windows" because Wayland clients don't report minimisation. — [xpra batch_delay_calculator.py](https://github.com/Xpra-org/xpra/blob/master/xpra/server/window/batch_delay_calculator.py)
- RDP EGFX defines `RDPGFX_MAP_SURFACE_TO_WINDOW_PDU` and `RDPGFX_MAP_SURFACE_TO_SCALED_WINDOW_PDU` for RAIL, besides `MAP_SURFACE_TO_OUTPUT` and `MAP_SURFACE_TO_SCALED_OUTPUT` for monitors. Each window gets its own offscreen surface, and blit and cache commands work across surfaces. — [FreeRDP rdpgfx.h](https://github.com/FreeRDP/FreeRDP/blob/master/include/freerdp/channels/rdpgfx.h); [MS-RDPEGFX 1.3 Overview](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/5229ee1e-1cb4-4178-9739-a36f1258b685)
- "For RDSH, only full desktop sessions are supported [for AVC444]; RemoteApp still uses proprietary codecs" (2016). — [Microsoft RDP 10 AVC blog](https://techcommunity.microsoft.com/t5/microsoft-security-and/remote-desktop-protocol-rdp-10-avc-h-264-improvements-in-windows/ba-p/249588)
- Citrix: "The Graphics Status Indicator is only available for Desktop Sessions and will not be available for Seamless Application sessions." Intelligent Build to Lossless makes its decisions per monitor, not per window. — [Citrix: Graphics policy settings](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/policies/reference/ica-policy-settings/graphics-policy-settings.html); [Citrix: Intelligent Build to Lossless](https://docs.citrix.com/en-us/citrix-virtual-apps-desktops/graphics/thinwire/intelligent-build-to-lossless)

### Inferences
- xpra is the closest prior art to our architecture, and its per-window policy modules are now written as pure, dataclass-driven functions (`encoding_policy.py` with frozen dataclasses, `refresh.py` "independent of the display and GLib"). That makes them easy to port as reference behaviour into our sans-IO cores.
- RDP's surface model fits our viewer-composites design: per-window surfaces, cross-surface blit and cache commands, and frame acks. We could model VP on EGFX's command set:
  - CreateSurface
  - WireToSurface (per codec, with a region mask)
  - SolidFill
  - SurfaceToSurface
  - SurfaceToCache/CacheToSurface
  - CacheImportOffer on attach
  - StartFrame/EndFrame/FrameAck

  It is a proven set, and every part of it fits with per-window encoding.

### Gaps
- I could not confirm whether current Windows Server (2025) RemoteApp uses AVC444 or still uses the "proprietary codecs".
- No source compared bandwidth for per-window against whole-desktop encoding.

---

## Cross-cutting summary: what to adopt for our spike

These are inferences drawn from the cited findings above, in priority order for the 4K browser-scroll problem (100–450 KB per frame, 42–57 ms host time):

1. **Do work only where there is damage (all systems).** Use Smithay's buffer damage and diff in tiles (64×64, as FreeRDP's `detect_changes()` and RemoteFX/Progressive do), not the whole frame. Hash and compress only damaged tiles.
2. **Send scrolls as copy commands with several zones (xpra, RDP SurfaceToSurface).** Use row hashes limited to the damaged band, several offset zones per frame (xpra uses up to 20), and copy rectangles relative to one snapshot. Encode only the leftover rows. Gate detection on a recent wheel or scroll input, as xpra does within about 1 s of a wheel event.
3. **Add a content-addressed tile cache with encoder-managed slots (RDP EGFX, NX).** Make it persistent on the viewer and offer its keys on reattach (RDP CacheImportOffer, max 5,462; NX persistent stores). Reasonable sizes: 4,096 to 25,600 slots, 16–100 MB.
4. **Classify per region with cheap signals (xpra, SPICE, Citrix).** Use the app-declared content kind, damage frequency (≥ 20 events, ≥ 10 fps over 5 s, ≥ 128×96), and a SPICE-style sampled "graduality" score to choose between lossless (text/UI), photo (lossy plus refresh) and video.
5. **Build to lossless with a quiet timer (xpra, SPICE, Citrix).** Keep a lossy-region set per window and send a lossless refresh after about 150 ms of inactivity, scaled with bandwidth and window size. Resend the last video frame losslessly when a stream stops.
6. **Consider AVC444-style packing (RDP, MSR-TR-2014-31)** when a text-bearing window must go through VA-API. LC-style "luma now, chroma later" is a cheap form of refinement.
7. **Use adaptive batching (xpra):** a 16–500 ms delay starting at 50 ms, driven by ack latency and backlog, and full-window fallback at 40 or more small regions.
