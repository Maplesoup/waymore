#!/usr/bin/env bash
# The checks CI runs on the Stage 1 workspace (the spike in spike/ is
# separate and exempt). Run it before pushing.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo xtask check-arch
if cargo deny --version >/dev/null 2>&1; then
    cargo deny --locked check
else
    echo "ci: cargo-deny isn't installed, skipping licences, sources and advisories (cargo install cargo-deny)" >&2
fi
if cargo kani --version >/dev/null 2>&1; then
    cargo kani -p pw-input
else
    echo "ci: Kani isn't installed, skipping proofs (cargo install --locked kani-verifier && cargo kani setup)" >&2
fi
