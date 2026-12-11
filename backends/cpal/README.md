# pw-cpal: a cpal host on libap

Rust apps that play and record through cpal (directly, or through rodio, kira and the like) do so in the waymore session, with no PipeWire. It's the counterpart of SDL's waymore audio driver (`backends/sdl`) for apps without SDL, and the audio half of Stage 3's toolkit backends: winit has no audio of its own. cpal 0.18's custom host lets a crate outside cpal be a host, so this needs no fork.

An app changes only the host it picks:

```rust
let host = if pw_cpal::available() { pw_cpal::host("org.example.Game") } else { cpal::default_host() };
```

## What it does

- **Playing.** The output device is an audio stream of the app's at the host (decision 20). The host sends it as Opus to the viewer that drives the session, and the viewer plays it in step with the app's pictures (`docs/design/audio.md`).
  - Samples are f32, mono or stereo, at a rate the protocol carries (8, 12, 16, 24 or 48 kHz; 48 kHz stereo by default).
  - Each stream has a thread. It wakes for each buffer (10 ms by default, 1 to 100 ms if the app asks), asks the app's callback for it, and sends it stamped on libap's clock 20 ms ahead of now, as SDL's driver does.
  - Stamps run on frame by frame, so playback is gapless. After a pause or a stall they start afresh.
  - The callback's playback instant is the stamp.
- **Recording.** The input device is the session's microphone (AP draft 17): what the driving viewer's microphone hears, 10 ms of 48 kHz mono at a time.
  - Building a stream asks the host for the microphone capability, so the user may be asked.
  - Samples start once the capability is granted. A refusal or revocation is the stream's error.
  - The callback's capture instant is when the host received them.
- **Connections.** Each stream has a libap connection of its own, under the host's app id, so audio never waits behind the app's windows. The host going away is each stream's error.
- **Streams** start paused, as cpal's do, and end when dropped.

The one `unsafe` is cpal's. A custom host hands the app its samples as a `cpal::Data` made from a pointer and a length (`Data::from_parts`), and here that is always the stream's own buffer. It was allowed on 2026-12-11, beside the C ABIs and codec-ffmpeg.

## Checked

- Unit tests:
  - the configurations each device takes and refuses;
  - stamps continuous to the frame at odd rates and buffers, and starting afresh when they fall behind.
- End to end, `testkit/tests/toolkits.rs`, as SDL's driver is tested:
  - `examples/cpal_tone.rs` plays a 440 Hz sine at half scale through cpal's API. The driving viewer gets 10 ms Opus packets, continuous on the app's clock, with the sine's power.
  - `examples/cpal_record.rs`, granted the microphone, records 0.6 s while the viewer sends 440 Hz, and hears 440 Hz at level 0.354, the viewer's.
- Mutation-checked:
  - stamps that drift;
  - half the buffer handed to the app;
  - recording only while paused;
  - never starting afresh.

## Not yet

- **Other sample formats.** Only f32 is offered, as libap carries it. cpal's sample conversion is the app's (rodio does it).
- **Device enumeration beyond the session's two.** The viewer's own devices are the viewer's business.
