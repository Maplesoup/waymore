//! Generates the wire types from schema/*.proto with protox (pure Rust, so the
//! build needs no protoc), and writes the descriptor set the conformance suite
//! reads.

// Build scripts run at compile time, outside the core.
#![allow(clippy::disallowed_methods)]

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let files = ["schema/common.proto", "schema/ap.proto", "schema/vp.proto"];
    for f in files {
        println!("cargo:rerun-if-changed={f}");
    }
    let descriptors = protox::compile(files, ["schema"])?;
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR")?);
    std::fs::write(out.join("descriptors.bin"), prost::Message::encode_to_vec(&descriptors))?;
    // `bytes` fields decode as slices of the received buffer: pixels aren't copied.
    prost_build::Config::new().bytes(["."]).compile_fds(descriptors)?;
    Ok(())
}
