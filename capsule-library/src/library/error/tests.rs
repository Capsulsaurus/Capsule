use super::*;

#[test]
fn a_library_of_another_version_is_refused_with_what_to_do() {
    let said = |found, expected| LibraryError::VersionMismatch { found, expected }.to_string();
    let older = said(2, 3);
    assert!(older.contains("version 2") && older.contains("version 3"));
    assert!(older.contains("import them into a new library"), "{older}");
    assert!(older.contains("may hold the only copy"), "{older}");
    assert!(said(4, 3).contains("Update Capsule"));
}
