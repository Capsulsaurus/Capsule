use super::*;
use crate::crypto::authority::{Authority, ReferenceAuthority};
use crate::crypto::keys::directory::{DeviceEntry, DirectoryCore};

const ALBUM: Uuid = Uuid::from_u128(0xA1);
const USER: Uuid = Uuid::from_u128(0x05E2);
const DEVICE: Uuid = Uuid::from_u128(0xD1);

fn key(seed: u8) -> HybridSigningKey {
    HybridSigningKey::from_seed_bytes(&[seed; 32], &[seed; 32])
}

fn record(n: u8) -> (Uuid, Hash32) {
    (Uuid::from_u128(n.into()), Hash32::from_bytes([n; 32]))
}

fn set(records: impl IntoIterator<Item = u8>) -> AdmittedRecords {
    records.into_iter().map(record).collect()
}

#[test]
fn a_closing_covers_the_set_and_not_the_order_it_was_seen_in() {
    assert_eq!(set([1, 2, 3]).closing(), set([3, 1, 2]).closing());
    assert_eq!(set([1, 2]).closing().count, 2);
    for other in [set([]), set([1]), set([1, 3]), set([1, 2, 3])] {
        assert_ne!(set([1, 2]).closing().digest, other.closing().digest);
    }
}

#[test]
fn a_set_holds_every_record_of_an_asset() {
    let mut records = set([1]);
    let later = Hash32::from_bytes([9; 32]);
    records.insert(record(1).0, later);
    assert_eq!(records.len(), 2);
    assert!(records.contains(&record(1).0, &record(1).1));
    assert!(records.contains(&record(1).0, &later));
    assert_ne!(records.closing(), set([1]).closing());
    let bytes: ByteBuf = records.clone().into();
    assert_eq!(AdmittedRecords::try_from(bytes), Ok(records));
}

/// A set of creates alone, as the builds before every change was covered wrote it, keeps its
/// digest: an album closed then still opens.
#[test]
fn a_set_from_before_every_change_was_covered_keeps_its_closing() {
    assert_eq!(
        set([1, 2]).closing().digest.to_string(),
        "243361d2b69429c6ee4a73e5f3fc1e4a412689a5faeee72c6c65d1c932ca462f"
    );
}

/// A set has one encoding, so its closing and a store's bytes cannot drift apart.
#[test]
fn a_set_decodes_only_from_its_own_encoding() {
    let bytes = |records: &AdmittedRecords| -> Vec<u8> {
        let bytes: ByteBuf = records.clone().into();
        bytes.into_vec()
    };
    let decode = |bytes: Vec<u8>| AdmittedRecords::try_from(ByteBuf::from(bytes));
    let two = bytes(&set([1, 2]));
    assert_eq!(decode(two.clone()), Ok(set([1, 2])));
    assert_eq!(two.len(), set([1, 2]).encoded_len());
    let swapped = [&two[PAIR_LEN..], &two[..PAIR_LEN]].concat();
    let twice = [&two[..PAIR_LEN], &two[..PAIR_LEN]].concat();
    for bad in [two[..=PAIR_LEN].to_vec(), swapped, twice] {
        assert!(decode(bad).is_err());
    }
}

/// Epoch 1 admitted 1, epoch 2 admitted 2 and took the late record 5, and epoch 3 is open.
fn admissions() -> Admissions {
    let mut admissions = Admissions::default();
    for records in [set([1]), set([2, 5])] {
        let epoch = admissions.closed.len() as u32 + 1;
        admissions.record(records.0);
        let seen = admissions.open().clone();
        admissions.close(epoch, seen.closing(), seen);
    }
    admissions
}

#[test]
fn a_record_is_judged_by_every_epoch_closed_since() {
    let mut admissions = admissions();
    let judge = |a: &Admissions, epoch, n| a.judge(3, epoch, &record(n).0, &record(n).1);
    assert_eq!(judge(&admissions, 1, 1), Admission::Admitted);
    assert_eq!(judge(&admissions, 1, 5), Admission::Admitted);
    assert_eq!(judge(&admissions, 1, 7), Admission::Late);
    assert_eq!(judge(&admissions, 3, 7), Admission::Open);
    admissions.record([record(7)]);
    assert_eq!(judge(&admissions, 1, 7), Admission::Admitted);

    // Without the records of epoch 2, one of epoch 1 may have been admitted late.
    admissions.closed.get_mut(&2).unwrap().records = None;
    assert_eq!(judge(&admissions, 1, 1), Admission::Admitted);
    assert_eq!(judge(&admissions, 1, 8), Admission::Unknown);
    assert!(!admissions.learn(2, set([2])));
    assert_eq!(judge(&admissions, 1, 8), Admission::Unknown);
    assert!(admissions.learn(2, set([2, 5])));
    assert_eq!(judge(&admissions, 1, 8), Admission::Late);
}

/// Another member closed the epoch over a record this device never saw, or without one it did.
#[test]
fn a_set_that_is_not_the_one_closed_is_not_kept() {
    let mut admissions = Admissions::default();
    admissions.close(1, set([1, 2]).closing(), set([1]));
    assert_eq!(admissions.records_of(1), None);
    assert_eq!(admissions.closing_of(1), Some(set([1, 2]).closing()));
}

fn directory(revoked: bool) -> DeviceDirectory {
    DirectoryCore {
        user_id: USER,
        directory_version: 1,
        updated_at: "2026-05-30T00:00:00Z".into(),
        devices: vec![DeviceEntry {
            device_id: DEVICE,
            dsk_public: key(1).verifying_key(),
            dek_public: None,
            added_at: "2026-05-30T00:00:00Z".into(),
            revoked_at: revoked.then(|| "2026-06-30T00:00:00Z".into()),
            unknown: BTreeMap::default(),
        }],
        recovery: None,
        unknown: BTreeMap::default(),
    }
    .sign(&key(9))
}

/// An album whose epoch 1, with write key 1, admitted record 1 and is closed. Key 2 is epoch 2's.
fn album() -> Authority {
    let admin = key(8);
    let mut ledger = ReferenceAuthority::new(ALBUM, admin.verifying_key()).with_epoch(
        &admin,
        AmkVersion(1),
        &key(1).verifying_key(),
        true,
    );
    ledger.record_admitted([record(1)]);
    ledger.attest_epoch(&admin, AmkVersion(2), &key(2).verifying_key(), true);
    ledger.into()
}

fn admission(epoch: u32) -> AdmissionCore {
    AdmissionCore {
        album_id: ALBUM,
        asset_id: record(5).0,
        statement_hash: record(5).1,
        amk_version: epoch,
        user_id: USER,
        device_id: DEVICE,
    }
}

#[test]
fn a_current_writer_admits_a_late_record() {
    let mut album = album();
    let judge = |album: &Authority| album.admission(AmkVersion(1), &record(5).0, &record(5).1);
    assert_eq!(judge(&album), Admission::Late);
    let signed = admission(2).sign(&key(2), &key(1)).unwrap();
    album.admit(&signed, &directory(false)).unwrap();
    assert_eq!(judge(&album), Admission::Admitted);
}

/// Above all the key of a closed epoch admits nothing, or a removed writer would admit its own.
#[test]
fn an_admission_needs_the_current_write_key_and_a_live_device() {
    let signed =
        |core: AdmissionCore, write: u8, device: u8| core.sign(&key(write), &key(device)).unwrap();
    let other_album = AdmissionCore {
        album_id: Uuid::from_u128(2),
        ..admission(2)
    };
    let mut swapped = signed(admission(2), 2, 1);
    swapped.core.asset_id = record(6).0;
    let cases = [
        (
            signed(other_album, 2, 1),
            false,
            AdmissionRefused::WrongAlbum,
        ),
        (
            signed(admission(1), 1, 1),
            false,
            AdmissionRefused::NotCurrent,
        ),
        (
            signed(admission(2), 1, 1),
            false,
            AdmissionRefused::BadSignature,
        ),
        (
            signed(admission(2), 2, 3),
            false,
            AdmissionRefused::BadSignature,
        ),
        (swapped, false, AdmissionRefused::BadSignature),
        (
            signed(admission(2), 2, 1),
            true,
            AdmissionRefused::UnknownDevice,
        ),
    ];
    for (admission, revoked, why) in cases {
        let mut album = album();
        assert_eq!(album.admit(&admission, &directory(revoked)), Err(why));
        assert_eq!(
            album.admission(AmkVersion(1), &record(5).0, &record(5).1),
            Admission::Late
        );
    }
}
