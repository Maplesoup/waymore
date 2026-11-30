# Screen content codecs (lossy and lossless) and fast lossless image compression for per-window remote GUI encoding

Research date: 2026-11-30. Spike baseline for comparison: a lossless scroll-aware codec (row hashes for whole-window vertical scroll, then zstd of the XOR delta against the scroll-shifted previous frame, BGRX) gives 100–450 KB per 4K browser scroll delta, at 42–57 ms per 4K frame on the host. A 4K BGRX frame is 3840×2160×4 = 33.2 MB, or 8.29 Mpx.

## 1. HEVC SCC (IBC, palette, ACT, AMVR): measured gains and hardware support

### Takeaway
HEVC SCC is the best-measured screen content toolset. On text-and-graphics content in RGB it cuts bitrate by 50–64% against HEVC RExt 4:4:4 (lossy) and by 29–48% (lossless). Intra block copy (IBC) does most of the work, then palette mode. ACT only matters for RGB lossy coding. Hardware support is thin: the only vendor path found is Intel Gen12+ HEVC SCC decode via VA-API (FFmpeg, 2023). No current Intel, NVIDIA, AMD or Apple encode or decode matrix lists SCC, and x265 has offered an IBC-only `--scc` mode since v4.0 (Sept 2024).

### Cited Findings
- **Test conditions.** The overview by Liu, Xu, Lei and Jou (MediaTek; APSIPA Trans. SIP vol. 4 e10, 2015) used SCM-3.0, 4:4:4, and BD-rate over QP 22/27/32/37. The text and graphics with motion (TGM) class has seven sequences: FlyingGraphics, Desktop, Console (1080p60), Web_browsing (720p30), Map, Programming (720p60) and SlideShow (720p20). Mixed content (MC) is 1440p/1080p, plus one animation and two camera sequences. Only the G/Y BD-rate is reported. — [Liu et al., Overview of HEVC extensions on screen content coding, 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf)
- **Lossy, Table 2: SCM-3.0 against HEVC RExt 4:4:4** (all-intra AI / random access RA / low-delay B LB) — [Liu et al. 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf)
  - RGB TGM: −64.0 / −55.2 / −49.6%
  - RGB mixed: −54.4 / −49.4 / −40.6%
  - YUV TGM: −57.0 / −45.9 / −39.1%
  - YUV mixed: −44.6 / −35.3 / −21.7%
  - YUV animation and camera content: about 0% (−1.2 to +0.8%)
- **Lossy, Table 2: SCM-3.0 against H.264 High 4:4:4 Predictive** — [Liu et al. 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf)
  - RGB TGM: −85.9 / −79.8 / −77.2%
  - YUV TGM: −74.3 / −67.1 / −64.7%
- **Lossless, Table 3: SCM-3.0 against RExt lossless** — [Liu et al. 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf)
  - RGB TGM: −48.0 / −30.2 / −29.2%
  - RGB mixed: −23.5 / −6.1 / −3.9%
  - YUV TGM: −50.6 / −31.1 / −29.1%
  - Against H.264 lossless, RGB TGM: −69.6 / −55.1 / −57.3%
- **Lossy, Table 4: BD-rate increase when one tool is switched off** (from SCM-3.0, RGB TGM, AI / RA / LB) — [Liu et al. 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf)
  - IBC off: +55.6 / +28.4 / +13.0%
  - Palette off: +19.4 / +12.4 / +7.5%
  - ACT off: +10.9 / +13.6 / +13.1%
  - In YUV, ACT off costs only +0.4 to +1.1%. In RGB mixed content, ACT is worth 20–32%.
- **Lossless, Table 5: same test** (RGB TGM, AI / RA / LB) — [Liu et al. 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf)
  - IBC off: +27.1 / +24.6 / +25.8%
  - Palette off: +14.2 / +3.0 / +2.5%
  - ACT about 0% in lossless.
  - Lossless ACT uses reversible YCoCg-R, which widens intermediate values by 1 bit.
- **AMVR (integer-pel motion vectors).** Signalled per slice. A two-pass encoder decision doubles encode time. A pre-analysis heuristic instead counts 8×8 blocks that are flat or have an exact match in ref list 0 and keeps most of the gain: about 3–4% BD-rate on 1080p TGM. There is no benefit on camera or animation content. — [Liu et al. 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf)
- **Canonical reference.** Xu, Joshi and Cohen, "Overview of the Emerging HEVC Screen Content Coding Extension", IEEE TCSVT 26(1):50–62, 2015/2016. It covers the same four tools. — [IEEE Xplore 7265040](https://ieeexplore.ieee.org/document/7265040/keywords); [MERL TR2015-126](https://merl.com/publications/TR2015-126)
- **Intel hardware decode.** Intel engineers (Linjie Fu, Haihao Xiang) built VA-API HEVC SCC decode in FFmpeg for "gen12, Tiger Lake+". Native SCC parsing patches date from 2020. The VA-API profile mapping and the "allow current picture as reference" change were committed in Jan–Feb 2023. — [FFmpeg-devel, HEVC native SCC support v2, Sept 2020](https://lists.mplayerhq.hu/pipermail/ffmpeg-devel/2020-September/269526.html); [FFmpeg-cvslog, vaapi_hevc SCC profile, Feb 2023](https://ffmpeg.org/pipermail/ffmpeg-cvslog/2023-February/136316.html); [FFmpeg-devel, loosen restricts for SCC decoding, Jan 2023](https://lists.ffmpeg.org/pipermail/ffmpeg-devel/2023-January/305268.html)
- **Intel QSV encode.** An FFmpeg patch, "lavc/qsvenc: add encode support for screen content coding extension", was posted in Jan 2022. Whether and when it merged was not confirmed. — [FFmpeg-devel, Jan 2022](https://lists.mplayerhq.hu/pipermail/ffmpeg-devel/2022-January/291206.html)
- **Intel driver documentation.** The intel/media-driver README codec table (platforms BDW through CRI, including TGL, DG2, MTL, LNL, BMG, PTL, NVL) lists HEVC 8/10-bit 4:4:4 decode and encode from ICL onward, and HEVC 12-bit 4:4:4 as decode only. It has no HEVC SCC row, and docs/media_features.md does not mention SCC, IBC or palette. — [intel/media-driver README](https://github.com/intel/media-driver); [media_features.md](https://github.com/intel/media-driver/blob/master/docs/media_features.md)
- **x265.** v4.0 (13 Sept 2024) lists "Screen Content Coding (SCC)". The `--scc <integer>` CLI option enables intra block copy in CTU analysis: mode 1 is a limited, faster search and mode 2 is a full exhaustive search. It is only available when built with `ENABLE_SCC_EXT`. No palette or ACT option is documented. — [x265 v4.0 announcement](https://mailman.videolan.org/pipermail/x265-devel/2024-September/013940.html); [x265 CLI docs](https://x265.readthedocs.io/en/master/cli.html)

### Inferences
- **What the tables mean for our codec.** The lossless LB numbers (−29% against RExt lossless on TGM, −57% against H.264 lossless) are the right comparison for our zstd-on-XOR path, which is effectively a lossless inter codec with one global motion vector. The lossy SCC numbers are not comparable with lossless.
- **Low-delay gains are smaller.** IBC's lossy gain falls from 55.6% in all-intra to 13% in low-delay, because inter prediction already finds most repeats when a previous frame exists. In our steady-state per-frame deltas, most of the gain comes from inter or scroll prediction, which we already do. The extra wins come from intra repeats such as glyphs and icons, which matter on first frames and newly exposed regions.
- **HEVC SCC is a poor main path for us.** Our licensing policy allows H.264/HEVC only from hardware or OS codecs, and no hardware SCC encoder is documented. Use it as a source of algorithmic ideas: palette, IBC with hash search, AMVR heuristics, YCoCg-R.

### Gaps
- No NVIDIA, AMD, Apple or Qualcomm documentation of HEVC SCC encode or decode was found. The NVIDIA matrix and Apple VideoToolbox docs never mention SCC, so assume it is unsupported.
- Whether Intel's oneVPL/QSV HEVC SCC encode ships in current drivers and FFmpeg releases was not confirmed.
- No SCC encode-time ratios were extracted. The paper's complexity section covers memory bandwidth only.

## 2. AV1 screen content tools, encoder speed, lossless mode, 4:4:4 decode

### Takeaway
AV1 has palette mode, IntraBC and screen content detection. In libaom RTC, `tune-content=screen` at speed 10–11 is what Chrome Remote Desktop and WebRTC use for screenshare. Google reports 45% better compression than VP9 speed 7 while running 35% faster on screen content (libaom 3.6, 2023), and another 10–19% from libaom 3.7. CRD keeps palette on but turns IntraBC off for real-time. IntraBC disables all loop filters for the frame. Lossless 4:4:4 (Profile 1) works in software: CRD uses it for its "lossless colour" mode, and dav1d decodes it. No hardware AV1 decoder found supports 4:4:4.

### Cited Findings
- **Toolset.** AOM's tool description lists screen content coding in libaom as intra block copy, palette mode and encoder content-type detection. — [AV1 Tool Description v11](https://aomedia.org/docs/AV1_ToolDescription_v11-clean.pdf)
- **IntraBC details** (libaom AlgorithmDescription.md) — [libaom AlgorithmDescription.md](https://aomedia.googlesource.com/aom/+show/HEAD/doc/AlgorithmDescription.md)
  - The predictor comes from reconstructed samples before in-loop filtering, and block vectors are integer-precision.
  - "When IntraBC is allowed, the loop filters are disabled": deblocking, CDEF and loop restoration.
  - Search area: for a superblock at (x0, y0), only positions with y < y0 and x < x0 + 2·(y0 − y) − D are usable, where D is a delay of 1 to n superblocks for hardware write-back.
- **Palette gain.** A libaom commit enabling palette for more small block sizes reported a 0.8% gain on screen content keyframes. — [aom enums.h commit](https://gitlab.xiph.org/xiph/aom-rav1e/-/blob/8b618f62a66ff99e02bebdeb485a961670dbd6af/av1/common/enums.h)
- **libaom 3.6 against VP9 (Chrome 113).** Speed 10 is aimed at low-CPU devices. On camera content, AV1 speed 10 is 12% better quality at equal bandwidth than VP9 speed 7 and 25% faster on desktops. On screen content it gives 45% better compression and runs 35% faster than VP9 speed 7. — [Chrome for Developers, "Improved video calling with faster AV1 encoding"](https://developer.chrome.com/blog/av1)
- **libaom 3.7.** Release notes list 10–19% BD-rate gains for speeds 6–10 in screen content mode. — [Phoronix, libaom 3.7](https://www.phoronix.com/news/Google-libaom-3.7-AV1)
- **libaom 3.13 (Aug 2025).** RC1 added RTC screen content visual-quality work and a speed feature for slide and scene changes. — [av1-discuss, libaom v3.13.0 RC1](https://groups.google.com/a/aomedia.org/g/av1-discuss/c/LC110WABtoQ)
- **WebRTC.** Added an AV1 encoder speed setting of 11 intended for screen sharing. — [WebRTC commit 17e3580](https://webrtc.googlesource.com/src/+/17e358096ef31c75bb6bc6586a9b5946e2f52aee)
- **Chrome Remote Desktop's AV1 encoder** (`remoting/codec/webrtc_video_encoder_av1.cc`) — [Chromium source](https://chromium.googlesource.com/chromium/src.git/+/main/remoting/codec/webrtc_video_encoder_av1.cc)
  - Rate control and buffering: `AOM_USAGE_REALTIME`, one pass, `g_lag_in_frames=0`, CBR, `rc_min_quantizer` 10, max 50, buffers 600/600/1000 ms.
  - Speed and tuning: `AOME_SET_CPUUSED` 10 or 11 ("a value of 10 or 11 should be chosen as they will give the best performance"), `AV1E_SET_TUNE_CONTENT=AOM_CONTENT_SCREEN` ("These make realtime encoding faster"), `ENABLE_PALETTE=1`, `ENABLE_INTRABC=0`, AQ mode 3, CDEF on.
  - Off: TPL, deltaq, order hints, OBMC, warped and global motion, ref-frame MVs, CfL, smooth, Paeth, filter-intra, rect partitions, loop restoration, TX64. Also `INTRA_DEFAULT_TX_ONLY=1` and max 3 reference frames.
  - Threading: row-mt; tiles set to log2 of the thread count; 64×64 superblocks forced above 4 threads (aomedia bug 3363).
  - `CDF_UPDATE_MODE=2` "decreased per-frame encode time by ~1ms at 3840x2160".
  - Active map (`AOME_SET_ACTIVEMAP`) only when 2.5–25% of 16×16 blocks changed, and never on keyframes.
  - Lossless colour switches to Profile 1 with I444 input.
- **SVT-AV1.** RTC mode gained IntraBC on intra frames, palette for intra blocks in inter frames, RTC preset retuning, and an `--enable-intrabc` option. The `scm` parameter takes 0 (off), 1 (on) or 2 (content-adaptive detection). v4.3.0 runs anti-aliasing-aware screen content detection only on I-frames in multi-threaded mode. These come from secondary changelog mirrors; the official GitLab notes could not be fetched. — [VideoHelp SVT-AV1 version history](https://www.videohelp.com/software/SVT-AV1/version-history); [encoding.com changelog, 4 Dec 2025](https://api.encoding.com/changelog/2025-12-04); [newreleases.io, SVT-AV1 v4.3.0](https://newreleases.io/project/gitlab/AOMediaCodec/SVT-AV1/release/v4.3.0)
- **Older speed figures.**
  - An earlier screen content prototype ran steady 1080p real-time encoding at zero latency at 15 fps on one CPU core. This is from Zoe Liu's "AV1 for RTC" talk and predates current libaom. — [AV1 for RTC: Current and Future, Zoe Liu](https://atscaleconference.com/?p=74622)
  - OpenBenchmarking reports libaom 3.0 speed 9 realtime on 1080p at about 13–189 fps depending on hardware. This is not screen content specific. — [OpenBenchmarking aom-av1](https://openbenchmarking.org/test/pts/aom-av1&eval=e1b210c631bee23485ec33d9ce28faa7811fd197)
- **Lossless still images (AVIF).** In the JPEG XL paper's lossless table on 8-bit screen content (JPEG XL CfP ClassD), libaom v3.11 lossless AVIF gives 8.69 bpp at speed 9 (0.8 s), 5.80 bpp at speed 6 (10.6 s) and 5.42 bpp at speed 0 (2 m 46 s). PNG gives 5.52 bpp. Lossless AV1 still images are therefore weak on screen content at fast speeds. — [Sneyers et al., The JPEG XL Image Coding System, arXiv 2506.05987, 2025](https://arxiv.org/pdf/2506.05987)
- **4:4:4 hardware decode.**
  - A LizardByte (Sunshine) discussion says that even hardware supporting both HEVC Main 4:4:4 and AV1 does not support AV1 4:4:4. — [LizardByte discussion 220](https://github.com/orgs/LizardByte/discussions/220)
  - A Mesa radeonsi/VCN commit (Dec 2024) makes the driver return an error for 4:2:2/4:4:4 AV1 and 12-bit VP9 decode. — [mesa-dev, Dec 2024](https://lists.freedesktop.org/archives/mesa-dev/2024-December/226415.html)
  - Intel's oneVPL hardware reference lists AV1 as 4:2:0 only, while HEVC and VP9 have 4:4:4 decode. — [Intel oneVPL developer reference, media Intel hardware](https://www.intel.com/content/www/us/en/docs/onevpl/developer-reference-media-intel-hardware/1-1/overview.html)

### Inferences
- **AV1 RTC is the strongest licence-compatible lossy path for UI content.** libaom RTC screen mode at speed 10–11 is it, and CRD's control list is a ready-made starting configuration. Leaving IntraBC off matches the RTC trade-off: it disables loop filters for the whole frame, costs search time, and in libaom is mainly useful on keyframes. SVT-AV1 has since added RTC IntraBC on intra frames, so a keyframe-only IntraBC policy is plausible.
- **4:4:4 AV1 is software-only on viewers.** Profile 1 needs dav1d, so a 4:4:4 AV1 path means software decode, which dav1d handles fast. 4:2:0 AV1 can use hardware decode. A per-window choice falls out naturally: text windows use lossless or 4:4:4 (software decode), video windows use 4:2:0 (hardware).
- **Use libaom's active map.** CRD's 2.5–25% dirty-block window shows how to use it, and it parallels our per-window damage tracking.

### Gaps
- No current published per-frame CPU figures were found for libaom speed 10/11 screen mode or SVT-AV1 RTC at 1080p or 4K. This needs benchmarking on the target host.
- No measured BD-rate for AV1 IntraBC on/off on screen content was found. The Facebook "Analysis of AV1 Coding Tools" paper may have it but was not read.
- SVT-AV1 RTC screen content behaviour and version dates should be checked against the official GitLab CHANGELOG, which could not be fetched (bot check).
- NVIDIA NVDEC and Apple AV1 decoders: no source states 4:4:4 support. Assume they lack it.

## 3. VVC SCC, VVenC/VVdeC, JPEG XS / XL / WebP lossless, and RDP codecs (ClearCodec, RemoteFX) as reference points

### Takeaway
VVC keeps HEVC's SCC tools (IBC, palette, ACT) and adds transform skip residual coding and BDPCM. VTM beats HM-SCC by 19–25% on 4:2:0 screen content. No source found says the open VVenC/VVdeC implementations support SCC tools or a low-delay screen mode. The JPEG XS 3rd-edition TDC profile adds wavelet-domain temporal prediction (no motion compensation) for desktop and gaming content, at line-level latency. Microsoft RDP's software encoder classifies content: text (about 80% of session data) goes to a custom text codec, images to H.264 or RemoteFX, video to H.264. Optional AVC444 is H.264 in YUV 4:4:4.

### Cited Findings
- **VVC screen content tools.** Five low-level tools: transform skip residual coding (TSRC), BDPCM, IBC, ACT and palette. TSRC and BDPCM have no HEVC equivalent. — [Nguyen et al., "Overview of the Screen Content Support in VVC", IEEE TCSVT 31(10):3801–3817, 2021 (MSR page)](https://www.microsoft.com/en-us/research/?p=798274); [Fraunhofer publica](https://publica.fraunhofer.de/entities/publication/52dc0666-a79e-462b-9c0e-e600bea1a811)
- **VVC screen content savings** — [Nguyen et al. 2021](https://www.microsoft.com/en-us/research/?p=798274)
  - Against HEVC without the SCC extensions, 4:4:4: about 33–64% for Y′CbCr and 43–66% for R′G′B′.
  - In a second 4:4:4 comparison, apparently against HM with SCC: about 13–27% (Y′CbCr) and 6–14% (R′G′B′).
  - 4:2:0 against HM Screen-Extended Main 10: about 19–25%.
- **Lossless learned coding.** A 2023 paper reports pixel-wise lossless coding beating lossy VVC on some screen content regions, with 4.98% BD-rate gain. — [arXiv 2305.05440](https://arxiv.org/html/2305.05440v3)
- **VVenC.** The README advertises five quality/speed presets and single- and two-pass rate control. It does not mention SCC, IBC, palette, lossless or low-delay presets. — [fraunhoferhhi/vvenc](https://github.com/fraunhoferhhi/vvenc)
- **JPEG XS TDC.** The 3rd edition adds a TDC profile on top of XS High: a wavelet-domain temporal prediction block with a single compressed frame buffer and no motion compensation. It keeps latency at a few lines. Authors report more than 10 dB PSNR gain on graphics, e-sports, gaming and desktop video, falling back to XS High on high motion. Separate USTC contributions propose intra screen content tools (an "intra pattern copy" reusing the TDC buffer), but these appear to be proposals. — [SMPTE MIJ, JPEG XS 3rd Edition TDC](https://journal.smpte.org/periodicals/SMPTE%20Motion%20Imaging%20Journal/134/5/16/); [SMPTE 2024 MTS, "Perfect Quality at Zero Latency"](https://journal.smpte.org/conferences/SMPTE%202024%20Media%20Technology%20Summit/1/); [USTC WG1 m104074](https://zhuoyuanli1997.github.io/files/JPEGxs/wg1m104074.pdf); [SPIE, JPEG XS screen content coding extensions](https://opticalengineering.spiedigitallibrary.org/conference-proceedings-of-spie/12226/122260R/JPEG-XS-screen-content-coding-extensions/10.1117/12.2632070.full)
- **JPEG XS over RTP.** The IETF RTP payload draft for the 3rd edition (Sept 2026 revisions) includes provisions for TDC. — [draft-ietf-avtcore-rtp-jpegxs-3ed-08](https://datatracker.ietf.org/doc/html/draft-ietf-avtcore-rtp-jpegxs-3ed-08/)
- **Microsoft Direct Stream / RDP pipeline** (doc dated 2024-10-15, updated Nov 2026) — [Microsoft Learn, Graphics encoding over Direct Stream](https://learn.microsoft.com/en-us/azure/virtual-desktop/graphics-encoding)
  - Pipeline: video detection, then image processors (delta detection, motion detection, cache), then a text/image classifier, then codec.
  - "Approximately 80% of the graphics data for a remote session is text", so it uses a custom text-optimised codec.
  - Images go to H.264 or RemoteFX; video to H.264. Mixed mode is software-encode only.
  - Full-screen H.264/HEVC mode "performs worse than mixed-mode encoding when the screen content is largely text based".
  - 4:4:4 needs full-screen AVC plus "Image Quality High".
- **RDP codecs.**
  - ClearCodec (RDPGFX codec ID 0x0008) uses up to three optional layers, each encoded differently.
  - RemoteFX (MS-RDPRFX) is a tile-based lossy transform codec with RLGR entropy coding.
  - AVC444 (codec ID 0x000E) carries H.264 YUV444 regions.
  - — [MS-RDPEGFX WIRE_TO_SURFACE_PDU_1](https://msdn.microsoft.com/en-us/library/hh537896.aspx); [MS-RDPRFX RemoteFX codec](https://msdn.microsoft.com/en-us/library/ee99f7e0-bbfe-4617-9b2b-0054eeabe48f); [Microsoft RDP 10 AVC/H.264 improvements blog](https://techcommunity.microsoft.com/t5/microsoft-security-and/remote-desktop-protocol-rdp-10-avc-h-264-improvements-in-windows/ba-p/249588)
- **JPEG XL and WebP lossless.** See section 5 for figures.

### Inferences
- **Microsoft's design matches our per-window codec choice.** It uses a cheap custom lossless or near-lossless text codec for most content and a rate-adaptive video codec for image and video regions. Its finding that whole-screen video does worse on text supports keeping our lossless text path as the default.
- **JPEG XS TDC is the closest standards analogue to our XOR-against-previous-frame design.** It is temporal prediction without motion compensation at very low latency. It is aimed at high-bitrate links (broadcast, KVM), not internet bandwidth.
- **VVC is not practical for us.** There is no evidence of a real-time SCC encoder, and hardware VVC decode is rare. Its BDPCM and transform-skip ideas map onto lossless pre-transforms.

### Gaps
- VVenC/VVdeC SCC status could not be confirmed from the README; check the changelog.
- No modern bitrate figures for ClearCodec or the RDP text codec. Microsoft publishes no measurements.
- JPEG XS TDC bitrate on desktop content at internet rates was not found.

## 4. H.264 and HEVC 4:4:4 hardware decode on viewer platforms

### Takeaway
HEVC 4:4:4 (RExt) hardware decode is solid on Intel (ICL and later; 12-bit on TGL and later) and NVIDIA NVDEC. H.264 High 4:4:4 decode is not supported on NVIDIA NVDEC and is not listed on Intel. No source found confirmed AMD VCN HEVC 4:4:4 decode. AV1 4:4:4 hardware decode is absent everywhere. Apple VideoToolbox, Android MediaCodec and WebCodecs 4:4:4 support is undocumented, so runtime probing is required.

### Cited Findings
- **Intel.**
  - The media-driver table lists HEVC 8-bit and 10-bit 4:4:4 decode and encode on ICL, EHL/JSL, TGL, DG1, DG2, MTL, LNL, BMG, PTL, NVL and CRI, and HEVC 12-bit 4:4:4 as decode only (DG1 and later). AVC is listed without a 4:4:4 row. — [intel/media-driver](https://github.com/intel/media-driver)
  - oneVPL lists HEVC and VP9 4:4:4 encode at 8/10-bit and decode at 8/10/12-bit on 11th–13th Gen and Arc, and AVC 8-bit 4:2:0 only. — [Intel oneVPL developer reference](https://www.intel.com/content/www/us/en/docs/onevpl/developer-reference-media-intel-hardware/1-1/overview.html)
- **FFmpeg VA-API 8-bit 4:4:4.** Decode support for HEVC and VP9 was declared in 2022 via the AYUV format. A 2023–2025 trac ticket reports 4:4:4 HEVC VA-API decode falling back to software. — [FFmpeg-cvslog, Aug 2022](https://ffmpeg.org/pipermail/ffmpeg-cvslog/2022-August/133301.html); [FFmpeg trac #10663](https://trac.ffmpeg.org/ticket/10663)
- **NVIDIA.**
  - NVIDIA staff say NVDEC decodes H.264 only in 4:2:0, while HEVC 4:4:4 encode and decode work. — [NVIDIA dev forum](https://forums.developer.nvidia.com/t/nvdec-not-supporting-h-264-4-4-4-when-nvenc-does/157198)
  - Blackwell adds H.264 High10/High422 and HEVC 4:2:2 decode (Video Codec SDK 13.0, Jan 2025). — [NVIDIA Video Codec SDK 13.0 blog](https://developer.nvidia.com/blog/nvidia-video-codec-sdk-13-0-powered-by-nvidia-blackwell/); [Video Codec SDK 13.0 Read Me](https://docs.nvidia.com/video-technologies/video-codec-sdk/13.0/read-me/index.html)
- **AMD.** No direct source on HEVC 4:4:4 decode. The radeonsi VCN driver explicitly rejects AV1 4:2:2/4:4:4 decode. — [mesa-dev Dec 2024](https://lists.freedesktop.org/archives/mesa-dev/2024-December/226415.html)
- **Moonlight/Sunshine (community).**
  - Sunshine's YUV 4:4:4 encode was Windows-host only.
  - moonlight-qt decodes 4:4:4 via Vulkan; SDL cannot consume YUV 4:4:4 textures.
  - Whether Intel and AMD drivers expose HEVC 4:4:4 through Vulkan Video was unconfirmed.
  - — [LizardByte discussion 220](https://github.com/orgs/LizardByte/discussions/220)
- **Apple.** No source confirms VideoToolbox hardware decode of HEVC 4:4:4. A VLC bug shows 4:4:4 HEVC chroma downsampled to 4:2:0 on Mac with hardware decode off. — [VLC issue 28610](https://code.videolan.org/videolan/vlc/-/issues/28610)
- **WebCodecs.** The spec lets implementers support any codec set. `isConfigSupported()` is the only reliable check. MDN's codec tables do not cover H.264 4:4:4 or HEVC RExt. — [MDN, VideoDecoder.isConfigSupported](https://developer.mozilla.org/en-US/docs/Web/API/VideoDecoder/isConfigSupported_static); [W3C WebCodecs](https://www.w3.org/TR/webcodecs/); [MDN, Codec selection](https://developer.mozilla.org/en-US/docs/Web/API/WebCodecs_API/Codec_selection)
- **RDP.** Microsoft ships AVC444 (H.264 4:4:4) to clients, and the YUV444 implementation differs between Windows Server 2016 and Windows 10. — [Microsoft RDP 10 AVC blog](https://techcommunity.microsoft.com/t5/microsoft-security-and/remote-desktop-protocol-rdp-10-avc-h-264-improvements-in-windows/ba-p/249588)

### Inferences
- **4:4:4 video works only for some viewers.** HEVC 4:4:4 from hardware is the one 4:4:4 video format with broad PC hardware decode (Intel, NVIDIA). AMD, Apple, Android and browsers are unconfirmed, so 4:4:4 cannot be the universal path. Text should stay on a lossless or palette-friendly codec that decodes cheaply in software. 4:2:0 video codecs suit only natural-image windows.
- **Probe decoder capabilities in the viewer SDK.** The viewer should report decode capabilities (VA-API / NVDEC / VideoToolbox / MediaCodec / WebCodecs `isConfigSupported`) during the handshake, so the host's per-window codec choice can use them.

### Gaps
- Apple VideoToolbox (M1–M4) HEVC 4:4:4 hardware decode: no primary documentation found.
- Android MediaCodec 4:4:4 profile availability (e.g. Qualcomm, MediaTek): not researched successfully.
- Browser WebCodecs results for `avc1.f4…` or HEVC RExt strings: none found. Needs empirical testing.
- AMD VCN HEVC 4:4:4: check `vainfo` or the Mesa radeonsi profile table.

## 5. Fast lossless codecs and pre-transforms for per-frame deltas

### Takeaway
At 4K, ratio-competitive lossless image coders run in roughly 10–60 ms per frame on one core: fpnge at 180–800 Mpx/s, JPEG XL effort 1 (fjxl) at hundreds of Mpx/s, QOI at about 160–310 Mpx/s. On screen content they need 4.7–6.8 bpp for full frames: WebP `-z 0` 4.66 bpp, JXL e2 5.37, PNG 5.52, JXL e1 6.24, QOI 6.84. JXL e3 reaches 5.02 bpp in about 4.5× e1's time. zstd -1 runs at about 510 MB/s on generic data (about 65 ms for a raw 33 MB 4K frame) but much faster on mostly-zero XOR deltas. The main lessons are pre-transforms: palette detection, YCoCg colour decorrelation, a gradient or Paeth predictor, and RLE of zero runs. These are what make fjxl and fpnge both fast and dense.

### Cited Findings
- **JPEG XL paper lossless table** (Figure 52, libjxl v0.11.1, M3 Pro MacBook Pro Nov 2023; "8-bit screen content (non-photo)" = JPEG XL CfP ClassD). Times are totals for the whole set:

  | Encoder | bpp | Time |
  |---|---|---|
  | PNG libpng default | 5.52 | 0.96 s |
  | oxipng max | 5.19 | 10.3 s |
  | QOI | 6.84 | 0.35 s |
  | WebP `-z 0` | 4.66 | 0.35 s |
  | WebP `-z 5` | 4.20 | 3.5 s |
  | WebP `-z 9` | 4.05 | 38 s |
  | AVIF lossless speed 9 | 8.69 | 0.8 s |
  | JPEG-LS | 5.18 | 1.9 s |
  | HTJ2K reversible | 6.91 | 0.36 s |
  | JPEG XL e1 | 6.24 | 0.06 s |
  | JPEG XL e2 | 5.37 | 0.18 s |
  | JPEG XL e3 | 5.02 | 0.27 s |
  | JPEG XL e5 | 4.27 | 1 s |
  | JPEG XL e7 | 4.07 | 1.9 s |
  | JPEG XL e10 | 3.73 | 4 m 41 s |

  On 8-bit photos: JXL e1 11.52 bpp in 0.60 s against QOI 17.06 bpp in 7.4 s and PNG 11.77 bpp in 36.7 s. — [Sneyers et al., arXiv 2506.05987 (2025)](https://arxiv.org/pdf/2506.05987)
- **Cloudinary, "JPEG XL and the Pareto front"** (28 Feb 2024) — [Cloudinary blog](https://cloudinary.com/blog/jpeg-xl-and-the-pareto-front)
  - Photos: libjxl's lowest lossless effort reaches 11.5 bpp at 427 Mpx/s, against QOI at 17 bpp and 154 Mpx/s.
  - Non-photographic (manga, 41 images): WebP default 4.30 bpp at 2.3 Mpx/s; libjxl 0.10 e5 4.25 bpp at 12.2 Mpx/s; e7 4.04 bpp at 5.9 Mpx/s.
  - Low-effort JXL is "twice as fast and 31% smaller" than QOI.
  - libjxl 0.10 halved e1 time on a test image (0.65 s to 0.3 s).
- **fjxl design** (Versari slides, Google) — [Versari, "FJXL and FPNGE" slides](https://www.lucaversari.it/FJXL_and_FPNGE.pdf); [fjxl source, libjxl experimental/fast_lossless](https://github.com/libjxl/libjxl/tree/main/experimental/fast_lossless)
  - Optional palette detection: a 65k-entry hash with no palette on any collision, sorted by luma, at most 256 entries. It fails fast on non-palette images (after about 256 distinct pixels). On palette images, coding one channel instead of 4 more than pays for detection.
  - 256×256 tiles.
  - YCoCg transform (8 to 9 bits).
  - Planar channels with the ClampedGradient predictor (T + L − TL, clamped to [min, max] of T, L, TL).
  - SIMD RLE, hybrid-uint symbols and a sampled, image-adapted prefix code with fewer than 16 symbols. Implementations exist for AVX2, NEON and scalar.
- **fpnge.**
  - Single-core 180–800 Mpx/s on a Threadripper 3970X, depending on compile settings and content. AVX2-only.
  - Picks the PNG filter per row by mock-encoding bit cost, with modes for fixed Paeth (fpnge4) or fixed Top (fpnge2).
  - Uses a custom Huffman table so lookups fit in vpshufb.
  - — [fpnge README](https://github.com/veluca93/fpnge); [Versari slides](https://www.lucaversari.it/FJXL_and_FPNGE.pdf)
- **fpng** (Geldreich; Xeon E5-2690, MSVC 2019): on 184 QOI test images, fpng 1-pass 115 Mpx/s encode, 162 Mpx/s decode, 392 MB; QOI 88 Mpx/s, 156 Mpx/s, 360 MB; fpng 2-pass 71 Mpx/s, 375 MB; lodepng 5.2 Mpx/s, 300 MB. That is 12–19× faster than stb_image_write and about 23× faster than libpng. — [fpng README](https://github.com/richgel999/fpng)
- **QOI official benchmark** (i7-6700K, single thread) — [qoiformat.org benchmark](https://qoiformat.org/benchmark/)
  - screenshot_web: QOI encode 26.2 ms at 310.6 Mpx/s and decode 425 Mpx/s, giving 2649 KB (8.3%), against libpng 549 ms and 2402 KB (7.6%).
  - screenshot_game: QOI 174 Mpx/s encode, 24.5%, against libpng 20.0%.
- **zstd and LZ4 (Silesia corpus, i7-9700K at 4.9 GHz, gcc 14.2)** — [facebook/zstd README](https://github.com/facebook/zstd)

  | Compressor | Ratio | Compress MB/s | Decompress MB/s |
  |---|---|---|---|
  | zstd 1.5.7 -1 | 2.896 | 510 | 1550 |
  | zstd --fast=1 | 2.439 | 545 | 1850 |
  | zstd --fast=4 | 2.146 | 665 | 2050 |
  | lz4 1.10.0 | 2.101 | 675 | 3850 |
  | zlib -1 | 2.743 | 105 | 390 |

  Dictionaries "greatly improve" ratio for small data, but gains are "mostly effective in the first few KB".
- **nvCOMP.** NVIDIA positions GDeflate as a tunable ratio/throughput format above LZ4/Snappy, and suggests Zstandard when CPU-side compatibility matters. Blackwell's hardware Decompression Engine reaches up to 600 GB/s decompression for standard formats. No GDeflate figures for small image-sized buffers were found. — [nvCOMP algorithm selection](https://docs.nvidia.com/cuda/nvcomp/algorithm_selection.html); [NVIDIA nvCOMP](https://developer.nvidia.com/nvcomp)
- **Pre-transforms in standards.** HEVC SCC lossless ACT uses YCoCg-R (lossless, +1 bit). — [Liu et al. 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf). VVC BDPCM predicts residuals from neighbouring residuals without a transform and is "relevant for Screen Content but also for lossless compression". — [Nguyen et al. 2021](https://www.microsoft.com/en-us/research/?p=798274)

### Inferences
- **4K per-frame cost** (8.29 Mpx; derived from the cited rates, not measured on our host):
  - fpnge: about 10–46 ms single-thread.
  - QOI: about 27 ms (screenshot_web rate).
  - fpng: about 72 ms.
  - zstd -1 on a raw frame: about 65 ms. Our XOR deltas are mostly zero, so zstd's effective speed is far higher; our 42–57 ms is probably dominated by other stages. Profile before switching codecs.
  - JXL e1 and e2: tens of ms single-thread, scaling across 256×256 tiles with threads.
- **Ratio on whole screenshots.** WebP `-z 0` (4.66 bpp) and JXL e2/e3 (5.0–5.4 bpp) beat PNG/zstd-class coders by about 15–30% on screen content at similar or better speed. On deltas against a scroll-shifted reference, most pixels are zero and the comparison changes. What carries over is the pipeline:
  - spatial prediction (gradient/Paeth) on the non-zero residual,
  - YCoCg-R on the residual,
  - palette indexing when a tile has 256 colours or fewer (typical for UI),
  - zero-run RLE before entropy coding.
- **Suggested experiment.** Replace "XOR then zstd" with:
  1. per-tile choice: skip (unchanged), copy (scroll/motion vector), palette, or residual;
  2. predictive residual coding for residual tiles, such as fjxl's pipeline applied to the difference image (or simply to the newly exposed rows);
  3. zstd or an ANS stage only over tile metadata.
  This is roughly what ClearCodec and RDP mixed mode do.
- **GPU lossless compression isn't worth it.** With zero-copy dmabuf, GPU lossless compression (nvCOMP GDeflate) would avoid a readback. But viewer decode needs a GPU or CPU GDeflate implementation, and the format is NVIDIA-centric. The better GPU option is a compute-shader tile hash/diff that sends only dirty tiles to CPU coding.

### Gaps
- No benchmark measures these codecs on XOR or difference images of UI frames. Needs a local benchmark on our captured scroll deltas: zstd -1/--fast, lz4, fjxl e1/e2, fpnge, WebP `-z 0`, QOI.
- Lossless WebP `-z 0` throughput in Mpx/s on 4K screenshots was not found as an absolute number. The table gives 0.35 s per set, the same as QOI.
- No numbers found for zstd dictionary gains on image deltas.
- No GDeflate throughput on small (sub-10 MB) buffers.

## 6. Motion search beyond whole-window vertical scroll

### Takeaway
The standard approach is hash-based block matching. Hash every block, either aligned blocks or every position via rolling hashes. Index the hashes, and find exact matches anywhere in the reference or current frame. This is how HEVC SCC's reference encoder finds IBC and inter matches. It covers horizontal scroll, sub-pane scroll and moved windows or content in one mechanism. Reported gains are 11–27% BD-rate on TGM content. Hash table construction can take half of encode time without hierarchical tricks. xpra uses row checksums with a 65% threshold, and its tracker proposes splitting rows into left, middle and right chunks so a partial-width scroll (a pane with a static scrollbar or sidebar) is still found.

### Cited Findings
- **Hash ME in HEVC SCC.**
  - A hash-based inter motion search was adopted in the HEVC SCC reference model.
  - A 2015 paper reports full-frame hash search gains for IBC of −26.6% (AI), −15.6% (RA) and −11.4% (LD) on TGM, against HM-13.0+RExt-6.0, and −12.2% (RA) and −11.5% (LD) for inter hash ME. The attribution between the two snippets is less certain.
  - A 2015 IEEE Trans. Multimedia paper reports 21% (AI) and 37% (LD) savings against HEVC for its hash-based block matching.
  - Hash table generation "may take up to half the encoding time". A hierarchical hash cut hash time by about 77%, saving 12–16% of encode time.
  - — [SPIE 9599, "Improved intra block copy and motion search methods for screen content coding" (2015)](https://remotesensing.spiedigitallibrary.org/conference-proceedings-of-spie/9599/95991D/Improved-intra-block-copy-and-motion-search-methods-for-screen/10.1117/12.2193685.full); [Fast Hash-Based Inter-Block Matching for Screen Content Coding](https://katalog.lib.cas.cz/KNAV/EdsRecord/edsair,edsair.doi...........09a29d9e1792ee310660b8d18fe57ab3)
- **VTM/ECM-style hash ME** (patent text). Hash tables cover 4×4 to 64×64 blocks and leave out "simple" (flat) blocks. If a hash motion vector exists, fractional ME is skipped. IBC uses 32-bit CRC hash keys for all allowed block sizes, with local search as fallback. — [Hash-based encoder decisions, US 11025923](https://image-ppubs.uspto.gov/dirsearch-public/print/downloadPdf/11025923); [US 12701261](https://image-ppubs.uspto.gov/dirsearch-public/print/downloadPdf/12701261)
- **AMVR pre-analysis.** Counting 8×8 blocks that are flat or exactly matched in the reference is itself a cheap screen content and integer-motion detector. — [Liu et al. 2015](https://www.cambridge.org/core/services/aop-cambridge-core/content/view/E12DCF69B0A59DD269EFE14CD1AFBFBE/S2048770315000116a.pdf/overview-of-hevc-extensions-on-screen-content-coding.pdf)
- **xpra.**
  - The server's motion module checksums rows of each new image against earlier frames (xxhash) to detect scroll.
  - The threshold was raised to 65% (r17112) because scroll encoding fired on almost every frame.
  - A feature request proposes splitting each line into first ~32 px, middle and last 32 px, so scrolls are found when edges such as scrollbars stay static.
  - `XPRA_SCROLL_ENCODING=0` disables it, and some workloads lose significant performance with it on.
  - — [xpra motion.pyx (2.4 snapshot)](https://genomics-lab.fleming.gr/fleming/reczko/protein/utils/xpra-2.4/xpra/server/window/motion.pyx); [xpra ticket #1320, lossless scrolling](https://www.xpra.org/trac/ticket/1320); [xpra ticket #1429](https://www.xpra.org/trac/ticket/1429?format=csv); [xpra ticket #2757, scroll paint corruption](https://www.xpra.org/trac/ticket/2757)
- **GTK Broadway** incrementally hashes every 32×32 block of each sent frame and refers back to matching blocks when encoding the next. — [GTK broadway-buffer.h](https://gitlab.gnome.org/GNOME/gtk/blob/04f9fb511f8062e22c50273aee1bf455897d33fd/gdk/broadway/broadway-buffer.h)
- **Google patent US9286862.** Detects scrolling by hashing pixel pairs in source and destination arrays and deriving a scroll offset from the hash matches. — [US9286862B2](https://patents.google.com/patent/US9286862)
- **Microsoft RDP.** Its image processors run delta detection, motion detection and a cache before classification. — [Microsoft Learn, Direct Stream graphics encoding](https://learn.microsoft.com/en-us/azure/virtual-desktop/graphics-encoding)
- **libaom active map.** CRD restricts encoding to changed 16×16 blocks via `AOME_SET_ACTIVEMAP` when 2.5–25% of blocks changed. — [Chromium webrtc_video_encoder_av1.cc](https://chromium.googlesource.com/chromium/src.git/+/main/remoting/codec/webrtc_video_encoder_av1.cc)

### Inferences
- **Generalising our scroll detector.** Moving from whole-row hashes to tile or block hashes (e.g. 16×16 or 32×32, with xxh3 or CRC32C) gives three things:
  - sub-region scroll: run the row-hash voting per column band, or per connected dirty rectangle, instead of per whole window;
  - horizontal scroll: hash columns, or do 2-D voting on block hash matches;
  - arbitrary moves and IBC-like repeats: look up block hashes from a global table built over the previous frame (and optionally the current one).
- **Keep the table cheap.** Hash only aligned blocks in the reference, but search all offsets near candidate motion vectors found by voting. Skip flat blocks, as VTM does. Reuse unchanged-tile hashes between frames.
- **Verify every match.** The xpra history (false positives, threshold tuning, paint corruption) argues for pixel-verifying matches, which is cheap with SIMD memcmp, and for a per-window fallback when scroll coverage is low.

### Gaps
- No public measurement of the xpra or Broadway scroll and block cache bandwidth savings.
- No published per-4K-frame CPU cost for exhaustive block-hash search at screen resolutions. The SCC papers report relative encode time only. Benchmark locally.
