#!/usr/bin/env bash
# Builds SDL 3 with the waymore video driver, against this tree's libap,
# into target/sdl (nothing installed), and the test apps beside it.
#
#   backends/sdl/build.sh [debug|release]   (libap's profile; default debug)
#
# SDL comes from its release tarball, checked against a pinned SHA-256. The
# drivers (video/ and audio/) are copied in and sdl-<version>.patch wires
# them into SDL's build. Wayland and X11 are left out: this SDL needs neither.
set -euo pipefail

VERSION=3.4.22
SHA256=60311d7eb782ba4db8dcf29c01c25e04071973a464a31dd96016dcdbe3ec9427
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
profile=${1:-debug}
out=$root/target/sdl
src=$out/SDL3-$VERSION

libap=$root/target/$profile/libpw_libap.so
if [ ! -f "$libap" ]; then
	echo "build.sh: $libap missing (cargo build -p pw-libap${profile/debug/})" >&2
	exit 1
fi
mkdir -p "$out"
tarball=$out/SDL3-$VERSION.tar.gz
if [ ! -f "$tarball" ] || ! echo "$SHA256  $tarball" | sha256sum -c --quiet - 2>/dev/null; then
	# Exit 2: no SDL to build (offline), as distinct from a failed build.
	curl -sSfL -o "$tarball.part" "https://github.com/libsdl-org/SDL/releases/download/release-$VERSION/SDL3-$VERSION.tar.gz" || {
		echo "build.sh: couldn't download SDL $VERSION" >&2
		exit 2
	}
	echo "$SHA256  $tarball.part" | sha256sum -c --quiet -
	mv "$tarball.part" "$tarball"
fi
# A fresh tree each time the driver or patch is newer than the last build.
stamp=$out/.patched
if [ ! -f "$stamp" ] || [ -n "$(find "$here/video" "$here/audio" "$here/sdl-$VERSION.patch" -newer "$stamp" -print -quit)" ]; then
	rm -rf "$src"
	tar -xzf "$tarball" -C "$out"
	cp -r "$here/video" "$src/src/video/waymore"
	cp -r "$here/audio" "$src/src/audio/waymore"
	patch -s -d "$src" -p1 < "$here/sdl-$VERSION.patch"
	touch "$stamp"
fi
cmake -S "$src" -B "$out/build" -DCMAKE_BUILD_TYPE=Release \
	-DSDL_WAYMORE=ON -DSDL_WAYMORE_INCLUDE_DIR="$root/lib/ap/include" -DSDL_WAYMORE_LIBRARY="$libap" \
	-DSDL_WAYLAND=OFF -DSDL_X11=OFF -DSDL_KMSDRM=OFF -DSDL_OPENGL=OFF -DSDL_OPENGLES=OFF -DSDL_VULKAN=OFF \
	-DSDL_UNIX_CONSOLE_BUILD=ON -DSDL_STATIC=OFF -DSDL_TESTS=OFF -DSDL_EXAMPLES=OFF -DSDL_INSTALL=OFF >"$out/configure.log"
cmake --build "$out/build" -j"$(nproc)" >"$out/build.log"
# The test apps, against this SDL.
for app in "$here"/tests/*.c; do
	name=$(basename "$app" .c)
	cc -O2 -Wall -Werror -o "$out/$name" "$app" -I"$src/include" -L"$out/build" -lSDL3 -Wl,-rpath,"$out/build"
	# The same app on the system's SDL, for running through the Wayland bridge.
	cc -O2 -Wall -Werror -o "$out/$name-system" "$app" -I"$src/include" -lSDL3
done
echo "$out/build/libSDL3.so"
