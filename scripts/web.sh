#!/bin/sh
# Builds the web viewer (docs/design/web-viewer.md) into target/web: the
# viewer compiled to WebAssembly with wasm-bindgen's glue, and the page
# around it (viewers/reference-web/web). Needs Rust's wasm32-unknown-unknown
# target (Arch: rust-wasm) and wasm-bindgen-cli at the version Cargo.lock
# has (cargo install wasm-bindgen-cli --version <it> --locked).
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
out="$root/target/web"
bindgen=$(command -v wasm-bindgen || echo "$HOME/.cargo/bin/wasm-bindgen")
cargo build --release --target wasm32-unknown-unknown -p pw-viewer-web --manifest-path "$root/Cargo.toml"
rm -rf -- "$out"
mkdir -p "$out"
"$bindgen" --target web --no-typescript --out-dir "$out" "$root/target/wasm32-unknown-unknown/release/pw_viewer_web.wasm"
cp "$root"/viewers/reference-web/web/* "$out/"
echo "web viewer: $out"
