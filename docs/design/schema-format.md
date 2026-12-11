# Schema format for AP and VP

Design note, 2026-12-01. Settles the format behind decision 10 (spec first: a language-neutral schema, Rust and C bindings generated from it) at the start of Stage 1, slice 1.

## Recommendation

Write AP and VP in **Protocol Buffers (proto3)**, one package per protocol plus a shared one (`ap.v0`, `vp.v0`, `common.v0`), versioned together as one protocol version carried in each `Hello`. In Rust, generate with prost, compiled by protox (pure Rust, so building needs no `protoc`), and decode `bytes` fields as `bytes::Bytes` so pixel payloads are never copied. For C, use protobuf-c (packaged by distributions) or nanopb. Every other viewer platform already has a generator: Swift, Kotlin, C#, and TypeScript for the browser viewer.

The Rust protocol crate wraps the generated types in idiomatic Rust types (enums without `Option` everywhere, validated on decode) that module cores use. Generated types stay private to the crate. The conformance suite enumerates messages from the descriptor set, so "every AP and VP message" is checked mechanically.

## Candidates

Measured with the slice 1 frame and input messages (`Frame` with a 3-zone, 5-run delta and 10 KB of compressed rows; a pointer motion), prost 0.14 against planus 1.3 (a pure-Rust FlatBuffers compiler), release build on the spike machine:

| | Protocol Buffers (prost) | FlatBuffers (planus) |
|---|---|---|
| Frame overhead beyond the payload | 81 B | 208 B |
| Pointer motion | 26 B | 96 B |
| Decode a frame | 231 ns (payload not copied) | 26 ns (verify and read, zero-copy) |
| Encode a frame | 303 ns | 674 ns |
| Rust types | Plain structs and enums | Owned builder types plus borrowed reader types |
| C | protobuf-c, nanopb, upb (protobuf-c in Arch's repos) | flatcc (not packaged here) |
| Other viewer languages | Swift, Kotlin, C#, TypeScript, Go: all mature | Most, of mixed quality |
| Schema evolution | Field numbers; `buf breaking` checks compatibility in CI | Append-only fields; no standard checker |
| Untrusted input | Decoding is memory-safe; depth limit | Verifier required before reading |

**FlatBuffers' advantage is zero-copy reads of structured data, and we have little of it.** The large things on either protocol are pixel payloads and audio, which are opaque bytes, and prost hands those out as slices of the received buffer. Decode time is irrelevant at our message rates: a thousand messages a second cost 0.2 ms with protobuf. Size isn't irrelevant: accessibility diffs and input must fit 20 kbit/s links (decision 18), and protobuf's varints make small messages two to four times smaller.

**A custom schema language** would give full control over versioning as a unit, documentation per message and conformance generation, as Wayland's XML does. But it means writing and maintaining a generator per language: Rust and C at Stage 1, then Swift, Kotlin, C# and TypeScript for third-party viewers. Protobuf descriptors give us the same control where we need it: docs, the conformance suite and compatibility checks are generated from the descriptor set, and prost-reflect reads it at run time.

**Cap'n Proto** was ruled out for its C support (the C implementation is unmaintained).

## Rules for the schema

- Field numbers are never reused; removed fields are `reserved`. Within a protocol version only additive changes are allowed, checked by `buf breaking` (from Stage 1 exit). A breaking change is a new version, so packages move together (`v0` to `v1`).

  **The check (2026-12-10):** `cargo xtask check-schema`, in `scripts/ci.sh`. It was planned for Stage 1's exit but never added until libap's freeze, which relies on it. It runs `buf breaking` on `proto/schema` against `proto/schema/baseline.json`, buf's image of the schema as last released (descriptors without comments, pretty JSON so its diffs read), so it needs no git history. The rules are buf's strictest, `FILE` (`proto/schema/buf.yaml`): nothing removed, renamed, renumbered or retyped, and no type moved between files or packages, since that renames generated code. A deliberate break records the new image in the same commit (`--update`), so the break shows in review. Without buf the check is skipped with a note; GitHub's CI installs buf 1.76.0, pinned by checksum. Its test copies the schema and checks that a field added passes and a field removed, renumbered or retyped, or a message renamed, fails.

  Run against a week of history it finds the two v0 drafts that broke: draft 27's theme (four fields removed, `dark` retyped as `color_scheme`) and draft 38's GPU types moved from `ap` to `common` (the wire unchanged, generated names not). The baseline was recorded after both.
- `Hello` carries the protocol version; the host refuses a version it doesn't implement in full (rule 1: hosts implement 100% of the core). Since libap froze at draft 38, drafts only add, so the host takes apps speaking any draft from 38 to its own and welcomes each with the draft it spoke (draft 39, `OLDEST_APP_VERSION`). Viewers speak the host's draft exactly.
- Enums start with an `_UNSPECIFIED = 0` value, which decoding rejects where a value is required.
- No file descriptors, paths or platform types (decision 7). Buffer sharing is a transport matter: libap and the local transport may pass handles beside messages, never in them.
- Geometry is logical pixels plus scale; keys are W3C `KeyboardEvent.code` plus the layout-resolved key (decision 23).
- Messages are length-delimited on byte streams (varint length, as prost writes it), with a maximum size per protocol.

## Risks

| Risk | Mitigation |
|---|---|
| proto3 has no field presence for scalars, so "unset" and "zero" look alike | Use `optional` where absence matters; validate in the Rust wrapper |
| Unknown fields are skipped silently, which could hide a peer speaking a newer minor version | The version check in `Hello`; the conformance suite checks that hosts send no unknown fields |
| Generated Rust types are awkward for cores | Cores use the hand-written idiomatic types; conversions live in one crate with round-trip tests |
| Varint decoding costs more than fixed layouts | Measured at 231 ns a frame; revisit only if a profile shows it |

## Records are the generated types (2026-12-01, draft 6)

Message envelopes (`AppMessage`, `HostMessage`, `ViewerMessage`) stay hand-written idiomatic enums, decoded with their checks. The larger plain-data records the v0 additions carry are the prost-generated types themselves, re-exported from `pw_proto::common` and `pw_proto::vp`: the theme and accessibility settings, menus and positioners, scroll areas, the text field and caret, the keyboard layout table, the layout record and the control channel's requests and replies. Each is checked on decode where a module core relies on it (`pw_proto::records`):
- rectangles finite and non-negative;
- menu item ids unique and non-zero;
- surrounding text within 1,024 scalar values a side, none for sensitive fields;
- positioners with a size;
- splits with a positive size per child;
- unique workspace ids;
- scripted input that is a valid input event.

Writing an idiomatic twin of each would double the code for no extra safety. Enum fields stay `i32` in these records, read through prost's accessors.
