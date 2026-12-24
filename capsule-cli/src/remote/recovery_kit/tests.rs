use capsule_core::crypto::primitives::Argon2Params;
use jiff::SignedDuration;
use tempfile::TempDir;

use super::*;

const FAST: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

fn seen(generation: u64) -> SeenEscrow {
    SeenEscrow {
        generation,
        digest: format!("digest {generation}"),
    }
}

fn library(dir: &TempDir) -> Workspace {
    Workspace::create_with_params(dir.path(), b"passphrase", FAST).expect("a library")
}

#[test]
fn a_check_comes_due_and_another_backup_starts_the_schedule_again() {
    let dir = TempDir::new().unwrap();
    let library = library(&dir);
    let start = Timestamp::UNIX_EPOCH;
    let day = |days: i64| start + SignedDuration::from_hours(24 * days);
    let checks = scheduled(&library, &seen(1), start).unwrap();
    save(&library, &checks).unwrap();
    assert_eq!(report(&checks, None, day(6)).secret, SecretCheck::Scheduled);
    let due = report(&checks, None, day(8));
    assert_eq!(due.secret, SecretCheck::Due);
    assert!(due.warnings()[0].contains("--check"));

    // Read back from disk, for the same backup and then for another.
    let same = scheduled(&library, &seen(1), day(8)).unwrap();
    assert_eq!(same, checks);
    let next = scheduled(&library, &seen(2), day(8)).unwrap();
    assert_eq!(report(&next, None, day(9)).secret, SecretCheck::Scheduled);
}

#[test]
fn a_failing_secret_is_told_apart_from_one_that_is_due() {
    let dir = TempDir::new().unwrap();
    let mut checks = scheduled(&library(&dir), &seen(1), Timestamp::UNIX_EPOCH).unwrap();
    for session in 0..3 {
        checks
            .cadence
            .record_failure(Timestamp::UNIX_EPOCH, session);
    }
    let failing = report(&checks, None, Timestamp::UNIX_EPOCH);
    assert_eq!(failing.secret, SecretCheck::Failing);
    assert!(failing.warnings()[0].contains("--replace"));
}

#[test]
fn a_kit_that_is_none_or_another_accounts_is_refused_and_leaves_nothing() {
    let dir = TempDir::new().unwrap();
    let target = dir.path().join("new");
    let refused = recover_from_kit(b"not a kit", &target, "secret", b"new", FAST);
    assert!(matches!(refused, Err(RemoteError::Kit(_))));
    assert!(!target.exists());
}
