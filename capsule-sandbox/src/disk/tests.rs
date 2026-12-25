use super::*;

fn kinds(errors: Errors) -> Vec<String> {
    rules(errors)
        .as_array()
        .unwrap()
        .iter()
        .map(|rule| rule["iotype"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_flush_fault_leaves_writes_alone_and_the_reverse() {
    assert_eq!(kinds(Errors::Flush), ["flush"]);
    assert!(!kinds(Errors::Write).contains(&"flush".to_owned()));
}

#[test]
fn a_read_only_disk_still_reads() {
    let kinds = kinds(Errors::ReadOnly);
    assert!(!kinds.contains(&"read".to_owned()));
    assert!(kinds.contains(&"write".to_owned()) && kinds.contains(&"flush".to_owned()));
}

#[test]
fn a_disk_that_was_only_filled_has_no_failing_layer() {
    let filled = json!([{ "node-name": "data" }, { "node-name": "data-log" }]);
    assert!(!has_failing_layer(&filled));
    let failing = json!([{ "node-name": "data" }, { "node-name": NODE }]);
    assert!(has_failing_layer(&failing));
}
