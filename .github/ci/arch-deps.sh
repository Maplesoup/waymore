#!/bin/sh
# What scripts/ci.sh needs on Arch Linux (the developers' system, so CI
# builds against the same FFmpeg, Opus and PipeWire): run as root in an
# archlinux container (.github/workflows/ci.yml; locally,
# .github/ci/local.sh). Tools the tests skip without (sway, Chromium,
# GNOME Shell...) aren't installed.
set -eu
pacman -Syu --noconfirm --needed \
    base-devel git clang pkgconf cmake ninja \
    rust rust-wasm wasm-bindgen cargo-deny \
    ffmpeg opus pipewire alsa-lib libxkbcommon libdrm libva mesa systemd-libs \
    libx11 libxcb wayland dbus python
