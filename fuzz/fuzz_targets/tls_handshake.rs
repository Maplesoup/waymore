#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| pw_quic::fuzz::tls_handshake(data));
