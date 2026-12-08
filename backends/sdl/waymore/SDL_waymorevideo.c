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
   renderer); pixels go to the host in shared memory. Input arrives as W3C
   key codes, pointer and wheel events in logical pixels.

   Chosen when SDL_VIDEO_DRIVER names "waymore", or when POST_WAYLAND_SOCKET
   is set (an app the host started) and the host answers. */

#include "../SDL_sysvideo.h"
#include "../../SDL_properties_c.h"
#include "../../events/SDL_events_c.h"
#include "../../events/SDL_keyboard_c.h"
#include "../../events/SDL_mouse_c.h"
#include "../../events/SDL_windowevents_c.h"

#include <pw_ap.h>

#include "SDL_waymorekeys.h"

#define WAYMORE_DRIVER_NAME "waymore"
#define WAYMORE_SURFACE     "SDL.internal.window.surface"
// The bridge's and browsers' wheel notch, in logical pixels.
#define WAYMORE_NOTCH_PIXELS 40.0f

struct SDL_VideoData
{
    PwApConnection *conn;
    // Wakes a wait for the host's events when another thread pushes an SDL event.
    PwApWaker *waker;
    // The last input serial delivered: commits say they reflect it.
    Uint64 input_serial;
    // Whether a window has taken focus with the launch's activation token.
    bool activated;
};

struct SDL_WindowData
{
    Uint32 id;
};

static PwApConnection *WAYMORE_Connection(SDL_VideoDevice *_this)
{
    return _this->internal->conn;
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
    default:
        break;
    }
}

static void WAYMORE_Dispatch(SDL_VideoDevice *_this, const PwApEvent *ev)
{
    const PwApEvent e = *ev;
    SDL_Window *window = WAYMORE_FindWindow(_this, e.window);
    {
        switch (e.kind) {
        case PwApEventConfigure:
            // 0 x 0: the app's choice; keep the size it has.
            if (window && e.width > 0 && e.height > 0) {
                SDL_SendWindowEvent(window, SDL_EVENT_WINDOW_RESIZED, (int)e.width, (int)e.height);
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
        default:
            break;
        }
    }
}

static void WAYMORE_PumpEvents(SDL_VideoDevice *_this)
{
    PwApEvent e;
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
    PwApEvent e;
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

static bool WAYMORE_CreateWindow(SDL_VideoDevice *_this, SDL_Window *window, SDL_PropertiesID create_props)
{
    SDL_WindowData *data = (SDL_WindowData *)SDL_calloc(1, sizeof(*data));
    if (!data) {
        return false;
    }
    data->id = pw_ap_create_window(WAYMORE_Connection(_this), window->title ? window->title : "",
                                   (Uint32)SDL_max(window->floating.w, 1), (Uint32)SDL_max(window->floating.h, 1));
    if (data->id == 0) {
        SDL_free(data);
        return SDL_SetError("waymore: couldn't open a window: %s", pw_ap_last_error());
    }
    window->internal = data;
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

static void WAYMORE_SetWindowSize(SDL_VideoDevice *_this, SDL_Window *window)
{
    // A window's size is whatever the app commits; viewers follow it.
    SDL_SendWindowEvent(window, SDL_EVENT_WINDOW_RESIZED, window->pending.w, window->pending.h);
}

static void WAYMORE_DestroyWindow(SDL_VideoDevice *_this, SDL_Window *window)
{
    if (window->internal) {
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
    if (pw_ap_commit(WAYMORE_Connection(_this), window->internal->id, (Uint32)surface->w, (Uint32)surface->h, scale,
                     (const Uint8 *)surface->pixels, n ? damage : NULL, n, _this->internal->input_serial) != 0) {
        return SDL_SetError("waymore: commit failed: %s", pw_ap_last_error());
    }
    return true;
}

static void WAYMORE_DestroyWindowFramebuffer(SDL_VideoDevice *_this, SDL_Window *window)
{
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
    return true;
}

static void WAYMORE_VideoQuit(SDL_VideoDevice *_this)
{
}

static void WAYMORE_DeleteDevice(SDL_VideoDevice *device)
{
    if (device->internal) {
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
    device->SetWindowSize = WAYMORE_SetWindowSize;
    device->DestroyWindow = WAYMORE_DestroyWindow;
    device->CreateWindowFramebuffer = WAYMORE_CreateWindowFramebuffer;
    device->UpdateWindowFramebuffer = WAYMORE_UpdateWindowFramebuffer;
    device->DestroyWindowFramebuffer = WAYMORE_DestroyWindowFramebuffer;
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
