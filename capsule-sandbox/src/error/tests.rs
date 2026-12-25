use std::collections::BTreeSet;

use super::*;

#[test]
fn every_reason_has_its_own_exit_code_and_name() {
    let codes: BTreeSet<u8> = Reason::ALL.iter().map(|r| r.code()).collect();
    let names: BTreeSet<&str> = Reason::ALL.iter().map(|r| r.name()).collect();
    assert_eq!(codes.len(), Reason::ALL.len());
    assert_eq!(names.len(), Reason::ALL.len());
    // Zero is success, and 20 to 22 belong to `mise-tasks/sandbox`.
    assert!(codes.iter().all(|c| *c != 0 && !(20..=22).contains(c)));
}
