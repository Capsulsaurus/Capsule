use serde_json::json;

use super::*;

#[test]
fn every_document_carries_the_schema() {
    let printed = document(&json!({ "a": 1 })).unwrap();
    assert_eq!(printed, json!({ "a": 1, "schema": SCHEMA }));
}

#[test]
fn a_document_that_is_not_an_object_is_refused() {
    assert!(document(&json!([1, 2])).is_err());
    assert!(document(&json!("text")).is_err());
}
