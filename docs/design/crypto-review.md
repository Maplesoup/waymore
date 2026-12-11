# Crypto design: packet for the external review

`docs/plan.md` (Stage 2, "Prove it works", line 409) requires an external review of the crypto design before Stage 2 exits. This packet is for that reviewer. It describes what the code does today (December 2026, AP/VP draft 37), cites the code as `path:line`, and says where the design notes disagree with the code. It also lists what we already suspect and what we want you to answer.

Paths are relative to the repository root. Third-party sources are cited by crate version and their own path (from `~/.cargo/registry` or the pinned git checkout).

Glossary: AP = app protocol (apps to host, Unix socket). VP = viewer protocol (viewers to host, QUIC or a Unix socket). QUIC = the IETF transport (RFC 9000) with TLS 1.3 (RFC 9001). 0-RTT = TLS 1.3 early data on a resumed session. ALPN = Application-Layer Protocol Negotiation. PSK = pre-shared key. DER = the binary X.509 encoding. TOFU = trust on first use.

## 1. Scope and threat model

### Parties

- **Host** (`pw-host`, `host/src/main.rs`). One per user session. Runs apps' windows. Listens for apps on a Unix socket and for viewers on QUIC (default `127.0.0.1:4433`, `host/src/main.rs:16-17`) and on a second Unix socket (local VP).
- **Apps.** Always on the same machine as the host, over the AP Unix socket (design rule 5). Same Unix user as the host. Includes bridges (the Wayland bridge) and the host's own "system clients" (the permission prompt, `pw-prompt`).
- **Viewers / devices.** Anything that attaches over VP: the reference viewer (`pw-viewer`), `hostctl` (a control-only client), the C viewer SDK, test probes. Local (same machine) or remote. Each device has its own key pair.
- **The user's other devices.** Paired by a one-time code, or by the host's local proof (same user on the host's machine, or via `hostrun --ssh`).
- **Other Unix users on the host's machine.** Can reach `127.0.0.1:4433`. Cannot read `$XDG_RUNTIME_DIR` (0700 by systemd-logind) or the user's home.
- **Network attackers.** On-path (read, drop, inject, replay, delay) and off-path. Can reach the QUIC port when the host listens on a routable address (`--listen 0.0.0.0:4433`, or on the remote side of `hostrun --ssh` when SSH arrived on one: it listens on the address SSH arrived on, and refuses a public one unless `--allow-public`, `tools/hostrun/src/main.rs:114-127,236-277`).
- **A malicious or compromised remote host** that one of the user's viewers connects to (relevant to credential reuse, see W2).

### Assets

- **Session contents:** window pictures, accessibility trees (including text), audio, window titles and app ids.
- **Input injection:** keyboard and pointer events into any app. Equivalent to running code as the user.
- **Clipboard, primary selection and drag-and-drop data**, both ways.
- **The microphone** (Opus datagrams from the driving viewer to apps granted it).
- **The control channel** (`hostctl`): list/focus/close/kill/move windows, screenshots, scripted input, pairing new devices, revoking devices, granting capabilities to apps, setting the theme, minting activation tokens. A control device can pair further control devices.
- **Long-lived secrets:** the host key, device keys, the local proof, pending pairing codes, the paired-devices list (integrity), capability grants (integrity).

### Trust assumptions (stated by the project)

- **Same-user processes are trusted** (`docs/design/session-semantics.md:141`). Anything running as the user can read the local proof and pair itself as control, read device keys, and edit the devices file.
- Root, the kernel and physical access are trusted / out of scope. Device keys have no passphrase (`docs/design/session-semantics.md:143`).
- App ids are self-declared; grants are scoped by app id plus the program the kernel reports (`adapters/ap-socket/src/program.rs:1-20`). This is authorization, not cryptography, and is out of scope except where noted.

### Out of scope

- The Stage 0 spike (`spike/`), which is exempt and not shipped.
- `pw-host --devices off` (`host/src/main.rs:50-54`), a legacy mode with no device authentication.
- In-process test hosts that use `server::listen` with a per-run key and no identity (`adapters/quic/src/server.rs:126-139`).
- Denial of service in general, except where it is pre-authentication and cheap (listed in section 3).

## 2. Mechanisms

### 2.1 QUIC and TLS 1.3 transport

- **Purpose:** confidentiality and integrity of all VP traffic between a viewer and the host; host authentication; device authentication.
- **Libraries** (`Cargo.lock`): quinn 0.11.12 and quinn-proto 0.11.19 from a fork pinned at rev `9902924b` (`Cargo.toml:149-150`; the fork changes congestion control and allocation only, see `docs/upstream.md:5,27,34-35`), rustls 0.23.46, ring 0.17.14 (the only crypto provider), rustls-webpki 0.103.17, rcgen 0.14.10, sha2 0.10.9.
- **Server config** (`adapters/quic/src/server.rs:145-157`):
  - ring provider, explicitly (`:147`).
  - TLS 1.3 only (`:149`).
  - Client certificates requested but optional, through a custom verifier, `AnyDevice` (`:150`, `adapters/quic/src/device.rs:526-580`).
  - One certificate: the host's (`:151`).
  - `max_early_data_size = u32::MAX`, so 0-RTT is accepted (`:152`; quinn requires 0 or `u32::MAX`).
  - Session storage is rustls's default: a stateful in-memory cache of 256 entries, no ticket encryption key (rustls 0.23.46 `src/server/builder.rs:113`, with the default `NeverProducesTickets` ticketer at `:116`).
- **Client config** (`adapters/quic/src/client.rs:77-104`):
  - ring, TLS 1.3 only (`:78-80`).
  - Host trust, one of two modes (`:81-90`, see 2.2).
  - Device certificate as the TLS client certificate when given (`:91-97`).
  - `enable_early_data = true` (`:99`).
- **Cipher suites and groups:** not set by us, so ring's defaults apply. TLS 1.3 suites: AES-256-GCM-SHA384, AES-128-GCM-SHA256, ChaCha20-Poly1305-SHA256. Key exchange: X25519, P-256, P-384 (rustls 0.23.46 `src/crypto/ring/mod.rs:35,72-77,180-181`). No hybrid post-quantum group: rustls offers X25519MLKEM768 only with the aws-lc-rs provider.
- **Signature schemes:** ring's `SUPPORTED_SIG_ALGS`, through both custom verifiers (`adapters/quic/src/trust.rs:299-304`, `adapters/quic/src/device.rs:574-579`). Both refuse TLS 1.2 signatures (`trust.rs:283-291`, `device.rs:558-566`).
- **ALPN:** none when this packet was written (W8). Since 2026-12-11 native viewers offer `waymore-vp` and the host lists `waymore-vp` and `h3` (section 2.14).
- **Server name:** every host's certificate says `host.post-wayland.invalid` (`adapters/quic/src/lib.rs:23`). The client always connects with that name (`client.rs:65`).
- **Transport parameters:** 10 s idle timeout, 2 s keep-alive (`adapters/quic/src/lib.rs:57-74`). QUIC address validation and NEW_TOKEN use quinn's defaults. quinn's token key is 64 bytes from `rand::rng()`, through HKDF-SHA256, per process (quinn-proto at the pinned rev, `quinn-proto/src/config/mod.rs:396-409`).
- **Framing:** one bidirectional stream carries every VP message except frames. Frames, input copies, audio and the microphone also go as QUIC DATAGRAM frames (`adapters/quic/src/server.rs:89-101,318-327`, `adapters/quic/src/client.rs:154-176`). Input is sent three times: at once, then at +8 ms and +24 ms (`adapters/quic/src/lib.rs:108,110-158`).

### 2.2 The host's certificate and how viewers pin it

- **Key generation:** `rcgen::generate_simple_self_signed` (`adapters/quic/src/trust.rs:212-218`). That is ECDSA P-256 with SHA-256 (rcgen 0.14.10 `src/key_pair.rs:85-86`), from ring's system RNG (getrandom). The validity is rcgen's default, 1975-01-01 to 4096-01-01 (rcgen `src/certificate.rs:84-85`).
- **Storage:** `$XDG_STATE_HOME/post-wayland/host.der` and `host.key` (else `~/.local/state/post-wayland`; `adapters/device-file/src/lib.rs:27-32`). The key is PKCS#8 DER, unencrypted, 0600, in a directory set to 0700 when the key is made (`trust.rs:199-209`, `device.rs:508-520`). On load, the permissions are not checked (`trust.rs:201-203`).
- **Lifetime:** kept across restarts (`host/src/main.rs:127-128`). No rotation mechanism; no revocation of the host key.
- **Published:** the certificate is also written to `$XDG_RUNTIME_DIR/post-wayland/host-cert.der` for this machine's viewers, with `std::fs::write` (umask mode) (`adapters/quic/src/server.rs:172-176`). It is public data.
- **Fingerprint:** SHA-256 of the whole certificate DER, not of the public key (`trust.rs:220-222`, `device.rs:504-506`). Shown as 64 hex digits in groups of four (`trust.rs:235-238`). `hostctl pair` prints it next to the code (`viewers/hostctl/src/main.rs:336-345`).
- **Two pinning modes** (`client.rs:81-90`):
  - `Trust::Cert`: the host's certificate as the only root in a rustls `RootCertStore`. webpki then checks the chain to that anchor, the server name and validity, and TLS checks the CertificateVerify signature.
  - `Trust::Fingerprint`: a custom `ServerCertVerifier`, `Pinned`, accepts the end-entity certificate whose SHA-256 matches (`trust.rs:267-281`). It ignores the server name, intermediates and validity dates. The handshake signature is still checked against the certificate's key (`trust.rs:293-300`).
- **Which mode** (`trust.rs:341-360`), in this order: `--cert FILE`; `--fingerprint HEX` (which is written to `known_hosts`, replacing what was there for that address, `:348-350`); a fingerprint remembered for the address; this machine's `host-cert.der`. There is no blind TOFU: with none of these, connecting fails.
- **known_hosts:** `$XDG_CONFIG_HOME/post-wayland/hosts`, one `address fingerprint` per line, at most 256 (oldest dropped), keyed by IP:port, 0600 (`trust.rs:307-335`).

### 2.3 Device certificates and client authentication

- **Key generation:** the same rcgen call with the name `device.post-wayland.invalid` (`adapters/quic/src/device.rs:469-474`). ECDSA P-256, self-signed, valid 1975 to 4096.
- **Storage:** `$XDG_CONFIG_HOME/post-wayland/device.der` and `device.key` (else `~/.config/post-wayland`), 0600, directory 0700 (`device.rs:456-466,478-483`). Unencrypted, never rotated.
- **In the handshake:** the device presents it as the TLS client certificate (`client.rs:91-97`). The host's `AnyDevice` verifier:
  - offers client auth but doesn't require it (`device.rs:537-543`);
  - accepts any certificate without parsing it (`device.rs:549-556`);
  - checks the CertificateVerify signature over the transcript with the certificate's key (`device.rs:568-575`).
- **Device identity:** the device key is SHA-256 of the leaf certificate DER the TLS session reports (`device.rs:583-595`). The transport tells the session the key before any of the device's messages (`adapters/quic/src/server.rs:256-271`).
- **Admission is in the session, not in TLS.** An unpaired or certificate-less client completes the TLS handshake. The session then closes it at its Hello, unless the Hello brings a valid credential (`modules/session/src/lib.rs:1059-1076`).

### 2.4 Admission and pairing (`modules/identity`, pure)

The Hello carries `local_proof` (bytes) and `pairing_code` (string) (`proto/schema/vp.proto:419-420`), each at most 64 bytes (`proto/src/vp.rs:725`). `Identity::admit` (`modules/identity/src/lib.rs:139-173`) decides:

1. No device key: refused (`:140`).
2. Expired codes are dropped (`:141`).
3. **A paired key is admitted with its stored role, and the credentials are ignored** (`:142-144`).
4. Otherwise, a proof equal to the local proof pairs the key as control (`:145-146`).
5. Otherwise, a code matching a pending code pairs the key with the code's role and name, and uses the code up (`:147-153`).
6. A wrong code adds to a counter shared by all clients. At 5 failures, every pending code is voided and the counter resets (`:154-161`).
7. At 256 paired devices, pairing is refused (`:166-168`).

Details:

- **Comparison:** `same()`, which folds XOR over equal lengths, and returns early only on a length mismatch (`:211-213`). Codes are upper-cased with non-alphanumerics removed first (`:206-208`).
- **Pairing codes** (`new_code`, `:177-191`): the first 10 bytes of SHA-256(seed ‖ "pairing code" ‖ counter as u64 LE), base32, so 16 characters and 80 bits, shown as `XXXX-XXXX-XXXX-XXXX`. They are good for 5 minutes (`:34`), at most 8 pending (the oldest is dropped, `:32,185-187`), and single use. Minting needs a control device (`modules/session/src/v0.rs:702-709,792-799`).
- **Seed:** 32 bytes from `/dev/urandom`, read fresh at each host start (`host/src/main.rs:68-73,108`). Kept only in memory.
- **The local proof:** 32 bytes from `/dev/urandom` at each host start (`host/src/main.rs:105`). Written to `$XDG_RUNTIME_DIR/post-wayland/local-proof`, 0600, directory 0700 (`host/src/main.rs:106-107`, `adapters/quic/src/device.rs:486-496`). It doesn't change while the host runs.
- **Binding:** neither the code nor the proof is bound to the TLS channel (no exporter, no MAC over the transcript). They are bearer secrets sent inside a channel whose server end is pinned. The client end is whichever key the TLS session carries.
- **Who sends the proof:** the reference viewer, `hostctl`, the C SDK and the probe read `$XDG_RUNTIME_DIR/post-wayland/local-proof` if present, and send it in every Hello to whatever host they connect to (`viewers/reference-linux/src/main.rs:123-128,197`, `viewers/hostctl/src/main.rs:282,286-295`, `sdk/viewer/capi/src/lib.rs:385,432`, `sdk/viewer/src/lib.rs:965-977`). See W2. **Changed 2026-12-09:** only to a host on this machine (section 3, the fixes).
- **Rate limiting:** the QUIC listener allows each source address 20 handshakes in a burst, refilled at 1/s. IPv6 counts by /64, loopback is exempt, and at most 4096 addresses are tracked, the least recently heard forgotten first (`adapters/quic/src/limit.rs:350-391`, applied at `adapters/quic/src/server.rs:186-193`).

### 2.5 Roles and revocation

- **View-only:** a view device's messages are dropped except Hello, FrameAck, ScreenReader, AudioPreference, A11yGeometry, WindowShown and Control (`modules/session/src/lib.rs:1130-1146`). Its control requests get an error (`modules/session/src/v0.rs:702-707`). Input, clipboard, the microphone, sizes and layout are dropped.
- **Control-only clients** (`hostctl`): Hello with `control_only` (`proto/schema/vp.proto:412`). They go through the same admission first (`modules/session/src/lib.rs:1065-1081`).
- **Revocation** (`hostctl revoke ID`, `modules/session/src/v0.rs:818-828`): removes the key matching a hex prefix (exactly one match required, `modules/identity/src/lib.rs:195-202`), stores the list, and closes every live connection whose device key matches. A later resumed TLS session from that device still carries its key, and admission refuses it as unpaired.
- **Persistence:** `$XDG_STATE_HOME/post-wayland/devices`, one line per device: hex key, role, paired time, name. Written to `devices.new` (0600), fsynced, then renamed (`adapters/device-file/src/lib.rs:67-121`). No integrity protection beyond file permissions.

### 2.6 0-RTT reattach and resumption

- **Client:** one `Client` (one rustls config, so one in-memory session cache) per viewer process, reused across reconnects (`viewers/reference-linux/src/main.rs:119`, `adapters/quic/src/client.rs:34-41`). If it holds a ticket, `connect` returns a connection at once (`into_0rtt`, `client.rs:66-69`). Everything the write task sends before the handshake completes is early data. That includes the Hello with proof and code, any Input (on the stream and as datagrams), and Microphone datagrams (`client.rs:154-176`). `hostctl` makes a new client per run, so it never sends 0-RTT (`viewers/hostctl/src/main.rs:283`).
- **Server:** accepts 0-RTT (`server.rs:252-255`). If the resumed session carries a client certificate, the device key is taken from it at once, without waiting for the handshake (`:258-264`). Messages then reach the session immediately. Input datagrams are passed on once a Hello has been seen, not once the handshake is confirmed (`:276-277,318-319`).
- **Tickets:** rustls's stateful tickets (session ids in the 256-entry server cache), advertised with a 24 h lifetime (rustls 0.23.46 `src/server/tls13.rs:1359`). Resumption calls `session_storage.take`, so each ticket can be used once per host process (`src/server/tls13.rs:121-136`). That single use is the only anti-replay for early data. Nothing in our code depends on it explicitly or tests it.
- **Changed 2026-12-09:** only the Hello is acted on before the handshake completes (W5 in section 3, the fixes).
- **Docs and code disagreed:** `docs/design/session-semantics.md:131` and `adapters/quic/src/server.rs:247-251` say replayed early data "is a Hello", which is harmless. The client can put more than a Hello in early data (above).

### 2.7 Connection migration and path memory

- Migration is quinn's default, on (quinn-proto `src/config/mod.rs:244`). Our code doesn't change it. Path validation is quinn's.
- The host remembers RTT, congestion window and loss per source **IP address**, not per device, and uses them to seed the next connection from that IP (`adapters/quic/src/server.rs:46-67,196-207,311`). The comment at `:50` says "Keyed by address until Stage 2's device identity"; it is still keyed by address.

### 2.8 Local VP over a Unix socket (`adapters/vp-local`)

- No TLS. The socket is at `$XDG_RUNTIME_DIR/post-wayland/viewer.sock`, and its directory is set to 0700 (`adapters/vp-local/src/lib.rs:62-64,185-195`).
- On accept, the peer's uid from `SO_PEERCRED` must equal the host's uid, else the connection is dropped (`:205-210`).
- **The device key** is SHA-256("post-wayland local viewer of user " ‖ decimal uid) (`:67-72`), pushed as the connection's key (`:226`). It is the same for every local connection of that user, and it is predictable.
- **Docs and code disagree:** `docs/design/local-vp.md:11` says local viewers are admitted by the local proof. By `modules/identity/src/lib.rs:142-144`, once that uid's key has been paired (stored in `devices`, across restarts), later local connections are admitted on the peer uid alone, with no proof.

### 2.9 `hostrun --ssh` bootstrap (`tools/hostrun`)

1. The local half runs `ssh TARGET -- hostrun --serve-ssh …` (`tools/hostrun/src/main.rs:281-292`).
2. The remote half reads the address SSH arrived on from `SSH_CONNECTION` (`:236-243`) and refuses if it's public (not loopback, RFC 1918, RFC 6598, link-local or IPv6 unique local) unless `--allow-public` (`:247-264`). It starts `pw-host --listen ARRIVED:PORT` if no host runs (`:114-127`). It prints one line: `waymore-endpoint ADDR CERT_HEX PROOF_HEX`, where ADDR is where the host listens, or the arrival address if it listens on every address (`:271-277`). It reads the certificate from `host-cert.der` and the proof from `local-proof` (`:209-229`). It refuses if the running host listens only on loopback and SSH didn't arrive there, and applies the public check to ADDR too.
3. The local half parses that line from SSH's stdout (`:293-305`). It refuses a loopback ADDR unless the target is this machine (SSH through a tunnel, `:306-308`). It writes `$XDG_RUNTIME_DIR/post-wayland/remote/HOST.der` and `HOST.proof` (`:309-316`): the directory is set to 0700, the proof file is written with the umask mode and then set to 0600.
4. It execs `pw-viewer --connect ADDR --cert HOST.der --proof-file HOST.proof` (`:321-324`). The viewer pins that certificate (`Trust::Cert`) and sends the remote proof, so its device pairs as control on the remote host.

Trust: SSH authenticates the remote machine and the user. The certificate and proof are only as authentic as SSH's channel. After this, the viewer's device stays paired (as control) on the remote host after SSH ends and after the proof changes.

### 2.10 Activation tokens

- **Purpose:** an app may take focus only with a token minted from the user's recent input (decision 28).
- **Seed:** `random_seed()` hashes `SystemTime::now()` with std's `RandomState`, that is SipHash-1-3 under per-process keys from the OS, giving 64 bits (`host/src/main.rs:75-80`, passed at `:169`, stored by `modules/session/src/lib.rs:765-768`).
- **Minting** (`modules/session/src/v0.rs:378-403`): only if the driving viewer sent input within 10 s (`:12-14,380-386`). The token is `xxh3_64_with_seed(n, seed) ‖ xxh3_64_with_seed(n, rotl(seed,32) ^ 0x9e3779b97f4a7c15)` in hex, where `n` is a counter (`:386-392`). Tokens live 30 s, at most 16 per app (`modules/session/src/lib.rs:411`).
- **Who gets them:** apps (`RequestActivationToken`, `v0.rs:507-510`) and control devices (`MintActivationToken`, `v0.rs:786-791`; `hostrun` passes it as `XDG_ACTIVATION_TOKEN`).
- **Spending:** the token is removed from a `BTreeMap` by lookup (`v0.rs:407-410`). Any app may spend any token; tokens aren't bound to an app.
- See W1: xxh3 is not a PRF, and one observed token may give away the seed. **Changed 2026-12-09:** HMAC-SHA256 under a 32-byte key from `/dev/urandom` (section 3, the fixes).

### 2.11 The AP app socket

- `$POST_WAYLAND_SOCKET` or `$XDG_RUNTIME_DIR/post-wayland/host.sock` (`adapters/ap-socket/src/lib.rs:62-66`).
- The parent directory is created and set to 0700; a stale socket is removed (`:282-294`).
- No uid check on accept, unlike local VP. The peer pid is read only to name the program and to recognise system clients (`:300-310`).
- **System clients** (the permission prompt, which can decide capability requests) are recognised by pid: the host registers its child's pid before telling it to connect (`:121-160`).

### 2.12 Stored grants (`modules/permissions`, `adapters/device-file`)

- Plain text in `$XDG_STATE_HOME/post-wayland/grants`: app id, capability, scope apps, program (`adapters/device-file/src/lib.rs:51-64,131-140`).
- Written whole, 0600, renamed (`:114-121`).
- No cryptography. Integrity rests on file permissions and the same-user assumption.

### 2.13 Handshake fuzzing

- **`pw_quic::fuzz::tls_handshake`** (`adapters/quic/src/fuzz.rs:1-14`) runs a real device and the real host handshake in process, on quinn-proto endpoints built from `client::config` and `server::config`. Each datagram is passed, dropped, corrupted, cut, repeated, forged or misdirected as the input says. The device presents its own certificate, none, or another device's.
  - **What must hold:** no panic, and a connected host reads exactly the key the device presented, or none.
  - **Where it runs:** on stable over 300 seeded scripts (`adapters/quic/tests/handshake_fuzz.rs`), and as the cargo-fuzz target `tls_handshake` (`fuzz/Cargo.toml:59-60`).
- **`pw_testkit::fuzz::handshake`** (`testkit/src/fuzz.rs:71-75`) fuzzes admission in the session core: a device key or none, and any first message. Nothing may be admitted without the proof or the pending code. It runs as `fuzz/fuzz_targets/handshake.rs` and in `testkit/tests/fuzz_smoke.rs`.
- **Not covered:** 0-RTT and resumption are not exercised by the TLS fuzzer as far as we can tell (it runs fresh handshakes), and migration isn't either.

### 2.14 Browsers: VP over WebTransport (`adapters/quic/src/web.rs`, 2026-12-11)

Stage 4's web viewer; the design is in `docs/design/web-viewer.md`. New mechanisms to review:

- **Routing.** The same endpoint and port; the TLS config offers ALPNs `waymore-vp` and `h3`. An `h3` connection is handed to wtransport 0.7.2 (WebTransport over HTTP/3, on the connection quinn accepted). Browsers do no 0-RTT here: their session starts after the handshake.
- **The host's certificate for browsers.** Browsers pin by hash only certificates valid at most 14 days. The host issues one from its own key (the same ECDSA P-256 key as its long-lived certificate), valid from an hour before to 13 days after issue, and issues it again in the certificate resolver when fewer than 4 days are left. The resolver picks it when the ClientHello offers `h3`, and the host's long-lived certificate otherwise. Its SHA-256 is written in hex to `web-cert-hash` beside `host-cert.der`. The host still sends a CertificateRequest to browsers (one TLS config for both ALPNs); they present none.
- **A browser's device proof.** No client certificates over WebTransport, so the CONNECT request's path carries `/vp?k=<65-byte P-256 point>&t=<ms since epoch>&s=<64-byte r‖s>`, hex. The signature is ECDSA P-256 with SHA-256 over `"waymore web device v1\0" ‖ SHA-256(host certificate for browsers) ‖ t (u64 big-endian)`, by a WebCrypto key the page makes non-extractable. The host accepts the current or the previous certificate hash, a time within 120 s of its clock, a signature that verifies (ring, `ECDSA_P256_SHA256_FIXED`), and one it hasn't seen among the last 1,024. The device key is SHA-256 of the 65-byte point. Without a valid proof, the browser connects as an unknown device, which the session refuses unless pairing is off. After that, admission, pairing codes and roles are as in 2.4 and 2.5.
- **Tests:** `adapters/quic/src/web.rs` (proofs refused for replay, another certificate, time and a swapped key; the replay memory's bound; the certificate's validity and reissue) and `testkit/tests/web.rs` (end to end, with a paired browser key, none, an unpaired one and a wrong pinned hash).

## 3. Known weaknesses and suspicions

Each item is a suspicion for you to confirm or dismiss. They were written against the code before any fixes. Since then (2026-12-09) we have fixed five and corrected the docs for two more. The line numbers below are the originals; the fixes are listed here so you can review them too:

- **W1, fixed.** Tokens are now the first 128 bits of HMAC-SHA256 (RFC 2104, built on `sha2`) of the count, under a 32-byte key `pw-host` reads from `/dev/urandom` (`modules/session/src/v0.rs`, `hmac_sha256`; `host/src/main.rs`, `with_token_key(random_bytes()?)`). The xxh3 seed and its time-and-hasher source are gone. Checked against Python's `hmac` for a 32-byte key; a session test checks tokens change with the key. Lookup is still a `BTreeMap` lookup, not constant time.
- **W2, fixed.** The default local proof is only sent to a host on this machine: over the local socket, or to a loopback address (`pw_quic::device::local_proof_for`, used by the reference viewer, `hostctl` and the C SDK's `pw_viewer_connect_with_code`). An explicit `--proof-file` (what `hostrun --ssh` passes for the other machine's own proof) is still sent. Unit test: loopback v4 and v6 get it; LAN, private and global addresses don't.
- **W5, fixed in part.** On a 0-RTT connection the host now acts only on the Hello before the handshake completes. Later stream messages and all datagrams (input, the microphone) wait for it (`adapters/quic/src/server.rs`, the `handshaken` watch). A contract test (`testkit/tests/contracts.rs`, `early_data_beyond_the_hello_waits_for_the_handshake`) resumes through a proxy that holds the device's packets after the host's first answer: the Hello arrives, the input doesn't until the handshake is let through. Removing either gate fails it. A replayed Hello still reaches the session (a new viewer, then admission by the resumed session's key). Replay protection is still rustls's default single-use tickets.
- **W7, fixed.** A connection that hasn't said Hello within 10 s is closed (`HELLO_WITHIN_US`, `modules/session/src/lib.rs`, `close_silent`, with a wake at the deadline). Viewers and control clients that said Hello are kept. Session test included.
- **W9, docs corrected.** `docs/design/local-vp.md` now says that after the first pairing, later local connections are admitted by the kernel's uid alone. That is the stated same-user trust; the code is unchanged.
- **W10, docs corrected.** The comments and help text now describe the kept host key and what `--devices off` admits.
- **W8, fixed (2026-12-11).** Native viewers offer ALPN `waymore-vp`; the host lists it and `h3`, for browsers on WebTransport (section 2.14), and routes each connection by the ALPN negotiated (`adapters/quic/src/server.rs`, `route`). QUIC's strict ALPN means a client offering none is refused.
- **Unchanged:** W3, W4, W6, W11 to W16. W6 is the intended trade (guessing voids codes: pairing can be blocked, not broken).

- **W1. Activation tokens may be forgeable from one observed token.** `xxh3_64_with_seed` on an 8-byte input (xxhash-rust 0.8.21 `src/xxh3.rs:660-674`) works in three steps. It mixes the seed with an invertible map, XORs the input with (constants − seed), and applies `strong_avalanche`, which is a bijection. So an app holding one token, and guessing the small counter `n`, can probably recover the 64-bit seed and mint every later token. Evidence: `modules/session/src/v0.rs:386-392`, seed at `host/src/main.rs:75-80`. Impact: focus stealing. The token is also matched by non-constant-time `BTreeMap` lookup (`v0.rs:408`). Both halves come from the same 64-bit seed, so the 128-bit token holds at most 64 bits of secret.
- **W2. The local proof is sent to every host a viewer connects to.** The reference viewer, `hostctl`, and the C SDK's `pw_viewer_connect_with_code` read this machine's proof and put it in every Hello, even to a remote host (`viewers/reference-linux/src/main.rs:123-128`, `viewers/hostctl/src/main.rs:282`, `sdk/viewer/capi/src/lib.rs:385`). A malicious or compromised remote host learns it. If the local host listens on the network, that host's operator can then pair any device here as control. The proof is a bearer secret, valid until the local host restarts, and accepted from any address.
- **W3. Pairing secrets aren't bound to the TLS channel or to the intended device.** Codes and the proof are bearer values in the Hello (`modules/identity/src/lib.rs:145-153`). Whoever presents the code first pairs their own key, for example someone who reads the `hostctl pair` line (it prints the fingerprint and the code together, `viewers/hostctl/src/main.rs:342-344`). Should this use channel binding (a TLS exporter) or a PAKE (password-authenticated key exchange, such as CPace or SPAKE2)?
- **W4. `hostrun --ssh` turns the remote host's local proof into a network credential.** The remote host is started on the address SSH arrived on, and a public one is refused without `--allow-public` (narrowed 2026-12-11; it was `0.0.0.0`). Its proof is copied to this machine and kept in a file (`tools/hostrun/src/main.rs:226,313-316`). Anyone who gets that file before the remote host restarts can pair any device as control from anywhere that reaches the port. Also, the proof file is written with the umask mode and only then set to 0600 (`:315-316`; mitigated by its 0700 directory).
- **W5. Early data may carry more than a Hello, and the server acts on it before the handshake completes.** The client sends whatever is queued as 0-RTT: Input stream messages, Input and Microphone datagrams, the proof and the code (`adapters/quic/src/client.rs:66-69,154-176`). The server passes it to the session as soon as the resumed session gives a device key (`adapters/quic/src/server.rs:252-264,276-277`). Replay protection rests only on rustls's single-use stateful tickets in a 256-entry cache (rustls `src/server/tls13.rs:131-133`), which we neither configure nor test. An attacker can still drop the original flight and deliver it later, within the 24 h ticket lifetime. We haven't established whether the viewer SDK actually emits Input before the Welcome on a resumed connection.
- **W6. Pre-authentication denial of service on pairing.** The failure counter is global (`modules/identity/src/lib.rs:154-160`). Any client that finishes a TLS handshake with any self-signed certificate (`adapters/quic/src/device.rs:549-556`) can void every pending code with 5 wrong guesses, and repeat (20 per address in a burst, `adapters/quic/src/limit.rs:350-351`). Loopback is exempt (`limit.rs:365-367`), so another user on the machine isn't limited at all.
- **W7. Unauthenticated connections hold viewer slots.** The session counts a viewer from `ViewerConnected`, before its Hello (`modules/session/src/lib.rs:845-848`), against a limit of 32 (`modules/session/src/lib.rs:414`). We found no timeout for a missing Hello; keep-alive keeps such a connection open (`adapters/quic/src/lib.rs:65-66`). A few addresses could lock out every real viewer.
- **W8. No ALPN.** Neither side sets `alpn_protocols` (`adapters/quic/src/server.rs:148-152`, `adapters/quic/src/client.rs:79-99`). RFC 9001 §8.1 requires ALPN unless another mechanism agrees the application protocol. Cross-protocol confusion seems unlikely (custom name, pinned keys), but it's a deviation.
- **W9. Local VP admits same-uid processes without the proof after the first pairing.** The uid-derived key is fixed and persisted (`adapters/vp-local/src/lib.rs:67-72`), and paired keys skip the credential check (`modules/identity/src/lib.rs:142-144`). This is consistent with "same user is trusted", but it contradicts `docs/design/local-vp.md:11`. It also means revoking that key only lasts until the next local connection that has the proof.
- **W10. Doc comments and design notes describe an older host key.** `adapters/quic/src/lib.rs:8-9`, `adapters/quic/src/server.rs:126-127` and `docs/design/session-semantics.md:122` say the host makes a certificate per run. `pw-host` keeps one across restarts (`adapters/quic/src/trust.rs:196-209`, `host/src/main.rs:128`). `host/src/main.rs:6` still says "no device auth until Stage 2". The `--devices off` help says "anyone with the certificate" (`host/src/main.rs:51-53`). In fact clients need no certificate at all, only network reach, including other local users over loopback.
- **W11. File permission gaps (low).**
  - `write_private` passes mode 0600 only when it creates a file. An existing file keeps its mode, for example a pre-existing `local-proof` rewritten at each start (`adapters/quic/src/device.rs:515-519`).
  - Key files are loaded without checking their mode (`trust.rs:201-203`, `device.rs:458-460`).
  - The state directory is made with the umask mode by `StateFiles` (`adapters/device-file/src/lib.rs:115`). It is set to 0700 only when the host key is first created (`trust.rs:205`).
  - `private_dir` creates the directory, then changes its mode, which leaves a short window (`device.rs:508-513`).
- **W12. The AP socket has no peer uid check.** It relies on its directory being 0700 (`adapters/ap-socket/src/lib.rs:282-310`). If `--socket` points into a shared directory, the code tries to chmod that directory to 0700 (`:288`). System clients are recognised by pid, which is open to pid reuse around `clients.add(pid)` and `clients.remove(pid)` (`:144,151`).
- **W13. Path memory is keyed by IP, not by device** (`adapters/quic/src/server.rs:59,196-207,311`). An unauthenticated client from the same IP or NAT inherits another device's congestion window and RTT. This is not confidentiality, but it does let a client influence how the host sends.
- **W14. Keystroke timing on the wire.** Each input event leaves as a small datagram repeated at +8 and +24 ms (`adapters/quic/src/lib.rs:108`), plus a stream copy, with no padding or cover traffic. Packet sizes and timing likely reveal typing rhythm to an on-path observer, as with SSH before keystroke obfuscation.
- **W15. No post-quantum key exchange.** The ring provider has no hybrid group (rustls `src/crypto/ring/mod.rs:180-181`). Recorded sessions could be decrypted later by a quantum adversary.
- **W16. Long-lived keys with no rotation or expiry.** Host and device certificates are valid until the year 4096 (rcgen `src/certificate.rs:84-85`). There is no rotation, and device keys have no passphrase. Revocation exists for devices (`modules/session/src/v0.rs:818-828`) but not for the host key: a stolen host key impersonates the host to every device that pinned it.

## 4. Questions for the reviewer

1. Is "TLS 1.3 with self-signed certificates, pinned by SHA-256 of the DER on the client and identified by SHA-256 of the DER on the host" sound as used? Would raw public keys (RFC 7250), or pinning the SubjectPublicKeyInfo, be better? The plan's risk table names these as preferred (`docs/plan.md:671`).
2. `AnyDevice` accepts any client certificate and leaves authorization to the session (`adapters/quic/src/device.rs:526-580`). Is there a risk in rustls's handling of a certificate we never parse (only the signature check parses it)?
3. Pairing (W3): channel binding with a TLS exporter, a PAKE, or a short authentication string the user compares? Which do you recommend, given the user types a code from one screen into another device?
4. Is an 80-bit single-use code, valid 5 minutes, with a global 5-failure void, the right trade-off? Should the void be per source instead, to avoid W6?
5. 0-RTT (W5): should early data be limited to the Hello (the server holds other messages until the handshake is confirmed, or the client sends nothing else early)? Is relying on rustls's stateful single-use tickets acceptable, and should we pin that configuration explicitly?
6. The local proof (W2, W4, W9): should a viewer send it only to a host on the same machine (loopback or the local socket)? Should the host accept it only on loopback and local VP? Should `hostrun --ssh` mint a one-time pairing code over SSH instead of copying the long-lived proof?
7. Activation tokens (W1): we plan to replace xxh3 with HMAC-SHA-256, or with 128 bits straight from the OS RNG kept in a table. Any objection? Their only power is focus.
8. Seed derivations: pairing codes come from SHA-256(seed ‖ label ‖ counter) (`modules/identity/src/lib.rs:179-184`). The core is pure, so it can't call an RNG itself. Is this acceptable, or should the shell pass in fresh OS randomness for each code?
9. Traffic analysis (W14): is it worth padding input datagrams or sending at a fixed cadence while typing, given the latency budget (typing within RTT + a few ms)?
10. Key storage: is an unencrypted PKCS#8 key in `~/.config` acceptable for Stage 2, given the same-user threat model? Should device keys move to a platform keystore or TPM later?
11. Migration and NAT rebinding: do you see a risk in leaving quinn's migration on with the device bound only at the handshake?
12. Is there anything in the custom `ServerCertVerifier` (`adapters/quic/src/trust.rs:267-305`) beyond the ignored name and dates that we should know about? For example, accepting any intermediates list.
13. Browsers (2.14): is a signature in the CONNECT path, bound to the pinned certificate's hash and a time, with a bounded replay memory, adequate in place of channel binding (the browser can't reach a TLS exporter)? Is reusing the host's key for the 13-day certificate acceptable?

## 5. How to run it

Builds need Rust (the project uses cargo 1.99) on Linux. All commands run from the repository root.

```sh
# The binaries the end-to-end tests drive (scripts/ci.sh:11)
cargo build --locked -p pw-host -p pw-viewer-linux -p pw-hostctl -p pw-hostrun -p pw-prompt

# Identity core: admission, codes, guessing, revocation, property test
cargo test -p pw-identity

# Transport: fingerprints, host and device key persistence, the rate limiter,
# and the TLS handshake fuzzer on stable (300 seeded scripts)
cargo test -p pw-quic
cargo test -p pw-quic --test handshake_fuzz

# End to end with the real host and hostctl: unpaired refused, wrong code,
# view-only can't click, revocation cuts off, restart keeps key and pairings,
# local VP with and without the proof (testkit/tests/devices.rs:93,249,335)
cargo test -p pw-testkit --test devices

# hostrun --ssh with a stand-in ssh (testkit/tests/remote.rs)
cargo test -p pw-testkit --test remote

# Fuzz bodies on stable, including the session's admission target
cargo test -p pw-testkit --test fuzz_smoke

# Under cargo-fuzz (nightly), memory-capped as CI does (scripts/ci.sh:53-57)
cd fuzz
../scripts/capped.sh 4G cargo +nightly fuzz run handshake -- -max_total_time=300 -rss_limit_mb=2048
../scripts/capped.sh 4G cargo +nightly fuzz run tls_handshake -- -max_total_time=300 -rss_limit_mb=2048
```

By hand, across two machines (`README.md:30,36`):

```sh
# On the host machine
target/debug/pw-host --listen 0.0.0.0:4433    # logs the fingerprint at startup
target/debug/hostctl pair                     # add --view-only for a watching device
# prints the code, and on stderr: pw-viewer --connect <this machine>:4433 --fingerprint … --pair CODE

# On the other machine
target/debug/pw-viewer --connect HOST:4433 --fingerprint XXXX-… --pair CODE
target/debug/pw-viewer --connect HOST:4433    # later: the fingerprint is remembered

# Back on the host
target/debug/hostctl devices
target/debug/hostctl revoke ID                # the viewer is closed at once

# One-command remote over SSH
target/debug/hostrun --ssh me@box -- foot
```

Files to look at on a test machine:

- Host: `$XDG_STATE_HOME/post-wayland/{host.der,host.key,devices,grants}` and `$XDG_RUNTIME_DIR/post-wayland/{host-cert.der,local-proof,host-listen,host.sock,viewer.sock}`.
- Device: `$XDG_CONFIG_HOME/post-wayland/{device.der,device.key,hosts}`.
- Setting `SSLKEYLOGFILE` does nothing: no key log is configured, so traffic decryption for analysis needs a code change.
