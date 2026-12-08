/* An SDL audio test app for waymore: plays a second of a 440 Hz sine at half
   amplitude (mean power 0.125) on the default playback device, printing
     playing DRIVER | done
   so tests can check what reaches a viewer. */
#include <SDL3/SDL.h>
#include <stdio.h>

#define RATE 48000

int main(int argc, char **argv)
{
    (void)argc;
    (void)argv;
    setvbuf(stdout, NULL, _IOLBF, 0);
    SDL_SetAppMetadata("SDL tone", "1.0", "org.waymore.SdlTone");
    if (!SDL_Init(SDL_INIT_AUDIO)) {
        fprintf(stderr, "SDL_Init: %s\n", SDL_GetError());
        return 1;
    }
    const SDL_AudioSpec spec = { SDL_AUDIO_F32, 2, RATE };
    SDL_AudioStream *stream = SDL_OpenAudioDeviceStream(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK, &spec, NULL, NULL);
    if (!stream) {
        fprintf(stderr, "SDL_OpenAudioDeviceStream: %s\n", SDL_GetError());
        return 1;
    }
    static float tone[RATE * 2];
    for (int i = 0; i < RATE; ++i) {
        const float s = 0.5f * SDL_sinf(2.0f * SDL_PI_F * 440.0f * (float)i / RATE);
        tone[2 * i] = tone[2 * i + 1] = s;
    }
    SDL_PutAudioStreamData(stream, tone, sizeof(tone));
    SDL_FlushAudioStream(stream);
    SDL_ResumeAudioStreamDevice(stream);
    printf("playing %s\n", SDL_GetCurrentAudioDriver());
    while (SDL_GetAudioStreamQueued(stream) > 0) {
        SDL_Delay(10);
    }
    SDL_Delay(100);
    printf("done\n");
    SDL_DestroyAudioStream(stream);
    SDL_Quit();
    return 0;
}
