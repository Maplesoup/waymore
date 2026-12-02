use bytes::Bytes;
use proptest::prelude::*;

use super::*;

#[test]
fn packets_are_10_ms_and_partial_frames_carry_over() {
    let mut p = Packetizer::new(48_000, 2);
    assert_eq!(p.frame_len(), 960);
    let mut got = Vec::new();
    // 15 ms, then 15 ms more: three frames.
    let samples: Vec<f32> = (0..1440).map(|i| i as f32).collect();
    p.push(1_000_000, &samples, |pts, f| got.push((pts, f[0], f.len())));
    p.push(1_015_000, &samples, |pts, f| got.push((pts, f[0], f.len())));
    assert_eq!(got, [(1_000_000, 0.0, 960), (1_010_000, 960.0, 960), (1_020_000, 480.0, 960)]);
}

#[test]
fn a_jump_in_time_starts_afresh() {
    let mut p = Packetizer::new(8_000, 1);
    let mut got = Vec::new();
    p.push(0, &[0.5; 40], |pts, _| got.push(pts));
    // Half a frame pending; the next samples are a second later.
    p.push(1_000_000, &[0.5; 80], |pts, _| got.push(pts));
    assert_eq!(got, [1_000_000]);
}

#[test]
fn raw_audio_round_trips_to_48k_stereo() {
    let mut e = Raw.encoder(24_000, 1).unwrap();
    let mut d = Raw.decoder(24_000, 1).unwrap();
    let pcm: Vec<f32> = (0..240).map(|i| (i as f32 / 240.0) - 0.5).collect();
    let mut packet = Vec::new();
    e.encode(&pcm, &mut packet).unwrap();
    let mut out = [0.0; FRAME_SAMPLES];
    d.decode(Some(&packet), &mut out).unwrap();
    for (i, s) in out.iter().enumerate() {
        assert!((s - pcm[i / 4]).abs() < 1e-4, "sample {i}");
    }
}

/// A test stream: 48 kHz stereo raw packets whose samples count up, so the
/// output shows exactly what played.
fn packet(seq: u64) -> Bytes {
    let mut out = Vec::new();
    let pcm: Vec<f32> = (0..FRAME_SAMPLES).map(|i| value(seq, i)).collect();
    RawEncoder.encode(&pcm, &mut out).unwrap();
    Bytes::from(out)
}

fn value(seq: u64, i: usize) -> f32 {
    (((seq as usize * FRAME_SAMPLES + i) / 2 % 20_000) as f32) / 32767.0
}

const PTS0: u64 = 50_000_000;

/// Plays packets arriving `delays[seq]` µs after their pts (None: lost),
/// rendering 5 ms at a time with a 10 ms device latency. Returns the output
/// from `from_us` on, and the stats.
fn play(delays: &[Option<u64>], render_until: u64) -> (Vec<f32>, PlayoutStats) {
    let mut p = Playout::new(Raw);
    p.start(1, 48_000, 2).unwrap();
    let mut arrivals: Vec<(u64, u64)> =
        delays.iter().enumerate().filter_map(|(i, d)| d.map(|d| (i as u64 + 1, (PTS0 + i as u64 * FRAME_US) + d))).collect();
    arrivals.sort_by_key(|(_, at)| *at);
    let mut out = Vec::new();
    let mut buf = [0.0; 480];
    let mut now = PTS0;
    let mut next = 0;
    while now < render_until {
        while next < arrivals.len() && arrivals[next].1 <= now {
            let (seq, at) = arrivals[next];
            p.packet(1, seq, PTS0 + (seq - 1) * FRAME_US, packet(seq - 1), at);
            next += 1;
        }
        p.render(now, now + 10_000, &mut buf);
        out.extend_from_slice(&buf);
        now += 5_000;
    }
    (out, p.stats())
}

#[test]
fn a_steady_stream_plays_every_sample_in_order() {
    let delays = vec![Some(30_000); 100];
    let (out, stats) = play(&delays, PTS0 + 900_000);
    assert_eq!(stats.concealed, 0);
    assert_eq!(stats.slips, 0);
    // Find where sound starts, then every sample follows the last.
    let start = out.iter().position(|&s| s != 0.0).unwrap() - 2;
    for (i, s) in out[start..start + 80 * FRAME_SAMPLES].iter().enumerate() {
        assert!((s - value(0, i)).abs() < 1e-4, "sample {i}");
    }
    // Heard at pts + delay + device latency + margin (rendering is in 5 ms steps).
    // The first render's first sample is heard 10 ms after PTS0.
    let heard = 10_000 + (start / 2) as i64 * 1_000_000 / 48_000;
    let expected = 30_000 + 10_000 + 5_000 + MARGIN_US;
    assert!((heard - expected).abs() <= 5_000, "heard {heard} µs after the pts, not about {expected}");
}

#[test]
fn a_lost_packet_is_concealed_and_play_continues() {
    let mut delays = vec![Some(30_000); 100];
    delays[40] = None;
    let (_, stats) = play(&delays, PTS0 + 1_200_000);
    // The lost one, and five past the stream's end before it goes quiet.
    assert_eq!(stats.concealed, 1 + 5);
    assert_eq!(stats.played, 99);
}

#[test]
fn reordering_within_the_margin_plays_in_order() {
    let mut delays = vec![Some(30_000); 100];
    delays[40] = Some(32_000);
    delays[41] = Some(25_000);
    let (_, stats) = play(&delays, PTS0 + 900_000);
    assert_eq!((stats.concealed, stats.late, stats.slips), (0, 0, 0));
}

#[test]
fn more_delay_re_times_the_stream_once() {
    let mut delays = vec![Some(30_000); 50];
    delays.extend(vec![Some(60_000); 50]);
    let (_, stats) = play(&delays, PTS0 + 1_400_000);
    // A sudden 30 ms costs a few packets once; the rest plays.
    assert!(stats.slips <= 1, "{stats:?}");
    assert!(stats.played >= 94, "{stats:?}");
}

proptest! {
    #[test]
    fn any_network_never_panics_or_clips(
        delays in proptest::collection::vec(proptest::option::weighted(0.9, 0u64..200_000), 1..200),
    ) {
        let end = PTS0 + delays.len() as u64 * FRAME_US + 400_000;
        let (out, stats) = play(&delays, end);
        prop_assert!(out.iter().all(|s| (-1.0..=1.0).contains(s)));
        prop_assert!(stats.played <= delays.iter().flatten().count() as u64);
    }
}

#[test]
fn a_long_steady_stream_wraps_its_delay_ring_without_slipping() {
    // 600 packets: the 256-entry delay ring wraps twice. Rendering stops
    // before the stream's end (past it, missing packets are concealed).
    let delays = vec![Some(30_000); 600];
    let (out, stats) = play(&delays, PTS0 + 5_900_000);
    assert_eq!((stats.concealed, stats.slips), (0, 0), "{stats:?}");
    let start = out.iter().position(|&s| s != 0.0).unwrap() - 2;
    for (i, s) in out[start..start + 580 * FRAME_SAMPLES].iter().enumerate() {
        assert!((s - value(0, i)).abs() < 1e-4, "sample {i}");
    }
}

#[test]
fn streams_past_the_limit_are_refused() {
    let mut p = Playout::with_max_streams(Raw, 2);
    p.start(1, 48_000, 2).unwrap();
    p.start(2, 48_000, 2).unwrap();
    assert!(p.start(3, 48_000, 2).is_err());
    p.start(2, 48_000, 2).expect("restarting a stream it has is fine");
    p.end(1);
    p.start(3, 48_000, 2).expect("room again");
}
