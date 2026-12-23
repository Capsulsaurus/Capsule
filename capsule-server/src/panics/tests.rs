use super::*;

/// Both payload forms `panic!` produces are read, and anything else is named rather than lost.
#[test]
fn a_panic_payload_is_read() {
    assert_eq!(message(&"literal"), "literal");
    assert_eq!(message(&"formatted".to_owned()), "formatted");
    assert_eq!(message(&7_u8), "a panic with no message");
}

/// The answer carries no word of the panic: a bare `500` problem.
#[test]
fn the_answer_is_a_bare_problem() {
    let response = Panicked.into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(crate::problem::is_problem(response.headers()));
}
