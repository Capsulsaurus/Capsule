use capsule_core::crypto::provenance::NewerVersion;
use capsule_sdk::fetch::FetchError;

use super::*;

/// #1802: rule C8 of Write Authorization, case by case. Only what may verify at a later run holds up
/// an album.
#[test]
fn only_a_history_that_may_still_verify_holds_up_an_album() {
    let hash = || "head".to_owned();
    let cases = [
        (
            HistoryError::Fetch {
                hash: hash(),
                source: FetchError::Gone,
            },
            true,
        ),
        (
            HistoryError::Newer {
                hash: hash(),
                newer: NewerVersion::Record(99),
            },
            true,
        ),
        (
            HistoryError::Malformed {
                hash: hash(),
                detail: "no map".to_owned(),
            },
            false,
        ),
        (HistoryError::TooLong { limit: 1 }, false),
        (HistoryError::Unbound, false),
    ];
    for (error, waits) in cases {
        assert_eq!(may_still_verify(&error), waits, "{error:?}");
    }
}
