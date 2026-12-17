/* An SDL cursor and text-input test app for waymore: a 160x128 window with
   the pointer cursor and a text input area at (20, 30, 100x16), caret 5
   pixels in. A click shows the app's own 8x8 cursor (half-transparent red,
   hotspot 2,3); a key hides the cursor. A secondary click turns relative
   mouse mode on, and again off; relative motion prints its deltas. A
   middle click confines the mouse to (10, 10, 50x40), and again lets go.
   F1 grabs the keyboard, and again lets go. F2 asks for fullscreen, and
   again to leave it; F3 asks to be maximized. Its icon is 4x4
   half-transparent blue. Prints
     ready | custom | hidden | relative on|off | moved <dx> <dy> |
     confined on|off | keyboard on|off | fullscreen on|off | maximized |
     quit */
#include <SDL3/SDL.h>
#include <stdio.h>

int main(int argc, char **argv)
{
    (void)argc;
    (void)argv;
    setvbuf(stdout, NULL, _IOLBF, 0);
    SDL_SetAppMetadata("SDL cursor", "1.0", "org.waymore.SdlCursor");
    if (!SDL_Init(SDL_INIT_VIDEO)) {
        fprintf(stderr, "SDL_Init: %s\n", SDL_GetError());
        return 1;
    }
    SDL_Window *window = SDL_CreateWindow("SDL cursor", 160, 128, SDL_WINDOW_RESIZABLE | SDL_WINDOW_HIGH_PIXEL_DENSITY);
    if (!window) {
        fprintf(stderr, "SDL_CreateWindow: %s\n", SDL_GetError());
        return 1;
    }
    SDL_Surface *icon = SDL_CreateSurface(4, 4, SDL_PIXELFORMAT_RGBA32);
    SDL_FillSurfaceRect(icon, NULL, SDL_MapSurfaceRGBA(icon, 0, 0, 0xff, 0x80));
    if (!SDL_SetWindowIcon(window, icon)) {
        fprintf(stderr, "SDL_SetWindowIcon: %s\n", SDL_GetError());
    }
    SDL_DestroySurface(icon);
    SDL_Surface *screen = SDL_GetWindowSurface(window);
    SDL_FillSurfaceRect(screen, NULL, SDL_MapSurfaceRGB(screen, 0x40, 0x40, 0x40));
    SDL_UpdateWindowSurface(window);
    SDL_Cursor *pointer = SDL_CreateSystemCursor(SDL_SYSTEM_CURSOR_POINTER);
    SDL_SetCursor(pointer);
    const SDL_Rect area = { 20, 30, 100, 16 };
    SDL_SetTextInputArea(window, &area, 5);
    SDL_StartTextInput(window);
    printf("ready\n");
    SDL_Cursor *custom = NULL;
    bool running = true;
    while (running) {
        SDL_Event e;
        if (!SDL_WaitEvent(&e)) {
            break;
        }
        if (e.type == SDL_EVENT_QUIT || e.type == SDL_EVENT_WINDOW_CLOSE_REQUESTED) {
            printf("quit\n");
            running = false;
        } else if (e.type == SDL_EVENT_MOUSE_BUTTON_DOWN && e.button.button == SDL_BUTTON_RIGHT) {
            bool on = !SDL_GetWindowRelativeMouseMode(window);
            if (!SDL_SetWindowRelativeMouseMode(window, on)) {
                fprintf(stderr, "relative mode: %s\n", SDL_GetError());
            }
            printf("relative %s\n", on ? "on" : "off");
        } else if (e.type == SDL_EVENT_MOUSE_BUTTON_DOWN && e.button.button == SDL_BUTTON_MIDDLE) {
            static const SDL_Rect confine = { 10, 10, 50, 40 };
            bool on = SDL_GetWindowMouseRect(window) == NULL;
            if (!SDL_SetWindowMouseRect(window, on ? &confine : NULL)) {
                fprintf(stderr, "mouse rect: %s\n", SDL_GetError());
            }
            printf("confined %s\n", on ? "on" : "off");
        } else if (e.type == SDL_EVENT_MOUSE_MOTION && SDL_GetWindowRelativeMouseMode(window)) {
            printf("moved %g %g\n", e.motion.xrel, e.motion.yrel);
        } else if (e.type == SDL_EVENT_MOUSE_BUTTON_DOWN && !custom) {
            SDL_Surface *s = SDL_CreateSurface(8, 8, SDL_PIXELFORMAT_RGBA32);
            SDL_FillSurfaceRect(s, NULL, SDL_MapSurfaceRGBA(s, 0xff, 0, 0, 0x80));
            custom = SDL_CreateColorCursor(s, 2, 3);
            SDL_DestroySurface(s);
            SDL_SetCursor(custom);
            printf("custom\n");
        } else if (e.type == SDL_EVENT_KEY_DOWN && e.key.scancode == SDL_SCANCODE_F2) {
            bool on = !(SDL_GetWindowFlags(window) & SDL_WINDOW_FULLSCREEN);
            if (!SDL_SetWindowFullscreen(window, on)) {
                fprintf(stderr, "fullscreen: %s\n", SDL_GetError());
            }
        } else if (e.type == SDL_EVENT_KEY_DOWN && e.key.scancode == SDL_SCANCODE_F3) {
            SDL_MaximizeWindow(window);
        } else if (e.type == SDL_EVENT_WINDOW_ENTER_FULLSCREEN) {
            printf("fullscreen on\n");
        } else if (e.type == SDL_EVENT_WINDOW_LEAVE_FULLSCREEN) {
            printf("fullscreen off\n");
        } else if (e.type == SDL_EVENT_WINDOW_MAXIMIZED) {
            printf("maximized\n");
        } else if (e.type == SDL_EVENT_WINDOW_PIXEL_SIZE_CHANGED) {
            // A new scale or size (draft 35): drawn again at its pixels.
            SDL_Surface *s = SDL_GetWindowSurface(window);
            if (s) {
                SDL_FillSurfaceRect(s, NULL, SDL_MapSurfaceRGB(s, 0x40, 0x40, 0x40));
                SDL_UpdateWindowSurface(window);
            }
            printf("pixels %d %d\n", e.window.data1, e.window.data2);
        } else if (e.type == SDL_EVENT_KEY_DOWN && e.key.scancode == SDL_SCANCODE_F1) {
            bool on = !SDL_GetWindowKeyboardGrab(window);
            if (!SDL_SetWindowKeyboardGrab(window, on)) {
                fprintf(stderr, "keyboard grab: %s\n", SDL_GetError());
            }
            printf("keyboard %s\n", on ? "on" : "off");
        } else if (e.type == SDL_EVENT_KEY_DOWN) {
            SDL_HideCursor();
            printf("hidden\n");
        }
    }
    SDL_StopTextInput(window);
    SDL_DestroyCursor(custom);
    SDL_DestroyCursor(pointer);
    SDL_DestroyWindow(window);
    SDL_Quit();
    return 0;
}
