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

/// The script itself, on a file here: one bit, and the size and time stay.
#[test]
fn a_flip_changes_one_bit_and_nothing_else() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("file");
    std::fs::write(&path, [0_u8; 64]).expect("written");
    let before = std::fs::metadata(&path).expect("metadata");
    let said = std::process::Command::new("python3")
        .args(["-I", "-c", FLIP])
        .arg(&path)
        .arg("1000")
        .output()
        .expect("python runs");
    assert!(said.status.success());
    assert_eq!(said.stdout, b"488\n");
    let bytes = std::fs::read(&path).expect("read");
    assert_eq!(bytes.iter().map(|byte| byte.count_ones()).sum::<u32>(), 1);
    assert_eq!(bytes[61], 1);
    let after = std::fs::metadata(&path).expect("metadata");
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
}
