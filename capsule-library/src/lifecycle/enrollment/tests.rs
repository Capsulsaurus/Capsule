use capsule_core::crypto::keys::DirectoryError;
use tempfile::TempDir;

use super::super::{FAST_PARAMS, LifecycleError, fast_workspace};
use super::*;

/// A, and a second device B that is joining its account.
fn two_devices() -> (TempDir, Workspace, NewDevice) {
    let lib_a = TempDir::new().unwrap();
    let a = fast_workspace(lib_a.path());
    (lib_a, a, NewDevice::generate())
}

/// Relay a payload through its wire form, as the server would carry it.
fn relay(payload: &EnrollmentPayload) -> EnrollmentPayload {
    EnrollmentPayload::decode(&payload.encode().unwrap()).unwrap()
}

/// **The ceremony, end to end, with nothing on the relay.** The commitment opens, both
/// codes match, A cross-signs B, and B verifies the directory it receives under the identity
/// key A advertised — finding itself and A in it.
#[test]
fn an_untampered_ceremony_admits_the_new_device() {
    let (_la, mut a, b) = two_devices();
    let before = a.device_directory().core.directory_version;

    let a_keys = a.enrollment_initiator_keys();
    let b_keys = b.advertised().clone();
    let EnrollmentPayload::Commitment(commitment) =
        relay(&EnrollmentPayload::Commitment(b_keys.commitment()))
    else {
        panic!("commitment did not round-trip");
    };
    let EnrollmentPayload::InitiatorKeys(a_seen_by_b) =
        relay(&EnrollmentPayload::InitiatorKeys(a_keys.clone()))
    else {
        panic!("initiator keys did not round-trip");
    };
    let EnrollmentPayload::EnrolleeKeys(b_seen_by_a) =
        relay(&EnrollmentPayload::EnrolleeKeys(b_keys.clone()))
    else {
        panic!("enrollee keys did not round-trip");
    };
    assert!(b_seen_by_a.matches_commitment(&commitment));

    assert_eq!(a_seen_by_b, a_keys);
    let code_on_a = enrollment_safety_code(&a_keys, &b_seen_by_a);
    let code_on_b = enrollment_safety_code(&a_seen_by_b, &b_keys);
    assert_eq!(code_on_a, code_on_b);

    let directory = a
        .cross_sign_device(
            b_seen_by_a
                .clone()
                .into_device_entry("2026-06-01T00:00:00Z".into()),
        )
        .unwrap();
    assert_eq!(directory.core.directory_version, before + 1);
    assert_eq!(a.device_directory(), &directory);

    let EnrollmentPayload::Directory(received) = relay(&EnrollmentPayload::Directory(directory))
    else {
        panic!("directory did not round-trip");
    };
    assert!(received.verify(&a_seen_by_b.user_ik_public));
    assert_eq!(received.core.user_id, a_seen_by_b.user_id);
    assert!(received.device(&a.device_id()).is_some());
    // A sends the keys, and B has a library of the account that shares A's albums' owner.
    let EnrollmentPayload::Keys(sealed) = relay(&EnrollmentPayload::Keys(
        a.seal_account_keys(&a_keys, &b_seen_by_a).unwrap(),
    )) else {
        panic!("sealed keys did not round-trip");
    };
    let lib_b = TempDir::new().unwrap();
    let root = lib_b.path().join("library");
    let b_id = b.advertised().device_id;
    let library = b
        .create_library(
            &root,
            b"device b",
            FAST_PARAMS,
            &a_seen_by_b,
            &received,
            &sealed,
        )
        .unwrap();
    drop(library);
    let library = Workspace::open(&root, b"device b", FAST_PARAMS).unwrap();
    assert_eq!(library.device_id(), b_id);
    assert_eq!(Workspace::library_id(&root).unwrap(), Some(b_id));
    assert_ne!(a.device_id(), b_id);
    assert_eq!(library.user_id(), a.user_id());
    assert_eq!(library.user_ik_public(), a.user_ik_public());
    assert_eq!(library.default_album_id(), a.default_album_id());
    assert_eq!(library.device_directory(), &received);
    // The server goes back to the directory from before this device: what the code covered stands.
    let mut older = received.core.clone();
    older.directory_version -= 1;
    let older = older.sign(&a.account.user_ik);
    assert!(matches!(
        library.check_published_directory(&older),
        Err(LifecycleError::DirectoryRolledBack { .. })
    ));
}

/// **The MITM abort.** A relay that swaps in its own device's keys toward A leaves the two
/// devices showing different codes.
#[test]
fn a_relay_that_swaps_the_enrollee_keys_diverges_the_codes() {
    let (_la, a, b) = two_devices();
    let lib_m = TempDir::new().unwrap();
    let mallory = fast_workspace(lib_m.path());

    let a_keys = a.enrollment_initiator_keys();
    let b_keys = b.advertised().clone();
    let swapped = NewDevice::generate().advertised().clone();
    assert_ne!(
        enrollment_safety_code(&a_keys, &swapped),
        enrollment_safety_code(&a_keys, &b_keys)
    );
    // And keys revealed after the fact do not open B's commitment.
    assert!(!swapped.matches_commitment(&b_keys.commitment()));
    // Nor does a relay that swaps A's keys toward B go unnoticed.
    assert_ne!(
        enrollment_safety_code(&mallory.enrollment_initiator_keys(), &b_keys),
        enrollment_safety_code(&a_keys, &b_keys)
    );
}

/// **The offline-grinding defence.** A's device keys are already published, so a man in the
/// middle knows them before it commits toward A. A fresh nonce per ceremony means it still
/// cannot predict the code A will show: the same static keys under another nonce give
/// another code. Likewise B's nonce rides under its commitment, so B's revealed keys from an
/// earlier attempt do not predict the next attempt's code or open its commitment.
#[test]
fn each_ceremony_draws_fresh_nonces_that_the_code_and_commitment_cover() {
    let (_la, a, b) = two_devices();
    let a_first = a.enrollment_initiator_keys();
    let a_second = a.enrollment_initiator_keys();
    let b_first = b.advertised().clone();
    let b_second = EnrolleeKeys {
        nonce: NewDevice::generate().advertised().nonce,
        ..b_first.clone()
    };

    // The static keys are the same; only the nonce is fresh.
    assert_eq!(a_first.dsk_public, a_second.dsk_public);
    assert_eq!(b_first.dsk_public, b_second.dsk_public);
    assert_ne!(a_first.nonce, a_second.nonce);
    assert_ne!(b_first.nonce, b_second.nonce);

    // A man in the middle holding A's published keys and an old nonce mispredicts the code.
    assert_ne!(
        enrollment_safety_code(&a_first, &b_first),
        enrollment_safety_code(&a_second, &b_first)
    );
    assert_ne!(
        enrollment_safety_code(&a_first, &b_first),
        enrollment_safety_code(&a_first, &b_second)
    );
    // B's commitment binds its nonce, not just its keys.
    assert_ne!(b_first.commitment(), b_second.commitment());
    assert!(!b_second.matches_commitment(&b_first.commitment()));
}

/// A refused cross-sign surfaces the directory's reason and leaves A's directory as it was.
#[test]
fn cross_signing_a_listed_device_is_refused_and_changes_nothing() {
    let (_la, mut a, b) = two_devices();
    let entry = b
        .advertised()
        .clone()
        .into_device_entry("2026-06-01T00:00:00Z".into());
    a.cross_sign_device(entry.clone()).unwrap();
    let admitted = a.device_directory().clone();

    let err = a.cross_sign_device(entry).unwrap_err();
    assert!(matches!(
        err,
        LifecycleError::Directory(DirectoryError::DeviceAlreadyListed(id)) if id == b.advertised().device_id
    ));
    assert_eq!(a.device_directory(), &admitted);

    // A's own device cannot be re-enrolled either.
    let own = EnrolleeKeys {
        device_id: a.device_id(),
        ..NewDevice::generate().advertised().clone()
    }
    .into_device_entry("2026-06-01T00:00:00Z".into());
    assert!(matches!(
        a.cross_sign_device(own),
        Err(LifecycleError::Directory(
            DirectoryError::DeviceAlreadyListed(_)
        ))
    ));
    assert_eq!(a.device_directory(), &admitted);
}

/// **#562.** A cross-signed device and the version it bumped survive a reopen of A, and the
/// next device A cross-signs lands on top of it rather than on a rebuilt version-1 directory.
#[test]
fn a_cross_signed_device_survives_a_reopen() {
    let (la, mut a, b) = two_devices();
    let admitted = a
        .cross_sign_device(
            b.advertised()
                .clone()
                .into_device_entry("2026-06-01T00:00:00Z".into()),
        )
        .unwrap();
    let directory_path = Workspace::directory_path(la.path());
    assert!(
        !crate::utils::paths::tmp_path(&directory_path).exists(),
        "the staged directory was renamed into place, not left beside it"
    );
    let a_id = a.device_id();
    drop(a);

    let mut reopened = Workspace::open(la.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(reopened.device_id(), a_id);
    assert_eq!(reopened.device_directory(), &admitted);
    assert!(
        reopened
            .device_directory()
            .device(&b.advertised().device_id)
            .is_some()
    );

    let c = NewDevice::generate();
    let next = reopened
        .cross_sign_device(
            c.advertised()
                .clone()
                .into_device_entry("2026-06-02T00:00:00Z".into()),
        )
        .unwrap();
    assert_eq!(
        next.core.directory_version,
        admitted.core.directory_version + 1
    );
    assert!(
        next.device(&b.advertised().device_id).is_some(),
        "B was not forgotten"
    );
    assert!(next.device(&c.advertised().device_id).is_some());
}

/// **#562.** A cross-sign that cannot be persisted is refused and adopts nothing, so memory
/// never runs ahead of the directory a reopen would restore.
#[test]
fn a_cross_sign_that_cannot_be_persisted_changes_nothing() {
    let (la, mut a, b) = two_devices();
    let before = a.device_directory().clone();
    // A directory where the file belongs makes the rename fail.
    let directory_path = Workspace::directory_path(la.path());
    std::fs::remove_file(&directory_path).unwrap();
    std::fs::create_dir(&directory_path).unwrap();

    let err = a
        .cross_sign_device(
            b.advertised()
                .clone()
                .into_device_entry("2026-06-01T00:00:00Z".into()),
        )
        .unwrap_err();
    assert!(matches!(err, LifecycleError::Io(_)), "{err:?}");
    assert_eq!(a.device_directory(), &before);
}

/// The entry A signs carries A's clock and no revocation, whatever B might have hoped for.
#[test]
fn the_cross_signed_entry_is_live_and_dated_by_the_initiator() {
    let (_la, _a, b) = two_devices();
    let entry = b
        .advertised()
        .clone()
        .into_device_entry("2026-06-01T00:00:00Z".into());
    assert_eq!(entry.added_at, "2026-06-01T00:00:00Z");
    assert_eq!(entry.revoked_at, None);
    assert_eq!(entry.device_id, b.advertised().device_id);
}

/// B writes nothing until everything it received answers the code the user compared.
#[test]
fn a_new_device_creates_no_library_from_another_accounts_directory_or_keys() {
    let (_la, a, b) = two_devices();
    let lib_m = TempDir::new().unwrap();
    let mallory = fast_workspace(lib_m.path());
    let a_keys = a.enrollment_initiator_keys();
    let keys = b.advertised().clone();
    let entry = keys
        .clone()
        .into_device_entry("2026-06-01T00:00:00Z".into());
    let good = a
        .directory_with_device(a.device_directory(), entry.clone())
        .unwrap();
    let foreign = mallory
        .directory_with_device(mallory.device_directory(), entry)
        .unwrap();
    let without_b = a.device_directory().clone();
    let sealed = a.seal_account_keys(&a_keys, &keys).unwrap();
    let other_ceremony = a
        .seal_account_keys(&a.enrollment_initiator_keys(), &keys)
        .unwrap();

    let lib_b = TempDir::new().unwrap();
    let root = lib_b.path().join("library");
    // The same new device tries each: rebuilt around the same keys, as `create_library` spends it.
    let attempt = |device: NewDevice, directory: &DeviceDirectory, sealed: &SealedKeys| {
        let refused = device.create_library(&root, b"b", FAST_PARAMS, &a_keys, directory, sealed);
        assert!(!root.exists(), "nothing is written");
        refused.err().expect("refused")
    };
    let untrusted = |error| matches!(error, LifecycleError::UntrustedDirectory(_));
    let again = |device: &NewDevice| NewDevice {
        keys: DeviceKeys {
            device_id: device.keys.device_id,
            ..DeviceKeys::generate(crate::ambient::system_ids())
        },
        advertised: device.advertised.clone(),
    };
    assert!(untrusted(attempt(again(&b), &foreign, &sealed)));
    assert!(untrusted(attempt(again(&b), &without_b, &sealed)));
    assert!(matches!(
        attempt(b, &good, &other_ceremony),
        LifecycleError::Crypto(_)
    ));
}
