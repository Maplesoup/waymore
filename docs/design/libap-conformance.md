# libap's conformance suite (Stage 3)

Stage 3 asks for the conformance suite extended to libap: every message and every error path. The host's suite (`testkit/src/conformance.rs`) checks the host's core against every AP and VP message. This one checks the other end: libap, the library apps use.

## How it works

`testkit/tests/libap.rs` runs libap against a scripted host on a real Unix socket. The test reads what each libap call sends, decoded by the host's own decoder, and sends every message a host can send, checking the event each becomes. Coverage is read from the traffic through the schema's descriptors, as in the host's suite. So the test fails if any AP message, in either direction, never crossed. Today none is missing, and none is excused.

It checks:

- **Every call** sends the message it says, with its arguments. Buffers' descriptors ride with their messages: one for shared memory, one a plane for GPU buffers.
- **Every host message** becomes the event it says, field for field.
- **Arguments libap refuses itself:** an error, and nothing sent. These include a long app id, pixels short of the size, an audio rate the protocol doesn't carry, half a frame of samples, an empty cursor, a positioner with no anchor, and a GPU buffer in a format the host didn't offer.
- **Arguments past the protocol's limits** (27 cases): libap refuses or cuts them, and never sends what the host would refuse.
- **Connecting** with no host there, to a host that closes before its welcome (refused at once), to one that answers another draft, and to one that never answers (refused after `CONNECT_TIMEOUT`).
- **A host that sends garbage:** a malformed message, a length past the limit, or a message the decoder refuses. The app is told it's disconnected.
- **A host that goes away:** the app is told, told again at once whenever it asks, and its calls return errors.
- **A C app** writing to a host that went away gets an error, not SIGPIPE.
- **Whole-buffer commits from C** (draft 38): a memory buffer shared with `pw_ap_add_buffer` and committed with damage, whose region's pixels the host finds at the right offset, and a GPU buffer committed whole, as SDL's driver does.

## What it found, now fixed (2026-12-09)

- **Over-limit arguments cost the app its connection.** 24 of the 27 limit cases sent a message the host's decoder refuses: too many clipboard types or menu items, long surrounding text, too many scroll areas, a scale of zero, a non-finite warp, a negative font size and more. The host would drop the app, which saw only `Disconnected`, with no error at the call. Now libap runs the host's own decoder on each message before sending it, so the two can't disagree. Past a limit is an `Error::Invalid` naming what's wrong (`pw_ap_last_error` in C). The exceptions are commits and audio data, the hot paths, which libap builds from arguments it has already checked. Commits also check the scale, the one thing the decoder checks there.
- **SIGPIPE killed C apps.** Sharing a buffer after the host had gone killed a C app with SIGPIPE: Rust programs ignore the signal, C programs don't. SDL's driver shares a buffer at every swap, so an SDL game would die when the host restarted. libap now sends everything with `MSG_NOSIGNAL`.
- **Asking again after `Disconnected` hung.** The `Disconnected` event came once; asking for an event again waited forever (`next_event`, or `pw_ap_next_event` with no timeout). Now every later wait says `Disconnected` at once.

- **A host closing before its welcome was an I/O error, sometimes.** If the host closed the connection before the app's Hello was written, the write failed with `EPIPE` and `connect` returned `Error::Io` instead of `Error::Refused`. It came up once in a loaded CI run. Now either side finding the host gone during the handshake means `Refused`. This one can't be forced from outside `connect`, so it isn't mutation-checked. The suite passed 25 runs in a row with the fix.

Each other fix was mutation-checked: undone, the suite fails. The suite also fails if a call is left out of it, or if two of an event's fields are swapped in libap's reader.
