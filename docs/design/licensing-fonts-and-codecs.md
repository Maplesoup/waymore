# Licensing: fonts for predictive echo, codecs for the software path

Design note, 2026-11-27. Answers two open questions in `docs/plan.md`: fonts for predictive echo (decision 21 against decision 12) and the software-path codec. This is research, not legal advice; what a lawyer should confirm is listed at the end.

## Recommendations

**Fonts.** Ship font files to viewers only when the font's licence is a recognised free licence: SIL OFL, Apache 2.0, Ubuntu Font Licence, Bitstream Vera, or GPL with the font exception. That covers the usual Linux desktop fonts (Noto, DejaVu, Liberation, JetBrains Mono, Fira, Cantarell, Inter, Ubuntu Sans, and nearly all Nerd Fonts). Send whole, unmodified files with their licence text, cached by hash, private to the viewer. For any other font (Windows, Apple, commercial or unknown), send nothing: the viewer uses the same font if the user installed it there, else a metric-compatible substitute (Liberation for Arial, Times New Roman and Courier New; Carlito for Calibri), so caret advance stays right and only glyph shapes are approximate. No host-side glyph atlas for non-free fonts: Microsoft's and Monotype's terms forbid converting fonts to per-letter bitmaps.

**Codecs.** Make AV1 the software default. Host: SVT-AV1 in `--rtc` low-delay mode with its screen-content tools, or libaom real-time (what Chrome Remote Desktop uses: speed 7–11, screen tuning, palette). Viewers: dav1d. VP9 (libvpx) is the royalty-free fallback. H.264 and HEVC only through hardware or OS codecs someone else has licensed (VideoToolbox, Media Foundation, MediaCodec, WebCodecs, VA-API); the project ships no H.264 or HEVC software codec. If a Linux viewer ever needs software H.264, fetch Cisco's OpenH264 binary at install time under Cisco's conditions.

## Fonts: findings

| Licence / font | Send file to a viewer? | Subset? | Glyph bitmaps? |
|---|---|---|---|
| **SIL OFL 1.1**: Noto, Liberation 2.x, JetBrains Mono, Fira, Cantarell, Inter, most Nerd Fonts | Yes: delivery "to another person is considered 'distribution'" (FAQ 1.11), allowed with notices and licence (1.9) | Removing parts is "modification" (2.6): no Reserved Font Name. Functionally equivalent on-the-fly subsetting is accepted for webfonts (2.7, 2.9) | Yes: graphics made with the font aren't covered (1.13) |
| **Apache 2.0**: Droid Sans Mono and older Google fonts | Yes, with a copy of the licence and any NOTICE file | Yes, as a modified file | Licence silent on output; no restriction |
| **Ubuntu Font Licence 1.0**: Ubuntu, Ubuntu Sans | Yes, with copyright notice and licence | Modified versions must be renamed ("derivative X"), so send whole files | Documents made with it aren't bound by it |
| **Bitstream Vera**: DejaVu (DejaVu's changes are public domain) | Yes. Can't be sold on its own | Modified fonts must be renamed, without "Bitstream" or "Vera" | No restriction |
| **GPL + font exception** | Yes, as GPL distribution | Exception covers embedding "this font or unaltered portions" in a *document*; a subset is unaltered portions | Exception is about documents; the font itself stays GPL |
| **Nerd Fonts** | Each patched font keeps its source licence (mostly OFL; also Bitstream Vera, Apache, UFL, MIT, BSD, CC BY-SA); icons CC BY 4.0, MIT, Apache, OFL | Per source | Per source |
| **Microsoft core fonts** (msttcorefonts EULA) | Only "true and complete" copies, not for profit, not "as part of your own product" | No, except subsetting when embedding in documents | Not addressed |
| **Windows fonts** (Microsoft font FAQ) | No: "You may not copy them to other computers". `fsType` embedding is for documents, "not … games, apps and devices" | Only in documents | Images of text fine; "converting the font to a bitmap font (where each letter is treated individually) is not allowed" |
| **Apple fonts** (macOS Sequoia SLA §E) | Licence is to "display and print content while running the Apple Software"; embed only where the font's restrictions allow | No | Not addressed |
| **Commercial** (Monotype desktop EULA, as hosted by CELSYS) | No: may not "give, lend, or further distribute"; server use only if every workstation reaching it is licensed | No "convert" | Includes "all bitmap representations"; static images not "used as a replacement for Font Software" |

How the comparable cases are treated:

- **PDF.** OFL allows full or subset embedding (FAQ 1.12). Under `fsType`, Installable fonts may be installed remotely; Editable and Preview & Print fonts are "temporarily loaded" and "must" be deleted when the document closes. Monotype allows only non-commercial documents that block extraction.
- **Web fonts.** OFL encourages serving fonts through `@font-face` (FAQ 2.1). Microsoft forbids self-hosting Windows fonts or converting them to WOFF.
- **Remote desktop.** RDP's glyph cache sends each glyph as a "1-bit-per-pixel bitmap" (MS-RDPEGDI), effectively a glyph atlas. No licence text addresses it, and Microsoft owns both RDP and its fonts, so it is no precedent for us. Microsoft allows temporary downloads to "a printer or output device", and Monotype counts "temporary renderings … for viewing on an output device" as internal use. Frames of whole windows, which every remote desktop sends, look safe; a per-letter atlas of a commercial font is a grey zone.
- **Same user, own device.** For free licences it doesn't matter whether this is distribution, since distribution is allowed. Proprietary licences limit where the font may be used ("other computers", "while running the Apple Software", a workstation count), so the user's own phone is still outside them.

## Codecs: findings

| Codec | Patent position | Software encoder for screen content | Decode on viewers |
|---|---|---|---|
| **H.264** | Via LA pool: first 100,000 units/year free, then $0.20 per unit, $0.10 per unit above 5 M, cap $9.75 M/year. A separate OS category covers end users' personal and internal-business use. Cisco pays only for its **binary** OpenH264, downloaded separately, "not integrated into or combined with" other software, user-switchable, with attribution; no iOS binary; source builds uncovered. Patents left (community list, 2026-11-20): US to 2031-05-22, Brazil to 2030-11, Malaysia; expired in Europe, China, Japan | OpenH264 (baseline profile). Other encoders (x264) carry no patent cover | Everywhere: MF (Windows 7+), VideoToolbox, MediaCodec (required), WebCodecs 99.6% |
| **AV1** | AOMedia Patent License: royalty-free, defensive termination. Sisvel's pool charges consumer devices €0.32 display / €0.11 non-display (less if compliant); software-only products aren't listed, but software royalties haven't been ruled out | SVT-AV1 4.3.0 (2026-11-01) added RTC screen tools (IntraBC, palette). libaom 3.6 speed 10 vs VP9 speed 7 on screen content: 45% better compression, 35% faster. rav1e: "near real-time" | dav1d (BSD), anywhere. Hardware: Apple M3, A17 Pro and later (Apple has no software AV1 for video), and many recent GPUs. Android: decoder since 10, mandatory from 14. WebCodecs ~88% |
| **VP9** | Google's royalty-free patent grant, with defensive termination. Sisvel also runs a VP9 pool | libvpx (real-time mode) | WebCodecs ~99.97%. Android 4.4+. No native macOS/iOS playback (MDN) |
| **HEVC** | Several pools. Access Advance charges for "HEVC Software Sold separately from a device". Not in Windows since 1709: the HEVC Video Extensions cost $0.99 | x265; patent cost either way | VideoToolbox; Android 5+; WebCodecs 73.6%. Avoid |

**Is using OS decoders fine without paying?** Very likely. The OS vendor holds the licence and passes on end-user rights (Via LA's OS category includes "the right of End Users to use them"; MDN says browser vendors license WebCodecs' encoders), and the project distributes no codec. Caveats: the MF H.264 decoder lists no supported Windows Server version, and Via LA charges paid AVC video services separately, which could catch a commercial hosted service built on us that streams H.264.

## What this means for decision 12 and the software path

- **Decision 12** should read: "Fonts are named, never shipped *by the theme*. VP may send free-licensed font files to viewers for prediction; other fonts are substituted on the viewer, never sent." The host classifies each font from its `name` table licence fields and the distro package's licence, not from `fsType` alone ("Installable" says nothing about the EULA); unknown means don't send. Predictive echo then has three levels per font: exact, metric-compatible substitute, off. How a substitute-font prediction looks is for a blind A/B.
- **Large free fonts** (Noto CJK) want on-demand subsetting; until a lawyer confirms it for Reserved Font Name fonts, send whole files.
- **Software path:** AV1 is the baseline every viewer can decode; fallbacks VP9, then H.264 through the OS. Hardware codecs are chosen per viewer when both ends have one, which fits decision 5 and the `codec` crate.
- **Per viewer platform:**
  - Linux: dav1d, plus VA-API when present.
  - Windows: dav1d, or hardware AV1 through MF where present; MF H.264 as fallback.
  - macOS/iOS: VideoToolbox H.264/HEVC and AV1 on M3/A17 Pro and later; dav1d on older devices.
  - Android: MediaCodec AV1 (14+), H.264 fallback.
  - Browser: WebCodecs, probed with `isConfigSupported` in the order AV1, VP9, H.264.
- **Text:** hardware and OS decoders are mostly 4:2:0, so sharp text stays on our lossless codec or uses 4:4:4 software decoding.
- **Measure in Stage 1:** I found no published fps for SVT-AV1 `--rtc` against libaom real-time on screen content on an old CPU. Benchmark both before fixing the default.

## Questions for a lawyer

1. Sending free fonts to a viewer owned by another person (shared sessions): is shipping the licence text with the file enough? Is on-the-fly subsetting of Reserved Font Name OFL fonts acceptable?
2. Are transient per-glyph bitmaps of a proprietary font, never stored, a "conversion to a bitmap font" under the Microsoft and Monotype terms?
3. Is our exposure to Sisvel's AV1 and VP9 pools nil for software we give away?
4. Is relying on OS, browser and Cisco-binary H.264 enough in the US (patents to 2031), and could a commercial hosted service built on us owe AVC streaming royalties?

## Sources

- SIL OFL FAQ: https://openfontlicense.org/ofl-faq/
- Ubuntu Font Licence: https://canonical.com/legal/font-licence; Ubuntu Sans licence file: https://github.com/canonical/Ubuntu-Sans-fonts/blob/main/LICENCE.txt
- GPL FAQ, font exception: https://www.gnu.org/licenses/gpl-faq.en.html
- Apache License 2.0: https://www.apache.org/licenses/LICENSE-2.0
- DejaVu licence: https://dejavu-fonts.github.io/License.html
- Nerd Fonts LICENSE and licence audit: https://github.com/ryanoasis/nerd-fonts/blob/master/LICENSE, https://github.com/ryanoasis/nerd-fonts/blob/master/license-audit.md
- Font licence files: https://github.com/liberationfonts/liberation-fonts/blob/main/LICENSE, https://github.com/mozilla/Fira/blob/master/LICENSE, https://github.com/JetBrains/JetBrainsMono/blob/master/OFL.txt, https://github.com/rsms/inter/blob/master/LICENSE.txt, https://github.com/notofonts/latin-greek-cyrillic/blob/main/OFL.txt, https://gitlab.gnome.org/GNOME/cantarell-fonts/-/raw/master/COPYING
- Microsoft font redistribution FAQ: https://learn.microsoft.com/en-us/typography/fonts/font-faq
- OpenType OS/2 `fsType`: https://learn.microsoft.com/en-us/typography/opentype/spec/os2#fstype
- Microsoft TrueType core fonts EULA: https://scancode-licensedb.aboutcode.org/ms-ttf-eula
- macOS Sequoia licence: https://www.apple.com/legal/sla/docs/macOSSequoia.pdf
- Monotype font EULA, CELSYS copy: https://www.celsys.com/information/monotype
- MS-RDPEGDI Cache Glyph: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi/6dc06088-b112-4f4f-b0bc-b97bba621a0c, https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpegdi/faf6e70b-fd0f-4905-8010-61c4439fbcad
- Via LA AVC/H.264 licence terms: https://www.via-la.com/licensing-programs/avc-h-264/
- Via LA 2026 AVC streaming fees: https://www.streamingmedia.com/Articles/ReadArticle.aspx?ArticleID=173935
- H.264 patent expiry list: https://meta.wikimedia.org/wiki/Have_the_patents_for_H.264_MPEG-4_AVC_expired_yet%3F
- Wikipedia, Advanced Video Coding: https://en.wikipedia.org/wiki/Advanced_Video_Coding
- OpenH264 binary licence and FAQ: https://www.openh264.org/BINARY_LICENSE.txt, https://www.openh264.org/faq.html
- AOMedia Patent License 1.0: https://aomedia.org/license/patent-license/
- Sisvel AV1 programme: https://sisvel.com/licensing-programmes/audio-and-video-coding-decoding/video-coding-platform-av1
- WebM/VP9 IP rights grant: https://www.webmproject.org/license/additional/
- Access Advance HEVC: https://accessadvance.com/licensing-programs/hevc-advance/, https://accessadvance.com/?p=184
- Dell on HEVC in Windows: https://www.dell.com/support/kbdoc/en-bs/000222670
- Chrome AV1 real-time post: https://developer.chrome.com/blog/av1
- Chrome Remote Desktop AV1 encoder: https://chromium.googlesource.com/chromium/src.git/+/main/remoting/codec/webrtc_video_encoder_av1.h (and `.cc`)
- SVT-AV1 parameters and changelog: https://gitlab.com/AOMediaCodec/SVT-AV1/-/raw/master/Docs/Parameters.md, https://gitlab.com/AOMediaCodec/SVT-AV1/-/raw/master/CHANGELOG.md
- rav1e README: https://github.com/xiph/rav1e
- Android supported media formats: https://developer.android.com/media/platform/supported-formats
- Media Foundation H.264 decoder: https://learn.microsoft.com/en-us/windows/win32/medfound/h-264-video-decoder
- MDN WebCodecs codec selection: https://developer.mozilla.org/en-US/docs/Web/API/WebCodecs_API/Codec_selection
- Bitmovin, Apple AV1 support (April 2026): https://bitmovin.com/blog/apple-av1-support/
