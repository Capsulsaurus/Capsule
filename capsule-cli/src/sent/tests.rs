//! What counts as sent, by what is known outside the library.

use super::*;

/// With an account too: everything would count as sent, and a photo without a record would never get
/// its pictures.
#[test]
fn a_database_that_is_not_there_is_not_one_that_cannot_be_read() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("capsule.sqlite");
    let known = Known::from_disk(Uuid::now_v7(), Some(&path));
    assert!(known.unread.is_empty() && known.sent.is_empty());
    assert!(!path.exists());

    std::fs::write(&path, "no database").unwrap();
    let known = Known::from_disk(Uuid::now_v7(), Some(&path));
    assert_eq!(known.unread.len(), 1);
}
