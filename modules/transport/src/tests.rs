use bytes::Bytes;
use proptest::prelude::*;
use pw_proto::{
    Message,
    vp::{HostDatagram, TransportFeedback},
};

use super::*;

const PATH: PathStats = PathStats { rtt_us: 150_000, cwnd: 1 << 20, sent_packets: 0, lost_packets: 0, max_datagram: Some(1200) };

fn object(seq: u64, len: usize) -> Bytes {
    (0..len).map(|i| (i as u64 * 7 + seq) as u8).collect::<Vec<u8>>().into()
}

/// The frame object inside a length-delimited stream write.
fn undelimit(bytes: &Bytes) -> Bytes {
    let mut len = 0usize;
    let mut shift = 0;
    for (i, b) in bytes.iter().enumerate() {
        len |= usize::from(b & 0x7f) << shift;
        shift += 7;
        if b & 0x80 == 0 {
            assert_eq!(bytes.len() - i - 1, len);
            return bytes.slice(i + 1..);
        }
    }
    panic!("no length")
}

/// Everything due by `now`: symbols, and whole stream writes (pieces joined).
fn drain_all(s: &mut FrameSender<XorParity>, now: u64) -> (Vec<pw_proto::vp::FrameSymbol>, Vec<StreamWrite>) {
    let (mut symbols, mut streams): (Vec<_>, Vec<StreamWrite>) = (Vec::new(), Vec::new());
    while let Some(o) = s.poll(now) {
        match o {
            Outbound::Datagram(d) => match HostDatagram::decode(d).unwrap() {
                HostDatagram::Symbol(sym) => symbols.push(sym),
                other => panic!("{other:?}"),
            },
            Outbound::Stream(w) => streams.push(w),
        }
    }
    (symbols, join(streams))
}

/// Joins consecutive pieces of one length-delimited message.
fn join(pieces: Vec<StreamWrite>) -> Vec<StreamWrite> {
    let mut out: Vec<StreamWrite> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut window = 0;
    for p in pieces {
        window = p.window;
        pending.extend_from_slice(&p.bytes);
        // Complete once the varint length says so.
        let mut len = 0usize;
        let mut shift = 0;
        for (i, b) in pending.iter().enumerate() {
            len |= usize::from(b & 0x7f) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                if pending.len() == i + 1 + len {
                    out.push(StreamWrite { window, bytes: Bytes::from(std::mem::take(&mut pending)) });
                }
                break;
            }
        }
    }
    assert!(pending.is_empty(), "a stream write left unfinished in window {window}");
    out
}

fn drain(s: &mut FrameSender<XorParity>, now: u64) -> Vec<pw_proto::vp::FrameSymbol> {
    drain_all(s, now).0
}

#[test]
fn repair_count_follows_loss() {
    assert_eq!(repair_count(1, 0.01, 1e-3), 1);
    assert_eq!(repair_count(3, 0.01, 1e-3), 1);
    assert_eq!(repair_count(8, 0.01, 1e-3), 2);
    assert_eq!(repair_count(2, 0.0, 1e-3), 0, "clean link: small frames go bare");
    assert_eq!(repair_count(60, 0.0, 1e-3), 1);
    assert_eq!(repair_count(60, 0.4, 1e-3), repair_count(60, MAX_FEC_LOSS, 1e-3), "sized for at most MAX_FEC_LOSS");
}

#[test]
fn a_lost_symbol_is_repaired_and_the_train_reported() {
    let mut s = FrameSender::new(XorParity, SenderConfig::default());
    s.send_frame(1, 1, false, object(1, 5_000), 0, &PATH).unwrap();
    let sources = drain(&mut s, 0);
    let repairs = drain(&mut s, REPAIR_DELAY_US);
    assert!(sources.iter().all(|x| x.index < x.k) && !repairs.is_empty() && repairs.iter().all(|x| x.index >= x.k));
    let mut r = FrameReceiver::<_, Bytes>::new(XorParity);
    let mut fb = Vec::new();
    let mut rebuilt = None;
    for (i, sym) in sources.iter().chain(&repairs).enumerate().skip(1) {
        if let Some(o) = r.on_symbol(sym, 1200, 1_000 + i as u64 * 100, &mut fb).unwrap() {
            rebuilt = Some(o);
        }
    }
    assert_eq!(rebuilt, Some(object(1, 5_000)));
    assert_eq!(r.stats.repaired, 1);
    assert!(matches!(fb[..], [TransportFeedback::Delivered { window: 1, seq: 1, .. }]));
}

#[test]
fn a_lost_frame_is_nacked_resent_on_the_stream_and_delivered_in_order() {
    let mut s = FrameSender::new(XorParity, SenderConfig::default());
    let mut r = FrameReceiver::<_, Bytes>::new(XorParity);
    let (mut fb, mut ready) = (Vec::new(), Vec::new());
    s.send_frame(1, 1, false, object(1, 3_000), 0, &PATH).unwrap();
    drain(&mut s, 10_000); // every symbol of frame 1 lost
    s.send_frame(1, 2, false, object(2, 300), 10_000, &PATH).unwrap();
    for sym in drain(&mut s, 20_000) {
        if let Some(o) = r.on_symbol(&sym, 400, 20_000, &mut fb).unwrap() {
            r.on_frame(1, sym.seq, o, &mut ready, &mut fb);
        }
    }
    assert!(ready.is_empty(), "frame 2 waits for frame 1");
    assert!(fb.contains(&TransportFeedback::Received { window: 1, seq: 2 }));
    fb.clear();
    r.tick(20_000, &mut fb);
    r.tick(20_000 + REORDER_GRACE_US, &mut fb);
    assert_eq!(fb, [TransportFeedback::Nack { window: 1, seq: 1 }]);
    s.on_feedback(fb[0], 30_000);
    let (_, writes) = drain_all(&mut s, 30_000);
    assert_eq!(writes.len(), 1);
    assert_eq!(undelimit(&writes[0].bytes), object(1, 3_000));
    r.on_frame(1, 1, undelimit(&writes[0].bytes), &mut ready, &mut fb);
    assert_eq!(ready, [object(1, 3_000), object(2, 300)]);
    assert_eq!(s.stats.nack_resends, 1);
}

#[test]
fn big_frames_and_congested_paths_use_the_stream() {
    let mut s = FrameSender::new(XorParity, SenderConfig::default());
    s.send_frame(1, 1, true, object(1, MAX_FEC_FRAME + 1), 0, &PATH).unwrap();
    assert_eq!(drain_all(&mut s, 0).1.len(), 1);
    // 10% loss over the next 600 packets: congestion, so the stream.
    s.send_frame(1, 2, false, object(2, 100), 1, &PATH).unwrap();
    s.send_frame(1, 3, false, object(3, 100), 2, &PathStats { sent_packets: 300, lost_packets: 30, ..PATH }).unwrap();
    assert!(s.using_fec(), "one sample isn't enough: {}", s.loss());
    s.send_frame(1, 4, false, object(4, 100), 3, &PathStats { sent_packets: 600, lost_packets: 60, ..PATH }).unwrap();
    assert!(!s.using_fec());
    assert_eq!(drain_all(&mut s, 3).1.len(), 1, "frame 4 went on the stream");
    // Clean again: back to datagrams once the estimate falls under 2%.
    let mut sent = 600;
    let mut seq = 5;
    while !s.using_fec() {
        sent += 300;
        s.send_frame(1, seq, false, object(seq, 100), seq, &PathStats { sent_packets: sent, lost_packets: 60, ..PATH }).unwrap();
        seq += 1;
    }
    assert!(s.loss() < RESUME_FEC_LOSS);
}

#[test]
fn a_frame_nothing_acknowledges_is_resent_after_two_round_trips() {
    let mut s = FrameSender::new(XorParity, SenderConfig::default());
    s.send_frame(1, 1, false, object(1, 100), 0, &PATH).unwrap();
    drain(&mut s, u64::MAX / 2);
    let due = s.next_timer(&PATH).unwrap();
    assert_eq!(due, 2 * PATH.rtt_us + 50_000);
    s.on_timer(due - 1, &PATH);
    assert!(drain_all(&mut s, due).1.is_empty());
    s.on_timer(due, &PATH);
    assert_eq!(drain_all(&mut s, due).1.len(), 1);
    assert_eq!(s.stats.timeout_resends, 1);
    s.on_ack(1, 1, due + 100_000);
    assert_eq!(s.in_flight(), 0);
}

#[test]
fn trains_set_pacing_and_the_flow_limit() {
    let mut s = FrameSender::new(XorParity, SenderConfig::default());
    s.send_frame(1, 1, false, object(1, 60_000), 0, &PATH).unwrap();
    // 50 datagrams over 20 ms: 3 MB/s, far below the 1.25 x cwnd / RTT it left at.
    s.on_feedback(TransportFeedback::Delivered { window: 1, seq: 1, datagrams: 50, bytes: 60_000, span_us: 20_000 }, 0);
    assert_eq!(s.delivery_rate(), Some(3_000_000));
    assert_eq!(s.flow_limit(&PATH), (3_000_000.0 * 0.15 * INFLIGHT_GAIN) as u64);
    // The next frame's sources are spread out at 1.5 x the rate.
    drain(&mut s, u64::MAX);
    s.send_frame(1, 2, false, object(2, 12_000), 100_000, &PATH).unwrap();
    let first = s.next_send_at().unwrap();
    let mut times = Vec::new();
    while let Some(at) = s.next_send_at() {
        times.push(at);
        s.poll(at);
    }
    assert_eq!(first, 100_000);
    assert!(times[1] - times[0] >= 200, "paced: {times:?}");
}

/// A simulated run: frames of random sizes, each datagram lost or not by a
/// pattern; NACKs, resends and acks always arrive. Every frame is delivered
/// exactly once and in order.
fn run(sizes: &[usize], lost: &[bool]) -> Vec<Bytes> {
    let mut s = FrameSender::new(XorParity, SenderConfig::default());
    let mut r = FrameReceiver::<_, Bytes>::new(XorParity);
    let (mut fb, mut ready) = (Vec::new(), Vec::new());
    let mut losses = lost.iter().cycle();
    let mut now = 0;
    let mut sent = 0;
    while ready.len() < sizes.len() && now < 60_000_000 {
        if sent < sizes.len() && s.in_flight() < 200_000 {
            sent += 1;
            s.send_frame(1, sent as u64, false, object(sent as u64, sizes[sent - 1]), now, &PATH).unwrap();
        }
        let mut pieces = Vec::new();
        while let Some(o) = s.poll(now) {
            let d = match o {
                Outbound::Stream(w) => {
                    pieces.push(w);
                    continue;
                }
                Outbound::Datagram(d) => d,
            };
            if *losses.next().unwrap() {
                continue;
            }
            let HostDatagram::Symbol(sym) = HostDatagram::decode(d.clone()).unwrap() else { unreachable!() };
            if let Some(o) = r.on_symbol(&sym, d.len(), now, &mut fb).unwrap_or(None) {
                r.on_frame(1, sym.seq, o, &mut ready, &mut fb);
            }
        }
        r.tick(now, &mut fb);
        s.on_timer(now, &PATH);
        for f in fb.drain(..) {
            s.on_feedback(f, now);
        }
        for w in join(pieces) {
            let o = undelimit(&w.bytes);
            let seq = (1..=sent as u64).find(|&q| object(q, sizes[q as usize - 1]) == o).unwrap();
            r.on_frame(1, seq, o, &mut ready, &mut fb);
        }
        s.on_ack(1, ready.len() as u64, now);
        now += 1_000;
    }
    ready
}

proptest! {
    #[test]
    fn every_frame_arrives_once_in_order_whatever_is_lost(
        sizes in proptest::collection::vec(1usize..20_000, 1..30),
        lost in proptest::collection::vec(proptest::bool::weighted(0.1), 1..64),
    ) {
        let got = run(&sizes, &lost);
        let want: Vec<Bytes> = sizes.iter().enumerate().map(|(i, &n)| object(i as u64 + 1, n)).collect();
        prop_assert_eq!(got, want);
    }
}

#[test]
fn late_frames_and_queued_bytes_are_reported() {
    let mut s = FrameSender::new(XorParity, SenderConfig::default());
    for seq in 1..=3 {
        s.send_frame(1, seq, false, object(seq, 100), seq * 10, &PATH).unwrap();
        // Acknowledged a round trip plus 150 ms after sending: late.
        s.on_ack(1, seq, seq * 10 + PATH.rtt_us + 150_000);
        assert_eq!(s.late(), seq == 3, "late only once three in a row were");
    }
    s.send_frame(1, 4, false, object(4, 100), 100, &PATH).unwrap();
    s.on_ack(1, 4, 100 + PATH.rtt_us + 1_000);
    assert!(!s.late(), "an on-time frame ends it");
    // With a measured rate, what's in flight beyond rate x RTT is queued.
    s.send_frame(1, 5, false, object(5, 60_000), 200, &PATH).unwrap();
    s.on_feedback(TransportFeedback::Delivered { window: 1, seq: 5, datagrams: 50, bytes: 60_000, span_us: 60_000 }, 300);
    assert_eq!(s.delivery_rate(), Some(1_000_000));
    assert_eq!(s.queued(), 0, "60 KB fits in the 150 KB the path holds");
    for seq in 6..=8 {
        s.send_frame(1, seq, false, object(seq, 60_000), 400, &PATH).unwrap();
    }
    assert_eq!(s.queued(), s.in_flight() - 150_000);
    assert!(s.queued() > 0);
}

#[test]
fn stream_frames_are_paced_in_pieces_once_a_rate_is_measured() {
    let mut s = FrameSender::new(XorParity, SenderConfig::default());
    s.send_frame(1, 1, false, object(1, 60_000), 0, &PATH).unwrap();
    s.on_feedback(TransportFeedback::Delivered { window: 1, seq: 1, datagrams: 50, bytes: 60_000, span_us: 60_000 }, 0);
    drain(&mut s, u64::MAX / 2);
    // A big frame on the stream: 16 KB pieces, 1.5 MB/s apart.
    s.send_frame(1, 2, true, object(2, MAX_FEC_FRAME + 1), 1_000_000, &PATH).unwrap();
    let mut times = Vec::new();
    while let Some(at) = s.next_send_at() {
        times.push(at);
        assert!(matches!(s.poll(at), Some(Outbound::Stream(w)) if w.bytes.len() <= STREAM_CHUNK));
    }
    assert_eq!(times.len(), (MAX_FEC_FRAME + 4).div_ceil(STREAM_CHUNK));
    let gap = times[1] - times[0];
    assert_eq!(gap, STREAM_CHUNK as u64 * 1_000_000 / 1_500_000);
}
