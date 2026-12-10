/* An SDL test app for waymore: a checkerboard window drawn with SDL's
   software framebuffer. A click paints a 16 px red square there, and the app
   prints what it receives (one line per event) so tests can check input:
     ready W H | resized W H | click X Y BUTTON | key SCANCODE-NAME | text T | wheel Y | quit
   The picture depends only on the size and the clicks, so it can be compared
   pixel for pixel whichever video driver shows it. Escape or a close quits. */
#include <SDL3/SDL.h>
#include <stdio.h>

#define SQUARE 16

static int clicks[64][2];
static int n_clicks;

static void draw(SDL_Window *window)
{
    SDL_Surface *s = SDL_GetWindowSurface(window);
    if (!s) {
        fprintf(stderr, "no surface: %s\n", SDL_GetError());
        return;
    }
    const SDL_PixelFormatDetails *f = SDL_GetPixelFormatDetails(s->format);
    const Uint32 light = SDL_MapRGB(f, NULL, 0xe0, 0xe0, 0xd0);
    const Uint32 dark = SDL_MapRGB(f, NULL, 0x30, 0x40, 0x60);
    const Uint32 red = SDL_MapRGB(f, NULL, 0xff, 0x00, 0x00);
    for (int y = 0; y < s->h; y += SQUARE) {
        for (int x = 0; x < s->w; x += SQUARE) {
            SDL_Rect r = { x, y, SQUARE, SQUARE };
            SDL_FillSurfaceRect(s, &r, ((x / SQUARE + y / SQUARE) & 1) ? dark : light);
        }
    }
    for (int i = 0; i < n_clicks; ++i) {
        SDL_Rect r = { clicks[i][0] / SQUARE * SQUARE, clicks[i][1] / SQUARE * SQUARE, SQUARE, SQUARE };
        SDL_FillSurfaceRect(s, &r, red);
    }
    SDL_UpdateWindowSurface(window);
}

/* Paints a click's square and updates only it (the rest is unchanged). */
static void paint_click(SDL_Window *window, int i)
{
    SDL_Surface *s = SDL_GetWindowSurface(window);
    if (!s) {
        fprintf(stderr, "no surface: %s\n", SDL_GetError());
        return;
    }
    SDL_Rect r = { clicks[i][0] / SQUARE * SQUARE, clicks[i][1] / SQUARE * SQUARE, SQUARE, SQUARE };
    SDL_FillSurfaceRect(s, &r, SDL_MapRGB(SDL_GetPixelFormatDetails(s->format), NULL, 0xff, 0x00, 0x00));
    SDL_UpdateWindowSurfaceRects(window, &r, 1);
}

int main(int argc, char **argv)
{
    (void)argc;
    (void)argv;
    setvbuf(stdout, NULL, _IOLBF, 0);
    SDL_SetAppMetadata("SDL checkers", "1.0", "org.waymore.SdlCheckers");
    if (!SDL_Init(SDL_INIT_VIDEO)) {
        fprintf(stderr, "SDL_Init: %s\n", SDL_GetError());
        return 1;
    }
    SDL_Window *window = SDL_CreateWindow("SDL checkers", 160, 128, 0);
    if (!window) {
        fprintf(stderr, "SDL_CreateWindow: %s\n", SDL_GetError());
        return 1;
    }
    SDL_StartTextInput(window);
    draw(window);
    printf("ready %s %d %d\n", SDL_GetCurrentVideoDriver(), 160, 128);
    bool running = true;
    while (running) {
        SDL_Event e;
        if (!SDL_WaitEventTimeout(&e, 100)) {
            continue;
        }
        switch (e.type) {
        case SDL_EVENT_QUIT:
        case SDL_EVENT_WINDOW_CLOSE_REQUESTED:
            running = false;
            break;
        case SDL_EVENT_WINDOW_RESIZED:
            printf("resized %d %d\n", e.window.data1, e.window.data2);
            draw(window);
            break;
        case SDL_EVENT_MOUSE_BUTTON_DOWN:
            printf("click %d %d %d\n", (int)e.button.x, (int)e.button.y, e.button.button);
            if (n_clicks < 64) {
                clicks[n_clicks][0] = (int)e.button.x;
                clicks[n_clicks][1] = (int)e.button.y;
                ++n_clicks;
                paint_click(window, n_clicks - 1);
            }
            break;
        case SDL_EVENT_MOUSE_WHEEL:
            printf("wheel %g\n", e.wheel.y);
            break;
        case SDL_EVENT_KEY_DOWN:
            printf("key %s\n", SDL_GetScancodeName(e.key.scancode));
            if (e.key.scancode == SDL_SCANCODE_ESCAPE) {
                running = false;
            }
            break;
        case SDL_EVENT_TEXT_INPUT:
            printf("text %s\n", e.text.text);
            break;
        case SDL_EVENT_WINDOW_FOCUS_GAINED:
            printf("focus gained\n");
            break;
        case SDL_EVENT_WINDOW_FOCUS_LOST:
            printf("focus lost\n");
            break;
        default:
            break;
        }
    }
    printf("quit\n");
    SDL_DestroyWindow(window);
    SDL_Quit();
    return 0;
}
