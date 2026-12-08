/* An SDL OpenGL ES test app for waymore: a 160x128 window cleared green,
   then blue after a click, through EGL on the waymore driver. Prints
     ready gl RENDERER | click | quit
   so tests can check the GPU path's pictures. */
#include <SDL3/SDL.h>
#include <stdio.h>

typedef void (*ClearColor)(float, float, float, float);
typedef void (*Clear)(unsigned int);
typedef const unsigned char *(*GetString)(unsigned int);
#define GL_COLOR_BUFFER_BIT 0x00004000
#define GL_RENDERER         0x1F01

int main(int argc, char **argv)
{
    (void)argc;
    (void)argv;
    setvbuf(stdout, NULL, _IOLBF, 0);
    SDL_SetAppMetadata("SDL GL", "1.0", "org.waymore.SdlGl");
    if (!SDL_Init(SDL_INIT_VIDEO)) {
        fprintf(stderr, "SDL_Init: %s\n", SDL_GetError());
        return 1;
    }
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_PROFILE_MASK, SDL_GL_CONTEXT_PROFILE_ES);
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_MAJOR_VERSION, 2);
    SDL_Window *window = SDL_CreateWindow("SDL GL", 160, 128, SDL_WINDOW_OPENGL);
    if (!window) {
        fprintf(stderr, "SDL_CreateWindow: %s\n", SDL_GetError());
        return 1;
    }
    SDL_GLContext context = SDL_GL_CreateContext(window);
    if (!context) {
        fprintf(stderr, "SDL_GL_CreateContext: %s\n", SDL_GetError());
        return 1;
    }
    const ClearColor clear_color = (ClearColor)SDL_GL_GetProcAddress("glClearColor");
    const Clear clear = (Clear)SDL_GL_GetProcAddress("glClear");
    const GetString get_string = (GetString)SDL_GL_GetProcAddress("glGetString");
    if (!clear_color || !clear || !get_string) {
        fprintf(stderr, "no GL functions\n");
        return 1;
    }
    SDL_GL_SetSwapInterval(1);
    bool blue = false, ready = false, running = true;
    while (running) {
        SDL_Event e;
        while (SDL_PollEvent(&e)) {
            if (e.type == SDL_EVENT_QUIT || e.type == SDL_EVENT_WINDOW_CLOSE_REQUESTED) {
                printf("quit\n");
                running = false;
            } else if (e.type == SDL_EVENT_MOUSE_BUTTON_DOWN) {
                printf("click\n");
                blue = true;
            }
        }
        clear_color(0.0f, blue ? 0.0f : 1.0f, blue ? 1.0f : 0.0f, 1.0f);
        clear(GL_COLOR_BUFFER_BIT);
        if (!SDL_GL_SwapWindow(window)) {
            fprintf(stderr, "SDL_GL_SwapWindow: %s\n", SDL_GetError());
            return 1;
        }
        if (!ready) {
            ready = true;
            printf("ready gl %s\n", (const char *)get_string(GL_RENDERER));
        }
    }
    SDL_GL_DestroyContext(context);
    SDL_DestroyWindow(window);
    SDL_Quit();
    return 0;
}
