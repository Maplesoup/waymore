//! The TLS handshake fuzz target (`pw_quic::fuzz`) on stable: untampered
//! handshakes connect with the key presented, and seeded scripts of dropped,
//! corrupted, cut, repeated and forged datagrams never panic or let the host
//! read another key. cargo-fuzz runs it far longer from `fuzz/`.

use pw_quic::fuzz;

#[test]
fn an_untampered_handshake_connects_with_the_key_presented() {
    for (choice, has_key) in [(0u8, true), (1, false), (2, true)] {
        let outcome = fuzz::run(&[choice]);
        assert!(outcome.connected, "device choice {choice}: {outcome:?}");
        assert_eq!(outcome.key, outcome.presented);
        assert_eq!(outcome.key.is_some(), has_key);
    }
    assert_ne!(fuzz::run(&[0]).key, fuzz::run(&[2]).key, "two devices, two keys");
}

#[test]
fn tampering_never_panics_or_changes_the_key_the_host_reads() {
    let mut state = 0x5eed_u64;
    let mut byte = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state as u8
    };
    let (mut connected, mut refused, mut tampered) = (0, 0, 0);
    for _ in 0..300 {
        let len = usize::from(byte()) % 40 + usize::from(byte() % 4) * 60;
        let script: Vec<u8> = (0..len).map(|_| byte()).collect();
        let outcome = std::panic::catch_unwind(|| fuzz::run(&script)).unwrap_or_else(|_| panic!("panicked on {script:02x?}"));
        tampered += outcome.tampered;
        if outcome.connected {
            assert_eq!(outcome.key, outcome.presented, "on {script:02x?}");
            connected += 1;
        } else {
            refused += 1;
        }
    }
    println!("handshake fuzz: {connected} connected despite tampering, {refused} didn't; {tampered} datagrams tampered with");
    assert!(connected > 0 && refused > 0, "both kinds of run happen: {connected} / {refused}");
    assert!(tampered > 300, "most runs tamper with something: {tampered}");
}
