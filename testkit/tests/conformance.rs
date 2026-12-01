//! The conformance suite v0 (Stage 1 gate): every case passes against the
//! host, and between them they exercise every message in the schema.

use pw_testkit::conformance;

#[test]
fn the_host_passes_every_case_and_every_message_is_exercised() {
    let report = conformance::run();
    let failed: Vec<String> = report.results.iter().filter_map(|(name, v)| v.as_ref().err().map(|e| format!("{name}: {e}"))).collect();
    println!("conformance: {} of {} cases pass", report.results.len() - failed.len(), report.results.len());
    println!(
        "conformance: {} of {} schema messages exercised ({} covered elsewhere)",
        report.seen.intersection(&report.all).count(),
        report.all.len(),
        conformance::ELSEWHERE.len()
    );
    let missing = conformance::coverage(&report);
    println!("conformance: not exercised: {missing:?}");
    assert!(failed.is_empty(), "failed:\n{}", failed.join("\n"));
    assert!(missing.is_empty(), "messages no case exercises: {missing:?}");
}
