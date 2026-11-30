# Host pipeline and transport optimisations for low-latency remote display

Researched 2026-11-30. Scope: (a) cutting host per-frame cost at 4K (damage-limited capture, hash and encode; GPU diffing; caches; parallelism) and (b) delivering bursty large frames over QUIC with little added latency (congestion control after idle, pacing, stream vs datagram, FEC). Spike baseline from the brief: 42–57 ms per 4K (3804x2085) frame from full-buffer copy, popup compositing into a clone, per-row hashing, scroll detection, XOR against the shifted previous frame and zstd. A browser scroll delta is 100–450 KB. Transport is quinn (Cubic by default) with RS-FEC datagrams, a reliable backstop stream and frame-ack backpressure. p50 4K scroll at 150 ms RTT is ~205 ms, and bursts after idle add up to ~120 ms for the first ~1.5 s.

Some of the most actionable findings come from reading the source of quinn-proto 0.11.19 (the version the spike locks), Smithay 0.7.0, Chromium, Qt, Mesa and gnome-remote-desktop. They are cited to the upstream files.

## 1. Using Wayland surface damage (and buffer age) to limit capture, hash and encode; how GNOME, PipeWire, Smithay and xpra use damage; how accurate client damage is

### Takeaway
Wayland damage is exactly the signal the host needs. It is defined per commit, relative to the surface's previous contents, so buffer age is a client-side concern and the host never needs it. Smithay already accumulates it in buffer coordinates, but keeps only the last 4 commits. Client accuracy varies by toolkit. GTK4, Qt widgets (shm) and Firefox (since FF 82) send real per-region damage. Chromium sends one bounding rectangle per commit through the legacy `wl_surface.damage`. Any EGL app that calls plain `eglSwapBuffers` (Qt Quick/QOpenGL, many games) sends full-surface damage on every frame. The host should therefore use damage as an upper bound and keep a cheap content check (hash or GPU compare) inside damaged tiles.

### Cited Findings
- **Protocol semantics.** `wl_surface.damage_buffer` "is used to describe the regions where the pending buffer is different from the current surface contents". Damage is double-buffered state that accumulates as a union until `wl_surface.commit`. `damage` and `damage_buffer` differ only in coordinate space, and compositors wanting both "will have to accumulate damage from the two requests separately and only transform from one to the other after receiving the wl_surface.commit." The spec tells new clients not to use `wl_surface.damage`. — [wayland.xml (freedesktop GitLab, main)](https://gitlab.freedesktop.org/wayland/wayland/-/raw/main/protocol/wayland.xml)
- **Why damage_buffer is preferred.** The protocol history notes that `wl_surface.damage` "can be implemented in a non-optimal way by the compositor, for example by always damaging the whole buffer." Surface damage (what EGL_KHR_swap_buffers_with_damage reports) and buffer age (what changed since this buffer was last used) are different concepts. — [Wayland protocol commit (launchpad mirror)](https://bazaar.launchpad.net/~wayland.admin/wayland/master/revision/2099); [Mozilla bug 1484812](https://bugzilla.mozilla.org/show_bug.cgi?id=1484812)
- **Smithay 0.7.0.** `RendererSurfaceState` keeps buffer-space damage in a `DamageBag` with `MAX_DAMAGE_AGE = 4` commits and `MAX_DAMAGE_RECTS = 16` per commit. `damage_since(commit_counter)` returns the union of damage since a stored `CommitCounter`, or `None` ("the whole element geometry should be considered as damaged") if the counter is older than 4 commits or the bag was reset on a resize. Surface-coordinate damage is converted to buffer coordinates. — [smithay v0.7.0 src/backend/renderer/utils/mod.rs and wayland.rs](https://github.com/Smithay/smithay/blob/v0.7.0/src/backend/renderer/utils/mod.rs)
- **gnome-remote-desktop's memcmp baseline.** g-r-d originally detected damage by memcmp of frames, which "can take several milliseconds" when a frame is mostly unchanged (Pascal Nowack, 2021–22). It added a damage-detector abstraction (memcmp, CUDA). — [g-r-d commit "rdp: Add classes for damage region detection"](https://mail.gnome.org/archives/commits-list/2022-March/msg01070.html); [g-r-d commit "rdp-surface: Create CUDA damage detector"](https://mail.gnome.org/archives/commits-list/2022-March/msg01088.html)
- **g-r-d tiles.** The current software detector (`grd-damage-detector-sw.c`) works on 64x64 tiles (`TILE_WIDTH 64`, `TILE_HEIGHT 64`). — [g-r-d main src/grd-damage-detector-sw.c](https://gitlab.gnome.org/GNOME/gnome-remote-desktop/-/raw/main/src/grd-damage-detector-sw.c)
- **Mutter damage over PipeWire.** An open Mutter issue asks for damage rects to be sent for each frame sent through PipeWire (RemoteDesktop). Mutter has also improved damage tracking for secondary-GPU copy buffers. — [mutter issue 1298](https://gitlab.gnome.org/GNOME/mutter/-/issues/1298); [Phoronix](https://www.phoronix.com/news/Mutter-2nd-GPU-Damage-Track)
- **PipeWire damage metadata.** PipeWire carries damage as `SPA_META_VideoDamage`, an array of `spa_meta_region`, and KWin's screencast advertises it. — [libspa_sys docs](https://pipewire.pages.freedesktop.org/pipewire-rs/libspa_sys/constant.SPA_META_VideoDamage.html); [KWin screencaststream.cpp (LXR)](https://lxr.kde.org/source/plasma/kwin/src/plugins/screencast/screencaststream.cpp)
- **A cautionary case.** KDE bug 510561 ("Remote Desktop: Dropped frames break damage tracking"): when frames are dropped, some `SPA_META_VideoDamage` events are lost, and "this will result in an incorrect/corrupt image." — [KDE bug 510561](https://bugs.kde.org/show_bug.cgi?id=510561)
- **xpra (developer tickets from 2014–2017, so behaviour may have changed).** xpra batches damage with a dynamic batch delay. Terminal scrolling caused "damage storms", worked around with `XPRA_FORCE_BATCH`. The delay oscillated between 20 and 400 ms under limited bandwidth. Scroll detection compares the image with the previous one line by line using xxhash, kicks in only after enough updates to the same rectangle, and has a 65% match threshold (r17112). One ticket recorded a scroll-encoding time of 89 ms. — [xpra #670](https://www.xpra.org/trac/ticket/670); [xpra #153](https://github.com/Xpra-org/xpra/issues/153); [xpra #1426](https://www.xpra.org/trac/ticket/1426); [xpra #1637](https://www.xpra.org/trac/ticket/1637?format=csv)
- **GTK4.** GTK4 redraws only changed regions and passes them to the compositor via `eglSwapBuffersWithDamageEXT`. The Vulkan renderer gained `VK_KHR_incremental_present` (Oct 2019, no measurements published). — [Georges Stavracas, "Incremental present in GTK4"](https://feaneron.com/?p=4190)
- **Chromium (main, 2026).** `WaylandSurface` accepts at most one damage rect per commit (`CHECK_LE(pending_state_.damage_px.size(), 1u)`). It sends it with legacy `wl_surface_damage` in surface coordinates ("The newer wl_surface_damage_buffer API is not currently supported by Ash"). The rect comes from the overlay plane's `damage_region`. — [chromium ui/ozone/platform/wayland/host/wayland_surface.cc](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/ui/ozone/platform/wayland/host/wayland_surface.cc); [wayland_frame_manager.cc](https://chromium.googlesource.com/chromium/src/+/refs/heads/main/ui/ozone/platform/wayland/host/wayland_frame_manager.cc)
- **Firefox.** WebRender partial present on Wayland EGL "never worked with official builds" (Mutter's damage overlay showed full damage on every frame) until it was fixed in Firefox 82. Enabling it by default was tracked in bug 1648799 (resolved fixed). Later bugs include artifacts with `max-partial-present-rects > 0` and NVIDIA suspend/resume breakage, worked around by setting the pref to 0. An older bug shows Firefox sending content outside its damage rects. — [bug 1648872](https://bugzilla.mozilla.org/show_bug.cgi?id=1648872); [bug 1648799](https://bugzilla.mozilla.org/show_bug.cgi?id=1648799); [bug 1640858](https://bugzilla.mozilla.org/show_bug.cgi?id=1640858); [bug 1743051](https://bugzilla.mozilla.org/show_bug.cgi?id=1743051); [bug 1637397](https://bugzilla.mozilla.org/show_bug.cgi?id=1637397)
- **Qt (qtbase dev, Wayland client).** `QWaylandWindow::commit(buffer, QRegion damage)` sends one `damage_buffer` per rect of the QRegion (shm backing store, so Qt Widgets get accurate multi-rect damage). The EGL path (`qwaylandglcontext.cpp`) calls plain `eglSwapBuffers` with no damage. — [qtbase src/plugins/platforms/wayland/qwaylandwindow.cpp](https://raw.githubusercontent.com/qt/qtbase/dev/src/plugins/platforms/wayland/qwaylandwindow.cpp); [qwaylandglcontext.cpp](https://raw.githubusercontent.com/qt/qtbase/dev/src/plugins/platforms/wayland/plugins/hardwareintegration/wayland-egl/qwaylandglcontext.cpp)
- **Mesa.** Mesa's Wayland EGL `try_damage_buffer` sends `wl_surface_damage_buffer(0, 0, INT32_MAX, INT32_MAX)` (full damage) when `n_rects == 0`, which is the case for plain `eglSwapBuffers`. With rects it sends per-rect damage, flipping y. — [mesa src/egl/drivers/dri2/platform_wayland.c](https://gitlab.freedesktop.org/mesa/mesa/-/raw/main/src/egl/drivers/dri2/platform_wayland.c)

### Inferences
- **The spike ignores damage.** Grepping the spike shows no use of damage at all. Every commit pays the full 31.7 MB (3804x2085x4) copy, hash and XOR. A caret blink or spinner in a GTK, Qt Widgets or Firefox window has tiny damage, so the cost should fall in proportion to it.
- **Don't rely on Smithay's 4-commit history.** With frame-ack backpressure (newest-frame slot), the host routinely skips commits, and more than 4 skipped commits gives `None`, which means full damage. The pure core should keep its own per-window "damage since last encoded frame" region, unioned on every commit and cleared on encode, as data fed in by the Smithay adapter. This also avoids the KDE-510561 failure mode, where dropped frames lose damage.
- **Damage is an upper bound, not truth.** Chromium unions everything into one bounding box, and GL apps send full damage. The host should split damage into tiles (64x64, as g-r-d and RDP Progressive do, or row bands to fit the row-hash/scroll design), then hash or compare only those tiles to find the real changes. A full-damage Qt Quick or GL app then costs one GPU compare (section 2) rather than a CPU pass over 32 MB.
- **Scroll detection can also be bounded.** Scroll detection only needs to examine the rows inside the damage bounding box. A browser scroll damages the content area, not the toolbar, which rules out work outside that area.
- **Popups.** Composite popups only into tiles that the popup or the parent damaged, not into a full clone of the buffer.

### Gaps
- I found no quantitative study of how accurate client damage is (the fraction of declared-damaged pixels that actually changed) for Chromium, Firefox, GTK or Qt. It would need measuring in the spike by logging declared damage against actual XOR-nonzero tiles.
- I did not verify whether Mutter now sends `SPA_META_VideoDamage` on its screencast stream, or whether g-r-d consumes it today (issue 1298 is the last evidence I found).
- I did not confirm Qt Quick's Wayland behaviour with the RHI/Vulkan backend (it may use `VK_KHR_incremental_present`). Only the EGL path was checked.

## 2. GPU compute for diffing and hashing tiles, tile-hash change detection, keeping frames on the GPU until encode, and the cost of reading back linear vs tiled dmabufs

### Takeaway
The state of the art (gnome-remote-desktop, 2025) imports the dmabuf into Vulkan and runs one compute shader. It compares against the previous frame per pixel, flags dirty 64x64 blocks and converts to YUV in the same pass. Only a tiny per-tile flag array comes back to the CPU. CPU reads of GPU buffers through write-combined or uncached mappings are notoriously slow, and tiled layouts are not CPU-addressable at all. So the spike's full-buffer CPU copy of a linear dmabuf is likely a large part of its 42–57 ms. The fix is to diff on the GPU, read back only dirty tiles, or copy to a cached staging buffer first.

### Cited Findings
- **CUDA damage detection (g-r-d, Pascal Nowack, Dec 2021, merged Mar 2022).** Four kernels:
  - `check_damaged_pixel`: per-pixel compare against the previous frame (32-bit reads), setting a global `region_is_damaged` flag.
  - `combine_damage_array_cols` and `combine_damage_array_rows`: log-step reductions over 6 passes.
  - `simplify_damage_array`: reduces to one value per 64x64 tile, so that "the data much smaller to copy from GPU to CPU."

  For NVENC only the single damaged flag is fetched. The 64x64 tile size was chosen because RFX Progressive uses it. The authors call GPU detection "much faster ... even when an upload of the frame data to the GPU is required" but give no benchmark numbers. — [g-r-d commit "hwaccel-nvidia: Add CUDA kernels for damage region detection"](https://mail.gnome.org/archives/commits-list/2022-March/msg01083.html); [classes commit](https://mail.gnome.org/archives/commits-list/2022-March/msg01070.html)
- **Vulkan path (g-r-d, 2025).** The Vulkan path (`grd-hwaccel-vulkan.c`, `grd-rdp-view-creator-avc.c`, shader `grd-avc-dual-view.comp`, added 2025-03-01 and renamed 2025-04-13) samples `src_new` and `src_old` images. It computes per-pixel `dmg = bgrx_new.bgr != bgrx_old.bgr` in 16x16 workgroups and sets shared `have_block_damage`. It writes `needs_update[y_64x64 * stride + x_64x64]` and an aux-view flag (for AVC444v2 chroma) per 64x64 block, while producing the YUV420 views in the same dispatch. Timestamps are taken with `vkCmdWriteTimestamp2KHR`. — [g-r-d main src/shaders/grd-avc-dual-view.comp](https://gitlab.gnome.org/GNOME/gnome-remote-desktop/-/raw/main/src/shaders/grd-avc-dual-view.comp); [grd-rdp-view-creator-avc.c](https://gitlab.gnome.org/GNOME/gnome-remote-desktop/-/raw/main/src/grd-rdp-view-creator-avc.c); [commit history via GitLab API](https://gitlab.gnome.org/GNOME/gnome-remote-desktop/-/commits/main/src/shaders/grd-avc-dual-view.comp)
- **Write-combined reads.** A DRM kernel commit notes "reading out of write-combining mapped memory is typically very slow since the CPU doesn't prefetch." — [linux-kernel 2012-03-21](https://lists.openwall.net/linux-kernel/2012/03/21/639)
- **Discrete GPUs.** Michel Dänzer (Nov 2020): direct CPU reads from discrete-GPU buffers can be "unusably slow (think single-digit frames per second)", which is why Mutter restricted handing out dma-bufs for screen capture. — [dri-devel 2020-11](https://lists.freedesktop.org/hyperkitty/list/dri-devel@lists.freedesktop.org/message/SBTU47SIWCUEPLIH3VIVSWROQVO7ZZIV)
- **i915 GTT WC mapping.** A 2015 i915 patch notes that the alternative to a cached CPU mapping is GTT WC, which will be "dead-slow for reading". — [lore.kernel.org (Tiago Vignatti)](https://lore.kernel.org/1438375344-4954-2-git-send-email-tiago.vignatti@intel.com/)
- **Tiled layouts.** Vendor tiled layouts make it "infeasible for the CPU to directly access the pixels at all". — [LWN](https://lwn.net/Articles/1023276/)
- **Sunshine and OBS.** Sunshine's Linux capture supports KMS/DRM and wlroots with VA-API encode. A 2025–26 PR adds a Vulkan encoder with zero-copy dmabuf import and Vulkan compute RGB→YUV. One user reports portal+Vulkan and portal+VA-API latency lower than KMS (an anecdote, not a benchmark). OBS and Weston have done experimental zero-copy capture. — [Sunshine README](https://github.com/LizardByte/Sunshine); [Sunshine PR 4603 mirror](https://gh.r-mj.com/LizardByte/Sunshine/pull/4603); [Phoronix: Sunshine Vulkan Video Encode](https://www.phoronix.com/news/Sunshine-v2026.413.143228); [Weston zero-copy capture (wayland-devel, Jun 2024)](https://lists.freedesktop.org/archives/wayland-devel/2024-June/043648.html)

### Inferences
- **Move the pipeline onto the GPU for linux-dmabuf windows.** Keep the previous frame as a GPU image. Run one compute pass that, per tile (64x64, or per row-band to match the scroll design), (i) compares against previous, (ii) computes a per-row hash (e.g. a 64-bit polynomial or xxh-like hash in-shader) for scroll detection, and (iii) optionally computes the XOR-with-shifted-previous residual. Read back only the dirty-tile bitmap and row hashes (a few KB for 4K), then copy only the dirty tiles into a host-cached buffer. This is the g-r-d design extended with row hashes. wgpu or ash compute fits as an adapter behind an "encode/diff" port.
- **Measure the readback before anything else.** If the spike reads a linear dmabuf through mmap and the memory is WC/uncached (typical for VRAM or GTT on AMD, Intel and NVIDIA), the copy alone could plausibly take tens of ms at 32 MB. This is unverified. Instrument the copy, hash, XOR and zstd stages separately (Tracy spans). If the copy dominates, a GPU blit to a `HOST_CACHED` Vulkan buffer followed by a cached CPU read is the cheap fix, even before GPU diffing.
- **shm buffers.** For shm clients the buffer is already in cached RAM, so CPU damage-bounded hashing is fine (see section 4 for throughput).
- **Keep the AP/VP rules intact.** GPU diffing is purely host-internal and touches no protocol rule. It belongs in a technology adapter (Vulkan), with the pure core deciding from per-tile flags and hashes.

### Gaps
- I found no published numbers for g-r-d's CUDA or Vulkan damage detection time, nor a measured comparison of CPU readback throughput for linear vs tiled dmabufs on AMD and Intel. A microbenchmark on the dev machine (mmap read, Vulkan copy plus cached read, and GPU compare) is needed.

## 3. Content-addressed tile and row caches on the viewer: hit rates for scroll-back, tab switching and re-exposed windows; memory budgets

### Takeaway
Production protocols size viewer caches at 16–100 MB and slot counts in the thousands (RDP EGFX: 100 MB/25,600 slots, or 16 MB/4,096 for thin clients; the legacy persistent bitmap cache is 10–40 MB). Vendors say caching mainly pays off for scrolling and re-exposure, where it sends cache indexes instead of pixels. The only aggregate number found is old: Microsoft reported ~25% bandwidth saving from caching across typical scenarios. I found no modern published hit rates for scroll-back or tab switching.

### Cited Findings
- **RDP EGFX cache.** `RDPGFX_SURFACE_TO_CACHE_PDU` copies a surface rectangle into a client cache slot (the server records cacheKey to slot in its Bitmap Cache Map). `RDPGFX_CACHE_TO_SURFACE_PDU` blits a cached slot to one or more destination points. The cache is 100 MB with up to 25,600 slots by default, or 16 MB with 4,096 slots when THINCLIENT/SMALL_CACHE is advertised (and forced to 16 MB under CAPSET_VERSION103). Caches can be imported across sessions via `RDPGFX_CACHE_IMPORT_*`. — [MS-RDPEGFX 2.2.2.6](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/01108b9f-a888-4e5c-b790-42d5c5985998); [2.2.2.7](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/78c00bcd-f5cb-4c33-8d6c-f4cd50facfab); [3.3.1.4 Bitmap Cache](https://msdn.microsoft.com/en-us/library/hh554773.aspx); [2.2.3.1 CAPSET_VERSION8](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegfx/027dd8eb-a066-42e8-ad65-2e0314c4dce5); [CACHE_IMPORT_REPLY](https://msdn.microsoft.com/en-us/library/0c4d88f8-50dc-465a-ab00-88a3fe0ec3c5)
- **RDP legacy persistent bitmap cache.** It survives the connection, and the client reports 64-bit keys of stored bitmaps so the server can skip resending them. Default Revision 2 sizes are 10 MB at 8 bpp up to 40 MB at 32 bpp. — [MS-RDPBCGR 3.2.1.14](https://docs.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/2da3e165-d1ba-4b65-8909-7a0f7f858d69); [MS-RDPEGDI 3.1.1.1.1](https://msdn.microsoft.com/en-us/library/2bf92588-42bd-4527-8b3e-b90c56e292d2)
- **Microsoft's old bandwidth figure.** An old Microsoft RDP paper (third-party mirror, dated: 16-bit colour, 56 kbps modem) reports caching saving ~25% of bandwidth across typical scenarios. — [CSDN mirror of the MS paper](https://blog.csdn.net/sun280/article/details/10472285)
- **PCoIP.** VMware/Omnissa document that the client-side image cache mainly helps scrolling over WAN, where "scrolling sends mostly cache indexes". — [Omnissa PCoIP client-side image cache](https://docs.omnissa.com/HorizonClient-iOSGuide-V2606/PCoIPClientSideImageCache)
- **VNC.** The VNC client cache held 1024 objects in the Yang/Nieh USENIX 2002 study. — [Yang et al., USENIX 2002](https://www.usenix.org/legacy/events/usenix02/full_papers/yang/yang_html/)

### Inferences
- **Viewer cache design.** The spike already hashes every row. A content-addressed row-band or tile cache keyed by a 64- or 128-bit hash (XXH3/XXH128, section 4) is cheap. The host keeps a mirror of the viewer's cache index (as RDP's Bitmap Cache Map does) and sends "copy cached tile H to (x, y)" instead of pixels. Scroll-back (returning to a previously seen region) and re-exposing a tab or window then become a few bytes per tile.
- **Budget.** A 64-row band of a 3804-px-wide window is about 1 MB (BGRA), so a 100 MB budget holds roughly 100 bands, about 3 screens of 4K content. Stored zstd-compressed in RAM, it holds several times more. RDP's 16 MB/100 MB tiers are a reasonable starting point. A per-viewer budget negotiated at attach fits the "viewer SDK owns it" model.
- **Reattach.** RDP's cache import across sessions maps naturally onto 0-RTT reattach. The viewer reports the hashes it holds, so the first frame after reattach can be mostly cache hits.
- **Collisions.** Use 128-bit hashes for cache keys (XXH128 is about as fast as XXH3) so collisions are negligible, or verify on the host.

### Gaps
- I found no modern measured hit rates for scroll-back, tab switching or window re-exposure in any system (RDP, xpra, NX, PCoIP). Running the spike on a recorded browsing trace would settle it.
- I did not obtain xpra's or NX's current cache designs from primary docs. xpra has a "scroll" encoding but I found no tile cache. NX/X2Go message caches were not researched.

## 4. Parallelism: tiles or stripes compressed on multiple cores (zstd MT, per-stripe encoding) and SIMD for XOR and hash

### Takeaway
Hashing is not the bottleneck. XXH3 runs at 31.5 GB/s (SSE2) to 59.4 GB/s (AVX2) in cache and is memory-bound at about 28 GB/s, so a whole 32 MB frame is about 1 ms on one core. XOR is likewise memory-bound. zstd level 1 is ~510 MB/s per core on general data. zstd's built-in multithreading has a 512 KB minimum job size and a blocking one-shot path, so independent per-stripe compression (for example rayon over row bands, each its own zstd frame) is the simpler fit. It parallelises decode on the viewer too, and isolates loss.

### Cited Findings
- **XXH3 throughput.** On an i7-9700K: XXH3 (AVX2) 59.4 GB/s, XXH128 (AVX2) 57.9 GB/s, XXH3 (SSE2) 31.5 GB/s, memcpy from RAM 28.0 GB/s. "Some algorithms feature faster than RAM speed. They can only reach their full speed potential when input is already in CPU cache." — [xxHash README](https://github.com/Cyan4973/xxHash/blob/dev/README.md)
- **zstd speed.** zstd 1.5.7 on an i7-9700K (Silesia corpus): `-1` 510 MB/s compress, 1550 MB/s decompress, ratio 2.896. `--fast=4` 665 MB/s, 2050 MB/s, ratio 2.146. lz4 675 MB/s compress, 3850 MB/s decompress. — [zstd README](https://github.com/facebook/zstd/blob/dev/README.md)
- **zstd multithreading.** `ZSTD_c_nbWorkers` enables async multithreaded compression. `ZSTD_c_jobSize` has a minimum of `ZSTDMT_JOBSIZE_MIN (= 512 KB)` or the overlap size, whichever is larger. If the first `ZSTD_compressStream2()` call uses `ZSTD_e_end`, it delegates to `ZSTD_compress2()`, "which is always a blocking call". — [zstd.h](https://github.com/facebook/zstd/blob/dev/lib/zstd.h); [zstdmt_compress.h](https://github.com/facebook/zstd/blob/dev/lib/compress/zstdmt_compress.h)
- **xpra.** Scroll detection depends on python-xxhash for per-line hashes. — [xpra #1426](https://www.xpra.org/trac/ticket/1426)

### Inferences
- **Arithmetic for the spike's 31.7 MB 4K frame.** Hashing every row with XXH3 costs about 0.5–1.1 ms single-threaded (memory-bound). XOR is a similar single pass. So the 42–57 ms is dominated by something else: most likely the dmabuf copy (section 2) and zstd over the full 31.7 MB XOR image. Even mostly-zero input has to be scanned. Damage bounding (section 1) cuts all of these in proportion.
- **Per-stripe compression.** Compress the damaged area as N independent row-band stripes (e.g. 64 or 128 rows each, matching scroll granularity) in parallel. Each stripe is its own zstd frame, so the viewer can decode in parallel, and a stripe lost beyond FEC recovery only invalidates that band. Alternatively, LZ4 or zstd `--fast` gives about 1.3x the speed at a lower ratio. That trade-off may suit LAN better than WAN.
- **Skipping all-zero runs.** Skipping all-zero XOR runs before compression (run-length or tile-skip flags derived from the dirty-tile bitmap) avoids running zstd over unchanged data at all.
- **Rust SIMD.** The `xxhash-rust` crate (with its xxh3 feature) and auto-vectorised u64/u128 XOR loops in Rust get most of the SIMD win without hand-written intrinsics. For the pure core, hashing and XOR are pure functions, so they comply with rule 8.

### Gaps
- I found no published per-stripe benchmarks for screen content (XOR residuals) at 4K. Silesia numbers don't represent sparse XOR images, so this must be measured in the spike.

## 5. Transport: congestion control after idle and app-limited periods (RFC 9002 / RFC 7661, BBR, Careful Resume, initial window, pacing), what interactive streaming systems do, and whether idle probing or padding is worth it

### Takeaway
The spike's ramp problem is mostly how quinn 0.11 behaves, not something the RFCs force:
- quinn decides "app-limited" from the connection state when an ACK arrives, not from when the acked packet was sent. ACKs for a frame burst arrive about one RTT later, when the app is idle, so Cubic never grows on them.
- quinn's pacer always paces at 1.25·cwnd/sRTT, even with BBR. A frame of S bytes therefore takes about 0.8·S·sRTT/cwnd to leave the host: about 54 ms for 450 KB with a 1 MB cwnd at 150 ms.

Interactive streaming systems (Google's SQP, Tencent's Pudica) use rate-based control. They send each frame as a short packet train paced at a multiple of the estimated bandwidth, and use the train's dispersion as the bandwidth sample, which avoids padding. Idle padding or filler is of doubtful value. Huitema's BBR-realtime experiments found "no particular improvement" and some cases were worse. WebRTC does use padding probes in ALR, but only every 5 s and capped. RFC 9959 Careful Resume (May 2026) covers new connections and reattach, not idle within a connection.

### Cited Findings
- **RFC 9002 (QUIC CC).**
  - Initial window: "Endpoints SHOULD use an initial congestion window of ten times the maximum datagram size ... limiting the window to the larger of 14,720 bytes or twice the maximum datagram size" (§7.2).
  - Pacing: "A sender SHOULD pace sending of all in-flight packets based on input from the congestion controller" (§7.7).
  - When underutilised, "the congestion window SHOULD NOT be increased in either slow start or congestion avoidance", and a sender "SHOULD NOT consider itself application limited if it would have fully utilized" the window but for pacing (§7.8).
  - No cwnd reset on idle is specified; only persistent congestion collapses cwnd to the minimum (§7.6.2).

  — [RFC 9002](https://www.rfc-editor.org/rfc/rfc9002.html)
- **RFC 7661 (Experimental, Oct 2015, obsoletes RFC 2861).** It lets a rate-limited TCP sender keep a non-validated cwnd and "restart quickly following a rate-limited interval". The non-validated period "SHOULD NOT exceed five minutes", after which cwnd is adjusted using pipeACK. — [RFC 7661](https://www.rfc-editor.org/rfc/rfc7661.txt)
- **draft-ietf-ccwg-ratelimited-increase-03 (17 Feb 2026, Standards Track, updates RFC 5681, 9002, 9260 and 9438).** "The sender MUST cap cwnd to be no larger than limit(maxFS)": 2×maxFS in slow start and SMSS+maxFS in congestion avoidance, where maxFS is the largest FlightSize since the last reduction. The draft calls RFC 9002 §7.8 more conservative. Linux has implemented Rate-Limited Increase in slow start since kernel 3.16 (Aug 2014), and in congestion avoidance "only allows the cwnd to grow when the sender is unconstrained". The rule caps growth but does not reduce cwnd on idle. — [draft-ietf-ccwg-ratelimited-increase-03](https://www.ietf.org/archive/id/draft-ietf-ccwg-ratelimited-increase-03.html)
- **RFC 9959, Careful Resume (Proposed Standard, May 2026; Kuhn, Stephan, Fairhurst, Secchi, Huitema).**
  - It saves `saved_cwnd` (data sent or acked in one RTT) and `saved_rtt` (minimum RTT) per remote endpoint, with a Lifetime of minutes for dynamic paths and hours for stable ones.
  - Phases: Reconnaissance (first RTT limited to the initial window; path confirmed), then Unvalidated (jump), then Validating (about one RTT), then Normal, or Safe Retreat on loss.
  - "jump_cwnd MUST be no more than half of the saved_cwnd". It stops if the current RTT is below saved_rtt/2 or above 10×saved_rtt.
  - Unvalidated packets MUST be paced, with inter-packet time = current_RTT·MPS/jump_cwnd.
  - Safe Retreat sets cwnd ≤ PipeSize/2.
  - Rate-limited senders may stay in Reconnaissance until they have enough data.
  - Reported gains on GEO satellite: a 5.3 MB transfer goes from about 9 s to about 4 s, and a 1 MB transfer is 62% faster.
  - It addresses new connections reusing saved state, not idle periods within a connection.

  — [RFC 9959](https://www.rfc-editor.org/rfc/rfc9959.html); [datatracker](https://datatracker.ietf.org/doc/rfc9959/)
- **quinn-proto 0.11.19 (the spike's version; also unchanged on quinn main as of Nov 2026).**
  - **App-limited flag.** `self.app_limited = buf.is_empty() && !congestion_blocked` is set at the end of each `poll_transmit`. `on_packet_acked` passes the current `self.app_limited` (connection state at ACK time) to `congestion.on_ack`. Cubic's `on_ack` returns without growing if `app_limited` is true. Pacing-blocked transmits set `congestion_blocked = true`.
  - **Pacer.** The pacer refills `window × 1.25 × elapsed/sRTT` tokens. Burst capacity is `window × 2 ms / sRTT`, clamped to 10–256 MTUs.
  - **Controller interface.** The `Controller` trait exposes only `window()` to the pacer. `pacing_rate` exists only in `ControllerMetrics`, and BBR's computed `pacing_rate` is private, so BBR still gets cwnd-derived pacing.
  - **Datagrams.** Unsent datagrams are dropped oldest first when the send buffer is full (`make_space_for`).
  - **Initial window.** Default `initial_window` is 14,720 bytes, clamped to 2–10 base datagrams.

  — [quinn-proto connection/mod.rs](https://github.com/quinn-rs/quinn/blob/main/quinn-proto/src/connection/mod.rs); [congestion/cubic.rs](https://github.com/quinn-rs/quinn/blob/main/quinn-proto/src/congestion/cubic.rs); [connection/pacing.rs](https://github.com/quinn-rs/quinn/blob/main/quinn-proto/src/connection/pacing.rs); [congestion.rs](https://github.com/quinn-rs/quinn/blob/main/quinn-proto/src/congestion.rs); [connection/datagrams.rs](https://github.com/quinn-rs/quinn/blob/main/quinn-proto/src/connection/datagrams.rs). The crate is at 0.11.19, updated 2026-09-30 per [crates.io](https://crates.io/crates/quinn-proto).
- **draft-ietf-ccwg-bbr-07 (2 Nov 2026, BBRv3, Experimental).**
  - Restart from idle: "When restarting from idle in ProbeBW states, BBR leaves C.cwnd as-is and paces packets at exactly BBR.bw" (§5.4.1).
  - App-limited samples: "By default, the estimator discards application-limited samples ... [but] does use application-limited samples if the measured delivery rate happens to be larger", with the update condition `RS.delivery_rate >= BBR.max_bw || !RS.is_app_limited` (§5.5.4–5.5.5).
  - The max_bw filter spans 2 ProbeBW cycles.
  - ProbeRTT holds inflight to 0.5×BDP for 200 ms, and the min_rtt filter window is 10 s.

  — [draft-ietf-ccwg-bbr](https://datatracker.ietf.org/doc/html/draft-ietf-ccwg-bbr)
- **draft-huitema-ccwg-bbr-realtime-00 (Jul 2024, expired).** Problems with BBR for real-time media over QUIC:
  - Startup builds queues (RTT doubles for 3 rounds).
  - An early Startup exit can cap the rate for "up to 60 rounds of ProbeBW-Cruise".
  - Wi-Fi suspensions of 100–200 ms.
  - Lingering in ProbeBW-UP while app-limited.
  - Bandwidth decay because "the application never fully uses the available rate".

  Fixes proposed: rapid ProbeBW-Up entry (pace 25% above measured), early Startup exit on a +25% RTT rise, and resetting cwnd to inflight on missing ACKs. Failed experiment: "Fake filler traffic during probing ... no particular improvement, and some cases were worse". — [draft-huitema-ccwg-bbr-realtime-00](https://www.ietf.org/archive/id/draft-huitema-ccwg-bbr-realtime-00.html)
- **C4.** Huitema's newer controller, designed "to drive towards low delays, with good support for the 'application limited' behavior frequently found when using variable rate encoding", tested in the picoquic simulator, including a Careful Resume scenario. — [draft-huitema-ccwg-c4-test-02 (Feb 2026)](https://www.ietf.org/ietf-ftp/internet-drafts/draft-huitema-ccwg-c4-test-02.html)
- **SQP (Google; Smith, Chu, Ray, Seshan, Wei; arXiv 2207.11857, Jul 2022).** For interactive streaming:
  - "The CCA must use a rate-based congestion control mechanism to minimize the end-to-end frame delay - the bursty nature and time-varying throughput of window-based mechanisms necessitate an undesirable trade-off".
  - The CCA must "achieve bandwidth probing in application-limited scenarios without the need for frame padding".
  - SQP "transmits each frame as a short burst that is faster than the network delivery rate". It uses the dispersion of the frame's packet train as the bandwidth sample, probing at sub-frame timescales (<16.66 ms at 60 fps) versus BBR's one min-RTT. The default pacing multiplier is m = 2 and the target multiplier T = 0.9.
  - BBR's ProbeRTT causes "200 ms of video stutter every 10 seconds".
  - Copa, Sprout and BBR show 140–290% higher frame delay than SQP. SQP gets about 2× WebRTC's throughput on emulated Wi-Fi/LTE, and 2–3× WebRTC's share against Cubic/BBR.
  - Padding "results in wastage of bandwidth", so SQP corrects samples for encoder undershoot instead.

  — [SQP arXiv abstract](https://arxiv.org/abs/2207.11857); [PDF](https://arxiv.org/pdf/2207.11857); [Google Research page](https://research.google/pubs/sqp-congestion-control-for-low-latency-interactive-video-streaming/)
- **Pudica (Tencent et al., NSDI 2024).**
  - Each game frame is a packet train with pace multiplier ρ, meaning the frame is sent within L/ρ: ρ = 2 sends a 60 fps frame within 8.34 ms. Pudica sets ρ = 1.25/min(R, 1), where R is the bandwidth utilisation ratio estimated as (D − Dmin)/L per frame, plus a few payload-free probe packets in the idle ("agnostic") gap.
  - Fixed 2× pacing (SQP) and burst sending both underestimate utilisation when cross-traffic is present.
  - Deployed at scale. On Ethernet: average frame delay 19.5 ms vs 26.9 (Copa), 21.5 (Salsify) and 41.8 (SQP); p95/p99 25.0/30.6 ms vs 47.2/79.9 (Copa); stall rate (>100 ms) 0.07% vs 0.48–1.68%; bitrate 47.5 vs 42–44 Mbps. On Wi-Fi: average 33.7 ms vs 76.5–302 ms.
  - Abstract: 3.1×/4.9× lower average/tail frame delay and 10.3× fewer stalls.
  - Context: base RTT is below 10 ms for 50% and below 20 ms for 90% of over a million sessions (edge servers), much shorter than the spike's 150 ms target.

  — [Pudica paper (NSDI '24)](https://www.usenix.org/system/files/nsdi24-wang-shibo.pdf); [presentation page](https://www.usenix.org/conference/nsdi24/presentation/wang-shibo)
- **WebRTC GCC.**
  - `AlrDetector` declares application-limited when the send rate is below a `bandwidth_usage_ratio = 0.65` of the estimate.
  - `ProbeController` defaults to ALR probing every 5 s, with a default probe cap of 5000 kbps when no max bitrate is set.
  - Probes are RTX or padding-only RTP packets used purely for estimation.
  - Google's SCReAM v2 change in libwebrtc detects app-limited when the acked rate over a fixed 100 ms window is below 0.9× target.

  — [alr_detector.h](https://webrtc.googlesource.com/src/+/HEAD/modules/congestion_controller/goog_cc/alr_detector.h); [probe_controller.cc](https://webrtc.googlesource.com/src/+/main/modules/congestion_controller/goog_cc/probe_controller.cc); [webrtcHacks on probing](https://webrtchacks.com/probing-webrtc-bandwidth-probing-why-and-how-in-gcc/); [SCReAM ALR commit](https://webrtc.googlesource.com/src/+/ef8d997c72); [str0m BWE docs](https://docs.rs/crate/str0m/latest/source/docs/BWE.md)
- **SCReAMv2 (draft-ietf-ccwg-rfc8298bis-screamv2, WG draft in 2026, obsoletes RFC 8298 when published).** A hybrid loss/delay controller with optional ECN/L4S support. Its L4S logic is similar to DCTCP/Prague, with changes for periodic (video) sources. It is evaluated in simulation and in LTE/5G simulators. I found no numbers. — [draft-ietf-ccwg-rfc8298bis-screamv2-01](https://www.ietf.org/archive/id/draft-ietf-ccwg-rfc8298bis-screamv2-01.html)
- **MoQ transport draft-20 (31 Aug 2026), §3.7 congestion control.**
  - "Traditional AIMD congestion controllers (ex. CUBIC and Reno) are prone to Bufferbloat."
  - "many MOQT applications will typically be limited by the available data to send, and not the congestion controller", so "applications might need to periodically ensure the congestion controller is not app-limited".
  - Congestion controllers "are commonly optimized for throughput, not consistency" (it cites BBR's PROBE_RTT).

  — [draft-ietf-moq-transport-20](https://www.ietf.org/archive/id/draft-ietf-moq-transport-20.txt)
- **RoQ (draft-ietf-avtcore-rtp-over-quic-14, 20 Mar 2025, expired Sep 2025).** §8.1 recommends delay-based control for real-time media, using "an increasing one-way delay as a signal of impending congestion". §8.2 warns that "running an additional congestion control algorithm at the application layer can have unintended effects" and advises using only the QUIC stack's bandwidth estimate. — [draft-ietf-avtcore-rtp-over-quic](https://datatracker.ietf.org/doc/html/draft-ietf-avtcore-rtp-over-quic)

### Inferences
- **Root cause in the spike (from quinn source; should be confirmed with qlog or tracing of cwnd).** A 100–450 KB frame that fits within cwnd is paced out over less than 1 RTT. Its ACKs return about 150 ms later, after the app has gone idle, so quinn passes `app_limited = true` and Cubic ignores every ACK. cwnd grows only when a frame exceeds cwnd, which is why the ramp takes ~1.5 s of continuous bursts. BBR samples are similarly flagged app-limited and kept only if higher. **Upstream fix to propose:** record app-limited per sent packet at send time, as BBR's delivery-rate estimation and Linux do, and treat pacing-limited packets as not app-limited. This fits the "fix it at the source" rule and should be logged in `docs/upstream.md`.
- **Pacing math (quinn's pacer, rate = 1.25·cwnd/sRTT).** At sRTT 150 ms, a 450 KB frame needs about 54 ms with a 1 MB cwnd, about 22 ms with 2.5 MB, and about 11 ms with 5 MB. Even with a perfectly warm cwnd, the frame's last byte leaves 20–50 ms after the first unless cwnd is far above the frame size. That is a plausible share of the 205 ms p50 (150 RTT + ~50 ms host). **Second upstream change:** let the `Controller` supply a pacing rate (BBR's `pacing_rate`, or a frame-train rate), and add an app hook to send a frame as a train at ρ × estimated bottleneck rate (SQP m = 2; Pudica ρ = 1.25/min(R, 1)).
- **Rate-based, frame-train control.** The evidence (SQP, Pudica, RoQ §8.1, MoQ §3.7) points away from Cubic for this traffic, towards frame-train pacing with dispersion-based bandwidth samples and one-way-delay feedback. The spike already has frame acks, so viewer receive timestamps of the first and last packet per frame give Pudica-style (D − Dmin)/L utilisation for free. A Rust controller following this design can live in a pure core (rule 8) and plug into quinn through the `Controller` trait (window) plus the proposed pacing hook.
- **Padding or probing during idle: mostly not worth it.** BBR-realtime found filler no better and sometimes worse. SQP explicitly avoids padding. WebRTC pads only in ALR, every 5 s and capped at 5 Mbps. If any warming is used, two options are better than empty padding:
  - (a) Keep cwnd across idle. quinn already does: there is no RFC 5681-style idle restart, and RFC 7661 allows up to 5 min. Fixing the ACK-time app-limited flag then lets cwnd reflect past bursts.
  - (b) Send useful bytes: extra FEC repair symbols on the first frames after idle, or cache pre-fill (section 3). These double as loss protection.
- **Careful Resume vs within-connection idle.** RFC 9959 matches the spike's reattach path ("remembered path state", initial_window override): jump to at most saved_cwnd/2, paced, with validation and retreat. The spike's current override is less conservative than the RFC. Within a connection, quinn does not shrink cwnd on idle, so Careful Resume is not needed there.

### Gaps
- I found no measurements of quinn specifically under app-limited bursts. The analysis is from source reading and needs confirming with cwnd traces (quinn exposes `ControllerMetrics` and qlog).
- I did not retrieve SCReAMv2/L4S latency numbers, or whether any access networks along the spike's target paths support L4S.
- Applying Pudica's results to 150 ms RTT paths is untested, since its population had base RTTs under 20 ms.
- I did not check msquic's or picoquic's datagram and pacing APIs in detail. picoquic implements C4 and Careful Resume per the C4 test draft.

## 6. Media over QUIC / RTP over QUIC practice for prioritising newest frames, dropping stale ones, choosing streams vs datagrams, and FEC choices (RS vs fountain/RaptorQ vs sliding-window Tetrys/RLC)

### Takeaway
The IETF media-over-QUIC work converges on a few practices:
- Separate streams per independently decodable unit (MoQ: per subgroup/group; RoQ: per frame or per frame type).
- Reset or STOP_SENDING streams carrying stale data, with delivery timeouts.
- Newest-first group order.
- Datagrams for loss-tolerant media.
- The application has to impose priority between datagrams and streams, because QUIC defines no default priority.

For FEC, block codes like per-frame RS are simple but waste redundancy on bursty loss under a deadline. Streaming codes (Tambur: 35% less redundancy and 26% fewer frame decode failures than Teams' in-frame block code) and sliding-window codes (RLC RFC 8681, Tetrys RFC 9407, FlEC in QUIC) spread protection across frames and recover without an RTT.

### Cited Findings
- **RoQ -14 (Mar 2025).**
  - Senders can open "a new stream per RTP packet", allowing streams "while avoiding head-of-line blocking" (§5.2), and can place "each type of video frame in a separate QUIC stream" (§9.1).
  - Flows may mix streams and DATAGRAMs (§9.1).
  - "There is no default relative priority between DATAGRAM frames with respect to each other" nor between DATAGRAMs and STREAM frames. DATAGRAMs "can be delayed until the controller allows them to be sent or dropped" (§3.2).
  - RFC 9221 "recommends, but does not require" a priority API between streams and DATAGRAMs (§9.2.3).
  - A receiver can STOP_SENDING to "fast forward" to new-enough frames, but "an RTP receiver cannot request a reset of a particular media frame" when frames share a stream (§5.2.2).
  - DATAGRAM retransmission is the application's job (§5.3).

  — [draft-ietf-avtcore-rtp-over-quic-14](https://datatracker.ietf.org/doc/html/draft-ietf-avtcore-rtp-over-quic)
- **MoQ transport draft-20 (31 Aug 2026).**
  - "Objects from two subgroups MUST NOT be sent on the same stream". A group uses at least as many streams as it has subgroups. Datagram-preference objects are not in subgroups (§2.2).
  - Publisher priority runs 0–255, lower is higher, default 128. Group order is Ascending (default) or Descending (§12.4–12.5).
  - Delivery timeouts (SUBGROUP_DELIVERY_TIMEOUT, OBJECT_DELIVERY_TIMEOUT) trigger stream resets with a DELIVERY_TIMEOUT code (§3.3.4, §8, §12.1–12.2). "Senders SHOULD terminate a stream on Group boundaries" (§11.4.3).

  — [draft-ietf-moq-transport-20](https://www.ietf.org/archive/id/draft-ietf-moq-transport-20.txt)
- **quinn datagrams.** quinn's datagram send buffer drops the oldest unsent datagrams first to make room. — [quinn-proto connection/datagrams.rs](https://github.com/quinn-rs/quinn/blob/main/quinn-proto/src/connection/datagrams.rs)
- **Tambur (NSDI '23; Rudow, Yan, Kumar, Ananthanarayanan, Ellis, Rashmi).** Block codes such as RS "are highly inefficient in their bandwidth consumption when recovering from burst losses under real-time latency requirements". Tambur's streaming codes handle variable frame sizes and partial bursts. Against Teams' in-frame block code, decoding failures fall 26% and redundancy bandwidth falls 35%. An open-source library is available. — [USENIX NSDI '23 page](https://www.usenix.org/conference/nsdi23/presentation/rudow); [NSF PAR copy](https://par.nsf.gov//servlets/purl/10467342); [github.com/Thesys-lab/tambur](https://github.com/Thesys-lab/tambur)
- **Khisti et al. survey.** Off-the-shelf "Reed-Solomon Codes, Digital Fountain Codes, or Random-Linear Convolutional Codes do not provide ideal error correction" for low-delay streaming. — [Khisti et al., SP Mag.](https://www.comm.utoronto.ca/~akhisti/sp-mag.pdf)
- **RFC 8681 (Standards Track, Jan 2020).** Sliding-window RLC FEC schemes over GF(2) and GF(2^8) for FECFRAME. — [RFC 8681](https://www.rfc-editor.org/rfc/rfc8681.txt)
- **RFC 9407 (IRTF Experimental, Jun 2023).** "Tetrys: An On-the-Fly Network Coding Protocol". — [RFC 9407](https://www.rfc-editor.org/rfc/rfc9407.txt)
- **RLC for QUIC (expired 2020 draft; Roca, Michel, Swett, Montpetit).** FEC helps real-time flows by "recovering packet losses independently of the round trip time". — [draft-roca-nwcrg-rlc-fec-scheme-for-quic](https://datatracker.ietf.org/doc/draft-roca-nwcrg-rlc-fec-scheme-for-quic/)
- **FlEC (Michel et al., arXiv Aug 2022).** A flexible erasure-correction framework inside QUIC. Applications choose anything from pure retransmission to FEC variants. It "outperforms the standard QUIC reliability mechanisms from a latency viewpoint" for delay-constrained messages. No numbers on the abstract page. — [arXiv 2208.07741](https://arxiv.org/abs/2208.07741)

### Inferences
- **The spike already matches most of this.** Newest-frame slots, datagram FEC and a reliable backstop line up with the guidance. Remaining gaps:
  - (i) Priority between FEC datagrams and the backstop stream, which quinn does not define. Consider sending the backstop at lower priority, or only on NACK.
  - (ii) Dropping stale datagrams in quinn's buffer happens oldest-first, at datagram rather than frame granularity. A frame-aware drop (all of frame N when frame N+1 supersedes it) belongs in the host's sans-IO core before handing datagrams to quinn.
  - (iii) If moving the backstop to streams, use one stream per frame (or per stripe) and RESET_STREAM when superseded, as in RoQ §5.2 and MoQ group-boundary resets.
- **FEC.** Per-frame RS is reasonable for single large frames, since a 450 KB frame is about 300 packets, enough for good RS block efficiency. But for small interactive frames (typing, cursor, ~1–10 packets), per-frame RS overhead is high and burst loss defeats it. A sliding-window or streaming code (RLC, Tambur-style) that protects across consecutive small frames recovers without an RTT at lower overhead. Fountain codes (RaptorQ) add little for fixed-deadline frames over RS, except avoiding block-size limits. This matches the planned "adaptive FEC overhead" work. Tambur's adaptive-redundancy approach is the best-documented design to follow.
- **Section 5 and 6 interact.** FEC repair symbols sent on the first frames after idle are both loss protection and useful bytes that probe and warm the path (section 5), so the spike does not need empty padding.

### Gaps
- I could not read MoQ draft-20 §7 (priority scheduling algorithm) or §8 (delivery timeout semantics) in full; only the referencing sections were retrieved.
- I found no head-to-head measurements of RS vs RLC/Tetrys vs RaptorQ for remote-desktop-style frames (large, rare frames mixed with tiny interactive ones). Tambur's comparison is against Teams' block code on videoconference traces.
- RFC 9221's priority recommendation and how quinn schedules datagrams relative to streams were not checked in quinn source beyond the drop policy.
