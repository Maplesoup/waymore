# SDL's waymore drivers

SDL 3 video and audio drivers that make SDL windows windows of a waymore host, and SDL audio its streams, through libap's C ABI (`lib/ap/include/pw_ap.h`), with no Wayland or X11 (Stage 3, "toolkit backends" and "audio in libap").

- `video/` holds the video driver: `SDL_waymorevideo.c`, and `SDL_waymorekeys.h` (W3C key codes to SDL scancodes). `audio/` holds the audio driver, `SDL_waymoreaudio.c`.
- `sdl-3.4.22.patch` wires it into SDL's build: the `SDL_WAYMORE` CMake option, the build config define, and the bootstrap entry, which comes ahead of Wayland and X11.
- `build.sh` downloads SDL's release tarball (SHA-256 pinned), copies the driver in, applies the patch, and builds into `target/sdl` against this tree's libap. Nothing is installed. Wayland and X11 are left out, because this SDL needs neither. It also builds `tests/checkers.c` twice: once against this SDL, and once against the system's (`checkers-system`).
- `testkit/tests/toolkits.rs` runs the checkers app on a host and checks its picture, clicks, keys, text, the wheel and a close. It then runs the same app on the system's SDL through the Wayland bridge, and the two pictures must be identical. CI builds and runs it, and skips it only if the download fails. The same file runs `tests/clipboard.c` for the clipboard, the primary selection and drops, and `tests/tone.c` for audio.

## What it does

- **When it's chosen:** if `SDL_VIDEO_DRIVER=waymore` is set, or if `POST_WAYLAND_SOCKET` is set (an app the host started) and the host answers. Otherwise SDL goes on to its other drivers, so desktop apps aren't pulled in just because a host is running.
- **Windows:** one AP window per SDL window, with titles kept in step. The first window takes focus with the launch's activation token (`XDG_ACTIVATION_TOKEN`, draft 31).
- **Pictures:** software framebuffers (`SDL_GetWindowSurface`, the software renderer) in BGRX, committed with SDL's damage rectangles. Each commit carries the last input serial it reflects. The driver shares a memfd of three pictures with the host once per size. Each update copies into a picture the host has released what changed since that picture was last written, then commits it whole (draft 38). The host copies nothing for these commits, and local viewers are passed the app's memory. With all three pictures held, an update goes inline. SDL uses the driver's framebuffer when there's no GPU or acceleration is off (`SDL_FRAMEBUFFER_ACCELERATION=0`). Otherwise it draws window surfaces with its GLES renderer, through the GPU path below.
- **Input:** W3C key codes become SDL scancodes, and text comes from the viewer's input method. Pointer motion, buttons (W3C numbering) and relative motion are passed on. The wheel is in notches of 40 logical pixels, as the bridge counts them. A viewer's close becomes `SDL_EVENT_WINDOW_CLOSE_REQUESTED`, and the host going away becomes `SDL_EVENT_QUIT`.
- **Audio:** the default playback device is an AP audio stream: 48 kHz float, mono or stereo (SDL converts to it), 10 ms per buffer. Samples are stamped 20 ms ahead on libap's clock (`pw_ap_now_us`), and the device thread paces itself to keep that lead; after a stall it starts afresh. Each device opens its own libap connection, so the audio thread never shares one with the video driver. The audio driver is chosen as the video driver is, by `SDL_AUDIO_DRIVER=waymore` or `POST_WAYLAND_SOCKET`. libap's C ABI gained `pw_ap_open_audio`, `pw_ap_write_audio`, `pw_ap_close_audio` and `pw_ap_now_us` for it. `tests/tone.c` plays a second of 440 Hz, and the test checks that the driving viewer gets the stream announced and 10 ms Opus packets, continuous and in order, that decode to the tone's power.
- **Recording:** the default recording device is the session's microphone, what the driving viewer's microphone hears, as 48 kHz mono float, 10 ms per buffer. Opening it asks the host for the microphone capability, so the user may be asked through the prompt. The stream opens once the capability is granted. A refusal, a revocation or the host going away loses the device. `tests/record.c` records 0.6 s, and the test (the app granted the microphone) checks it hears the viewer's 440 Hz at the level sent.
- **OpenGL ES:** an `SDL_WINDOW_OPENGL` window renders through EGL on GBM, using the first render node (or `WAYMORE_RENDER_NODE`), into a GBM surface whose layouts are the ones the host reads. Each `SDL_GL_SwapWindow` locks the swap's buffer and shares it once as a dmabuf (`pw_ap_add_gpu_buffer`). It commits it whole (`pw_ap_commit_gpu`), and the host reads it on the GPU. The buffer goes back to GBM when the host says it has copied it (`PwApEventCommitCopied`), and a swap waits for a free buffer if GBM has none. Swap interval 1 keeps one frame in flight, paced by the host's `FrameDone`. A resize gets a new surface at the next swap. Contexts default to OpenGL ES 2.0. Without a host that reads GPU buffers, creating an OpenGL window fails. SDL's build turns on OpenGL ES and links libgbm. libap's C ABI gained `pw_ap_gpu_layouts`, `pw_ap_add_gpu_buffer`, `pw_ap_commit_gpu`, `pw_ap_remove_buffer` and `PwApEventCommitCopied` for it. `tests/gl.c` clears green, then blue after a click; the test (a host that reads GPU buffers) checks every pixel of both at the viewer. On an AMD 780M a click takes 5.4 ms to reach the picture.
- **Cursors:** system cursors go as their CSS shapes, so the viewer's theme draws them. Colour cursors (`SDL_CreateColorCursor`) go as the app's own picture, converted to premultiplied BGRA. A hidden cursor goes as the `none` shape. Windows made later get the cursor shown.
- **Text input area:** while text input is on, `SDL_SetTextInputArea` gives the caret (the area's left edge plus the cursor offset, 1 pixel wide, the area's height) through `pw_ap_set_caret`, so viewers can echo typing in place and magnifiers follow it. `SDL_StopTextInput` clears it. `tests/cursor.c` and its test check the pointer shape, the caret, a half-transparent colour cursor's premultiplied pixels and hotspot, hiding, and relative mode.
- **Relative mouse mode:** `SDL_SetWindowRelativeMouseMode` locks the pointer over the focused window (`pw_ap_constrain_pointer`, the viewer's pointer lock), and the viewer's unaccelerated motion arrives as SDL's relative motion. Turning it off, or focus moving away, lets go. A mouse grab (`SDL_SetWindowMouseGrab`) confines the pointer to the window, and `SDL_SetWindowMouseRect` to a rectangle in it. Each window has one constraint, worked out from all three (relative mode first) and sent only when it changes. A keyboard grab (`SDL_SetWindowKeyboardGrab`) asks for the device's shortcuts to go to the window while it's focused (`pw_ap_inhibit_shortcuts`).
- **Scale (draft 35):** windows created with `SDL_WINDOW_HIGH_PIXEL_DENSITY` draw at the driving viewer's scale, which arrives with a configure: their pixel size and content scale follow it (SDL's `PIXEL_SIZE_CHANGED` and `DISPLAY_SCALE_CHANGED`), and commits say the scale they're drawn at. Other windows draw a pixel per logical pixel, and viewers scale them.
- **Window states (draft 34):** `SDL_SetWindowFullscreen`, `SDL_MaximizeWindow`, `SDL_RestoreWindow` and `SDL_MinimizeWindow` ask the viewer through `pw_ap_request_window_state`. The states it gives arrive with a configure as SDL's `ENTER_FULLSCREEN`/`LEAVE_FULLSCREEN` and `MAXIMIZED`/`RESTORED` events. Exclusive fullscreen modes are treated as desktop fullscreen, since a viewer never changes its display's mode for an app.
- **Clipboard:** SDL's clipboard is the session's, through libap's C ABI clipboard. A copy offers SDL's MIME types, and the host's reads are answered from SDL's data callback. A paste reads from the session, waiting up to 2 s while other events are handled. A copy elsewhere becomes `SDL_EVENT_CLIPBOARD_UPDATE` with its types. The primary selection works the same way, as text.
- **Drops:** a drag from the device over a window is taken as files (`text/uri-list`) or text. It becomes SDL's drop events: positions as it moves, then `SDL_EVENT_DROP_FILE` per `file://` path (percent-decoded) or `SDL_EVENT_DROP_TEXT`, then `SDL_EVENT_DROP_COMPLETE`. SDL has no drag source, so SDL apps don't start drags.
- **Waiting:** SDL blocks on libap (`pw_ap_next_event` with a timeout), and other threads wake it with `pw_ap_wake`, so it doesn't poll. Without this, SDL's fallback polls every millisecond, which made native clicks slower than bridged ones.

## Measured (2026-12-08, loopback, debug libap)

Click to the viewer's picture showing it, median of 10, a 160×128 window:

| Path | Click to picture |
| --- | --- |
| Native (this driver) | 1.30–1.37 ms |
| Through the Wayland bridge (system SDL) | 1.63–1.93 ms |

What the same 50 clicks cost (the test prints these each run; one run on the developer machine on 2026-12-09, not a bare-metal runner):

| Path | Click to picture, median of medians | App side CPU | App side resident | Host and viewer CPU | Bytes to the viewer |
| --- | --- | --- | --- | --- | --- |
| Native | 1.28 ms | 4.8 ms (the app) | 7.4 MB | 87 ms | 4,022 |
| Through the Wayland bridge | 2.10 ms | 57.6 ms (the bridge, its PipeWire and the app) | 134 MB | 151 ms | 4,016 |

CPU is time on CPU for every thread of the process tree, read from `schedstat`. The host and viewer column is the test process, which holds both. Bytes are the VP messages the viewer received, as encoded.

Stage 3 asks that native be equal or better on every metric, and the test holds it to that: native's latency within a tenth of bridged's, its app-side CPU and the host's within a quarter (noise), its resident memory no more, and its bytes within a twentieth. The bytes differ by a few: the same pictures, encoded alike, in commits that differ slightly in timing. Mutation-checked for latency (a 3 ms delay before each commit), app CPU (a busy loop after each) and memory (200 MB touched). The host-CPU and bytes checks are coarse: the host diffs pictures, so an app sending more doesn't send the viewer more, and the bridged path costs the host so much more that only a large regression shows.

The pictures are pixel-identical. Through the bridge, SDL ignores the first click, the one that focuses its window, unless `SDL_HINT_MOUSE_FOCUS_CLICKTHROUGH` is set. That's SDL's desktop behaviour, not the bridge's. Natively the window has keyboard focus from the start.

## Not yet

- Vulkan surfaces (a WSI layer of our own over libap's GPU buffers), and desktop OpenGL (only OpenGL ES is built).
- Animated cursors, and the window's own size requests.
- Accessibility: SDL has none of its own. Apps publish trees through AccessKit and libap.

## Upstream

This driver isn't offered to SDL. SDL asks that its contributions not be generated by AI, and this one was, so it stays in waymore's tree under SDL's zlib license. A driver written by a person could be offered upstream later.
