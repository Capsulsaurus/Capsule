use super::*;

fn held(reason: &'static str, state: HoldState, overdue: bool) -> Code {
    let hold = Hold {
        state,
        reason,
        detail: String::new(),
    };
    held_code(&Unverified {
        overdue,
        ..Unverified::new(b"an-asset", &hold)
    })
}

#[test]
fn an_unsettled_entry_is_the_finding_that_names_its_way_out() {
    use HoldState::{Pending, Quarantined};
    for (reason, state, overdue, expected) in [
        (Hold::NEWER, Pending, false, Code::AlbumVersionNewer),
        (Hold::SERVER_BEHIND, Pending, false, Code::SyncServerBehind),
        (Hold::AWAITING_KEYS, Pending, false, Code::KeyPending),
        (Hold::AWAITING_KEYS, Pending, true, Code::KeyOverdue),
        (Hold::STALE, Quarantined, false, Code::StaleRevival),
        ("rejected", Quarantined, false, Code::SyncRefused),
        ("never_verified", Pending, false, Code::SyncUnverified),
    ] {
        assert_eq!(held(reason, state, overdue), expected, "{reason}");
    }
}

#[test]
fn a_library_that_did_not_open_is_refused_or_reported_by_why() {
    let root = tempfile::tempdir().unwrap();
    let kind = |error| crate::failure::Failure::of(&unopened(root.path(), error).unwrap_err()).kind;
    let nothing = LifecycleError::Io("not found".to_owned());
    assert_eq!(kind(nothing), Kind::Usage, "no library is there");

    std::fs::create_dir(root.path().join(".library")).unwrap();
    let passphrase = LifecycleError::Crypto(CryptoError::Auth("unwrap"));
    assert_eq!(kind(passphrase), Kind::Usage);

    let newer = LibraryError::CatalogTooNew {
        found: 9,
        supported: 8,
    };
    let (_, found) = unopened(root.path(), newer.into()).unwrap();
    assert_eq!(found.unwrap().code, Code::CatalogNewer);

    let missing = root.path().join(".library/account.cbor");
    let (reason, found) =
        unopened(root.path(), LifecycleError::AccountFileMissing(missing)).unwrap();
    assert!(reason.contains(".library/account.cbor"), "{reason}");
    assert_eq!(found, None);

    let missing = root.path().join(".library/albums.cbor");
    let (reason, found) = unopened(root.path(), LifecycleError::AlbumKeysMissing(missing)).unwrap();
    assert!(reason.contains(".library/albums.cbor"), "{reason}");
    assert_eq!(found, None);

    let damaged = LifecycleError::Cbor("torn".to_owned());
    assert_eq!(unopened(root.path(), damaged).unwrap().1, None);
}

/// An original that cannot be read has no time to compare, so the check did not look at everything.
#[test]
fn an_unreadable_original_leaves_the_capture_times_unchecked() {
    let mut detected = repair::Detection {
        scanned: 1,
        agrees: 1,
        ..Default::default()
    };
    let mut report = Report::default();
    capture_times(&mut report, &detected);
    assert_eq!(report.verdict(), Verdict::Clean);

    detected
        .unreadable
        .push((uuid::Uuid::nil(), "permission denied".to_owned()));
    let mut report = Report::default();
    capture_times(&mut report, &detected);
    assert_eq!(report.verdict(), Verdict::Unchecked);
}
