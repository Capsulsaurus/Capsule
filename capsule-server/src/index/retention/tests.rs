//! The rule for a trashed asset's deadline, over every pairing of deleter and window.

use super::*;

const DAY: i64 = 24 * 60 * 60;

fn days(days: i64) -> SignedDuration {
    SignedDuration::from_secs(days * DAY)
}

fn at(day: i64) -> Timestamp {
    Timestamp::UNIX_EPOCH + days(day)
}

/// The deadline of a delete by `by` received on day 100, in an album that keeps its trash for 60
/// days, of an asset `creator` made in an album `owner` owns.
fn until(by: &str, running: Option<Option<Timestamp>>, asked: Option<i64>) -> Option<Timestamp> {
    let terms = DeleteTerms {
        by: Some(UserId::new(by)),
        album_retention_secs: u64::try_from(60 * DAY).unwrap(),
    };
    let creator = UserId::new("creator");
    terms.deadline(
        &OwnerId::new("owner"),
        Some(&creator),
        running,
        asked.map(|asked| at(100 + asked)),
        at(100),
    )
}

/// The creator and the owner have the window they ask for, from the receipt on. Anyone else has
/// at least the album's.
#[test]
fn only_the_creator_and_the_owner_go_under_the_albums_window() {
    for by in ["creator", "owner"] {
        assert_eq!(until(by, None, Some(1)), Some(at(101)), "{by}");
        assert_eq!(until(by, None, Some(90)), Some(at(190)), "{by}");
    }
    assert_eq!(until("writer", None, Some(1)), Some(at(160)));
    assert_eq!(until("writer", None, Some(90)), Some(at(190)));
    // A delete that asks for no window is never purged, whoever signs it.
    assert_eq!(until("writer", None, None), None);
    assert_eq!(until("owner", None, None), None);
}

/// A second delete only ever brings the end forward, and only for the creator or the owner.
#[test]
fn a_second_delete_shortens_and_never_extends() {
    let running = Some(Some(at(120)));
    for by in ["creator", "owner"] {
        assert_eq!(until(by, running, Some(0)), Some(at(100)), "{by}");
        assert_eq!(until(by, running, Some(90)), Some(at(120)), "{by}");
        assert_eq!(until(by, running, None), Some(at(120)), "{by}");
        assert_eq!(until(by, Some(None), Some(0)), Some(at(100)), "{by}");
    }
    assert_eq!(until("writer", running, Some(0)), Some(at(120)));
    assert_eq!(until("writer", running, Some(90)), Some(at(120)));
    assert_eq!(until("writer", Some(None), Some(0)), None);
}

/// An asset with no creator on record was made by nobody who asks, and a window no calendar holds
/// ends with it.
#[test]
fn an_unknown_creator_decides_nothing() {
    let terms = DeleteTerms {
        by: Some(UserId::new("creator")),
        album_retention_secs: u64::MAX,
    };
    let owner = OwnerId::new("owner");
    assert_eq!(
        terms.deadline(&owner, None, None, Some(at(101)), at(100)),
        Some(Timestamp::MAX)
    );
}

/// A deleter the server did not identify is neither the creator nor the owner, also of an asset
/// whose creator is not on record either, and the ledger keeps it so.
#[test]
fn an_unidentified_deleter_decides_nothing() {
    let terms = DeleteTerms {
        by: None,
        album_retention_secs: u64::try_from(60 * DAY).unwrap(),
    };
    let owner = OwnerId::new("owner");
    let creator = UserId::new("creator");
    for creator in [None, Some(&creator)] {
        let until = |running| terms.deadline(&owner, creator, running, Some(at(100)), at(100));
        assert_eq!(until(None), Some(at(160)));
        assert_eq!(until(Some(Some(at(170)))), Some(at(170)));
    }
    let kept = capsule_core::cbor::to_canonical_vec(&terms).unwrap();
    assert_eq!(
        capsule_core::cbor::from_slice::<DeleteTerms>(&kept).unwrap(),
        terms
    );
}
