use super::*;

#[test]
fn every_check_that_can_fail_on_data_has_a_planted_defect() {
    let planted: BTreeSet<&str> = Plant::ALL.iter().map(|(_, check)| *check).collect();
    // `disks` fails on what e2fsck repairs, which a copied file cannot show.
    assert_eq!(
        planted,
        BTreeSet::from([
            "originals",
            "leaks",
            "ledgers",
            "receipts",
            "histories",
            "blobs",
            "server_scrub"
        ])
    );
    for plant in <Plant as clap::ValueEnum>::value_variants() {
        assert!(
            Plant::ALL.iter().any(|(known, _)| known == plant),
            "{plant:?}"
        );
    }
}

#[test]
fn a_check_that_could_not_run_does_not_pass() {
    let mut check = Check::new("blobs");
    assert!(check.passed());
    check.unchecked.push("no disk".to_owned());
    assert!(!check.passed());
    assert_eq!(check.document()["result"], "unchecked");
    check.violations.push("a blob".to_owned());
    assert_eq!(check.document()["result"], "fail");
}

#[test]
fn a_document_holds_the_first_violations_and_the_count_of_all() {
    let mut check = Check::new("leaks");
    check.violations = (0..500).map(|n| n.to_string()).collect();
    let document = check.document();
    assert_eq!(document["violations"], 500);
    assert_eq!(document["first_violations"].as_array().unwrap().len(), 10);
}

#[test]
fn the_last_frame_starts_after_the_ones_before_it() {
    let bytes = [&[0, 0, 0, 2, 9, 9][..], &[0, 0, 0, 1, 9]].concat();
    assert_eq!(last_frame(&bytes), 6);
    assert_eq!(last_frame(&[]), 0);
}
