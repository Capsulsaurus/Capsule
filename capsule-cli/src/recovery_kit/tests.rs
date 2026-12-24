use super::*;

#[test]
fn each_failure_says_what_to_do() {
    assert!(reason(&RemoteError::NoRecoveryCopy).contains("capsule auth escrow"));
    let line = capsule_core::backup::kit::KitError::Line { line: 4 };
    assert!(reason(&RemoteError::Kit(line)).contains("line 4"));
    assert!(kit_line(KitStanding::Outdated).contains("recovery-kit"));
    assert!(KEEP_APART.contains("recovery secret"));
}
