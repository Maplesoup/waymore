/* An SDL clipboard and drop test app for waymore: a 160x128 window that
   copies "copied in SDL" and sets the primary selection to "selected in
   SDL", then prints
     copied | pasted: TEXT | dropped file: PATH | dropped text: TEXT |
     drop complete
   (pasted: when the clipboard changes to someone else's copy) until it's
   closed, so tests can check what crosses the session. */
#include <SDL3/SDL.h>
#include <stdio.h>

int main(int argc, char **argv)
{
    (void)argc;
    (void)argv;
    setvbuf(stdout, NULL, _IOLBF, 0);
    SDL_SetAppMetadata("SDL clipboard", "1.0", "org.waymore.SdlClipboard");
    if (!SDL_Init(SDL_INIT_VIDEO)) {
        fprintf(stderr, "SDL_Init: %s\n", SDL_GetError());
        return 1;
    }
    SDL_Window *window = SDL_CreateWindow("SDL clipboard", 160, 128, 0);
    if (!window) {
        fprintf(stderr, "SDL_CreateWindow: %s\n", SDL_GetError());
        return 1;
    }
    SDL_Surface *surface = SDL_GetWindowSurface(window);
    SDL_FillSurfaceRect(surface, NULL, SDL_MapSurfaceRGB(surface, 0x30, 0x40, 0x60));
    SDL_UpdateWindowSurface(window);
    if (!SDL_SetClipboardText("copied in SDL") || !SDL_SetPrimarySelectionText("selected in SDL")) {
        fprintf(stderr, "copying: %s\n", SDL_GetError());
        return 1;
    }
    printf("copied\n");
    for (bool running = true; running;) {
        SDL_Event e;
        if (!SDL_WaitEvent(&e)) {
            break;
        }
        switch (e.type) {
        case SDL_EVENT_CLIPBOARD_UPDATE:
            if (!e.clipboard.owner && SDL_HasClipboardText()) {
                char *text = SDL_GetClipboardText();
                printf("pasted: %s\n", text);
                SDL_free(text);
            }
            break;
        case SDL_EVENT_DROP_FILE:
            printf("dropped file: %s\n", e.drop.data);
            break;
        case SDL_EVENT_DROP_TEXT:
            printf("dropped text: %s\n", e.drop.data);
            break;
        case SDL_EVENT_DROP_COMPLETE:
            printf("drop complete\n");
            break;
        case SDL_EVENT_QUIT:
        case SDL_EVENT_WINDOW_CLOSE_REQUESTED:
            running = false;
            break;
        default:
            break;
        }
    }
    SDL_DestroyWindow(window);
    SDL_Quit();
    return 0;
}
