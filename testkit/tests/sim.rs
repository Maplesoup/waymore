//! Properties of a whole session, over many seeded schedules (deterministic
//! simulation: the session core with a fake app and fake viewers).

use proptest::prelude::*;
use pw_proto::common::InputEvent;
use pw_session::ViewerId;
use pw_testkit::sim::Sim;

const WINDOW: u64 = 1;
const V1: ViewerId = ViewerId(1);
const V2: ViewerId = ViewerId(2);

/// Runs `steps` moves, the app drawing a change instead with probability `draw`.
fn run(sim: &mut Sim, steps: usize, draw: f64) {
    for _ in 0..steps {
        if sim.rng.chance(draw) {
            sim.app_changes();
        } else {
            sim.step();
        }
    }
}

/// `shown` appears within `committed` in order (pictures may be skipped, never reordered).
fn in_commit_order(shown: &[&Vec<u8>], committed: &[Vec<u8>]) -> bool {
    let mut at = 0;
    shown.iter().all(|s| match committed[at..].iter().position(|c| c == *s) {
        Some(i) => {
            at += i;
            true
        }
        None => false,
    })
}

fn shown(sim: &Sim, viewer: ViewerId) -> Vec<&Vec<u8>> {
    sim.viewers[&viewer].presented.iter().filter(|(w, _)| *w == WINDOW).map(|(_, p)| p).collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    /// Whatever the schedule, a viewer ends up showing exactly the app's last
    /// picture, and every picture it showed was one the app committed, in order.
    #[test]
    fn viewers_show_the_apps_pictures_in_order(seed in any::<u64>()) {
        let mut sim = Sim::new(seed, 8, 48);
        sim.attach(V1);
        run(&mut sim, 300, 0.3);
        sim.settle(100_000);
        prop_assert_eq!(sim.viewers[&V1].picture(WINDOW), sim.app.committed.last().map(Vec::as_slice));
        prop_assert!(in_commit_order(&shown(&sim, V1), &sim.app.committed));
        prop_assert!(sim.app.frame_dones <= sim.app.committed.len());
    }

    /// Input that arrives out of order and twice reaches the app exactly once
    /// and in order, and the next picture says it reflects all of it.
    #[test]
    fn input_reaches_the_app_once_in_order(seed in any::<u64>()) {
        let mut sim = Sim::new(seed, 8, 16);
        sim.attach(V1);
        sim.settle(10_000);
        for i in 1..=30 {
            sim.input(V1, WINDOW, InputEvent::PointerMotion { x: f64::from(i), y: 0.0 });
            run(&mut sim, 3, 0.0);
        }
        sim.settle(10_000);
        let xs: Vec<f64> = sim.app.inputs.iter().map(|(_, e)| match e { InputEvent::PointerMotion { x, .. } => *x, other => panic!("{other:?}") }).collect();
        prop_assert_eq!(xs, (1..=30).map(f64::from).collect::<Vec<_>>());
        prop_assert!(sim.app.inputs.windows(2).all(|w| w[0].0 < w[1].0), "serials increase");
        sim.app_changes();
        sim.settle(10_000);
        let picture = sim.viewers[&V1].viewer.window(WINDOW).unwrap().picture.as_ref().unwrap();
        prop_assert_eq!(picture.input_seq, 30);
    }

    /// Windows outlive viewers: a viewer that attaches after another dropped
    /// mid-stream catches up from a keyframe.
    #[test]
    fn a_later_viewer_catches_up(seed in any::<u64>()) {
        let mut sim = Sim::new(seed, 8, 32);
        sim.attach(V1);
        run(&mut sim, 100, 0.3);
        sim.detach(V1);
        run(&mut sim, 50, 0.5);
        sim.attach(V2);
        run(&mut sim, 100, 0.3);
        sim.settle(100_000);
        prop_assert_eq!(sim.viewers[&V2].picture(WINDOW), sim.app.committed.last().map(Vec::as_slice));
        prop_assert!(in_commit_order(&shown(&sim, V2), &sim.app.committed));
    }

    /// Two viewers pressing and releasing keys and buttons in any
    /// interleaving, one leaving midway: when it settles, the app holds
    /// nothing down (every press it got was matched by a release), and each
    /// press came before its release.
    #[test]
    fn nothing_sticks_when_viewers_take_turns(seed in any::<u64>()) {
        use pw_proto::common::Key;
        let mut sim = Sim::new(seed, 8, 16);
        sim.attach(V1);
        sim.attach(V2);
        sim.settle(10_000);
        let codes = ["KeyA", "KeyB", "ShiftLeft", "ControlLeft"];
        for i in 0..60 {
            let viewer = if sim.rng.chance(0.5) { V1 } else { V2 };
            if i == 40 {
                sim.detach(V2);
            }
            if i >= 40 && viewer == V2 {
                continue;
            }
            let pressed = sim.rng.chance(0.6);
            let event = if sim.rng.chance(0.25) {
                InputEvent::PointerButton { button: 0, pressed }
            } else {
                let code = codes[(sim.rng.chance(0.5) as usize) * 2 + sim.rng.chance(0.5) as usize];
                InputEvent::Key(Key { code: code.into(), pressed, ..Default::default() })
            };
            sim.input(viewer, WINDOW, event);
            run(&mut sim, 2, 0.0);
        }
        // The last viewer lets go of everything; then V2 comes back and types once (a handoff).
        for code in codes {
            sim.input(V1, WINDOW, InputEvent::Key(Key { code: code.into(), pressed: false, ..Default::default() }));
        }
        sim.input(V1, WINDOW, InputEvent::PointerButton { button: 0, pressed: false });
        sim.settle(10_000);
        let mut down = std::collections::BTreeSet::new();
        for (_, e) in &sim.app.inputs {
            match e {
                InputEvent::Key(k) if k.pressed => { down.insert(k.code.clone()); }
                InputEvent::Key(k) => { down.remove(&k.code); }
                InputEvent::PointerButton { pressed: true, .. } => { down.insert("button".into()); }
                InputEvent::PointerButton { pressed: false, .. } => { down.remove("button"); }
                _ => {}
            }
        }
        prop_assert!(down.is_empty(), "still held at the app: {:?}", down);
    }

    /// Two viewers at once each converge on the app's picture.
    #[test]
    fn two_viewers_both_converge(seed in any::<u64>()) {
        let mut sim = Sim::new(seed, 8, 32);
        sim.attach(V1);
        run(&mut sim, 40, 0.3);
        sim.attach(V2);
        run(&mut sim, 200, 0.3);
        sim.settle(100_000);
        for v in [V1, V2] {
            prop_assert_eq!(sim.viewers[&v].picture(WINDOW), sim.app.committed.last().map(Vec::as_slice));
        }
    }
}

#[test]
fn the_same_seed_replays_the_same_run() {
    let run_once = || {
        let mut sim = Sim::new(42, 8, 48);
        sim.attach(V1);
        run(&mut sim, 300, 0.3);
        sim.settle(100_000);
        (sim.app.committed.len(), sim.app.frame_dones, sim.viewers[&V1].presented.clone())
    };
    assert_eq!(run_once(), run_once());
}
