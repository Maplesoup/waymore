#!/bin/sh
# The crates a viewer on Windows or macOS builds on (the protocol, the pure
# cores, the viewer SDK and its shell, the QUIC transport and the codecs
# and audio that aren't Linux's), checked there: clippy, then their tests.
# Run by .github/workflows/ci.yml's Windows and macOS jobs, and in the
# Windows VM (scripts/windows-vm.sh). The rest of the workspace is Linux's
# (the host, the bridges, the reference viewer's Wayland and X11 adapters).
set -eu
crates="pw-proto pw-arena pw-frame pw-keymap pw-a11y pw-audio pw-status pw-windows pw-input pw-encode
  pw-transport pw-clipboard pw-identity pw-permissions pw-session pw-session-shell pw-viewer-sdk
  pw-viewer-shell pw-fec-rs pw-codec-ruzstd pw-codec-opus-pure pw-audio-cpal pw-quic pw-device-file"
args=""
for c in $crates; do args="$args -p $c"; done
# CMake 4 configures the libopus audiopus_sys bundles (a test's reference)
# only with this.
export CMAKE_POLICY_VERSION_MINIMUM=3.5
cargo clippy --locked --all-targets $args -- -D warnings
cargo test --locked $args
