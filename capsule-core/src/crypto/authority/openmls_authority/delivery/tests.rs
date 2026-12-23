use openmls::prelude::MlsMessageIn;
use uuid::Uuid;

use super::super::AlbumAuthority as _;
use super::super::messages::HistoryPolicy;
use super::super::tests::{Album, Device, add_and_join, album, known, to_in};
use super::*;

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

fn entry(epoch: u32, seed: u8) -> AmkHistoryEntry {
    AmkHistoryEntry {
        amk_version: epoch,
        amk_bytes: [seed; 32],
        write_tier_pub: HybridSigningKey::from_seed_bytes(&[seed; 32], &[seed; 32]).verifying_key(),
    }
}

fn history(entries: Vec<AmkHistoryEntry>) -> MlsAppPayload {
    MlsAppPayload::History(AlbumHistoryBundle { entries })
}

/// The reader joined at the current epoch and the owner invited it. Nobody else tells it what came
/// before, and the owner does so only while the reader is where it joined.
#[test]
fn history_is_taken_only_from_the_inviter_at_the_epoch_of_joining() {
    let mut album = album();
    let honest = history(vec![AmkHistoryEntry {
        amk_version: 1,
        amk_bytes: album.owner.amk(AmkVersion(1)).unwrap(),
        write_tier_pub: album.owner.write_tier_pubkey(AmkVersion(1)).unwrap(),
    }]);
    assert!(matches!(
        delivered(&mut album.writer, &mut album.reader, &honest),
        Err(OpenMlsAuthorityError::WrongSender(_))
    ));
    delivered(&mut album.owner, &mut album.reader, &honest).unwrap();

    // Past that epoch, and to a member who founded the album, it says nothing, true or false.
    rotated(&mut album);
    let false_one = history(vec![entry(1, 1)]);
    for told in [&honest, &false_one] {
        delivered(&mut album.owner, &mut album.reader, told).unwrap();
        delivered(&mut album.writer, &mut album.owner, told).unwrap();
    }
    for member in [&album.owner, &album.reader] {
        assert_eq!(member.amk(AmkVersion(1)), album.writer.amk(AmkVersion(1)));
    }
}

/// One bad entry refuses the whole bundle, and an epoch already held is never overwritten.
#[test]
fn a_history_outside_its_bounds_or_against_a_held_key_is_refused_whole() {
    let mut album = album();
    let ceiling = album.reader.epoch_ceiling().0;
    for bad in [ceiling, ceiling + 1] {
        assert!(matches!(
            delivered(
                &mut album.owner,
                &mut album.reader,
                &history(vec![entry(bad, 1)])
            ),
            Err(OpenMlsAuthorityError::Message(_))
        ));
    }
    assert!(matches!(
        delivered(
            &mut album.owner,
            &mut album.reader,
            &history(vec![entry(1, 1)])
        ),
        Err(OpenMlsAuthorityError::KeyDivergence(1))
    ));
    assert_eq!(
        album.reader.amk(AmkVersion(1)),
        album.owner.amk(AmkVersion(1))
    );
}

#[test]
fn history_the_policy_withholds_is_refused() {
    let mut owner = OpenMlsAuthority::create_album(
        Device::new(1, 0x11, 1).identity(),
        Uuid::from_u128(0xCA9),
        HistoryPolicy::Capped(1),
    )
    .unwrap();
    let mut joiner = add_and_join(&mut owner, &Device::new(2, 0x22, 2));
    assert!(matches!(
        delivered(&mut owner, &mut joiner, &history(vec![entry(1, 1)])),
        Err(OpenMlsAuthorityError::Message(_))
    ));
    assert_eq!(joiner.amk(AmkVersion(1)), None);
}
