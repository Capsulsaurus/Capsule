use super::*;

/// An epoch this device does not know may be one another device opened, so its asset waits for the
/// key. A signature that does not verify is refused.
#[test]
fn an_epoch_not_known_here_waits_and_a_bad_signature_does_not() {
    let hold = |reason| hold_of(&QuarantineReason::Rejected(reason));
    let newer = hold(RejectReason::WrongEpoch);
    assert_eq!(newer.state, HoldState::Pending);
    assert!(newer.waits_for_a_key());
    let forged = hold(RejectReason::BadWriteSig);
    assert_eq!(forged.state, HoldState::Quarantined);
    assert!(!forged.waits_for_a_key());
}
