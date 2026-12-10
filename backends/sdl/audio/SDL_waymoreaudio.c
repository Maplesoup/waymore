/*
  waymore's SDL audio driver. Copyright the waymore authors.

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

#ifdef SDL_AUDIO_DRIVER_WAYMORE

/* The waymore audio driver: an SDL playback device as an audio stream of the
   app's at the waymore host, through libap's C ABI. The host sends it, as
   Opus, to the viewer that drives the session (and any that ask), which
   plays it in step with the app's pictures.

   Each device has a libap connection of its own, so SDL's audio thread never
   shares one with the video driver's. Samples go as 48 kHz float, 10 ms at a
   time, stamped on libap's clock a little ahead of now; the device thread
   paces itself to keep that lead.

   The recording device is the session's microphone: what the driving
   viewer's microphone hears, 10 ms of 48 kHz mono float at a time. Opening
   it asks the host for the microphone capability (the user may be asked);
   the stream opens once it's granted, and a refusal or revocation loses the
   device.

   Chosen as the video driver is: SDL_AUDIO_DRIVER names "waymore", or
   POST_WAYLAND_SOCKET is set and the host answers. */

#include "../SDL_sysaudio.h"

#include <pw_ap.h>

// How far ahead of now samples are stamped: the host and viewer add their
// own buffering on top.
#define WAYMORE_LEAD_US 20000
// libap's rate and the 10 ms the host cuts streams into.
#define WAYMORE_RATE   48000
#define WAYMORE_FRAMES 480
// The schema's Capability for the microphone.
#define WAYMORE_MICROPHONE 8
// How long a wait for the microphone sleeps before looking at shutdown.
#define WAYMORE_POLL_MS 20

struct SDL_PrivateAudioData
{
    PwApConnection *conn;
    Uint32 stream;
    float *mixbuf;
    // When the next samples are heard, on libap's clock (microseconds).
    Uint64 next_pts;
    // Recording: the microphone stream (0 until granted), and the 10 ms
    // that came, if not yet taken.
    Uint32 mic;
    bool have;
    PwApEvent event;
};

static bool WAYMORE_WaitDevice(SDL_AudioDevice *device)
{
    // Sleep until the next buffer is due: when the lead would drop below its target.
    const Uint64 now = pw_ap_now_us();
    const Uint64 due = device->hidden->next_pts > WAYMORE_LEAD_US ? device->hidden->next_pts - WAYMORE_LEAD_US : 0;
    if (due > now) {
        SDL_DelayNS((due - now) * 1000);
    }
    return true;
}

static bool WAYMORE_PlayDevice(SDL_AudioDevice *device, const Uint8 *buffer, int buffer_size)
{
    struct SDL_PrivateAudioData *h = device->hidden;
    const Uint64 now = pw_ap_now_us();
    // Behind (the app stalled, or the first buffer): start afresh, a lead ahead.
    if (h->next_pts < now + WAYMORE_LEAD_US / 2) {
        h->next_pts = now + WAYMORE_LEAD_US;
    }
    const size_t samples = (size_t)buffer_size / sizeof(float);
    if (pw_ap_write_audio(h->conn, h->stream, h->next_pts, (const float *)buffer, samples) != 0) {
        return SDL_SetError("waymore: writing audio: %s", pw_ap_last_error());
    }
    const Uint64 frames = samples / (Uint64)device->spec.channels;
    h->next_pts += frames * 1000000 / WAYMORE_RATE;
    return true;
}

// Waits for the next 10 ms of the microphone (opening it once granted).
// False when the device is lost: refused, revoked or the host gone.
static bool WAYMORE_WaitRecordingDevice(SDL_AudioDevice *device)
{
    struct SDL_PrivateAudioData *h = device->hidden;
    while (!h->have && !SDL_GetAtomicInt(&device->shutdown)) {
        h->event.size = sizeof h->event;
        const int got = pw_ap_next_event(h->conn, &h->event, WAYMORE_POLL_MS);
        if (got < 0) {
            return SDL_SetError("waymore: the host went away");
        }
        if (got == 0) {
            continue;
        }
        switch (h->event.kind) {
        case PwApEventCapability:
            if (h->event.capability != WAYMORE_MICROPHONE) {
                break;
            }
            if (!h->event.granted) {
                return SDL_SetError("waymore: the microphone wasn't granted");
            }
            if (h->mic == 0) {
                h->mic = pw_ap_open_microphone(h->conn);
                if (h->mic == 0) {
                    return SDL_SetError("waymore: opening the microphone: %s", pw_ap_last_error());
                }
            }
            break;
        case PwApEventMicrophone:
            if (h->event.stream == h->mic) {
                h->have = true;
            }
            break;
        case PwApEventMicrophoneEnded:
            if (h->event.stream == h->mic) {
                return SDL_SetError("waymore: the microphone ended: %s", h->event.text);
            }
            break;
        case PwApEventDisconnected:
            return SDL_SetError("waymore: the host went away");
        default:
            break;
        }
    }
    return true;
}

static int WAYMORE_RecordDevice(SDL_AudioDevice *device, void *buffer, int buflen)
{
    struct SDL_PrivateAudioData *h = device->hidden;
    if (!h->have) {
        return 0;
    }
    h->have = false;
    const int bytes = SDL_min(buflen, (int)sizeof(h->event.samples));
    SDL_memcpy(buffer, h->event.samples, (size_t)bytes);
    return bytes;
}

static void WAYMORE_FlushRecording(SDL_AudioDevice *device)
{
    device->hidden->have = false;
}

static Uint8 *WAYMORE_GetDeviceBuf(SDL_AudioDevice *device, int *buffer_size)
{
    return (Uint8 *)device->hidden->mixbuf;
}

static void WAYMORE_CloseDevice(SDL_AudioDevice *device)
{
    struct SDL_PrivateAudioData *h = device->hidden;
    if (h) {
        if (h->conn) {
            if (h->stream) {
                pw_ap_close_audio(h->conn, h->stream);
            }
            if (h->mic) {
                pw_ap_close_microphone(h->conn, h->mic);
            }
            pw_ap_disconnect(h->conn);
        }
        SDL_free(h->mixbuf);
        SDL_free(h);
        device->hidden = NULL;
    }
}

static const char *WAYMORE_AppId(void)
{
    const char *id = SDL_GetHint(SDL_HINT_APP_ID);
    if (!id || !*id) {
        id = SDL_GetAppMetadataProperty(SDL_PROP_APP_METADATA_IDENTIFIER_STRING);
    }
    return id && *id ? id : "org.libsdl.app";
}

static bool WAYMORE_OpenDevice(SDL_AudioDevice *device)
{
    // What libap takes: float, 48 kHz, mono or stereo; SDL converts to it.
    // The microphone gives mono.
    device->spec.format = SDL_AUDIO_F32;
    device->spec.freq = WAYMORE_RATE;
    if (device->recording) {
        device->spec.channels = 1;
    } else if (device->spec.channels > 2) {
        device->spec.channels = 2;
    }
    device->sample_frames = WAYMORE_FRAMES;
    SDL_UpdatedAudioDeviceFormat(device);

    struct SDL_PrivateAudioData *h = (struct SDL_PrivateAudioData *)SDL_calloc(1, sizeof(*h));
    if (!h) {
        return false;
    }
    device->hidden = h;
    h->mixbuf = (float *)SDL_calloc(1, device->buffer_size);
    if (!h->mixbuf) {
        return false;
    }
    h->conn = pw_ap_connect(WAYMORE_AppId());
    if (!h->conn) {
        return SDL_SetError("waymore: no host: %s", pw_ap_last_error());
    }
    if (device->recording) {
        // Granted before: the answer comes at once; else when the user decides.
        if (pw_ap_request_capability(h->conn, WAYMORE_MICROPHONE, "Records from the microphone") != 0) {
            return SDL_SetError("waymore: asking for the microphone: %s", pw_ap_last_error());
        }
        return true;
    }
    const char *name = SDL_GetAppMetadataProperty(SDL_PROP_APP_METADATA_NAME_STRING);
    h->stream = pw_ap_open_audio(h->conn, 0, WAYMORE_RATE, (Uint32)device->spec.channels, name ? name : "SDL");
    if (h->stream == 0) {
        return SDL_SetError("waymore: opening a stream: %s", pw_ap_last_error());
    }
    return true;
}

static void WAYMORE_DetectDevices(SDL_AudioDevice **default_playback, SDL_AudioDevice **default_recording)
{
    *default_playback = SDL_AddAudioDevice(false, DEFAULT_PLAYBACK_DEVNAME, NULL, (void *)0x1);
    *default_recording = SDL_AddAudioDevice(true, DEFAULT_RECORDING_DEVNAME, NULL, (void *)0x2);
}

static bool WAYMORE_Init(SDL_AudioDriverImpl *impl)
{
    // As the video driver: asked for by name, or started by the host.
    const char *hint = SDL_GetHint(SDL_HINT_AUDIO_DRIVER);
    const bool named = hint && SDL_strstr(hint, "waymore");
    if (!named && !SDL_getenv("POST_WAYLAND_SOCKET")) {
        return false;
    }
    if (pw_ap_abi_version() != PW_AP_ABI) {
        return SDL_SetError("waymore: libap's ABI is %u, SDL was built for %u", pw_ap_abi_version(), PW_AP_ABI);
    }
    impl->OpenDevice = WAYMORE_OpenDevice;
    impl->WaitDevice = WAYMORE_WaitDevice;
    impl->PlayDevice = WAYMORE_PlayDevice;
    impl->GetDeviceBuf = WAYMORE_GetDeviceBuf;
    impl->CloseDevice = WAYMORE_CloseDevice;
    impl->DetectDevices = WAYMORE_DetectDevices;
    impl->WaitRecordingDevice = WAYMORE_WaitRecordingDevice;
    impl->RecordDevice = WAYMORE_RecordDevice;
    impl->FlushRecording = WAYMORE_FlushRecording;
    impl->OnlyHasDefaultPlaybackDevice = true;
    impl->OnlyHasDefaultRecordingDevice = true;
    impl->HasRecordingSupport = true;
    return true;
}

AudioBootStrap WAYMORE_AUDIO_bootstrap = {
    "waymore", "waymore session host audio", WAYMORE_Init, false, false
};

#endif // SDL_AUDIO_DRIVER_WAYMORE
