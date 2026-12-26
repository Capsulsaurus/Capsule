use openmls::prelude::MlsMessageIn;
use uuid::Uuid;

use super::super::AlbumAuthority as _;
use super::super::messages::HistoryPolicy;
use super::super::tests::{Album, Device, add_and_join, album, known, to_in};
use super::*;
use crate::crypto::hash::Hash32;

/// Rotate as the owner, with everyone at the new epoch and no key delivered yet.
fn rotated(album: &mut Album) -> (AmkVersion, Vec<MlsMessageIn>) {
    let rotation = album.owner.rotate_epoch().unwrap();
    let commit = to_in(rotation.commit);
    album.writer.process_commit(&commit, &known()).unwrap();
    album.reader.process_commit(&commit, &known()).unwrap();
    (
        album.owner.epoch_ceiling(),
        rotation.key_delivery.into_iter().map(to_in).collect(),
    )
}

/// Send `payload` from `by` and give it to `to`, whose state must not change on a refusal.
fn delivered(
    by: &mut OpenMlsAuthority,
    to: &mut OpenMlsAuthority,
    payload: &MlsAppPayload,
) -> Result<()> {
    let message = to_in(by.create_app_message(payload).unwrap());
    let before = to.export_state().unwrap();
    let taken = to.process_key_delivery(message);
    if taken.is_err() {
        assert_eq!(to.export_state().unwrap(), before);
    }
    taken
}

/// A distribution of `key` as the write key of `version`, sealed to every other writer.
fn distribution(
    by: &OpenMlsAuthority,
    version: AmkVersion,
    key: &HybridSigningKey,
) -> MlsAppPayload {
    let sealed = by
        .writers()
        .into_iter()
        .map(|leaf| {
            by.seal_write_key(leaf, version, &*key.to_seed_bytes())
                .unwrap()
        })
        .collect();
    MlsAppPayload::WriteTier(WriteTierDistribution {
        amk_version: version.0,
        sealed,
    })
}

#[test]
fn a_reader_is_never_handed_a_write_key_it_can_open() {
    let mut album = album();
    let (epoch, delivery) = rotated(&mut album);
    for message in delivery {
        album.writer.process_key_delivery(message.clone()).unwrap();
        album.reader.process_key_delivery(message).unwrap();
    }
    assert!(album.writer.write_tier_signing_key(epoch).is_some());
    assert!(album.reader.write_tier_signing_key(epoch).is_none());
    assert!(album.reader.has_amk(epoch));

    // The copy it did see is sealed to another leaf.
    let key = album.owner.write_tier_signing_key(epoch).unwrap().clone();
    let MlsAppPayload::WriteTier(message) = distribution(&album.owner, epoch, &key) else {
        unreachable!()
    };
    for sealed in &message.sealed {
        assert!(album.reader.open_write_key(sealed, epoch.0).is_err());
    }
}

#[test]
fn a_sealed_write_key_opens_for_its_epoch_alone() {
    let mut album = album();
    let (epoch, _) = rotated(&mut album);
    let key = HybridSigningKey::generate();
    let own = album.writer.group.own_leaf_index();
    let sealed = album
        .owner
        .seal_write_key(own, epoch, &*key.to_seed_bytes())
        .unwrap();
    assert_eq!(
        *album.writer.open_write_key(&sealed, epoch.0).unwrap(),
        *key.to_seed_bytes()
    );
    assert!(album.writer.open_write_key(&sealed, epoch.0 + 1).is_err());
}

#[test]
fn a_write_key_is_taken_only_from_the_leaf_that_opened_the_epoch() {
    let mut album = album();
    let (epoch, delivery) = rotated(&mut album);
    // The genuine key, passed on by another writer who holds it.
    for message in delivery {
        album.writer.process_key_delivery(message).unwrap();
    }
    let genuine = album.writer.write_tier_signing_key(epoch).unwrap().clone();
    let relayed = distribution(&album.writer, epoch, &genuine);
    assert!(matches!(
        delivered(&mut album.writer, &mut album.owner, &relayed),
        Err(OpenMlsAuthorityError::WrongSender(_))
    ));

    // Another key, from the leaf that did open it.
    let forged = distribution(&album.owner, epoch, &HybridSigningKey::generate());
    assert!(matches!(
        delivered(&mut album.owner, &mut album.writer, &forged),
        Err(OpenMlsAuthorityError::KeyDivergence(at)) if at == epoch.0
    ));
    assert_eq!(
        album
            .writer
            .write_tier_signing_key(epoch)
            .unwrap()
            .verifying_key(),
        genuine.verifying_key()
    );
}

#[test]
fn a_receipt_that_disagrees_with_the_receivers_own_export_is_refused() {
    let mut album = album();
    let (epoch, _) = rotated(&mut album);
    let receipt = MlsAppPayload::KeyDistribution(AlbumKeyDistribution {
        amk_version: epoch.0,
        amk_bytes: [7; 32],
    });
    assert!(matches!(
        delivered(&mut album.writer, &mut album.reader, &receipt),
        Err(OpenMlsAuthorityError::KeyDivergence(_))
    ));
    // Any member may send an honest one.
    let amk_bytes = album.writer.amk(epoch).unwrap();
    let receipt = MlsAppPayload::KeyDistribution(AlbumKeyDistribution {
        amk_version: epoch.0,
        amk_bytes,
    });
    delivered(&mut album.writer, &mut album.reader, &receipt).unwrap();
    assert!(album.reader.has_amk(epoch));
}

/// The entries the owner would hand a joiner of the current epoch.
fn honest_history(owner: &OpenMlsAuthority) -> Vec<AmkHistoryEntry> {
    (1..owner.epoch_ceiling().0)
        .map(|epoch| AmkHistoryEntry {
            amk_version: epoch,
            write_tier_pub: owner.write_tier_pubkey(AmkVersion(epoch)).unwrap(),
            amk_commitment: owner.epochs[&epoch].amk_commitment,
            amk_bytes: owner.amk(AmkVersion(epoch)),
            closing: owner.admissions.closing_of(epoch).unwrap(),
        })
        .collect()
}

fn history(entries: Vec<AmkHistoryEntry>) -> MlsAppPayload {
    MlsAppPayload::History(AlbumHistoryBundle { entries })
}

/// The reader joined at the current epoch and the owner invited it. Nobody else tells it what came
/// before, and the owner does so only while the reader is where it joined.
#[test]
fn history_is_taken_only_from_the_inviter_at_the_epoch_of_joining() {
    let mut album = album();
    let honest = honest_history(&album.owner);
    assert!(matches!(
        delivered(
            &mut album.writer,
            &mut album.reader,
            &history(honest.clone())
        ),
        Err(OpenMlsAuthorityError::WrongSender(_))
    ));
    delivered(
        &mut album.owner,
        &mut album.reader,
        &history(honest.clone()),
    )
    .unwrap();

    // Past that epoch, and to a member who founded the album, it says nothing, true or false.
    rotated(&mut album);
    let mut forged = honest.clone();
    forged[0].write_tier_pub = HybridSigningKey::generate().verifying_key();
    for told in [&history(honest), &history(forged)] {
        delivered(&mut album.owner, &mut album.reader, told).unwrap();
        delivered(&mut album.writer, &mut album.owner, told).unwrap();
    }
    for epoch in [AmkVersion(1), AmkVersion(2)] {
        let key = album.writer.write_tier_pubkey(epoch);
        assert_eq!(album.reader.write_tier_pubkey(epoch), key);
        assert_eq!(album.owner.write_tier_pubkey(epoch), key);
    }
}

type Edit = fn(&mut Vec<AmkHistoryEntry>);

/// The group commits to the whole history, so the inviter cannot misstate any part of it.
#[test]
fn a_history_the_album_does_not_commit_to_is_refused_whole() {
    let mut album = album();
    let honest = honest_history(&album.owner);
    assert_eq!(honest.len(), 2);
    let edits: [(&str, Edit); 9] = [
        ("another write key", |h| {
            h[0].write_tier_pub = HybridSigningKey::generate().verifying_key();
        }),
        ("another AMK", |h| h[0].amk_bytes = Some([7; 32])),
        ("another commitment", |h| {
            h[1].amk_bytes = None;
            h[1].amk_commitment = Hash32::from_bytes([7; 32]);
        }),
        ("another count of records", |h| h[0].closing.count += 1),
        ("another set of records", |h| {
            h[1].closing.digest = Hash32::from_bytes([7; 32]);
        }),
        ("the first epoch left out", |h| drop(h.remove(0))),
        ("the last epoch left out", |h| drop(h.pop())),
        ("the epochs swapped", |h| h.swap(0, 1)),
        ("the current epoch too", |h| {
            let mut more = h[1].clone();
            more.amk_version = 3;
            more.amk_bytes = None;
            h.push(more);
        }),
    ];
    for (what, edit) in edits {
        let mut told = honest.clone();
        edit(&mut told);
        assert!(
            matches!(
                delivered(&mut album.owner, &mut album.reader, &history(told)),
                Err(OpenMlsAuthorityError::History(_))
            ),
            "{what}"
        );
    }
    delivered(&mut album.owner, &mut album.reader, &history(honest)).unwrap();
}

/// A capped joiner learns every epoch's public values, and the AMKs its album opens to it only.
#[test]
fn history_the_policy_withholds_is_refused() {
    let mut owner = OpenMlsAuthority::create_album(
        Device::new(1, 0x11, 1).identity(),
        Uuid::from_u128(0xCA9),
        HistoryPolicy::Capped(1),
    )
    .unwrap();
    let mut joiner = add_and_join(&mut owner, &Device::new(2, 0x22, 2));
    assert_eq!(joiner.amk(AmkVersion(1)), None);
    assert!(!joiner.has_amk(AmkVersion(1)));
    assert_eq!(
        joiner.write_tier_pubkey(AmkVersion(1)),
        owner.write_tier_pubkey(AmkVersion(1))
    );
    let told = history(honest_history(&owner));
    assert!(matches!(
        delivered(&mut owner, &mut joiner, &told),
        Err(OpenMlsAuthorityError::History(_))
    ));
    assert_eq!(joiner.amk(AmkVersion(1)), None);
}
