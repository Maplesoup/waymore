//! The C header is generated from the C ABI and kept in the repository;
//! this fails if it's out of date. `PW_UPDATE_HEADERS=1` rewrites it.

#[test]
fn the_c_header_is_current() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let config = cbindgen::Config::from_file(format!("{dir}/cbindgen.toml")).expect("cbindgen.toml");
    let mut generated = Vec::new();
    cbindgen::Builder::new()
        .with_config(config)
        .with_src(format!("{dir}/src/lib.rs"))
        .generate()
        .expect("generating the header")
        .write(&mut generated);
    let path = format!("{dir}/include/pw_viewer.h");
    if std::env::var_os("PW_UPDATE_HEADERS").is_some() {
        std::fs::write(&path, &generated).expect("writing the header");
    }
    let current = std::fs::read(&path).unwrap_or_default();
    assert!(current == generated, "include/pw_viewer.h is out of date: run PW_UPDATE_HEADERS=1 cargo test -p pw-viewer-capi --test header");
}
