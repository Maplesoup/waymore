/* A libap app in C: a window that shows the last key typed as a bar of
 * colour, says what was typed to screen readers, and quits on Escape or when
 * a viewer closes it.
 *
 *   cargo build -p pw-libap
 *   cc -std=c11 -Wall -Wextra -Werror -I lib/ap/include lib/ap/examples/hello.c \
 *      target/debug/libpw_libap.a -lpthread -ldl -lm -o hello
 *   ./hello            # with pw-host running
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "pw_ap.h"

enum { WIDTH = 320, HEIGHT = 200 };

static void paint(uint8_t *pixels, uint32_t width, uint32_t height, uint32_t typed) {
    for (uint32_t y = 0; y < height; y++) {
        for (uint32_t x = 0; x < width; x++) {
            uint8_t *p = pixels + (y * width + x) * 4;
            int bar = y > height / 2 - 10 && y < height / 2 + 10 && x < (typed * 8) % width;
            p[0] = bar ? 0xe0 : (uint8_t)(x * 255 / width); /* B */
            p[1] = bar ? 0x90 : 0x30;                       /* G */
            p[2] = bar ? 0x30 : (uint8_t)(y * 255 / height); /* R */
            p[3] = 0;
        }
    }
}

int main(void) {
    printf("libap C ABI, protocol draft %u\n", pw_ap_version());
    PwApConnection *conn = pw_ap_connect("org.post-wayland.HelloC");
    if (!conn) {
        fprintf(stderr, "can't connect: %s\n", pw_ap_last_error());
        return 1;
    }
    uint32_t window = pw_ap_create_window(conn, "Hello from C", WIDTH, HEIGHT);
    uint32_t width = WIDTH, height = HEIGHT, typed = 0;
    uint64_t serial = 0;
    uint8_t *pixels = malloc((size_t)width * height * 4);
    if (!window || !pixels) {
        fprintf(stderr, "no window: %s\n", pw_ap_last_error());
        return 1;
    }
    paint(pixels, width, height, typed);
    pw_ap_commit(conn, window, width, height, 1.0, pixels, NULL, 0, serial);
    for (;;) {
        PwApEvent e = { .size = sizeof e };
        int got = pw_ap_next_event(conn, &e, -1);
        if (got < 0 || e.kind == PwApEventCloseRequested) {
            break;
        }
        if (e.kind == PwApEventConfigure && e.width > 0 && e.height > 0) {
            width = e.width;
            height = e.height;
            uint8_t *bigger = realloc(pixels, (size_t)width * height * 4);
            if (!bigger) {
                break;
            }
            pixels = bigger;
        } else if (e.kind == PwApEventInput) {
            serial = e.serial;
            if (e.input == PwApInputKey && e.pressed && strcmp(e.code, "Escape") == 0) {
                break;
            }
            if (e.input != PwApInputText) {
                continue;
            }
            typed += 1;
            char said[300];
            snprintf(said, sizeof said, "Typed %s", e.text);
            pw_ap_announce(conn, window, said, false);
        } else {
            continue;
        }
        paint(pixels, width, height, typed);
        if (pw_ap_commit(conn, window, width, height, 1.0, pixels, NULL, 0, serial) < 0) {
            fprintf(stderr, "commit: %s\n", pw_ap_last_error());
        }
    }
    free(pixels);
    pw_ap_disconnect(conn);
    return 0;
}
