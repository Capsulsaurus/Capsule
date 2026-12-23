use super::*;

#[test]
fn a_registered_session_is_not_taken_over_until_every_finisher_ends() {
    let upload = UploadId::new("driving-one".to_owned());
    let first = register(&upload);
    let second = register(&upload);
    assert!(take_over(&upload).is_none());
    drop(first);
    assert!(take_over(&upload).is_none());
    drop(second);

    let taken = take_over(&upload).expect("nobody drives it");
    assert!(take_over(&upload).is_none(), "one takeover at a time");
    drop(taken);
    assert!(take_over(&upload).is_some());
}
