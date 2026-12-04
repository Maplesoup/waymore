use proptest::prelude::*;
use pw_proto::common::{BlockedKind, StatusRecord, WorkState};

use super::{
    Applied, Records, alert, mark,
    osc::{self, Found, Scanner},
};

fn record(id: &str, state: WorkState) -> StatusRecord {
    StatusRecord { id: id.into(), state: state as i32, ..Default::default() }
}

fn scan(bytes: &[u8]) -> Vec<Found> {
    let mut found = Vec::new();
    Scanner::default().feed(bytes, |f| found.push(f));
    found
}

fn report(body: &str) -> Option<StatusRecord> {
    osc::parse(body.as_bytes())
}

#[test]
fn the_specs_example_reads_as_a_blocked_permission_record() {
    // "Apply 3 changes?" in base64, padding dropped.
    let found = scan(b"before\x1b]7501;state=blocked:kind=permission:app=terraform:msg=QXBwbHkgMyBjaGFuZ2VzPw\x1b\\after");
    let expected = StatusRecord {
        state: WorkState::Blocked as i32,
        kind: BlockedKind::Permission as i32,
        app: "terraform".into(),
        message: "Apply 3 changes?".into(),
        ..Default::default()
    };
    assert_eq!(found, [Found::Report(expected)]);
}

#[test]
fn reports_are_read_as_the_spec_says() {
    let working = |progress| StatusRecord { state: WorkState::Working as i32, progress, ..Default::default() };
    // BEL ends one too; whitespace around keys and values goes; a repeated key takes its last value.
    assert_eq!(scan(b"\x1b]7501; state = idle :state=working\x07"), [Found::Report(working(None))]);
    assert_eq!(report("state=working:progress=40"), Some(working(Some(40))));
    // Malformed pairs and unknown keys are skipped.
    assert_eq!(report("state=working:nonsense:colour=red:Bad=1:msg=!!!"), Some(working(None)));
    // Values that don't apply count as absent.
    assert_eq!(report("state=working:progress=101"), Some(working(None)));
    assert_eq!(report("state=working:kind=question"), Some(working(None)));
    assert_eq!(report("state=done:progress=50").map(|r| r.progress), Some(None));
    assert_eq!(report("state=blocked:kind=dance").map(|r| r.kind), Some(BlockedKind::Unspecified as i32));
    assert_eq!(report("state=idle:app=far-too-long-an-app-name-for-osc-7501").map(|r| r.app), Some(String::new()));
    // Ignored whole: no state, an unknown one, a malformed id, bad base64, control characters, past a limit.
    for ignored in [
        "app=x",
        "state=sleeping",
        "state=idle:id=a//b",
        "state=idle:id=a/b/c/d/e/f/g/h/i",
        "state=idle:msg=A",            // base64 of no whole byte
        "state=idle:msg=dHdvCmxpbmVz", // "two\nlines"
        "state=idle:msg=QQ=Q",
    ] {
        assert_eq!(report(ignored), None, "{ignored}");
    }
    let long_title = format!("state=idle:title={}", "QUFB".repeat(65));
    assert_eq!(report(&long_title), None, "a title past 256 encoded bytes");
    // A clear carries only its id.
    assert_eq!(report("state=clear:id=build:app=cargo:msg=eA"), Some(StatusRecord { id: "build".into(), ..Default::default() }));
    // Ids are paths.
    assert_eq!(report("state=idle:id=us-east/web.1").map(|r| r.id), Some("us-east/web.1".into()));
}

#[test]
fn the_scanner_finds_queries_and_prompts_and_ignores_other_sequences() {
    assert_eq!(scan(b"\x1b]7501;?\x1b\\"), [Found::Query]);
    assert_eq!(scan(b"\x1b]133;A\x07\x1b]133;A;cl=m\x07\x1b]133;C\x07"), [Found::Prompt, Found::Prompt]);
    assert!(scan(b"\x1b]0;a title\x07\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\x1b[1mbold").is_empty());
    // An ESC that isn't ST ends the sequence unfinished.
    assert!(scan(b"\x1b]7501;state=idle\x1b[0m").is_empty());
    // Past 4096 bytes a sequence is skipped, and the next is still read.
    let mut long = b"\x1b]7501;state=idle:title=".to_vec();
    long.extend(std::iter::repeat_n(b'Q', osc::MAX_SEQUENCE));
    long.extend(b"\x07\x1b]7501;state=done\x07");
    assert_eq!(scan(&long), [Found::Report(record("", WorkState::Done))]);
    assert_eq!(osc::QUERY_REPLY, b"\x1b]7501;?\x1b\\");
}

#[test]
fn osc_9_4_progress_is_the_root_record_until_osc_7501_speaks() {
    let working = |progress| StatusRecord { state: WorkState::Working as i32, progress, ..Default::default() };
    assert_eq!(scan(b"\x1b]9;4;1;40\x07"), [Found::Report(working(Some(40)))]);
    assert_eq!(scan(b"\x1b]9;4;3\x1b\\"), [Found::Report(working(None))], "indeterminate");
    assert_eq!(scan(b"\x1b]9;4;2;70\x07"), [Found::Report(record("", WorkState::Error))]);
    assert_eq!(scan(b"\x1b]9;4;0;0\x07"), [Found::Report(StatusRecord::default())], "0 clears");
    assert!(scan(b"\x1b]9;4;9;1\x07").is_empty(), "no such state");
    assert!(scan(b"\x1b]9;Build done\x07").is_empty(), "OSC 9 alone is a notification, not progress");
    // Once a program speaks OSC 7501, 9;4 is ignored.
    let both = scan(b"\x1b]7501;state=idle\x07\x1b]9;4;1;50\x07");
    assert_eq!(both, [Found::Report(record("", WorkState::Idle))]);
}

#[test]
fn records_replace_clear_their_subtrees_and_say_what_they_were() {
    let mut r = Records::new(8);
    assert_eq!(r.apply(record("a", WorkState::Working)), Applied::Changed { before: None, evicted: vec![] });
    assert_eq!(r.apply(record("a", WorkState::Working)), Applied::Unchanged, "the same again");
    assert_eq!(r.apply(record("a", WorkState::Done)), Applied::Changed { before: Some(record("a", WorkState::Working)), evicted: vec![] });
    r.apply(record("a/b", WorkState::Idle));
    r.apply(record("ab", WorkState::Idle));
    // A clear takes the record and those beneath it, not those that merely start alike.
    assert!(matches!(r.apply(StatusRecord { id: "a".into(), ..Default::default() }), Applied::Changed { .. }));
    assert_eq!(r.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["ab"]);
    assert_eq!(r.apply(StatusRecord { id: "zz".into(), ..Default::default() }), Applied::Unchanged, "a clear of nothing");
    // The root's clear takes everything.
    r.apply(StatusRecord::default());
    assert!(r.is_empty());
}

#[test]
fn past_the_limit_the_least_recently_set_leaf_goes() {
    let mut r = Records::new(3);
    r.apply(record("a", WorkState::Idle));
    r.apply(record("a/b", WorkState::Idle));
    r.apply(record("c", WorkState::Idle));
    // "a" is oldest but has "a/b" beneath it: "a/b" goes.
    assert_eq!(r.apply(record("d", WorkState::Idle)), Applied::Changed { before: None, evicted: vec!["a/b".into()] });
    assert_eq!(r.len(), 3);
}

#[test]
fn the_most_pressing_record_and_its_mark() {
    let mut r = Records::default();
    assert_eq!(mark(&r), None);
    r.apply(StatusRecord { id: "build".into(), state: WorkState::Working as i32, progress: Some(40), ..Default::default() });
    assert_eq!(mark(&r).as_deref(), Some("Working 40%"));
    r.apply(record("old", WorkState::Done));
    assert_eq!(mark(&r).as_deref(), Some("Working 40%"), "work outranks finished work");
    r.apply(record("agent", WorkState::Blocked));
    assert_eq!(mark(&r).as_deref(), Some("Waiting for you"));
    r.apply(record("agent", WorkState::Error));
    assert_eq!(mark(&r).as_deref(), Some("Failed"), "a failure outranks work");
    r.apply(record("agent", WorkState::Idle));
    r.apply(record("build", WorkState::Idle));
    assert_eq!(mark(&r).as_deref(), Some("Done"));
    assert_eq!(r.end_work(), Vec::<String>::new());
    r.apply(record("x", WorkState::Working));
    assert_eq!(r.end_work(), ["x"], "a prompt ends work");
}

#[test]
fn apps_are_inherited_from_the_nearest_ancestor() {
    let mut r = Records::default();
    r.apply(StatusRecord { app: "terraform".into(), ..record("deploy", WorkState::Working) });
    r.apply(record("deploy/us-east/web", WorkState::Blocked));
    let web = r.get("deploy/us-east/web").unwrap().clone();
    assert_eq!(r.app_of(&web), "terraform");
    assert_eq!(r.app_of(&record("other", WorkState::Idle)), "");
}

#[test]
fn the_user_is_told_only_on_starting_to_wait_finishing_or_failing() {
    const ALL: [WorkState; 6] =
        [WorkState::None, WorkState::Idle, WorkState::Working, WorkState::Blocked, WorkState::Done, WorkState::Error];
    for before in ALL {
        for now in ALL {
            let told = alert("claude", Some(&record("", before)), &record("", now));
            let expected = before != now && matches!(now, WorkState::Blocked | WorkState::Done | WorkState::Error);
            assert_eq!(told.is_some(), expected, "{before:?} -> {now:?}");
        }
    }
    let ask = StatusRecord {
        state: WorkState::Blocked as i32,
        kind: BlockedKind::Permission as i32,
        title: "Tests".into(),
        message: "Allow Bash(cargo test)?".into(),
        ..Default::default()
    };
    let told = alert("claude", None, &ask).unwrap();
    assert_eq!((told.summary.as_str(), told.urgency), ("claude needs your permission", 2));
    assert_eq!(told.spoken(), "claude needs your permission: Tests: Allow Bash(cargo test)?");
    let question = StatusRecord { kind: BlockedKind::Question as i32, title: String::new(), ..ask };
    assert_eq!(alert("claude", None, &question).unwrap().spoken(), "claude has a question: Allow Bash(cargo test)?");
    assert_eq!(alert("", None, &record("", WorkState::Done)).unwrap().spoken(), "A window is done");
}

fn word() -> impl Strategy<Value = String> {
    "[A-Za-z0-9_.+-]{1,8}"
}

/// Records the protocol accepts.
fn any_record() -> impl Strategy<Value = StatusRecord> {
    let id = prop::collection::vec(word(), 0..4).prop_map(|s| s.join("/"));
    let text = "[ -~é日]{0,12}";
    (id, 0..6i32, 0..4i32, prop::option::of(0..=100u32), prop::option::of(word()), text, text).prop_map(
        |(id, state, kind, progress, app, title, message)| {
            let s = WorkState::try_from(state).unwrap();
            if s == WorkState::None {
                return StatusRecord { id, ..Default::default() };
            }
            StatusRecord {
                id,
                state,
                kind: if s == WorkState::Blocked { kind } else { 0 },
                progress: progress.filter(|_| matches!(s, WorkState::Working | WorkState::Blocked)),
                app: app.unwrap_or_default(),
                title,
                message,
            }
        },
    )
}

proptest! {
    /// What a relay reads is what the program said, however the output is cut.
    #[test]
    fn records_survive_encoding_and_any_chunking(records in prop::collection::vec(any_record(), 1..6), cut in 1usize..64) {
        let mut bytes = b"text \x1b[1m".to_vec();
        for r in &records {
            prop_assert!(pw_proto::records::status_record(r).is_ok());
            bytes.extend(osc::encode(r));
            bytes.extend(b"more text\r\n");
        }
        let mut found = Vec::new();
        let mut scanner = Scanner::default();
        for chunk in bytes.chunks(cut) {
            scanner.feed(chunk, |f| found.push(f));
        }
        let expected: Vec<Found> = records.into_iter().map(Found::Report).collect();
        prop_assert_eq!(found, expected);
    }

    /// Any output at all: no panic, and every record found is one the protocol accepts.
    #[test]
    fn any_output_yields_only_records_the_protocol_accepts(bytes in prop::collection::vec(any::<u8>(), 0..512), seeded in any::<bool>()) {
        let bytes = if seeded { [b"\x1b]7501;".as_slice(), &bytes, b"\x07"].concat() } else { bytes };
        for f in scan(&bytes) {
            if let Found::Report(r) = f {
                prop_assert!(pw_proto::records::status_record(&r).is_ok(), "{:?}", r);
            }
        }
    }

    /// The bound holds, and a viewer mirroring what the host sends (its
    /// evictions as clears, then the record) keeps the same records.
    #[test]
    fn records_stay_bounded_and_a_mirror_stays_equal(ops in prop::collection::vec(any_record(), 0..80), limit in 1usize..8) {
        let (mut host, mut viewer) = (Records::new(limit), Records::new(limit));
        for op in ops {
            if let Applied::Changed { evicted, .. } = host.apply(op.clone()) {
                for id in evicted {
                    viewer.apply(StatusRecord { id, ..Default::default() });
                }
                viewer.apply(op);
            }
            prop_assert!(host.len() <= limit);
            let mut h: Vec<_> = host.iter().cloned().collect();
            let mut v: Vec<_> = viewer.iter().cloned().collect();
            h.sort_by(|a, b| a.id.cmp(&b.id));
            v.sort_by(|a, b| a.id.cmp(&b.id));
            prop_assert_eq!(h, v);
        }
    }
}
