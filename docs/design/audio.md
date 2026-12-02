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

## Still to do

- **Pictures held until their timestamp:** the viewer maps `pts` with the stream's offset, for sync under ±10 ms.
- **The audio bridge** (Stage 2, decision 20): a per-session PipeWire sink mapping legacy streams to their apps.
- **Audio across reattach:** streams resume when a viewer reattaches, but nothing is remembered between connections.
- **Audio follows the active viewer:** it does in the session, but 0-RTT reattach isn't ported yet.
- **Microphone capture** behind its capability.
- **Screen-reader speech** as an audio stream tagged assistive (decision 19).
- **Later work:** Opus in-band FEC or redundancy under loss, after BBR; PCM for viewers on the host's machine.
- **A listening test** for clicks on re-timing.
