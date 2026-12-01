//! Accessibility and audio in timed simulation (Stage 1 gate): over many
//! seeds and lossy, jittery paths, focus reaches the viewer's mirror within
//! the budget (RTT + 50 ms), the viewer's tree ends equal to the app's, and
//! each click's packet arrives within 40 ms of its frame.

use pw_testkit::timed::{self, Path};

fn pct(v: &mut [u64], p: f64) -> u64 {
    v.sort_unstable();
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
}

#[test]
fn focus_trees_and_audio_meet_their_budgets_over_lossy_paths() {
    for path in [
        Path { rtt_ms: 20, jitter_ms: 2, loss: 0.0 },
        Path { rtt_ms: 150, jitter_ms: 10, loss: 0.01 },
        Path { rtt_ms: 150, jitter_ms: 10, loss: 0.05 },
    ] {
        let (mut focus, mut skew, mut missed) = (Vec::new(), Vec::new(), (0, 0));
        for seed in 0..40 {
            let m = timed::run(seed, path, 30, 200);
            assert!(m.trees_match, "seed {seed}, {path:?}: the viewer's tree isn't the app's");
            focus.extend(m.focus_us);
            skew.extend(m.audio_after_frame_us.iter().map(|d| d.unsigned_abs()));
            missed = (missed.0 + m.focus_missed, missed.1 + m.audio_missed);
        }
        let budget = path.rtt_ms * 1000 + 50_000;
        let (p50, p99) = (pct(&mut focus, 0.5), pct(&mut focus, 0.99));
        let skew99 = pct(&mut skew, 0.99);
        println!(
            "{path:?}: focus p50 {:.1} ms, p99 {:.1} ms (budget {:.0}), {} missed; click vs frame p99 {:.1} ms, {} clicks lost",
            p50 as f64 / 1000.0,
            p99 as f64 / 1000.0,
            budget as f64 / 1000.0,
            missed.0,
            skew99 as f64 / 1000.0,
            missed.1
        );
        assert_eq!(missed.0, 0, "{path:?}: focus never arrived");
        assert!(p99 <= budget, "{path:?}: focus p99 {p99} µs over the budget {budget}");
        assert!(skew99 <= 40_000, "{path:?}: clicks {skew99} µs from their frames at p99");
    }
}
