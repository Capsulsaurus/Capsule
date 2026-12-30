use super::*;
use crate::failure::Failure;

#[test]
fn an_answer_that_cannot_be_read_is_not_a_no() {
    assert!(answered(Ok(true)).unwrap());
    assert!(!answered(Ok(false)).unwrap());
    let error = answered(Err(std::io::Error::other("the terminal went away").into())).unwrap_err();
    assert_eq!(Failure::of(&error).kind, Kind::Usage);
}

#[test]
fn only_a_library_that_was_never_used_gets_its_passphrase() {
    let folder = tempfile::tempdir().unwrap();
    let library = folder.path().join("library");
    assert!(!sets_the_passphrase(&library), "there is no library");

    drop(capsule_library::library::init_library(&library, "Photos").unwrap());
    assert!(sets_the_passphrase(&library));

    let params = capsule_core::crypto::primitives::Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    drop(Workspace::open(&library, b"passphrase", params).unwrap());
    assert!(!sets_the_passphrase(&library));

    let account = library.join(".library").join("account.cbor");
    std::fs::remove_file(account).unwrap();
    assert!(!sets_the_passphrase(&library), "its account file is lost");
}
