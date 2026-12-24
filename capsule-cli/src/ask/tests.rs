use super::*;
use crate::failure::Failure;

#[test]
fn an_answer_that_cannot_be_read_is_not_a_no() {
    assert!(answered(Ok(true)).unwrap());
    assert!(!answered(Ok(false)).unwrap());
    let error = answered(Err(std::io::Error::other("the terminal went away").into())).unwrap_err();
    assert_eq!(Failure::of(&error).kind, Kind::Usage);
}
