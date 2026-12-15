#!/usr/bin/env bash
# Builds wlroots 0.20.3 into target/wlroots (nothing installed) for the
# coexisting tests' sway, and copies the system's sway beside it: the tests
# start that copy against it when both are there (testkit/tests/coexisting.rs,
# `Sway`). A copy, as Arch's sway has a file capability (cap_sys_nice, for
# its scheduling priority), which has the loader ignore LD_LIBRARY_PATH; a
# plain copy has none.
#
#   scripts/wlroots.sh
#
# Why: wlroots 0.20.2 (Arch's and Omarchy's as of 2026-12-15) can leave an
# X11 window unmapped for good when its X message comes after its surface's
# commit, as under load; 0.20.3 fixes it (wlroots ee497c4, docs/upstream.md).
# Drop this script once the system's sway is on 0.20.3 or later.
#
# wlroots comes from its release tarball, checked against a pinned SHA-256.
# Meson and Ninja are the system's if it has them, else pinned ones in a
# virtualenv beside the build. Exit 2: nothing to build with (offline), as
# distinct from a failed build.
set -euo pipefail

VERSION=0.20.3
SHA256=461111b1642392c274d09b661147ed53e71e557c096ff63c9ff1ee1831b9fb62
MESON=1.12.1
NINJA=1.13.0
root=$(cd "$(dirname "$0")/.." && pwd)
out=$root/target/wlroots
src=$out/wlroots-$VERSION
lib=$out/build/libwlroots-0.20.so

mkdir -p "$out"
tarball=$out/wlroots-$VERSION.tar.gz
if [ ! -f "$tarball" ] || ! echo "$SHA256  $tarball" | sha256sum -c --quiet - 2>/dev/null; then
	curl -sSfL -o "$tarball.part" "https://gitlab.freedesktop.org/wlroots/wlroots/-/releases/$VERSION/downloads/wlroots-$VERSION.tar.gz" || {
		echo "wlroots.sh: couldn't download wlroots $VERSION" >&2
		exit 2
	}
	echo "$SHA256  $tarball.part" | sha256sum -c --quiet -
	mv "$tarball.part" "$tarball"
fi
[ -d "$src" ] || tar -xzf "$tarball" -C "$out"

if ! command -v meson >/dev/null || ! command -v ninja >/dev/null; then
	tools=$out/tools
	if [ ! -x "$tools/bin/meson" ] || [ ! -x "$tools/bin/ninja" ]; then
		python3 -m venv "$tools"
		"$tools/bin/pip" -q install "meson==$MESON" "ninja==$NINJA" >"$out/tools.log" 2>&1 || {
			echo "wlroots.sh: couldn't install Meson and Ninja (target/wlroots/tools.log)" >&2
			exit 2
		}
	fi
	PATH=$tools/bin:$PATH
fi
if [ ! -f "$out/build/build.ninja" ]; then
	meson setup "$out/build" "$src" --buildtype=release -Dexamples=false -Dxwayland=enabled >"$out/configure.log"
fi
ninja -C "$out/build" >"$out/build.log"
if command -v sway >/dev/null; then
	cp "$(command -v sway)" "$out/sway.part"
	mv "$out/sway.part" "$out/sway"
fi
echo "$lib"
