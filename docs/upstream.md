# Upstream findings and patches

Every improvement, optimisation or missing feature we find in a dependency goes here. See "Dependencies are not black boxes" in `CLAUDE.md`.

| Date | Dependency | Finding | Measured gain | Our patch (fork + rev) | Upstream PR / status |
| --- | --- | --- | --- | --- | --- |
| 2026-11-27 | quinn 0.11 | Default congestion control (Cubic) caps throughput near 0.9 Mbit/s at 150 ms RTT and 1% random loss. BBR (`quinn::congestion::BbrConfig`, marked experimental) keeps the full rate. | Scrolling at 150 ms / 1%: 1–13 fps → 60 fps; typing p50 2.5–8 s → 156 ms | None, config only (BBR is the spike default) | Not filed. Next: evaluate quinn's BBR under burst loss and against competing flows; consider BBRv3. |
| 2026-11-27 | quinn 0.11 | No way to see bytes in flight or queued-but-unsent bytes per stream, so senders can't tell whether data they wrote is still queued locally. We added application-level frame acks to get backpressure. | Typing behind a scroll on a 3 Mbit/s link: p50 3.2 s → 0.6 s | None (app-level acks) | Not filed. Candidate: expose per-stream unsent/unacked bytes, or a "written data has been sent" signal. |
| 2026-11-27 | FFmpeg h264_vaapi / Mesa radeonsi (AMD VCN, HawkPoint) | Vertical motion search covers only about ±32 px: a P-frame for a 48 px scroll is 31 KB against 4 KB for 32 px. | — (finding) | None | Not filed. Check whether VCN exposes a larger search range or motion-vector hints through VA-API. Scroll-aware zstd avoids the problem for text. |
| 2026-11-27 | FFmpeg swscale | BGRX → NV12 on the CPU takes 1.5 ms of the 4 ms H.264 encode at 1280×800. | — (finding) | None | Next: encode straight from RGB surfaces (radeonsi supports RGB input with conversion on the GPU) or use VA-API VPP. |
| 2026-11-27 | ffmpeg-sys-next 9.1 | Works against FFmpeg 9.0 (Arch). The SWS flags are now a Rust enum (`SwsFlags::SWS_BILINEAR`), not constants. | — | None | — |
