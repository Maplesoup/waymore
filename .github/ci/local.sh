#!/bin/sh
# Runs CI as GitHub does (.github/workflows/ci.yml's check job), in an
# archlinux container on this machine, on the working tree (tracked and
# untracked files, as git sees them; not target/). Cargo's downloads and the
# build are kept in volumes between runs. With --keep-going, every test
# binary runs after a failure (cargo test --no-fail-fast) instead of CI
# stopping at the first.
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
engine=$(command -v docker || command -v podman)
keep_going=${1:-}
exec "$engine" run --rm -v "$root:/src:ro" -v waymore-ci-cargo:/cargo -v waymore-ci-target:/work/target \
    -e CARGO_HOME=/cargo -e KEEP_GOING="$keep_going" \
    docker.io/library/archlinux:latest sh -euc '
        sh /src/.github/ci/arch-deps.sh >/dev/null
        sh /src/.github/ci/buf.sh
        git config --global --add safe.directory "*"
        (cd /src && git ls-files -z -co --exclude-standard | tar --null --ignore-failed-read -T - -cf -) | (cd /work && tar xf -)
        id ci >/dev/null 2>&1 || useradd -m ci
        chown -R ci /work /cargo
        if [ "$KEEP_GOING" = --keep-going ]; then
            sed -i "s/^cargo test --workspace --locked$/cargo test --workspace --locked --no-fail-fast/" /work/scripts/ci.sh
        fi
        su ci -c "cd /work && PATH=/usr/local/bin:\$PATH CARGO_HOME=/cargo scripts/ci.sh"
    '
