/* An SDL recording test app for waymore: records 0.6 s from the default
   recording device (the session's microphone) as 48 kHz mono float, then
   prints its pitch (by zero crossings, past the first 100 ms) and level:
     recording DRIVER | heard SAMPLES PITCH LEVEL
   so tests can check what a viewer's microphone gave it. */
#include <SDL3/SDL.h>
#include <stdio.h>

#define RATE 48000
#define WANT (RATE * 6 / 10)

int main(int argc, char **argv)
{
    (void)argc;
    (void)argv;
    setvbuf(stdout, NULL, _IOLBF, 0);
    SDL_SetAppMetadata("SDL record", "1.0", "org.waymore.SdlRecord");
    if (!SDL_Init(SDL_INIT_AUDIO)) {
        fprintf(stderr, "SDL_Init: %s\n", SDL_GetError());
        return 1;
    }
    const SDL_AudioSpec spec = { SDL_AUDIO_F32, 1, RATE };
    SDL_AudioStream *stream = SDL_OpenAudioDeviceStream(SDL_AUDIO_DEVICE_DEFAULT_RECORDING, &spec, NULL, NULL);
    if (!stream) {
        fprintf(stderr, "SDL_OpenAudioDeviceStream: %s\n", SDL_GetError());
        return 1;
    }
    SDL_ResumeAudioStreamDevice(stream);
    printf("recording %s\n", SDL_GetCurrentAudioDriver());
    static float heard[WANT];
    int got = 0;
    const Uint64 started = SDL_GetTicks();
    while (got < WANT && SDL_GetTicks() - started < 15000) {
        const int n = SDL_GetAudioStreamData(stream, heard + got, (int)sizeof(float) * (WANT - got));
        if (n < 0) {
            fprintf(stderr, "SDL_GetAudioStreamData: %s\n", SDL_GetError());
            return 1;
        }
        got += n / (int)sizeof(float);
        if (n == 0) {
            SDL_Delay(5);
        }
    }
    const int skip = RATE / 10;
    int crossings = 0;
    double power = 0.0;
    for (int i = skip + 1; i < got; ++i) {
        crossings += heard[i - 1] < 0.0f && heard[i] >= 0.0f;
        power += (double)heard[i] * heard[i];
    }
    const int tail = got > skip + 1 ? got - skip - 1 : 1;
    printf("heard %d %.0f %.3f\n", got, crossings / ((double)tail / RATE), SDL_sqrt(power / tail));
    SDL_DestroyAudioStream(stream);
    SDL_Quit();
    return 0;
}
