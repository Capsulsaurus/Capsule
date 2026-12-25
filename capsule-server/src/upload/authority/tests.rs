use capsule_core::crypto::keys::{DeviceEntry, DirectoryCore, HybridSigningKey};

use super::*;

const DEVICE: Uuid = Uuid::from_u128(0xD1);

/// Version 7 of a directory listing [`DEVICE`].
fn directory(added_at: &str, revoked_at: Option<&str>) -> DeviceDirectory {
    let key = HybridSigningKey::from_seed64(&[1; 64]);
    DirectoryCore {
        recovery: None,
        user_id: Uuid::from_u128(7),
        directory_version: 7,
        updated_at: "2026-01-01T00:00:00Z".to_owned(),
        devices: vec![DeviceEntry {
            device_id: DEVICE,
            dsk_public: key.verifying_key(),
            dek_public: None,
            added_at: added_at.to_owned(),
            revoked_at: revoked_at.map(str::to_owned),
            unknown: Default::default(),
        }],
        unknown: Default::default(),
    }
    .sign(&key)
}

/// Invariant 7 reads the entry and its revocation, never a time: an entry dated in the far future,
/// or not dated at all, is as listed as any other.
#[test]
fn a_listed_device_is_in_force_whatever_its_dates_say() {
    for added_at in ["1999-01-01T00:00:00Z", "2999-01-01T00:00:00Z", "yesterday"] {
        let judged = DeviceInForce::judge(Some(&directory(added_at, None)), DEVICE)
            .expect("the device is listed");
        assert_eq!(judged.device(), DEVICE);
        assert_eq!(judged.directory_version(), 7);
    }
}

#[test]
fn a_revoked_an_unlisted_and_a_directoryless_device_are_refused() {
    // Revoked is revoked: a date still to come does not leave the device in force until then.
    for revoked_at in ["2026-04-01T00:00:00Z", "2999-01-01T00:00:00Z"] {
        assert_eq!(
            DeviceInForce::judge(
                Some(&directory("2026-01-01T00:00:00Z", Some(revoked_at))),
                DEVICE
            ),
            Err(DeviceFault::Revoked)
        );
    }
    assert_eq!(
        DeviceInForce::judge(
            Some(&directory("2026-01-01T00:00:00Z", None)),
            Uuid::from_u128(0xD2)
        ),
        Err(DeviceFault::Unlisted)
    );
    assert_eq!(
        DeviceInForce::judge(None, DEVICE),
        Err(DeviceFault::NoDirectory)
    );
}
