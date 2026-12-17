#!/bin/sh
# buf, for the schema's compatibility check (cargo xtask check-schema),
# pinned by version and checksum, into /usr/local/bin (run as root).
set -eu
tmp=$(mktemp)
curl -sSfL -o "$tmp" https://github.com/bufbuild/buf/releases/download/v1.76.0/buf-Linux-x86_64
echo "a5207dc47826c273d84ce310b803e802c44d5de7d00e999ab3f240905696a0b8  $tmp" | sha256sum -c - >/dev/null
install -m 755 "$tmp" /usr/local/bin/buf
rm -f "$tmp"
