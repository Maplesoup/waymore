#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| pw_testkit::fuzz::handshake(data));
