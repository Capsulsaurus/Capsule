use tempfile::TempDir;
use uuid::Uuid;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;

fn at_version(ws: &Workspace, version: u64, updated_at: &str) -> DeviceDirectory {
    let mut core = ws.device_directory().core.clone();
    core.directory_version = version;
    core.updated_at = updated_at.to_owned();
    core.sign(&ws.account.user_ik)
}

/// The refusal survives a restart, and holds at every way in.
#[test]
fn an_older_directory_of_the_own_account_is_refused_across_a_restart() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let (old, new) = (at_version(&ws, 4, "a"), at_version(&ws, 5, "b"));
    ws.extend_account_directory(&old).unwrap();
    ws.extend_account_directory(&new).unwrap();
    drop(ws);

    let mut ws = Workspace::open(dir.path(), b"passphrase", FAST_PARAMS).unwrap();
    let rolled_back = |result: Result<()>| {
        assert!(
            matches!(
                result,
                Err(LifecycleError::DirectoryRolledBack {
                    seen: 5,
                    offered: 4 | 5
                })
            ),
            "{result:?}"
        );
    };
    rolled_back(ws.check_published_directory(&old));
    rolled_back(ws.note_published_directory(&old));
    rolled_back(ws.extend_account_directory(&old).map(|_| ()));
    rolled_back(ws.use_account_directory(old).map(|_| ()));
    rolled_back(ws.check_published_directory(&at_version(&ws, 5, "another")));
    assert_eq!(ws.device_directory(), &new);
    // The same one again, signed again, is no news.
    ws.note_published_directory(&at_version(&ws, 5, "b"))
        .unwrap();
}

/// Each mark an account leaves is enough by itself, so that no photo counts as never sent on a
/// guess.
#[test]
fn a_library_is_on_no_server_until_anything_says_that_it_may_be() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    assert!(ws.is_on_no_server());

    let pins = attestation_key_pins_path(dir.path());
    fs::write(&pins, b"not to be read").unwrap();
    assert!(!ws.is_on_no_server(), "a pinned server key");
    fs::remove_file(&pins).unwrap();
    assert!(ws.is_on_no_server());

    ws.note_published_directory(&ws.device_directory().clone())
        .unwrap();
    assert!(!ws.is_on_no_server(), "a published directory");
    fs::remove_file(ws.seen_directory_path()).unwrap();
    assert!(ws.is_on_no_server());

    ws.bind_account_id(Uuid::now_v7()).unwrap();
    assert!(!ws.is_on_no_server(), "an account's id");
    drop(ws);
    let ws = Workspace::open(dir.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(!ws.is_on_no_server(), "after a restart");
}

/// A directory that is damaged is replaced in memory by one of the first version, which says nothing.
#[test]
fn a_directory_that_was_not_taken_may_be_of_an_account() {
    let dir = TempDir::new().unwrap();
    drop(fast_workspace(dir.path()));
    let path = Workspace::directory_path(dir.path());
    fs::write(&path, b"damaged").unwrap();
    let ws = Workspace::open(dir.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(ws.device_directory().core.directory_version, 1);
    assert!(!ws.is_on_no_server());
    drop(ws);

    fs::remove_file(&path).unwrap();
    let ws = Workspace::open(dir.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert!(ws.is_on_no_server(), "no file is no sign");
}

/// Keys that were left in escrow were left with a server.
#[test]
fn an_escrow_is_a_sign_of_an_account() {
    let dir = TempDir::new().unwrap();
    let ws = fast_workspace(dir.path());
    assert!(ws.is_on_no_server());
    fs::write(ws.seen_escrow_path(), b"not to be read").unwrap();
    assert!(!ws.is_on_no_server());
}

/// A device's own directory runs ahead of the server's when a publish fails. What the server still
/// has is then no rollback.
#[test]
fn a_directory_that_was_never_published_raises_nothing() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let published = at_version(&ws, 3, "a");
    ws.note_published_directory(&published).unwrap();
    ws.adopt_directory(at_version(&ws, 4, "unpublished"))
        .unwrap();
    ws.check_published_directory(&published).unwrap();
}

#[test]
fn a_dry_run_remembers_nothing() {
    let dir = TempDir::new().unwrap();
    let mut ws = fast_workspace(dir.path());
    let (old, new) = (at_version(&ws, 4, "a"), at_version(&ws, 5, "b"));
    ws.use_account_directory(new).unwrap();
    ws.check_published_directory(&old).unwrap();
}

#[test]
fn an_unreadable_memory_is_no_first_contact() {
    let dir = TempDir::new().unwrap();
    let ws = fast_workspace(dir.path());
    fs::write(ws.seen_directory_path(), b"garbage").unwrap();
    let offered = at_version(&ws, 9, "a");
    assert!(matches!(
        ws.note_published_directory(&offered),
        Err(LifecycleError::Cbor(_))
    ));
}
