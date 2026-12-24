use tempfile::TempDir;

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
