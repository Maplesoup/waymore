#!/usr/bin/env bash
# The checks CI runs on the Stage 1 workspace (the spike in spike/ is
# separate and exempt). Run it before pushing.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
# The binaries the end-to-end tests drive, first (golden images,
# coexisting, hostctl, devices, remote, chaos) (a stale one speaks an older protocol draft).
cargo build --locked -p pw-bridge-wayland -p pw-portal -p pw-viewer-linux -p pw-hostctl -p pw-hostrun -p pw-host -p pw-prompt -p pw-mcp -p pw-probe
# The winit backend's test app (testkit/tests/toolkits.rs).
cargo build --locked -p pw-winit --example checkers --example transfer --example a11y
cargo build --locked -p pw-winit-twin
cargo build --locked -p pw-desktop-window --example scripted_ime
# SDL with the waymore video driver (testkit/tests/toolkits.rs runs an SDL app on
# it, and through the bridge): built from SDL's pinned release tarball.
if command -v cmake >/dev/null && command -v cc >/dev/null; then
    cargo build --locked -p pw-libap
    status=0
    backends/sdl/build.sh >/dev/null || status=$?
    case $status in
        0) ;;
        2) echo "ci: SDL couldn't be downloaded, skipping the SDL driver" >&2 ;;
        *) echo "ci: building SDL with the waymore driver failed (target/sdl/*.log)" >&2; exit 1 ;;
    esac
else
    echo "ci: no cmake or C compiler, skipping the SDL driver" >&2
fi
# wlroots 0.20.3 for the coexisting tests' sway (the system's 0.20.2 can
# leave an X11 window unmapped under load; docs/upstream.md): built from its
# pinned release tarball beside a copy of sway, nothing installed.
if command -v sway >/dev/null && command -v cc >/dev/null; then
    status=0
    scripts/wlroots.sh >/dev/null || status=$?
    case $status in
        0) ;;
        2) echo "ci: wlroots couldn't be downloaded, the sway tests run on the system's" >&2 ;;
        *) echo "ci: building wlroots 0.20.3 failed (target/wlroots/*.log)" >&2; exit 1 ;;
    esac
fi
# The web viewer's page (testkit/tests/web_page.rs runs it in headless
# Chromium): needs Rust's wasm32 target and wasm-bindgen-cli.
if [ -d "$(rustc --print sysroot)/lib/rustlib/wasm32-unknown-unknown" ] \
    && { command -v wasm-bindgen >/dev/null || [ -x "$HOME/.cargo/bin/wasm-bindgen" ]; }; then
    scripts/web.sh >/dev/null
else
    echo "ci: no wasm32 target or wasm-bindgen-cli, skipping the web viewer's page (scripts/web.sh)" >&2
fi
cargo test --workspace --locked
cargo xtask check-arch
# The C ABIs against the last released ones: additions pass, breaks only
# with the ABI version raised (lib/ap/include/pw_ap.abi, sdk/viewer/capi/include/pw_viewer.abi).
cargo xtask check-abi
# The schema against the last released one (proto/schema/baseline.json):
# within a protocol version only additions, by buf's FILE rules. Skipped
# with a note without buf.
cargo xtask check-schema
# The C ABIs: their headers compile as C11 and C++17 with every warning an
# error, and the C examples build against the libraries (the headers are
# checked current by the crates' tests).
if command -v cc >/dev/null && command -v c++ >/dev/null; then
    cargo build --locked -p pw-libap -p pw-viewer-capi
    out=$(mktemp -d)
    cc -std=c11 -Wall -Wextra -Werror -I lib/ap/include lib/ap/examples/hello.c target/debug/libpw_libap.a -lpthread -ldl -lm -o "$out/hello"
    cc -std=c11 -D_POSIX_C_SOURCE=200809L -Wall -Wextra -Werror -I sdk/viewer/capi/include sdk/viewer/capi/examples/tour.c target/debug/libpw_viewer_capi.so -o "$out/tour"
    printf '#include "pw_ap.h"\n#include "pw_viewer.h"\nint main() { return 0; }\n' | c++ -std=c++17 -Wall -Werror -x c++ -fsyntax-only -I lib/ap/include -I sdk/viewer/capi/include -
    rm -r "$out"
else
    echo "ci: no C compiler, skipping the C ABI checks" >&2
fi
if cargo deny --version >/dev/null 2>&1; then
    cargo deny --locked check
else
    echo "ci: cargo-deny isn't installed, skipping licences, sources and advisories (cargo install cargo-deny)" >&2
fi
# Fuzzing (needs nightly and cargo-fuzz): each target for a while. The
# same bodies run on stable in testkit/tests/fuzz_smoke.rs above.
if cargo +nightly fuzz --version >/dev/null 2>&1; then
    for target in messages deframer a11y frames handshake tls_handshake; do
        (cd fuzz && ../scripts/capped.sh "${PW_FUZZ_MEMORY:-4G}" \
            cargo +nightly fuzz run "$target" -- -max_total_time="${PW_FUZZ_SECONDS:-30}" -rss_limit_mb=2048)
    done
else
    echo "ci: no nightly cargo-fuzz, skipping fuzzing runs (the smoke test ran the targets on stable)" >&2
fi
if cargo kani --version >/dev/null 2>&1; then
    # Proofs run capped (memory and time): a harness CBMC can't handle
    # small should fail here, not take the machine. Keep harnesses small
    # (the "bounded state" rule in docs/plan.md, "Code structure").
    timeout "${PW_KANI_SECONDS:-600}" scripts/capped.sh "${PW_KANI_MEMORY:-6G}" cargo kani -p pw-input
else
    echo "ci: Kani isn't installed, skipping proofs (cargo install --locked kani-verifier && cargo kani setup)" >&2
fi
