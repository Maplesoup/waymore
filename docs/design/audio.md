# Audio (decision 20), Stage 1

2026-12-01. What was built, how it's timed, and what it measured.

## Shape

- **AP (draft 5).** An app opens a stream (`AudioOpen`: rate 8, 12, 16, 24 or 48 kHz, so the host never resamples; 1 or 2 channels; optionally tied to a window) and sends interleaved f32 samples (`AudioData`), each batch stamped with when its first sample should be heard on the host's monotonic clock (`pts_us`). Apps share that clock because they run on the host's machine (rule 5); libap exposes it as `now_us()`. A commit can carry the same clock (`Commit.pts_us`, libap `present_at`) so a viewer can keep sound and picture together.
- **Host.** The session cuts each stream into 10 ms frames (`pw_audio::Packetizer`; a timestamp more than 20 ms from where the previous samples end starts the stream afresh) and encodes each frame once with Opus (`adapters/codec-opus`: the `Audio` application, 64 kbit/s per channel, through audiopus, which links the system's libopus). It sends packets as QUIC datagrams (`HostDatagram::Audio`): a late audio packet is worse than a lost one, and datagrams never wait behind frames or control messages. With no one listening, nothing is encoded.
- **Routing.** Every viewer hears of every stream (`AudioStart`, `AudioEnd`); packets go only to listening viewers. These are the viewer the user is driving (the greeted viewer most recently attached or used for input) and any viewer that asked to always play audio (`AudioPreference`). `AudioRouting` tells a viewer when it starts or stops playing. When the driving viewer leaves, the one used before it takes over.
- **Viewer.** The SDK core tracks streams and routing and hands packets to a `Speaker` port. `pw_audio::Playout` is the pure jitter buffer. `adapters/audio-cpal` implements the port on cpal, using ALSA's default device, so PipeWire or PulseAudio through their ALSA plugins; it asks for a 5 ms buffer. The device callback renders the playout for the instant the device says the buffer will be heard; packets are stamped on arrival with the same clock.

## Playout timing

The viewer never learns the host's clock. Per stream, it plays the sample stamped `pts` at `pts + offset`, where:

`offset = max(arrival - pts) over the last 2 s + device latency + the render buffer's length + 3 ms`

The maximum folds the clock difference, network delay and jitter into one number. The result is the least delay that doesn't run dry. Playback is sample-continuous: packets are decoded in sequence, and a missing packet is concealed by Opus (up to 5 in a row, then the stream goes quiet until packets return). The stream is re-timed in two cases:

- **Ahead.** It runs 2 ms ahead of where it should be, which happens when the delay rose. It pads silence at once, because every packet later than the margin is lost.
- **Behind.** It runs 30 ms behind. It skips ahead, but rarely: the windowed maximum falls back after jitter, and a lower threshold would re-time the stream back and forth.

Nothing is allocated per packet or render once a stream has started. Packets sit in a fixed ring of 64 slots, holding the received datagram's bytes without copying them, and decode into a fixed frame. The host carves each encoded packet from a small arena (`pw-arena`), so it allocates nothing per packet either. The QUIC adapter still allocates one buffer per datagram it sends.

## Measurements

The probe (`pw-probe --audio`) plays the session's audio through the real playout and Opus into a simulated device with 10 ms latency, rendering 2 ms at a time. It types into the `click` example, which flashes white and plays 50 ms of 1 kHz on each keypress, picture and sound stamped with the same time and written 10 to 20 ms ahead. The probe finds each click's onset in its output. It runs on the host's machine, so it shares the host's clock and timestamps compare directly. There were 60 keypresses, 300 ms apart.

| Path | Keypress to sound, p50 / p95 | Sound after its timestamp, p50 (host + network + viewer) | Sound after picture, p50 / p95 | Playout |
|---|---|---|---|---|
| Loopback | 30.1 / 34.7 ms | 15.4 ms | 27.2 / 32.2 ms | no losses, 1 re-timing |
| 150 ms RTT | 181.0 / 185.6 ms | 90.6 ms | 28.8 / 32.5 ms | no losses, 1 re-timing |
| 150 ms, 10 ms jitter | 194.6 / 201.4 ms | 99.5 ms | 32.0 / 38.3 ms | no losses, 2 re-timings |
| 150 ms, 2% loss (NewReno) | 213.8 / 377.8 ms | 121.3 ms | 58.6 / 109.0 ms | 48 concealed, 7 late, 7 restarts |

- **Budget, added latency beyond the RTT (≤ 40 ms p95):** 34.7 ms on loopback and 35.6 ms at 150 ms. This includes the app's 10 to 20 ms lead and the simulated 10 ms device. The system's own share is about 5 ms beyond the device and the one-way delay.
- **Budget, sync (±40 ms):** met on clean and jittery paths, though only just with jitter (38.3 ms p95). Sound trails the picture by 27 to 32 ms because the viewer shows pictures on arrival and doesn't yet hold a stamped picture until its time. Holding stamped pictures (or delaying audio less) is the next step for sync.
- **Bandwidth:** 64 kbit/s of payload for mono (85-byte packets with the datagram header), 100 packets a second.
- **The real device:** the reference viewer played a session's stream through cpal and PipeWire for 10 s: 998 packets, none concealed.
- **Tests:** the Opus adapter meets the codec contract at every rate and channel count. An end-to-end test through the real adapters checks that packets arrive in sequence, stamped from the picture's instant, and decode to the app's tone.

## Findings

1. **Random loss starves audio under NewReno.** With 2% loss at 150 ms, packets arrived up to 168 ms after their timestamp against a 67 ms median, and the stream restarted 4 to 7 times. Quinn's default congestion control shrinks its window towards the minimum, about 2 packets per RTT. That barely carries 100 audio datagrams a second, so they queue. The same run under quinn's BBR: at most 69 ms, no restarts, and concealment equal to the losses. The transport slice switched to the spike's patched BBR: packets then arrived at most 77 ms after their timestamp at 2% loss, with no restarts (docs/design/transport.md).
2. **Re-time promptly upward.** With an 8 ms threshold for running ahead, 10 ms of jitter left 7% of packets late: rises in delay smaller than the threshold went uncorrected. With 2 ms, none were late, at the cost of one or two short pads.
3. **opus 0.4 builds libopus with cmake** (opusic-sys's default `bundled` feature). audiopus finds the system's libopus through pkg-config, so the build needs no cmake.

## The audio bridge (Stage 2, 2026-12-04)

Legacy apps play through PipeWire or PulseAudio, not AP. The Wayland bridge now carries their sound too (`bridges/wayland/src/audio.rs`), so it reaches the session as each app's own audio stream and follows the driving viewer like a native app's.

- **A PipeWire of the bridge's own.** As it runs its own Xwayland, the bridge runs a `pipewire` daemon with a configuration it writes. It has the native and PulseAudio protocols, link creation, a timer driving the graph at 48 kHz and one silent sink, "The session", for apps that want a device. Nothing in it opens devices, talks to D-Bus or asks for realtime priority, and its PulseAudio server is pointed at this daemon (by default it would connect to the desktop's). Its sockets sit beside the bridge's Wayland socket: `<socket>-pipewire` and `<socket>-pulse`. The daemon ends with the bridge (setpriv's parent-death signal, if the bridge is killed). `--audio off` leaves it out.
- **Apps play to it.** The bridge's launch command, and anything `hostrun` starts, get `PIPEWIRE_REMOTE` and `PULSE_SERVER` pointing at it. Their sound never reaches the desktop's PipeWire or speakers; it goes to the session, and from there to the driving viewer.
- **The bridge is its session manager.** There's no WirePlumber, so the bridge does a session manager's work:
  - It asks each app stream for a port per channel (DSP mode, stereo; PulseAudio streams, made inside the daemon, have theirs already).
  - It opens a capture stream of its own and links the app's ports to it, channel by channel (a mono stream's one port to both).
  - It also links the app's ports to the silent sink. PipeWire's PulseAudio server confirms a new stream only once it's linked to an `Audio/Sink` (`find_peer_for_link` in `collect.c`), and the app then has a device to name.
  - It sets PulseAudio streams' channel volumes to full. With no session manager to restore them they start empty, which is silence.
- **Each stream is its app's.** The stream's process comes from its node (a PulseAudio app's own process id; else the process that connected). The bridge walks up from that process to the nearest one that is an app here: a Wayland client, or an X11 window's `_NET_WM_PID`. Browsers play from helper processes, so the walk matters. The stream is opened on that app's AP connection, tied to its first window. A process that's no app here becomes an app of its own (named by its process) that only plays sound, until its last stream ends.
- **Timing.** Samples go on as the capture stream hears them, stamped "now" on the host's clock and running on from there; a gap or a drift past 20 ms starts the stamps afresh. At most 64 chunks wait for the bridge's loop, after which new ones are dropped; vectors are reused.

Checked (`testkit/tests/coexisting.rs`, `legacy_apps_sound_reaches_the_session_as_theirs`): a GTK app (`testkit/apps/tone.py`) plays 440 Hz from a `pw-play` child process, and a separate `paplay` plays 660 Hz through PulseAudio. A viewer core sees the app's stream tied to the app's window, and the player's as a stream with no window. Decoded from the Opus packets, they come out at 440 and 660 Hz, at the level played. Passed 3 of 3 runs, in under 2 s each.

Not yet:
- **Latency through the bridge** isn't measured. The graph runs 10 ms quanta, and apps add their own buffering (`paplay` asks PulseAudio for 2 s).
- **Sound before a window.** A stream opened before its app's first window counts as a sound-only app, and stays one.
- **Untested:** ALSA apps through pipewire-alsa (which should follow `PIPEWIRE_REMOTE`), and JACK apps.
- **Apps started outside the bridge and hostrun** keep the desktop's audio.

## The microphone (draft 17, 2026-12-04)

Decision 20: microphone input is a capability. It follows the driving viewer, as audio does.

- **Apps** open microphone streams (AP's `MicrophoneOpen`; libap's `open_microphone`) once their app id has been granted the microphone (`hostctl grant APP_ID microphone`, or a request a controlling device approves). Without the grant, the host answers `MicrophoneEnded` at once. Revoking the grant ends running streams.
- **The driving viewer is asked.** While any stream is open, the host sends the driving viewer `MicrophoneWanted` with the apps listening, and takes it back when the last stream closes or the user drives another viewer. View-only devices are never asked.
- **The viewer sends** 10 ms Opus packets (48 kHz mono) as QUIC datagrams, numbered from 1 per capture; late audio is worse than lost. The session hears only the viewer it asked. It decodes each packet once, conceals up to 5 lost in a row, and sends every open stream the same 480 mono f32 samples, stamped with when it received them (`MicrophoneData`).
- **The reference viewer** captures only with `--microphone`, and only while asked. While it captures, every window's title starts with `[Microphone on: <apps>]` (in desktop mode, the canvas's), which the desktop's window list and screen readers both see, and it logs `MICROPHONE ON`. The capture is cpal's default input, its first channel at 48 kHz.
- **Legacy apps** record from the bridge's PipeWire. A source there, "The session's microphone", plays what the session hears (at most 200 ms queued, silence when there's nothing). The bridge links it to each recording stream, native or PulseAudio, and opens a microphone stream on the recording app's connection (by process, as for its sound). The host refuses that unless the app id has the grant; the bridge then logs how to grant it.

Checked:
- **Session tests:** refused without the grant; the driving viewer asked and heard by every open stream; repeats dropped and losses concealed; the ask follows the driver; revoking ends the streams; the per-app bound.
- **Conformance case**, covering every new message, including the microphone datagram.
- **End to end through QUIC and Opus** (`testkit/tests/stack.rs`): a viewer core, once asked, sends 440 Hz; a libap app granted the microphone hears 440 Hz at the level sent.
- **Legacy recorders** (`testkit/tests/coexisting.rs`): `pw-record` launched by the bridge and a separate `parecord`, both granted, record the viewer's 440 Hz at the level sent. The viewer was asked for both apps.

Not yet:
- **An indicator of the viewer's own** beyond window titles (a tray icon, an overlay). The grant's prompt is in (`docs/design/session-semantics.md`, AP draft 18).
- **C programs end to end.** The C ABIs have the microphone (2026-12-04), but no C program has used it against a host yet:
  - libap: `pw_ap_request_capability`, `pw_ap_open_microphone` and `pw_ap_close_microphone`, with events for the capability's answer, 10 ms of samples (480 floats in the event) and the stream's end.
  - The viewer SDK: `PwViewerEventMicrophone` (on or off, and the apps), and `pw_viewer_microphone`, which takes samples in any amount and sends them as 10 ms Opus packets while the session asks.
  - Checked: unit tests of the events and refusals, both headers regenerated, and the C examples and headers built as C11 and C++17 with every warning an error.
- **Echo cancellation** in the viewer SDK.
- **Real capture** isn't run in tests: the end-to-end tests stand in for the device, so the user's microphone is never opened.

## Native apps' audio (Stage 3)

Apps that skip Wayland reach the session's audio without PipeWire through their toolkit:

- **SDL apps** use the waymore audio driver (`backends/sdl/audio`). It plays as an AP stream and records the session's microphone.
- **Apps on cpal** (rodio, kira, winit games, since winit has no audio) use pw-cpal (`backends/cpal`, 2026-12-11). It's a cpal custom host on libap, so the app changes only the host it picks.

Both drivers work the same way: each stream has a connection of its own, and samples are stamped 20 ms ahead on libap's clock, 10 ms at a time. The microphone opens once the capability is granted. Each is tested end to end against a viewer: a 440 Hz tone reaches it with the right power and continuous stamps, and the app hears the viewer's 440 Hz.

## Still to do

- **Pictures held until their timestamp:** the viewer maps `pts` with the stream's offset, for sync under ±10 ms.
- **The audio bridge's latency**, and ALSA and JACK apps (see above).
- **Audio across reattach:** streams resume when a viewer reattaches, but nothing is remembered between connections.
- **Audio follows the active viewer:** it does in the session, but 0-RTT reattach isn't ported yet.
- **Screen-reader speech** as an audio stream tagged assistive (decision 19).
- **Later work:** Opus in-band FEC or redundancy under loss, after BBR; PCM for viewers on the host's machine.
- **A listening test** for clicks on re-timing.
