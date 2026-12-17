/*
  waymore's SDL video driver. Copyright the waymore authors.

  Under the zlib license, as SDL is: this software is provided 'as-is',
  without any express or implied warranty. Permission is granted to anyone
  to use it for any purpose, including commercial applications, and to
  alter and redistribute it freely, subject to: 1. the origin of this
  software must not be misrepresented; 2. altered versions must be plainly
  marked as such; 3. this notice may not be removed or altered from any
  source distribution.

  Not part of SDL, and not offered to it: SDL doesn't take generated code.
*/
#include "SDL_internal.h"

#ifdef SDL_VIDEO_DRIVER_WAYMORE

/* The waymore video driver: SDL windows as windows of a waymore session
   host, through libap's C ABI (pw_ap.h). No Wayland or X11: the host
   holds the windows and any number of viewers show them, locally or over
   a network. Software framebuffers (SDL_GetWindowSurface, the software
   renderer) go to the host in its messages; OpenGL ES windows render
   through EGL into a GBM surface on the GPU, and each swap's buffer goes
   to the host as a dmabuf it reads on the GPU (when the host reads GPU
   buffers). Input arrives as W3C key codes, pointer and wheel events in
   logical pixels.

   Chosen when SDL_VIDEO_DRIVER names "waymore", or when POST_WAYLAND_SOCKET
   is set (an app the host started) and the host answers. */

#include "../SDL_sysvideo.h"
#include "../SDL_clipboard_c.h"
#include "../../SDL_properties_c.h"
#include "../../events/SDL_clipboardevents_c.h"
#include "../../events/SDL_dropevents_c.h"
#include "../../events/SDL_events_c.h"
#include "../../events/SDL_keyboard_c.h"
#include "../../events/SDL_mouse_c.h"
#include "../../events/SDL_windowevents_c.h"

#include <pw_ap.h>

#include "SDL_waymorekeys.h"

#ifdef SDL_VIDEO_OPENGL_EGL
#include "../SDL_egl_c.h"
#include <fcntl.h>
#include <gbm.h>
#include <unistd.h>
#ifndef EGL_PLATFORM_GBM_KHR
#define EGL_PLATFORM_GBM_KHR 0x31D7
#endif
// The layouts (DRM modifiers) of the host's kept; GBM surfaces' buffers.
#define WAYMORE_MAX_LAYOUTS 64
#define WAYMORE_MAX_BOS     4
// How long a swap waits for the host to finish with a buffer, or (swap
// interval 1) for the host to say it handled the last frame.
#define WAYMORE_SWAP_WAIT_MS 1000
#define WAYMORE_FRAME_WAIT_MS 100
#endif

#include <fcntl.h>
#include <sys/mman.h>
#include <unistd.h>

/* The software framebuffer's pictures in the memory shared with the host
   (draft 38), the rectangles a picture keeps of what changed since it was
   last written (more: all of it), and the commits the host may hold at once
   (one per picture, and the oldest's released while those after it drain). */
#define WAYMORE_FB_PICTURES 3
#define WAYMORE_FB_STALE    16
#define WAYMORE_FB_QUEUE    (WAYMORE_FB_PICTURES + 1)

#define WAYMORE_DRIVER_NAME "waymore"
#define WAYMORE_SURFACE     "SDL.internal.window.surface"
// The bridge's and browsers' wheel notch, in logical pixels.
#define WAYMORE_NOTCH_PIXELS 40.0f
// How long a paste waits for the session's answer.
#define WAYMORE_PASTE_MS 2000
// The protocol's selections and drag actions.
#define WAYMORE_CLIPBOARD 0
#define WAYMORE_PRIMARY   1
#define WAYMORE_DRAG      2
#define WAYMORE_COPY      1
#define WAYMORE_TEXT      "text/plain;charset=utf-8"

struct SDL_VideoData
{
    PwApConnection *conn;
    // Wakes a wait for the host's events when another thread pushes an SDL event.
    PwApWaker *waker;
    // The last input serial delivered: commits say they reflect it.
    Uint64 input_serial;
    // Whether a window has taken focus with the launch's activation token.
    bool activated;
    // The last clipboard request number used.
    Uint32 last_request;
    // The app's primary selection (SDL_SetPrimarySelectionText), while it
    // owns it, and the session's primary selection's types, one per line.
    char *primary;
    char primary_types[256];
    // A drag over a window: the type the app would take (empty: none) and
    // the window; a drop's read waiting (its request, 0: none).
    char drag_type[64];
    Uint32 drag_window;
    Uint32 drop_request;
    // The cursor shown (NULL: hidden), once SDL has shown one; new windows
    // get it too.
    SDL_Cursor *cursor;
    bool cursor_known;
    /* Relative mouse mode is on (the focused window's pointer locked). */
    bool relative;
#ifdef SDL_VIDEO_OPENGL_EGL
    // OpenGL ES: the render node and GBM device EGL runs on, and the
    // layouts the host reads XRGB8888 buffers in.
    int drm_fd;
    struct gbm_device *gbm;
    Uint64 layouts[WAYMORE_MAX_LAYOUTS];
    int n_layouts;
#endif
};

/* What changed in a framebuffer picture since it was last written: up to
   WAYMORE_FB_STALE rectangles, or all of it (n < 0). */
typedef struct
{
    SDL_Rect rects[WAYMORE_FB_STALE];
    int n;
} WAYMORE_Stale;

/* A framebuffer commit the host hasn't released: its picture (generation
   * WAYMORE_FB_PICTURES + index; -1 once released) and the inline commits
   after it, released after it. */
typedef struct
{
    int picture;
    Uint32 more;
} WAYMORE_Owed;

/* The software framebuffer as the host sees it: a memfd of
   WAYMORE_FB_PICTURES pictures of the surface's size, shared once; each
   update is copied into a picture the host has released and committed
   whole, so the host copies nothing (and local viewers are passed it). */
typedef struct
{
    int fd;
    Uint8 *map;
    size_t picture_size;
    int w, h;
    Uint32 buffer;
    /* The buffer before, removed after the first commit from this one. */
    Uint32 retired;
    int generation;
    bool busy[WAYMORE_FB_PICTURES];
    WAYMORE_Stale stale[WAYMORE_FB_PICTURES];
    /* Bound: WAYMORE_FB_QUEUE (see above); full, an update goes inline. */
    WAYMORE_Owed owed[WAYMORE_FB_QUEUE];
    int n_owed;
    /* Inline commits owed with no whole one before them. */
    Uint32 leading;
} WAYMORE_Framebuffer;

struct SDL_WindowData
{
    Uint32 id;
    WAYMORE_Framebuffer fb;
    /* SDL grabs the mouse to the window (confined to it). */
    bool grabbed;
    /* The pointer constraint last asked for (0 none, 1 lock, 2 confine)
       and its rectangle (empty: the whole window). */
    Uint32 constraint;
    SDL_Rect constraint_rect;
    /* The states the viewer last gave the window (draft 34), and the scale
       (draft 35: buffer pixels per logical pixel; 0 until told, meaning 1). */
    bool is_fullscreen;
    bool is_maximized;
    double scale;
#ifdef SDL_VIDEO_OPENGL_EGL
    // An OpenGL ES window's surface (its size in pixels), and the buffers
    // committed that the host hasn't copied yet, oldest first.
    EGLSurface egl_surface;
    struct gbm_surface *gs;
    int gl_w, gl_h;
    struct gbm_bo *in_flight[WAYMORE_MAX_BOS];
    int n_in_flight;
    // A frame committed that the host hasn't said it handled (FrameDone).
    bool frame_pending;
#endif
};

static PwApConnection *WAYMORE_Connection(SDL_VideoDevice *_this)
{
    return _this->internal->conn;
}

/* The host released the oldest framebuffer commit (true), if one is owed. */
static bool WAYMORE_FramebufferReleased(WAYMORE_Framebuffer *fb)
{
    if (fb->leading > 0) {
        fb->leading -= 1;
        return true;
    }
    if (fb->n_owed == 0) {
        return false;
    }
    WAYMORE_Owed *front = &fb->owed[0];
    if (front->picture >= 0) {
        if (front->picture / WAYMORE_FB_PICTURES == fb->generation) {
            fb->busy[front->picture % WAYMORE_FB_PICTURES] = false;
        }
        front->picture = -1;
    } else if (front->more > 0) {
        front->more -= 1;
    }
    if (front->picture < 0 && front->more == 0) {
        SDL_memmove(fb->owed, fb->owed + 1, sizeof(fb->owed[0]) * (size_t)(fb->n_owed - 1));
        fb->n_owed -= 1;
    }
    return true;
}

/* Lets the framebuffer's memory go (the host keeps what it holds, and
   forgets the buffer once it has handled the commits before). Commits owed
   stay counted; releases of the old pictures change nothing now. */
static void WAYMORE_FramebufferFree(PwApConnection *conn, WAYMORE_Framebuffer *fb)
{
    if (fb->retired) {
        pw_ap_remove_buffer(conn, fb->retired);
        fb->retired = 0;
    }
    if (fb->buffer) {
        pw_ap_remove_buffer(conn, fb->buffer);
        fb->buffer = 0;
    }
    if (fb->map) {
        munmap(fb->map, fb->picture_size * WAYMORE_FB_PICTURES);
        fb->map = NULL;
    }
    if (fb->fd >= 0) {
        close(fb->fd);
    }
    fb->fd = -1;
    fb->w = fb->h = 0;
    fb->generation += 1;
    for (int i = 0; i < WAYMORE_FB_PICTURES; ++i) {
        fb->busy[i] = false;
        fb->stale[i].n = -1;
    }
}

/* Shares memory for `w` x `h` pictures with the host; false if it can't
   (updates then go inline). The old memory's buffer is removed once a
   picture from the new one is committed, so the host never holds a picture
   in a removed buffer (which it would have to copy). */
static bool WAYMORE_FramebufferAllocate(PwApConnection *conn, WAYMORE_Framebuffer *fb, int w, int h)
{
    const Uint32 old = fb->buffer;
    fb->buffer = 0;
    WAYMORE_FramebufferFree(conn, fb);
    fb->retired = old;
    const size_t size = (size_t)w * (size_t)h * 4;
    const int fd = memfd_create("waymore-framebuffer", MFD_CLOEXEC | MFD_ALLOW_SEALING);
    if (fd < 0) {
        return false;
    }
    void *map = MAP_FAILED;
    if (ftruncate(fd, (off_t)(size * WAYMORE_FB_PICTURES)) == 0 && fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_SEAL) == 0) {
        map = mmap(NULL, size * WAYMORE_FB_PICTURES, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    }
    const Uint32 buffer = map == MAP_FAILED ? 0 : pw_ap_add_buffer(conn, fd);
    if (buffer == 0) {
        if (map != MAP_FAILED) {
            munmap(map, size * WAYMORE_FB_PICTURES);
        }
        close(fd);
        return false;
    }
    fb->fd = fd;
    fb->map = (Uint8 *)map;
    fb->picture_size = size;
    fb->w = w;
    fb->h = h;
    fb->buffer = buffer;
    return true;
}

/* Adds what changed to a picture's record of it. */
static void WAYMORE_Stale_Add(WAYMORE_Stale *stale, const PwApRect *damage, size_t n)
{
    if (stale->n < 0) {
        return;
    }
    if (n == 0 || stale->n + (int)n > WAYMORE_FB_STALE) {
        stale->n = -1;
        return;
    }
    for (size_t i = 0; i < n; ++i) {
        stale->rects[stale->n++] = (SDL_Rect){ (int)damage[i].x, (int)damage[i].y, (int)damage[i].width, (int)damage[i].height };
    }
}

/* Commits the surface's pixels from a released picture (true), copying into
   it what changed since it was last written; false if none is free. */
static bool WAYMORE_FramebufferCommit(SDL_VideoDevice *_this, SDL_Window *window, SDL_Surface *surface, double scale,
                                      const PwApRect *damage, size_t n)
{
    WAYMORE_Framebuffer *fb = &window->internal->fb;
    PwApConnection *conn = WAYMORE_Connection(_this);
    if ((fb->w != surface->w || fb->h != surface->h) && !WAYMORE_FramebufferAllocate(conn, fb, surface->w, surface->h)) {
        return false;
    }
    for (int i = 0; i < WAYMORE_FB_PICTURES; ++i) {
        WAYMORE_Stale_Add(&fb->stale[i], damage, n);
    }
    int free_picture = -1;
    for (int i = 0; i < WAYMORE_FB_PICTURES && free_picture < 0; ++i) {
        if (!fb->busy[i]) {
            free_picture = i;
        }
    }
    if (free_picture < 0 || fb->n_owed == WAYMORE_FB_QUEUE) {
        return false;
    }
    Uint8 *picture = fb->map + fb->picture_size * (size_t)free_picture;
    const size_t stride = (size_t)surface->w * 4;
    WAYMORE_Stale *stale = &fb->stale[free_picture];
    if (stale->n < 0) {
        SDL_memcpy(picture, surface->pixels, fb->picture_size);
    } else {
        for (int i = 0; i < stale->n; ++i) {
            const SDL_Rect r = stale->rects[i];
            for (int y = r.y; y < r.y + r.h; ++y) {
                const size_t at = (size_t)y * stride + (size_t)r.x * 4;
                SDL_memcpy(picture + at, (const Uint8 *)surface->pixels + at, (size_t)r.w * 4);
            }
        }
    }
    stale->n = 0;
    if (pw_ap_commit_buffer(conn, window->internal->id, fb->buffer, fb->picture_size * (size_t)free_picture, (Uint32)stride,
                            (Uint32)surface->w, (Uint32)surface->h, scale, n ? damage : NULL, n, _this->internal->input_serial) != 0) {
        return SDL_SetError("waymore: commit failed: %s", pw_ap_last_error());
    }
    fb->busy[free_picture] = true;
    fb->owed[fb->n_owed++] = (WAYMORE_Owed){ fb->generation * WAYMORE_FB_PICTURES + free_picture, 0 };
    if (fb->retired) {
        pw_ap_remove_buffer(conn, fb->retired);
        fb->retired = 0;
    }
    return true;
}

static SDL_Window *WAYMORE_FindWindow(SDL_VideoDevice *_this, Uint32 id)
{
    for (SDL_Window *window = _this->windows; window; window = window->next) {
        if (window->internal && window->internal->id == id) {
            return window;
        }
    }
    return NULL;
}

static SDL_Scancode WAYMORE_Scancode(const char *code)
{
    for (size_t i = 0; i < SDL_arraysize(WAYMORE_keys); ++i) {
        if (SDL_strcmp(WAYMORE_keys[i].code, code) == 0) {
            return WAYMORE_keys[i].scancode;
        }
    }
    return SDL_SCANCODE_UNKNOWN;
}

static Uint8 WAYMORE_Button(Uint32 button)
{
    // W3C MouseEvent.button: 0 primary, 1 middle, 2 secondary, 3 back, 4 forward.
    switch (button) {
    case 0:
        return SDL_BUTTON_LEFT;
    case 1:
        return SDL_BUTTON_MIDDLE;
    case 2:
        return SDL_BUTTON_RIGHT;
    case 3:
        return SDL_BUTTON_X1;
    case 4:
        return SDL_BUTTON_X2;
    default:
        return 0;
    }
}

static void WAYMORE_HandleInput(SDL_VideoDevice *_this, SDL_Window *window, const PwApEvent *e)
{
    const Uint64 now = 0; // SDL stamps events itself
    if (e->serial > _this->internal->input_serial) {
        _this->internal->input_serial = e->serial;
    }
    switch (e->input) {
    case PwApInputPointerMotion:
        if (SDL_GetMouseFocus() != window) {
            SDL_SetMouseFocus(window);
        }
        SDL_SendMouseMotion(now, window, SDL_DEFAULT_MOUSE_ID, false, (float)e->x, (float)e->y);
        break;
    case PwApInputPointerRelative:
        SDL_SendMouseMotion(now, window, SDL_DEFAULT_MOUSE_ID, true, (float)e->x, (float)e->y);
        break;
    case PwApInputPointerLeave:
        if (SDL_GetMouseFocus() == window) {
            SDL_SetMouseFocus(NULL);
        }
        break;
    case PwApInputPointerButton: {
        const Uint8 button = WAYMORE_Button(e->button);
        if (button) {
            SDL_SendMouseButton(now, window, SDL_DEFAULT_MOUSE_ID, button, e->pressed);
        }
        break;
    }
    case PwApInputScroll:
        // Positive y scrolls down in waymore; SDL's positive y is away from the user.
        SDL_SendMouseWheel(now, window, SDL_DEFAULT_MOUSE_ID, (float)e->x / WAYMORE_NOTCH_PIXELS,
                           (float)-e->y / WAYMORE_NOTCH_PIXELS, SDL_MOUSEWHEEL_NORMAL);
        break;
    case PwApInputKey: {
        if (SDL_GetKeyboardFocus() != window) {
            SDL_SetKeyboardFocus(window);
        }
        const SDL_Scancode scancode = WAYMORE_Scancode(e->code);
        if (scancode != SDL_SCANCODE_UNKNOWN) {
            SDL_SendKeyboardKey(now, SDL_DEFAULT_KEYBOARD_ID, (int)scancode, scancode, e->pressed);
        }
        break;
    }
    case PwApInputText:
        if (SDL_GetKeyboardFocus() != window) {
            SDL_SetKeyboardFocus(window);
        }
        SDL_SendKeyboardText(e->text);
        break;
    case PwApInputKeyboardFocus:
        // The desktop focused the viewer's window, or something else (draft 37).
        if (e->pressed) {
            if (SDL_GetKeyboardFocus() != window) {
                SDL_SetKeyboardFocus(window);
            }
        } else if (SDL_GetKeyboardFocus() == window) {
            SDL_SetKeyboardFocus(NULL);
        }
        break;
    default:
        break;
    }
}

static Uint32 WAYMORE_NextRequest(SDL_VideoDevice *_this)
{
    if (++_this->internal->last_request == 0) {
        ++_this->internal->last_request;
    }
    return _this->internal->last_request;
}

// Whether `types` (one per line) has `mime`.
static bool WAYMORE_HasType(const char *types, const char *mime)
{
    const size_t n = SDL_strlen(mime);
    for (const char *line = types; *line;) {
        const char *end = SDL_strchr(line, '\n');
        const size_t len = end ? (size_t)(end - line) : SDL_strlen(line);
        if (len == n && SDL_strncmp(line, mime, n) == 0) {
            return true;
        }
        if (!end) {
            break;
        }
        line = end + 1;
    }
    return false;
}

static void WAYMORE_Dispatch(SDL_VideoDevice *_this, const PwApEvent *ev);
static void WAYMORE_ConfigureStates(SDL_Window *window, bool fullscreen, bool maximized);

// Reads type `mime` of `selection` from the session: waits for the answer
// (other events are handled meanwhile). NUL-terminated; NULL if none.
static void *WAYMORE_Read(SDL_VideoDevice *_this, Uint32 selection, const char *mime, size_t *size)
{
    PwApConnection *conn = _this->internal->conn;
    const Uint32 request = WAYMORE_NextRequest(_this);
    if (pw_ap_clipboard_read(conn, request, selection, mime) != 0) {
        return NULL;
    }
    const Uint64 deadline = SDL_GetTicks() + WAYMORE_PASTE_MS;
    while (SDL_GetTicks() < deadline) {
        PwApEvent e = { .size = sizeof e };
        const int got = pw_ap_next_event(conn, &e, 50);
        if (got < 0) {
            SDL_SendQuit();
            return NULL;
        }
        if (got == 0) {
            continue;
        }
        if (e.kind == PwApEventClipboardContents && e.serial == request) {
            if (!e.granted) {
                return NULL;
            }
            // Zeros after the data: text comes out terminated.
            char *data = (char *)SDL_calloc(1, (size_t)e.width + sizeof(Uint32));
            if (!data) {
                return NULL;
            }
            const intptr_t n = pw_ap_clipboard_contents(conn, request, (uint8_t *)data, e.width);
            if (n < 0) {
                SDL_free(data);
                return NULL;
            }
            if (size) {
                *size = (size_t)SDL_min((size_t)n, (size_t)e.width);
            }
            return data;
        }
        WAYMORE_Dispatch(_this, &e);
    }
    return NULL;
}

// The app copied (SDL_SetClipboardData): its types offered to the session.
static bool WAYMORE_SetClipboardData(SDL_VideoDevice *_this)
{
    char types[4096] = "";
    for (size_t i = 0; i < _this->num_clipboard_mime_types; ++i) {
        if (i) {
            SDL_strlcat(types, "\n", sizeof(types));
        }
        SDL_strlcat(types, _this->clipboard_mime_types[i], sizeof(types));
    }
    if (_this->num_clipboard_mime_types == 0) {
        return true;
    }
    if (pw_ap_clipboard_offer(_this->internal->conn, WAYMORE_CLIPBOARD, types, false) != 0) {
        return SDL_SetError("waymore: couldn't copy: %s", pw_ap_last_error());
    }
    return true;
}

static void *WAYMORE_GetClipboardData(SDL_VideoDevice *_this, const char *mime_type, size_t *size)
{
    // The app's own copy; else the session's, if it has the type.
    if (_this->clipboard_callback) {
        return SDL_GetInternalClipboardData(_this, mime_type, size);
    }
    if (!SDL_HasInternalClipboardData(_this, mime_type)) {
        return NULL;
    }
    return WAYMORE_Read(_this, WAYMORE_CLIPBOARD, mime_type, size);
}

// The app's or session's types (SDL keeps the session's after an update).
static bool WAYMORE_HasClipboardData(SDL_VideoDevice *_this, const char *mime_type)
{
    return SDL_HasInternalClipboardData(_this, mime_type);
}

static bool WAYMORE_SetPrimarySelectionText(SDL_VideoDevice *_this, const char *text)
{
    SDL_free(_this->internal->primary);
    _this->internal->primary = SDL_strdup(text);
    if (pw_ap_clipboard_offer(_this->internal->conn, WAYMORE_PRIMARY, WAYMORE_TEXT "\ntext/plain", false) != 0) {
        return SDL_SetError("waymore: couldn't set the primary selection: %s", pw_ap_last_error());
    }
    return true;
}

static char *WAYMORE_GetPrimarySelectionText(SDL_VideoDevice *_this)
{
    if (_this->internal->primary) {
        return SDL_strdup(_this->internal->primary);
    }
    if (WAYMORE_HasType(_this->internal->primary_types, WAYMORE_TEXT)) {
        char *text = (char *)WAYMORE_Read(_this, WAYMORE_PRIMARY, WAYMORE_TEXT, NULL);
        if (text) {
            return text;
        }
    }
    return SDL_strdup("");
}

static bool WAYMORE_HasPrimarySelectionText(SDL_VideoDevice *_this)
{
    if (_this->internal->primary) {
        return _this->internal->primary[0] != '\0';
    }
    return WAYMORE_HasType(_this->internal->primary_types, WAYMORE_TEXT);
}

// The session's selection changed: SDL hears of its types.
static void WAYMORE_Offered(SDL_VideoDevice *_this, Uint32 selection, const char *types)
{
    if (selection == WAYMORE_PRIMARY) {
        SDL_free(_this->internal->primary);
        _this->internal->primary = NULL;
        SDL_strlcpy(_this->internal->primary_types, types, sizeof(_this->internal->primary_types));
        return;
    }
    if (selection != WAYMORE_CLIPBOARD) {
        return;
    }
    // One allocation: the pointers, then the strings (as SDL's Wayland driver does).
    size_t n = 0;
    for (const char *c = types; *c; ++c) {
        n += (*c == '\n');
    }
    n += *types ? 1 : 0;
    const size_t length = SDL_strlen(types);
    char **mime_types = (char **)SDL_AllocateTemporaryMemory((n + 1) * sizeof(char *) + length + 1);
    if (!mime_types) {
        return;
    }
    char *strings = (char *)(mime_types + n + 1);
    SDL_memcpy(strings, types, length + 1);
    size_t i = 0;
    for (char *line = strings; i < n; ++i) {
        mime_types[i] = line;
        char *end = SDL_strchr(line, '\n');
        if (end) {
            *end = '\0';
            line = end + 1;
        }
    }
    mime_types[n] = NULL;
    SDL_SendClipboardUpdate(false, mime_types, n);
}

// The host wants a type of the app's copy (or primary selection).
static void WAYMORE_Answer(SDL_VideoDevice *_this, Uint32 request, Uint32 selection, const char *mime)
{
    PwApConnection *conn = _this->internal->conn;
    if (selection == WAYMORE_PRIMARY) {
        const char *text = _this->internal->primary;
        pw_ap_clipboard_data(conn, request, (const uint8_t *)text, text ? SDL_strlen(text) : 0);
        return;
    }
    size_t size = 0;
    void *data = selection == WAYMORE_CLIPBOARD ? SDL_GetInternalClipboardData(_this, mime, &size) : NULL;
    pw_ap_clipboard_data(conn, request, (const uint8_t *)data, size);
    SDL_free(data);
}

// A drag over a window: SDL takes files (text/uri-list) and text.
static void WAYMORE_DragOver(SDL_VideoDevice *_this, SDL_Window *window, const PwApEvent *e, bool entered)
{
    SDL_VideoData *d = _this->internal;
    if (entered) {
        static const char *const wanted[] = { "text/uri-list", WAYMORE_TEXT, "text/plain" };
        d->drag_type[0] = '\0';
        d->drag_window = e->window;
        for (size_t i = 0; i < SDL_arraysize(wanted) && !d->drag_type[0]; ++i) {
            if (WAYMORE_HasType(e->text, wanted[i])) {
                SDL_strlcpy(d->drag_type, wanted[i], sizeof(d->drag_type));
            }
        }
    }
    if (d->drag_window != e->window) {
        return;
    }
    const bool taken = d->drag_type[0] != '\0';
    pw_ap_drag_feedback(d->conn, e->window, taken ? d->drag_type : NULL, WAYMORE_COPY);
    if (taken && window) {
        SDL_SendDropPosition(window, (float)e->x, (float)e->y);
    }
}

// A text/uri-list's files as SDL drops: file:// URIs, percent-decoded.
static void WAYMORE_DropFiles(SDL_Window *window, char *list)
{
    char *rest = NULL;
    for (char *line = SDL_strtok_r(list, "\r\n", &rest); line; line = SDL_strtok_r(NULL, "\r\n", &rest)) {
        if (*line == '#' || SDL_strncmp(line, "file://", 7) != 0) {
            continue;
        }
        char *path = SDL_strchr(line + 7, '/'); // past any host
        if (!path) {
            continue;
        }
        char *out = path;
        for (const char *in = path; *in; ++in) {
            if (in[0] == '%' && SDL_isxdigit(in[1]) && SDL_isxdigit(in[2])) {
                const char hex[3] = { in[1], in[2], '\0' };
                *out++ = (char)SDL_strtol(hex, NULL, 16);
                in += 2;
            } else {
                *out++ = *in;
            }
        }
        *out = '\0';
        SDL_SendDropFile(window, NULL, path);
    }
}

// The drop's data came: SDL's drop events, and the drop is done.
static void WAYMORE_Dropped(SDL_VideoDevice *_this, const PwApEvent *e)
{
    SDL_VideoData *d = _this->internal;
    const Uint32 window_id = d->drag_window;
    d->drop_request = 0;
    SDL_Window *window = WAYMORE_FindWindow(_this, window_id);
    char *data = e->granted ? (char *)SDL_calloc(1, (size_t)e->width + 1) : NULL;
    const bool read = data && pw_ap_clipboard_contents(d->conn, (Uint32)e->serial, (uint8_t *)data, e->width) >= 0;
    if (read && window) {
        if (SDL_strcmp(d->drag_type, "text/uri-list") == 0) {
            WAYMORE_DropFiles(window, data);
        } else {
            SDL_SendDropText(window, data);
        }
        SDL_SendDropComplete(window);
    }
    SDL_free(data);
    pw_ap_finish_drop(d->conn, window_id, read && window ? WAYMORE_COPY : 0);
    d->drag_type[0] = '\0';
}

static void WAYMORE_Dispatch(SDL_VideoDevice *_this, const PwApEvent *ev)
{
    const PwApEvent e = *ev;
    SDL_Window *window = WAYMORE_FindWindow(_this, e.window);
    {
        switch (e.kind) {
        case PwApEventConfigure:
            if (window && window->internal) {
                WAYMORE_ConfigureStates(window, (e.button & PW_AP_STATE_FULLSCREEN) != 0, (e.button & PW_AP_STATE_MAXIMIZED) != 0);
            }
            // The scale first (draft 35), so the new size's pixels follow it.
            if (window && window->internal && e.scale > 0.0) {
                window->internal->scale = e.scale;
            }
            // 0 x 0: the app's choice; keep the size it has.
            if (window && e.width > 0 && e.height > 0) {
                SDL_SendWindowEvent(window, SDL_EVENT_WINDOW_RESIZED, (int)e.width, (int)e.height);
            }
            // A new scale at the same size: SDL hears of the pixels anyway.
            if (window) {
                SDL_CheckWindowPixelSizeChanged(window);
            }
            break;
        case PwApEventInput:
            if (window) {
                WAYMORE_HandleInput(_this, window, ev);
            }
            break;
        case PwApEventCloseRequested:
            if (window) {
                SDL_SendWindowEvent(window, SDL_EVENT_WINDOW_CLOSE_REQUESTED, 0, 0);
            }
            break;
        case PwApEventDisconnected:
            SDL_SendQuit();
            break;
#ifdef SDL_VIDEO_OPENGL_EGL
        case PwApEventFrameDone:
            if (window && window->internal) {
                window->internal->frame_pending = false;
            }
            break;
        case PwApEventCommitCopied:
            if (window && window->internal && WAYMORE_FramebufferReleased(&window->internal->fb)) {
                break;
            }
            // The host has the oldest GPU buffer's pixels: GBM may reuse it.
            if (window && window->internal && window->internal->n_in_flight > 0) {
                SDL_WindowData *w = window->internal;
                gbm_surface_release_buffer(w->gs, w->in_flight[0]);
                SDL_memmove(w->in_flight, w->in_flight + 1, sizeof(w->in_flight[0]) * (size_t)(w->n_in_flight - 1));
                w->n_in_flight -= 1;
            }
            break;
#endif
        case PwApEventClipboardOffered:
            WAYMORE_Offered(_this, e.button, e.text);
            break;
        case PwApEventClipboardRequest:
            WAYMORE_Answer(_this, (Uint32)e.serial, e.button, e.text);
            break;
        case PwApEventClipboardContents:
            if (e.serial == _this->internal->drop_request && e.serial != 0) {
                WAYMORE_Dropped(_this, ev);
            }
            break;
        case PwApEventDragEntered:
            WAYMORE_DragOver(_this, window, ev, true);
            break;
        case PwApEventDragMotion:
            WAYMORE_DragOver(_this, window, ev, false);
            break;
        case PwApEventDragLeft:
            if (window && e.window == _this->internal->drag_window && _this->internal->drag_type[0]) {
                SDL_SendDropComplete(window);
            }
            _this->internal->drag_type[0] = '\0';
            break;
        case PwApEventDropped: {
            SDL_VideoData *d = _this->internal;
            if (e.window == d->drag_window && d->drag_type[0]) {
                d->drop_request = WAYMORE_NextRequest(_this);
                if (pw_ap_clipboard_read(d->conn, d->drop_request, WAYMORE_DRAG, d->drag_type) != 0) {
                    d->drop_request = 0;
                    pw_ap_finish_drop(d->conn, e.window, 0);
                }
            } else {
                pw_ap_finish_drop(d->conn, e.window, 0);
            }
            break;
        }
        default:
            break;
        }
    }
}

static void WAYMORE_PumpEvents(SDL_VideoDevice *_this)
{
    PwApEvent e = { .size = sizeof e };
    for (;;) {
        const int got = pw_ap_next_event(WAYMORE_Connection(_this), &e, 0);
        if (got < 0) {
            SDL_SendQuit();
            return;
        }
        if (got == 0) {
            return;
        }
        WAYMORE_Dispatch(_this, &e);
    }
}

// Blocks for the host's next event (no polling): 1 if it came or the wait
// was woken, 0 once the timeout has passed.
static int WAYMORE_WaitEventTimeout(SDL_VideoDevice *_this, Sint64 timeoutNS)
{
    const Uint64 start = SDL_GetTicksNS();
    const int ms = timeoutNS < 0 ? -1 : (int)SDL_min((timeoutNS + 999999) / 1000000, SDL_MAX_SINT32);
    PwApEvent e = { .size = sizeof e };
    const int got = pw_ap_next_event(WAYMORE_Connection(_this), &e, ms);
    if (got < 0) {
        SDL_SendQuit();
        return 1;
    }
    if (got > 0) {
        WAYMORE_Dispatch(_this, &e);
        return 1;
    }
    // Woken (another thread's event), or the time is up.
    return (timeoutNS < 0 || (Sint64)(SDL_GetTicksNS() - start) < timeoutNS) ? 1 : 0;
}

static void WAYMORE_SendWakeupEvent(SDL_VideoDevice *_this, SDL_Window *window)
{
    pw_ap_wake(_this->internal->waker);
}

// A cursor: a CSS shape from the viewer's theme, or the app's own picture
// (premultiplied BGRA).
struct SDL_CursorData
{
    Uint32 shape;
    int w, h, hot_x, hot_y;
    Uint8 *pixels;
};

// The schema's CursorShape numbers (CSS names).
#define WAYMORE_CURSOR_DEFAULT 0
#define WAYMORE_CURSOR_NONE    1

static void WAYMORE_ApplyCursor(SDL_VideoDevice *_this, SDL_Window *window, SDL_Cursor *cursor)
{
    if (!window->internal) {
        return;
    }
    PwApConnection *conn = WAYMORE_Connection(_this);
    const Uint32 id = window->internal->id;
    const SDL_CursorData *c = cursor ? cursor->internal : NULL;
    if (!c) {
        pw_ap_set_cursor_shape(conn, id, WAYMORE_CURSOR_NONE);
    } else if (c->pixels) {
        pw_ap_set_cursor_image(conn, id, (Uint32)c->w, (Uint32)c->h, 1.0, (Uint32)c->hot_x, (Uint32)c->hot_y, c->pixels);
    } else {
        pw_ap_set_cursor_shape(conn, id, c->shape);
    }
}

static SDL_Cursor *WAYMORE_CreateSystemCursor(SDL_SystemCursor id)
{
    static const Uint32 shapes[SDL_SYSTEM_CURSOR_COUNT] = {
        [SDL_SYSTEM_CURSOR_DEFAULT] = 0, [SDL_SYSTEM_CURSOR_TEXT] = 9, [SDL_SYSTEM_CURSOR_WAIT] = 6,
        [SDL_SYSTEM_CURSOR_CROSSHAIR] = 8, [SDL_SYSTEM_CURSOR_PROGRESS] = 5, [SDL_SYSTEM_CURSOR_NWSE_RESIZE] = 29,
        [SDL_SYSTEM_CURSOR_NESW_RESIZE] = 28, [SDL_SYSTEM_CURSOR_EW_RESIZE] = 26, [SDL_SYSTEM_CURSOR_NS_RESIZE] = 27,
        [SDL_SYSTEM_CURSOR_MOVE] = 13, [SDL_SYSTEM_CURSOR_NOT_ALLOWED] = 15, [SDL_SYSTEM_CURSOR_POINTER] = 4,
        [SDL_SYSTEM_CURSOR_NW_RESIZE] = 21, [SDL_SYSTEM_CURSOR_N_RESIZE] = 19, [SDL_SYSTEM_CURSOR_NE_RESIZE] = 20,
        [SDL_SYSTEM_CURSOR_E_RESIZE] = 18, [SDL_SYSTEM_CURSOR_SE_RESIZE] = 23, [SDL_SYSTEM_CURSOR_S_RESIZE] = 22,
        [SDL_SYSTEM_CURSOR_SW_RESIZE] = 24, [SDL_SYSTEM_CURSOR_W_RESIZE] = 25,
    };
    SDL_Cursor *cursor = (SDL_Cursor *)SDL_calloc(1, sizeof(*cursor));
    SDL_CursorData *c = (SDL_CursorData *)SDL_calloc(1, sizeof(*c));
    if (!cursor || !c) {
        SDL_free(cursor);
        SDL_free(c);
        return NULL;
    }
    c->shape = (id >= 0 && id < SDL_SYSTEM_CURSOR_COUNT) ? shapes[id] : WAYMORE_CURSOR_DEFAULT;
    cursor->internal = c;
    return cursor;
}

// The app's picture, premultiplied BGRA rows packed (the protocol takes 1 to
// 256 pixels a side; libap refuses others, and the default shape shows).
static SDL_Cursor *WAYMORE_CreateCursor(SDL_Surface *surface, int hot_x, int hot_y)
{
    SDL_Surface *bgra = SDL_ConvertSurface(surface, SDL_PIXELFORMAT_ARGB8888);
    if (!bgra) {
        return NULL;
    }
    SDL_PremultiplySurfaceAlpha(bgra, false);
    SDL_Cursor *cursor = (SDL_Cursor *)SDL_calloc(1, sizeof(*cursor));
    SDL_CursorData *c = (SDL_CursorData *)SDL_calloc(1, sizeof(*c));
    Uint8 *pixels = (Uint8 *)SDL_malloc((size_t)bgra->w * (size_t)bgra->h * 4);
    if (!cursor || !c || !pixels) {
        SDL_free(cursor);
        SDL_free(c);
        SDL_free(pixels);
        SDL_DestroySurface(bgra);
        return NULL;
    }
    for (int y = 0; y < bgra->h; ++y) {
        SDL_memcpy(pixels + (size_t)y * (size_t)bgra->w * 4, (const Uint8 *)bgra->pixels + (size_t)y * (size_t)bgra->pitch, (size_t)bgra->w * 4);
    }
    *c = (SDL_CursorData){ WAYMORE_CURSOR_DEFAULT, bgra->w, bgra->h, hot_x, hot_y, pixels };
    cursor->internal = c;
    SDL_DestroySurface(bgra);
    return cursor;
}

static bool WAYMORE_ShowCursor(SDL_Cursor *cursor)
{
    SDL_VideoDevice *_this = SDL_GetVideoDevice();
    if (!_this || !_this->internal) {
        return true;
    }
    _this->internal->cursor = cursor;
    _this->internal->cursor_known = true;
    for (SDL_Window *w = _this->windows; w; w = w->next) {
        WAYMORE_ApplyCursor(_this, w, cursor);
    }
    return true;
}

/* A window's one pointer constraint, from everything that asks for one:
   relative mode locks the focused window's pointer; otherwise a grab, or a
   mouse rectangle, confines it (to the rectangle if there is one). Sent
   only when it changes. */
static bool WAYMORE_UpdateConstraint(SDL_VideoDevice *_this, SDL_Window *window)
{
    SDL_WindowData *w = window->internal;
    if (!w) {
        return true;
    }
    Uint32 kind = 0;
    SDL_Rect rect = { 0, 0, 0, 0 };
    if (_this->internal->relative && window == SDL_GetKeyboardFocus()) {
        kind = 1;
    } else if (!SDL_RectEmpty(&window->mouse_rect)) {
        kind = 2;
        rect = window->mouse_rect;
    } else if (w->grabbed) {
        kind = 2;
    }
    if (kind == w->constraint && SDL_RectsEqual(&rect, &w->constraint_rect)) {
        return true;
    }
    if (pw_ap_constrain_pointer(WAYMORE_Connection(_this), w->id, kind, rect.x, rect.y, rect.w, rect.h) != 0) {
        return SDL_SetError("waymore: %s", pw_ap_last_error());
    }
    w->constraint = kind;
    w->constraint_rect = rect;
    return true;
}

/* Relative mode: the pointer over the focused window locked in place, its
   unaccelerated motion coming as relative input. */
static bool WAYMORE_SetRelativeMouseMode(bool enabled)
{
    SDL_VideoDevice *_this = SDL_GetVideoDevice();
    if (!_this || !_this->internal) {
        return SDL_SetError("waymore: no video device");
    }
    if (enabled && !SDL_GetKeyboardFocus()) {
        return SDL_SetError("waymore: relative mode needs a focused window");
    }
    _this->internal->relative = enabled;
    bool ok = true;
    for (SDL_Window *w = _this->windows; w; w = w->next) {
        ok = WAYMORE_UpdateConstraint(_this, w) && ok;
    }
    return ok;
}

static bool WAYMORE_SetWindowMouseGrab(SDL_VideoDevice *_this, SDL_Window *window, bool grabbed)
{
    if (window->internal) {
        window->internal->grabbed = grabbed;
    }
    return WAYMORE_UpdateConstraint(_this, window);
}

/* Window states (draft 34): asked of the viewer, which decides; what it
   gives comes with a configure. SDL's exclusive fullscreen modes are treated
   as desktop fullscreen: a viewer never changes its display's mode for an
   app. */
static SDL_FullscreenResult WAYMORE_SetWindowFullscreen(SDL_VideoDevice *_this, SDL_Window *window, SDL_VideoDisplay *display,
                                                        SDL_FullscreenOp op)
{
    (void)display;
    SDL_WindowData *w = window->internal;
    if (!w) {
        return SDL_FULLSCREEN_FAILED;
    }
    bool want = op != SDL_FULLSCREEN_OP_LEAVE;
    if (want == w->is_fullscreen) {
        return SDL_FULLSCREEN_SUCCEEDED;
    }
    if (op == SDL_FULLSCREEN_OP_UPDATE) {
        return SDL_FULLSCREEN_PENDING;
    }
    if (pw_ap_request_window_state(WAYMORE_Connection(_this), w->id, 1, want) != 0) {
        SDL_SetError("waymore: %s", pw_ap_last_error());
        return SDL_FULLSCREEN_FAILED;
    }
    return SDL_FULLSCREEN_PENDING;
}

static void WAYMORE_MaximizeWindow(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->internal) {
        pw_ap_request_window_state(WAYMORE_Connection(_this), window->internal->id, 2, true);
    }
}

static void WAYMORE_RestoreWindow(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->internal && window->internal->is_maximized) {
        pw_ap_request_window_state(WAYMORE_Connection(_this), window->internal->id, 2, false);
    }
}

static void WAYMORE_MinimizeWindow(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->internal) {
        pw_ap_request_window_state(WAYMORE_Connection(_this), window->internal->id, 3, true);
    }
}

/* The states a configure gives, as SDL's window events. */
static void WAYMORE_ConfigureStates(SDL_Window *window, bool fullscreen, bool maximized)
{
    SDL_WindowData *w = window->internal;
    if (fullscreen != w->is_fullscreen) {
        w->is_fullscreen = fullscreen;
        if (fullscreen) {
            SDL_copyp(&window->current_fullscreen_mode, &window->requested_fullscreen_mode);
            SDL_SendWindowEvent(window, SDL_EVENT_WINDOW_ENTER_FULLSCREEN, 0, 0);
            SDL_UpdateFullscreenMode(window, SDL_FULLSCREEN_OP_ENTER, false);
        } else {
            SDL_SendWindowEvent(window, SDL_EVENT_WINDOW_LEAVE_FULLSCREEN, 0, 0);
            SDL_UpdateFullscreenMode(window, SDL_FULLSCREEN_OP_LEAVE, false);
        }
    }
    if (maximized != w->is_maximized) {
        w->is_maximized = maximized;
        SDL_SendWindowEvent(window, (maximized && !fullscreen) ? SDL_EVENT_WINDOW_MAXIMIZED : SDL_EVENT_WINDOW_RESTORED, 0, 0);
    }
}

/* A keyboard grab: the device's shortcuts go to the window while focused. */
static bool WAYMORE_SetWindowKeyboardGrab(SDL_VideoDevice *_this, SDL_Window *window, bool grabbed)
{
    if (!window->internal) {
        return true;
    }
    if (pw_ap_inhibit_shortcuts(WAYMORE_Connection(_this), window->internal->id, grabbed) != 0) {
        return SDL_SetError("waymore: %s", pw_ap_last_error());
    }
    return true;
}

static bool WAYMORE_SetWindowMouseRect(SDL_VideoDevice *_this, SDL_Window *window)
{
    return WAYMORE_UpdateConstraint(_this, window);
}

static void WAYMORE_FreeCursor(SDL_Cursor *cursor)
{
    SDL_VideoDevice *_this = SDL_GetVideoDevice();
    if (_this && _this->internal && _this->internal->cursor == cursor) {
        _this->internal->cursor = NULL;
        _this->internal->cursor_known = false;
    }
    if (cursor->internal) {
        SDL_free(cursor->internal->pixels);
        SDL_free(cursor->internal);
    }
    SDL_free(cursor);
}

// Where typing goes (the app's text input area, in window coordinates):
// viewers draw typed characters there at once and magnifiers follow it.
static void WAYMORE_SendTextInputArea(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (!window->internal) {
        return;
    }
    const SDL_Rect *r = &window->text_input_rect;
    if (r->h <= 0) {
        return; // no area given yet
    }
    const double x = (double)r->x + (double)window->text_input_cursor;
    pw_ap_set_caret(WAYMORE_Connection(_this), window->internal->id, x, (double)r->y, 1.0, (double)r->h, _this->internal->input_serial);
}

static bool WAYMORE_UpdateTextInputArea(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->text_input_active) {
        WAYMORE_SendTextInputArea(_this, window);
    }
    return true;
}

// (SDL marks the window's text input active after this returns.)
static bool WAYMORE_StartTextInput(SDL_VideoDevice *_this, SDL_Window *window, SDL_PropertiesID props)
{
    (void)props;
    WAYMORE_SendTextInputArea(_this, window);
    return true;
}

static bool WAYMORE_StopTextInput(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->internal) {
        pw_ap_set_caret(WAYMORE_Connection(_this), window->internal->id, 0, 0, 0, 0, _this->internal->input_serial);
    }
    return true;
}

#ifdef SDL_VIDEO_OPENGL_EGL

// Waits up to `ms` for one of the host's events and handles it. False if
// none came (or the host went away).
static bool WAYMORE_WaitOne(SDL_VideoDevice *_this, int ms)
{
    PwApEvent e = { .size = sizeof e };
    const int got = pw_ap_next_event(WAYMORE_Connection(_this), &e, ms);
    if (got < 0) {
        SDL_SendQuit();
        return false;
    }
    if (got == 1) {
        WAYMORE_Dispatch(_this, &e);
    }
    return got == 1;
}

// Opens the first render node that opens, and a GBM device on it.
static bool WAYMORE_GL_OpenDevice(SDL_VideoData *d)
{
    const char *named = SDL_getenv("WAYMORE_RENDER_NODE");
    for (int i = 0; i < 8 && !d->gbm; ++i) {
        char path[32];
        SDL_snprintf(path, sizeof(path), "/dev/dri/renderD%d", 128 + i);
        d->drm_fd = open(named ? named : path, O_RDWR | O_CLOEXEC);
        if (d->drm_fd >= 0) {
            d->gbm = gbm_create_device(d->drm_fd);
            if (!d->gbm) {
                close(d->drm_fd);
                d->drm_fd = -1;
            }
        }
        if (named) {
            break;
        }
    }
    return d->gbm != NULL;
}

static bool WAYMORE_GLES_LoadLibrary(SDL_VideoDevice *_this, const char *path)
{
    SDL_VideoData *d = _this->internal;
    const int n = pw_ap_gpu_layouts(d->conn, 0, d->layouts, WAYMORE_MAX_LAYOUTS);
    if (n <= 0) {
        return SDL_SetError("waymore: the host reads no GPU buffers, so no OpenGL");
    }
    d->n_layouts = SDL_min(n, WAYMORE_MAX_LAYOUTS);
    if (!d->gbm && !WAYMORE_GL_OpenDevice(d)) {
        return SDL_SetError("waymore: no GPU render node with GBM");
    }
    return SDL_EGL_LoadLibrary(_this, path, (NativeDisplayType)d->gbm, EGL_PLATFORM_GBM_KHR);
}

static void WAYMORE_GLES_UnloadLibrary(SDL_VideoDevice *_this)
{
    SDL_VideoData *d = _this->internal;
    SDL_EGL_UnloadLibrary(_this);
    if (d->gbm) {
        gbm_device_destroy(d->gbm);
        d->gbm = NULL;
    }
    if (d->drm_fd >= 0) {
        close(d->drm_fd);
        d->drm_fd = -1;
    }
}

// Only OpenGL ES is built: contexts default to ES 2.0.
static void WAYMORE_GLES_DefaultProfileConfig(SDL_VideoDevice *_this, int *mask, int *major, int *minor)
{
    *mask = SDL_GL_CONTEXT_PROFILE_ES;
    *major = 2;
    *minor = 0;
}

// The host's number for a GBM buffer, shared the first time it's seen.
struct WAYMORE_Bo
{
    PwApConnection *conn;
    Uint32 buffer;
};

static void WAYMORE_BoGone(struct gbm_bo *bo, void *data)
{
    struct WAYMORE_Bo *b = (struct WAYMORE_Bo *)data;
    (void)bo;
    pw_ap_remove_buffer(b->conn, b->buffer);
    SDL_free(b);
}

static Uint32 WAYMORE_BufferFor(SDL_VideoDevice *_this, struct gbm_bo *bo)
{
    struct WAYMORE_Bo *b = (struct WAYMORE_Bo *)gbm_bo_get_user_data(bo);
    if (b) {
        return b->buffer;
    }
    const int planes = gbm_bo_get_plane_count(bo);
    if (planes < 1 || planes > 4) {
        return 0;
    }
    int fds[4] = { -1, -1, -1, -1 };
    Uint32 offsets[4], strides[4];
    for (int i = 0; i < planes; ++i) {
        fds[i] = gbm_bo_get_fd_for_plane(bo, i);
        offsets[i] = gbm_bo_get_offset(bo, i);
        strides[i] = gbm_bo_get_stride_for_plane(bo, i);
    }
    Uint32 id = 0;
    if (fds[planes - 1] >= 0) {
        id = pw_ap_add_gpu_buffer(WAYMORE_Connection(_this), gbm_bo_get_width(bo), gbm_bo_get_height(bo), 0, gbm_bo_get_modifier(bo),
                                  (Uint32)planes, fds, offsets, strides);
    }
    for (int i = 0; i < planes; ++i) {
        if (fds[i] >= 0) {
            close(fds[i]);
        }
    }
    b = id ? (struct WAYMORE_Bo *)SDL_malloc(sizeof(*b)) : NULL;
    if (!b) {
        if (id) {
            pw_ap_remove_buffer(WAYMORE_Connection(_this), id);
        }
        SDL_SetError("waymore: sharing a GPU buffer: %s", pw_ap_last_error());
        return 0;
    }
    b->conn = WAYMORE_Connection(_this);
    b->buffer = id;
    gbm_bo_set_user_data(bo, b, WAYMORE_BoGone);
    return id;
}

// A GBM surface the window's size in pixels, in a layout the host reads,
// and an EGL surface on it.
static bool WAYMORE_GL_CreateSurface(SDL_VideoDevice *_this, SDL_Window *window)
{
    SDL_VideoData *d = _this->internal;
    SDL_WindowData *w = window->internal;
    if (!d->gbm) {
        return SDL_SetError("waymore: OpenGL isn't loaded");
    }
    SDL_GetWindowSizeInPixels(window, &w->gl_w, &w->gl_h);
    w->gl_w = SDL_max(w->gl_w, 1);
    w->gl_h = SDL_max(w->gl_h, 1);
    w->gs = gbm_surface_create_with_modifiers2(d->gbm, (Uint32)w->gl_w, (Uint32)w->gl_h, GBM_FORMAT_XRGB8888, d->layouts,
                                               (unsigned int)d->n_layouts, GBM_BO_USE_RENDERING);
    if (!w->gs) {
        return SDL_SetError("waymore: no GBM surface in a layout the host reads");
    }
    SDL_EGL_SetRequiredVisualId(_this, GBM_FORMAT_XRGB8888);
    w->egl_surface = SDL_EGL_CreateSurface(_this, window, (NativeWindowType)w->gs);
    if (w->egl_surface == EGL_NO_SURFACE) {
        gbm_surface_destroy(w->gs);
        w->gs = NULL;
        return false;
    }
    return true;
}

// Waits for the host to copy every buffer committed, then lets them go.
static void WAYMORE_GL_Drain(SDL_VideoDevice *_this, SDL_WindowData *w)
{
    const Uint64 deadline = SDL_GetTicks() + WAYMORE_SWAP_WAIT_MS;
    while (w->n_in_flight > 0 && SDL_GetTicks() < deadline) {
        WAYMORE_WaitOne(_this, 10);
    }
    for (int i = 0; i < w->n_in_flight; ++i) {
        gbm_surface_release_buffer(w->gs, w->in_flight[i]);
    }
    w->n_in_flight = 0;
}

static void WAYMORE_GL_DestroySurface(SDL_VideoDevice *_this, SDL_Window *window)
{
    SDL_WindowData *w = window->internal;
    if (!w || !w->gs) {
        return;
    }
    WAYMORE_GL_Drain(_this, w);
    if (w->egl_surface != EGL_NO_SURFACE) {
        if (SDL_GL_GetCurrentWindow() == window) {
            SDL_EGL_MakeCurrent(_this, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        }
        SDL_EGL_DestroySurface(_this, w->egl_surface);
        w->egl_surface = EGL_NO_SURFACE;
    }
    gbm_surface_destroy(w->gs);
    w->gs = NULL;
}

SDL_EGL_CreateContext_impl(WAYMORE)
SDL_EGL_MakeCurrent_impl(WAYMORE)

static bool WAYMORE_GLES_SetSwapInterval(SDL_VideoDevice *_this, int interval)
{
    if (!_this->egl_data) {
        return SDL_SetError("EGL not initialized");
    }
    if (interval != 0 && interval != 1) {
        return SDL_SetError("waymore: swap intervals are 0 or 1");
    }
    _this->egl_data->egl_swapinterval = interval;
    return true;
}

static bool WAYMORE_GLES_GetSwapInterval(SDL_VideoDevice *_this, int *interval)
{
    if (!_this->egl_data) {
        return SDL_SetError("EGL not initialized");
    }
    *interval = _this->egl_data->egl_swapinterval;
    return true;
}

// Shows what was drawn: the swap's buffer goes to the host, which reads it
// on the GPU; GBM gets it back once the host has copied it.
static bool WAYMORE_GLES_SwapWindow(SDL_VideoDevice *_this, SDL_Window *window)
{
    SDL_WindowData *w = window->internal;
    if (!w || !w->gs) {
        return SDL_SetError("waymore: not an OpenGL window");
    }
    // Swap interval 1: one frame in flight, as a display would pace it.
    if (_this->egl_data->egl_swapinterval > 0) {
        const Uint64 deadline = SDL_GetTicks() + WAYMORE_FRAME_WAIT_MS;
        while (w->frame_pending && SDL_GetTicks() < deadline) {
            WAYMORE_WaitOne(_this, 5);
        }
    }
    if (!SDL_EGL_SwapBuffers(_this, w->egl_surface)) {
        return false;
    }
    struct gbm_bo *bo = gbm_surface_lock_front_buffer(w->gs);
    if (!bo) {
        return SDL_SetError("waymore: no buffer after the swap");
    }
    const Uint32 buffer = WAYMORE_BufferFor(_this, bo);
    if (buffer == 0 || w->n_in_flight >= WAYMORE_MAX_BOS) {
        gbm_surface_release_buffer(w->gs, bo);
        return buffer == 0 ? false : SDL_SetError("waymore: too many buffers in flight");
    }
    const Uint32 width = gbm_bo_get_width(bo), height = gbm_bo_get_height(bo);
    const double scale = window->w > 0 ? (double)width / (double)window->w : 1.0;
    if (pw_ap_commit_gpu(WAYMORE_Connection(_this), w->id, buffer, width, height, scale, NULL, 0, _this->internal->input_serial) != 0) {
        gbm_surface_release_buffer(w->gs, bo);
        return SDL_SetError("waymore: committing: %s", pw_ap_last_error());
    }
    w->in_flight[w->n_in_flight++] = bo;
    w->frame_pending = true;
    // The next frame needs a buffer to draw into: wait for the host to be
    // done with one if GBM has none.
    const Uint64 deadline = SDL_GetTicks() + WAYMORE_SWAP_WAIT_MS;
    while (!gbm_surface_has_free_buffers(w->gs) && w->n_in_flight > 0 && SDL_GetTicks() < deadline) {
        WAYMORE_WaitOne(_this, 10);
    }
    // Resized: a new surface the new size, made current with the context.
    int pw, ph;
    SDL_GetWindowSizeInPixels(window, &pw, &ph);
    if ((pw != w->gl_w || ph != w->gl_h) && pw > 0 && ph > 0) {
        SDL_GLContext context = SDL_GL_GetCurrentContext();
        WAYMORE_GL_DestroySurface(_this, window);
        if (!WAYMORE_GL_CreateSurface(_this, window)) {
            return false;
        }
        if (context && !SDL_EGL_MakeCurrent(_this, w->egl_surface, context)) {
            return false;
        }
    }
    return true;
}

#endif // SDL_VIDEO_OPENGL_EGL

/* Windows that ask for high pixel density get the driving viewer's scale
   (draft 35); the rest draw a pixel a logical pixel, and viewers scale them. */
static double WAYMORE_PixelDensity(SDL_Window *window)
{
    const double scale = window->internal ? window->internal->scale : 0.0;
    return (window->flags & SDL_WINDOW_HIGH_PIXEL_DENSITY) && scale > 0.0 ? scale : 1.0;
}

static void WAYMORE_GetWindowSizeInPixels(SDL_VideoDevice *_this, SDL_Window *window, int *w, int *h)
{
    const double density = WAYMORE_PixelDensity(window);
    *w = (int)SDL_ceil(window->w * density);
    *h = (int)SDL_ceil(window->h * density);
}

static float WAYMORE_GetWindowContentScale(SDL_VideoDevice *_this, SDL_Window *window)
{
    return (float)WAYMORE_PixelDensity(window);
}

static bool WAYMORE_CreateWindow(SDL_VideoDevice *_this, SDL_Window *window, SDL_PropertiesID create_props)
{
    SDL_WindowData *data = (SDL_WindowData *)SDL_calloc(1, sizeof(*data));
    if (!data) {
        return false;
    }
    data->fb.fd = -1;
    data->id = pw_ap_create_window(WAYMORE_Connection(_this), window->title ? window->title : "",
                                   (Uint32)SDL_max(window->floating.w, 1), (Uint32)SDL_max(window->floating.h, 1));
    if (data->id == 0) {
        SDL_free(data);
        return SDL_SetError("waymore: couldn't open a window: %s", pw_ap_last_error());
    }
    window->internal = data;
#ifdef SDL_VIDEO_OPENGL_EGL
    if ((window->flags & SDL_WINDOW_OPENGL) && !WAYMORE_GL_CreateSurface(_this, window)) {
        pw_ap_destroy_window(WAYMORE_Connection(_this), data->id);
        SDL_free(data);
        window->internal = NULL;
        return false;
    }
#endif
    if (_this->internal->cursor_known) {
        WAYMORE_ApplyCursor(_this, window, _this->internal->cursor);
    }
    // The first window a launched app opens takes focus with its launch's token.
    if (!_this->internal->activated) {
        _this->internal->activated = true;
        pw_ap_activate_with_startup_token(WAYMORE_Connection(_this), data->id);
    }
    if (!SDL_GetKeyboardFocus()) {
        SDL_SetKeyboardFocus(window);
    }
    return true;
}

static void WAYMORE_SetWindowTitle(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->internal) {
        pw_ap_set_title(WAYMORE_Connection(_this), window->internal->id, window->title ? window->title : "");
    }
}

// The window's icon (draft 45): the surface as premultiplied BGRA (SDL's
// ARGB8888 in memory), scaled down to the protocol's 256 pixels a side if
// bigger. One picture; viewers scale it to the sizes they show.
static bool WAYMORE_SetWindowIcon(SDL_VideoDevice *_this, SDL_Window *window, SDL_Surface *icon)
{
    if (!window->internal) {
        return true;
    }
    SDL_Surface *fitted = icon;
    if (icon->w > 256 || icon->h > 256) {
        const float shrink = 256.0f / (float)SDL_max(icon->w, icon->h);
        fitted = SDL_ScaleSurface(icon, SDL_max(1, (int)(icon->w * shrink)), SDL_max(1, (int)(icon->h * shrink)), SDL_SCALEMODE_LINEAR);
        if (!fitted) {
            return false;
        }
    }
    const int w = fitted->w, h = fitted->h;
    Uint8 *pixels = SDL_malloc((size_t)w * (size_t)h * 4);
    bool ok = pixels && SDL_PremultiplyAlpha(w, h, fitted->format, fitted->pixels, fitted->pitch, SDL_PIXELFORMAT_ARGB8888, pixels, w * 4, false);
    if (ok && pw_ap_set_window_icon(WAYMORE_Connection(_this), window->internal->id, (uint32_t)w, (uint32_t)h, pixels) != 0) {
        ok = SDL_SetError("waymore: the window's icon wasn't sent");
    }
    SDL_free(pixels);
    if (fitted != icon) {
        SDL_DestroySurface(fitted);
    }
    return ok;
}

static void WAYMORE_SetWindowSize(SDL_VideoDevice *_this, SDL_Window *window)
{
    // A window's size is whatever the app commits; viewers follow it.
    SDL_SendWindowEvent(window, SDL_EVENT_WINDOW_RESIZED, window->pending.w, window->pending.h);
}

static void WAYMORE_DestroyWindow(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->internal) {
#ifdef SDL_VIDEO_OPENGL_EGL
        WAYMORE_GL_DestroySurface(_this, window);
#endif
        WAYMORE_FramebufferFree(WAYMORE_Connection(_this), &window->internal->fb);
        pw_ap_destroy_window(WAYMORE_Connection(_this), window->internal->id);
        SDL_free(window->internal);
        window->internal = NULL;
    }
}

static bool WAYMORE_CreateWindowFramebuffer(SDL_VideoDevice *_this, SDL_Window *window, SDL_PixelFormat *format, void **pixels, int *pitch)
{
    // BGRX in memory, as the host takes pixels.
    const SDL_PixelFormat surface_format = SDL_PIXELFORMAT_XRGB8888;
    int w, h;
    SDL_GetWindowSizeInPixels(window, &w, &h);
    SDL_Surface *surface = SDL_CreateSurface(w, h, surface_format);
    if (!surface) {
        return false;
    }
    if (surface->pitch != w * 4) {
        SDL_DestroySurface(surface);
        return SDL_SetError("waymore: a framebuffer with padded rows");
    }
    SDL_SetSurfaceProperty(SDL_GetWindowProperties(window), WAYMORE_SURFACE, surface);
    *format = surface_format;
    *pixels = surface->pixels;
    *pitch = surface->pitch;
    return true;
}

static bool WAYMORE_UpdateWindowFramebuffer(SDL_VideoDevice *_this, SDL_Window *window, const SDL_Rect *rects, int numrects)
{
    SDL_Surface *surface = (SDL_Surface *)SDL_GetPointerProperty(SDL_GetWindowProperties(window), WAYMORE_SURFACE, NULL);
    if (!surface || !window->internal) {
        return SDL_SetError("waymore: no framebuffer for the window");
    }
    // Damage, clipped to the surface; none means all of it.
    PwApRect damage[32];
    size_t n = 0;
    if (numrects > 0 && numrects <= (int)SDL_arraysize(damage)) {
        for (int i = 0; i < numrects; ++i) {
            SDL_Rect r = rects[i];
            const SDL_Rect all = { 0, 0, surface->w, surface->h };
            if (SDL_GetRectIntersection(&r, &all, &r)) {
                damage[n++] = (PwApRect){ (Uint32)r.x, (Uint32)r.y, (Uint32)r.w, (Uint32)r.h };
            }
        }
        if (n == 0) {
            return true;
        }
    }
    int lw, lh;
    SDL_GetWindowSize(window, &lw, &lh);
    const double scale = lw > 0 ? (double)surface->w / (double)lw : 1.0;
    // From a picture in shared memory, whole (draft 38); else inline.
    if (WAYMORE_FramebufferCommit(_this, window, surface, scale, damage, n)) {
        return true;
    }
    if (pw_ap_commit(WAYMORE_Connection(_this), window->internal->id, (Uint32)surface->w, (Uint32)surface->h, scale,
                     (const Uint8 *)surface->pixels, n ? damage : NULL, n, _this->internal->input_serial) != 0) {
        return SDL_SetError("waymore: commit failed: %s", pw_ap_last_error());
    }
    WAYMORE_Framebuffer *fb = &window->internal->fb;
    if (fb->n_owed == 0) {
        fb->leading += 1;
    } else {
        fb->owed[fb->n_owed - 1].more += 1;
    }
    return true;
}

static void WAYMORE_DestroyWindowFramebuffer(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->internal) {
        WAYMORE_FramebufferFree(WAYMORE_Connection(_this), &window->internal->fb);
    }
    SDL_ClearProperty(SDL_GetWindowProperties(window), WAYMORE_SURFACE);
}

static bool WAYMORE_VideoInit(SDL_VideoDevice *_this)
{
    // Apps don't see the viewers' screens: one display, a common size.
    SDL_DisplayMode mode;
    SDL_zero(mode);
    mode.format = SDL_PIXELFORMAT_XRGB8888;
    mode.w = 1920;
    mode.h = 1080;
    mode.refresh_rate = 60.0f;
    if (SDL_AddBasicVideoDisplay(&mode) == 0) {
        return false;
    }
    SDL_Mouse *mouse = SDL_GetMouse();
    mouse->CreateCursor = WAYMORE_CreateCursor;
    mouse->CreateSystemCursor = WAYMORE_CreateSystemCursor;
    mouse->ShowCursor = WAYMORE_ShowCursor;
    mouse->FreeCursor = WAYMORE_FreeCursor;
    mouse->SetRelativeMouseMode = WAYMORE_SetRelativeMouseMode;
    SDL_SetDefaultCursor(WAYMORE_CreateSystemCursor(SDL_SYSTEM_CURSOR_DEFAULT));
    return true;
}

static void WAYMORE_VideoQuit(SDL_VideoDevice *_this)
{
}

static void WAYMORE_DeleteDevice(SDL_VideoDevice *device)
{
    if (device->internal) {
        SDL_free(device->internal->primary);
        pw_ap_waker_free(device->internal->waker);
        pw_ap_disconnect(device->internal->conn);
        SDL_free(device->internal);
    }
    SDL_free(device);
}

static const char *WAYMORE_AppId(void)
{
    const char *id = SDL_GetHint(SDL_HINT_APP_ID);
    if (!id || !*id) {
        id = SDL_GetAppMetadataProperty(SDL_PROP_APP_METADATA_IDENTIFIER_STRING);
    }
    return id && *id ? id : "org.libsdl.app";
}

static SDL_VideoDevice *WAYMORE_CreateDevice(void)
{
    // Asked for by name, or started by the host.
    const char *hint = SDL_GetHint(SDL_HINT_VIDEO_DRIVER);
    const bool named = hint && SDL_strstr(hint, WAYMORE_DRIVER_NAME);
    if (!named && !SDL_getenv("POST_WAYLAND_SOCKET")) {
        return NULL;
    }
    if (pw_ap_abi_version() != PW_AP_ABI) {
        SDL_SetError("waymore: libap's ABI is %u, SDL was built for %u", pw_ap_abi_version(), PW_AP_ABI);
        return NULL;
    }
    PwApConnection *conn = pw_ap_connect(WAYMORE_AppId());
    if (!conn) {
        SDL_SetError("waymore: no host: %s", pw_ap_last_error());
        return NULL;
    }
    SDL_VideoDevice *device = (SDL_VideoDevice *)SDL_calloc(1, sizeof(SDL_VideoDevice));
    SDL_VideoData *data = (SDL_VideoData *)SDL_calloc(1, sizeof(SDL_VideoData));
    if (!device || !data) {
        SDL_free(device);
        SDL_free(data);
        pw_ap_disconnect(conn);
        return NULL;
    }
    data->conn = conn;
    data->waker = pw_ap_waker(conn);
    device->StartTextInput = WAYMORE_StartTextInput;
    device->StopTextInput = WAYMORE_StopTextInput;
    device->UpdateTextInputArea = WAYMORE_UpdateTextInputArea;
#ifdef SDL_VIDEO_OPENGL_EGL
    data->drm_fd = -1;
    device->GL_LoadLibrary = WAYMORE_GLES_LoadLibrary;
    device->GL_GetProcAddress = SDL_EGL_GetProcAddressInternal;
    device->GL_UnloadLibrary = WAYMORE_GLES_UnloadLibrary;
    device->GL_CreateContext = WAYMORE_GLES_CreateContext;
    device->GL_MakeCurrent = WAYMORE_GLES_MakeCurrent;
    device->GL_SetSwapInterval = WAYMORE_GLES_SetSwapInterval;
    device->GL_GetSwapInterval = WAYMORE_GLES_GetSwapInterval;
    device->GL_SwapWindow = WAYMORE_GLES_SwapWindow;
    device->GL_DestroyContext = SDL_EGL_DestroyContext;
    device->GL_DefaultProfileConfig = WAYMORE_GLES_DefaultProfileConfig;
#endif
    device->internal = data;
    device->VideoInit = WAYMORE_VideoInit;
    device->VideoQuit = WAYMORE_VideoQuit;
    device->PumpEvents = WAYMORE_PumpEvents;
    if (data->waker) {
        device->WaitEventTimeout = WAYMORE_WaitEventTimeout;
        device->SendWakeupEvent = WAYMORE_SendWakeupEvent;
    }
    device->CreateSDLWindow = WAYMORE_CreateWindow;
    device->SetWindowTitle = WAYMORE_SetWindowTitle;
    device->SetWindowIcon = WAYMORE_SetWindowIcon;
    device->SetWindowMouseGrab = WAYMORE_SetWindowMouseGrab;
    device->SetWindowMouseRect = WAYMORE_SetWindowMouseRect;
    device->SetWindowKeyboardGrab = WAYMORE_SetWindowKeyboardGrab;
    device->SetWindowFullscreen = WAYMORE_SetWindowFullscreen;
    device->MaximizeWindow = WAYMORE_MaximizeWindow;
    device->RestoreWindow = WAYMORE_RestoreWindow;
    device->MinimizeWindow = WAYMORE_MinimizeWindow;
    device->SetWindowSize = WAYMORE_SetWindowSize;
    device->GetWindowSizeInPixels = WAYMORE_GetWindowSizeInPixels;
    device->GetWindowContentScale = WAYMORE_GetWindowContentScale;
    device->DestroyWindow = WAYMORE_DestroyWindow;
    device->CreateWindowFramebuffer = WAYMORE_CreateWindowFramebuffer;
    device->UpdateWindowFramebuffer = WAYMORE_UpdateWindowFramebuffer;
    device->DestroyWindowFramebuffer = WAYMORE_DestroyWindowFramebuffer;
    device->SetClipboardData = WAYMORE_SetClipboardData;
    device->GetClipboardData = WAYMORE_GetClipboardData;
    device->HasClipboardData = WAYMORE_HasClipboardData;
    device->SetPrimarySelectionText = WAYMORE_SetPrimarySelectionText;
    device->GetPrimarySelectionText = WAYMORE_GetPrimarySelectionText;
    device->HasPrimarySelectionText = WAYMORE_HasPrimarySelectionText;
    device->free = WAYMORE_DeleteDevice;
    return device;
}

VideoBootStrap WAYMORE_bootstrap = {
    WAYMORE_DRIVER_NAME, "SDL waymore video driver",
    WAYMORE_CreateDevice,
    NULL, // no ShowMessageBox implementation
    false
};

#endif // SDL_VIDEO_DRIVER_WAYMORE
