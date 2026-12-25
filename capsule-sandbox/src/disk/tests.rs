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
