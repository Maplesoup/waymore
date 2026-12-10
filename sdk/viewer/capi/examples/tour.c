/* A viewer in C: attaches to the host, prints what happens, types "hi" into
 * the first window it sees, and reports the pictures that come back, for a
 * few seconds.
 *
 *   cargo build -p pw-viewer-capi
 *   cc -std=c11 -D_POSIX_C_SOURCE=200809L -Wall -Wextra -Werror -I sdk/viewer/capi/include \
 *      sdk/viewer/capi/examples/tour.c target/debug/libpw_viewer_capi.so -o tour
 *   ./tour 127.0.0.1:4433 $XDG_RUNTIME_DIR/post-wayland/host-cert.der
 */
#include <stdio.h>
#include <stdlib.h>
#include <time.h>

#include "pw_viewer.h"

static double now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (double)t.tv_sec + (double)t.tv_nsec / 1e9;
}

int main(int argc, char **argv) {
    if (argc < 3) {
        fprintf(stderr, "usage: %s HOST:PORT CERT.der [SECONDS]\n", argv[0]);
        return 2;
    }
    double seconds = argc > 3 ? (double)atoi(argv[3]) : 3.0;
    printf("viewer SDK C ABI, protocol draft %u\n", pw_viewer_version());
    PwViewer *viewer = pw_viewer_connect(argv[1], argv[2], "tour.c");
    if (!viewer) {
        fprintf(stderr, "can't start: %s\n", pw_viewer_last_error());
        return 1;
    }
    // Act as a viewer whose screen reader runs, so announcements come.
    pw_viewer_screen_reader(viewer, true);
    uint64_t first = 0;
    int pictures = 0, typed = 0;
    double until = now() + seconds;
    while (now() < until) {
        PwViewerEvent e = { .size = sizeof e };
        int got = pw_viewer_next_event(viewer, &e, 100);
        if (got < 0) {
            printf("stopped: %s\n", e.title);
            break;
        }
        if (got == 0) {
            continue;
        }
        switch (e.kind) {
        case PwViewerEventWindowAdded:
            printf("window %llu: \"%s\" %ux%u%s\n", (unsigned long long)e.window, e.title, e.width, e.height, e.system ? " (system)" : "");
            if (!first) {
                first = e.window;
            }
            break;
        case PwViewerEventPicture: {
            const uint8_t *pixels;
            uint32_t w, h;
            if (pw_viewer_picture(viewer, e.window, &pixels, &w, &h) == 0) {
                pictures++;
                printf("picture %d of window %llu: %ux%u, reflects input %llu, first pixel %02x%02x%02x\n", pictures, (unsigned long long)e.window, w, h,
                       (unsigned long long)e.input_seq, pixels[2], pixels[1], pixels[0]);
            }
            if (e.window == first && !typed) {
                typed = 1;
                pw_viewer_key(viewer, first, "KeyH", "h", true, 0);
                pw_viewer_text(viewer, first, "h");
                pw_viewer_key(viewer, first, "KeyH", "h", false, 0);
                pw_viewer_key(viewer, first, "KeyI", "i", true, 0);
                pw_viewer_text(viewer, first, "i");
                pw_viewer_key(viewer, first, "KeyI", "i", false, 0);
            }
            break;
        }
        case PwViewerEventAnnounce:
            printf("announce: %s\n", e.title);
            break;
        case PwViewerEventWindowRemoved:
            printf("window %llu removed\n", (unsigned long long)e.window);
            break;
        default:
            break;
        }
    }
    pw_viewer_disconnect(viewer);
    return pictures > 0 ? 0 : 1;
}
