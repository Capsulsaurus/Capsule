//! A re-key against an attacker who holds the secrets of a leaf. The attacker is played by a copy
//! of that device's whole state.

use uuid::Uuid;

use super::super::MlsDeviceIdentity;
use super::super::messages::HistoryPolicy;
use super::super::tests::{Album, Device, add_and_join, album, known, to_in};
use super::*;
use crate::ambient::testing::TestIds;
use crate::crypto::keys::AmkVersion;

const COMPROMISE: RekeyReason = RekeyReason::SuspectedCompromise;

fn copy_of(member: &OpenMlsAuthority) -> OpenMlsAuthority {
    let state = member.export_state().unwrap();
    OpenMlsAuthority::import_state(&state, member.identity.dsk.clone()).unwrap()
}

/// A new identity of a member's device, and the KeyPackage it publishes.
fn fresh(member: &OpenMlsAuthority) -> (MlsDeviceIdentity, SignedKeyPackage) {
    let old = &member.identity;
    let identity =
        MlsDeviceIdentity::with_dsk(old.user_id, old.device_id, old.dsk.clone()).unwrap();
    let package = identity.key_package().unwrap();
    (identity, package)
}

fn rekey(owner: &mut OpenMlsAuthority, packages: &[SignedKeyPackage]) -> Result<RekeyOutcome> {
    owner.rekey_group(TestIds::new(7).ids(), COMPROMISE, packages, &known())
}

fn rejoin(
    member: &OpenMlsAuthority,
    identity: MlsDeviceIdentity,
    outcome: &RekeyOutcome,
) -> OpenMlsAuthority {
    let deliveries = outcome.key_delivery.iter().cloned().map(to_in).collect();
    let welcome = to_in(outcome.welcome.clone().unwrap());
    member
        .rejoin_via_welcome(identity, &welcome, deliveries, &known())
        .unwrap()
}

#[test]
fn a_rekey_after_a_compromise_shuts_out_whoever_holds_any_leaf() {
    let Album {
        mut owner,
        mut writer,
        reader,
    } = album();
    let before: Vec<_> = owner.group.members().collect();
    let thieves = [copy_of(&owner), copy_of(&writer), copy_of(&reader)];

    let (writer_id, writer_kp) = fresh(&writer);
    let (reader_id, reader_kp) = fresh(&reader);
    let outcome = rekey(&mut owner, &[reader_kp, writer_kp]).unwrap();
    let commit = to_in(outcome.commit.clone());
    let epoch = owner.epoch_ceiling();
    for mut thief in thieves {
        assert!(thief.process_commit(&commit, &known()).is_err());
        assert_eq!(thief.amk(epoch), None);
    }
    // Nothing of any old leaf is left in the tree, the committer's own included.
    for member in owner.group.members() {
        assert!(before.iter().all(|old| {
            old.encryption_key != member.encryption_key && old.signature_key != member.signature_key
        }));
    }

    assert!(matches!(
        writer.process_commit(&commit, &known()),
        Err(OpenMlsAuthorityError::Evicted)
    ));
    let mut writer = rejoin(&writer, writer_id, &outcome);
    let mut reader = rejoin(&reader, reader_id, &outcome);
    assert_eq!(owner.member_count(), 3);
    for member in [&writer, &reader] {
        for version in 1..=epoch.0 {
            let version = AmkVersion(version);
            assert_eq!(member.amk(version), owner.amk(version));
            assert!(member.has_amk(version));
        }
        assert_eq!(member.context, owner.context);
    }
    assert!(writer.write_tier_signing_key(epoch).is_some());
    assert!(reader.write_tier_signing_key(epoch).is_none());

    // The owner's new signature key is the one it goes on with, across a restart too.
    let mut owner = copy_of(&owner);
    let next = to_in(owner.rotate_epoch().unwrap().commit);
    writer.process_commit(&next, &known()).unwrap();
    reader.process_commit(&next, &known()).unwrap();
    assert_eq!(reader.epoch_ceiling(), owner.epoch_ceiling());
}

/// One leaf left in place is one an attacker may follow, so the re-key does not start.
#[test]
fn a_rekey_is_refused_while_a_member_has_no_fresh_package() {
    let mut album = album();
    let (_, writer) = fresh(&album.writer);
    let (_, reader) = fresh(&album.reader);
    let spent = album.reader.identity.key_package().unwrap();
    let before = album.owner.export_state().unwrap();
    for packages in [vec![writer.clone()], vec![writer.clone(), spent]] {
        let refusal = rekey(&mut album.owner, &packages).err().unwrap();
        assert!(
            matches!(&refusal, OpenMlsAuthorityError::NoFreshKeyPackage(devices)
                if *devices == [Uuid::from_u128(0x33)]),
            "{refusal}"
        );
    }
    let (_, stranger) = {
        let identity = Device::new(4, 0x44, 4).identity();
        let package = identity.key_package().unwrap();
        (identity, package)
    };
    assert!(matches!(
        rekey(&mut album.owner, &[writer, reader, stranger]),
        Err(OpenMlsAuthorityError::NotEntitled(_))
    ));
    assert_eq!(album.owner.export_state().unwrap(), before);
}

#[test]
fn only_the_owner_replaces_every_leaf() {
    let mut album = album();
    let packages = [fresh(&album.owner).1, fresh(&album.reader).1];
    assert!(matches!(
        rekey(&mut album.writer, &packages),
        Err(OpenMlsAuthorityError::NotEntitled(_))
    ));
}

/// The members are out of the group until the Welcome reaches them, so a crash must not lose it.
#[test]
fn an_interrupted_rekey_still_has_the_welcome() {
    let mut album = album();
    let (writer_id, writer) = fresh(&album.writer);
    let (_, reader) = fresh(&album.reader);
    let intent = album
        .owner
        .begin_rekey(
            TestIds::new(7).ids(),
            COMPROMISE,
            &[writer, reader],
            &known(),
        )
        .unwrap();
    let mut owner = copy_of(&album.owner);
    let outcome = owner.resume_rekey().unwrap().unwrap();
    assert_eq!(outcome.intent_id, intent);
    let writer = rejoin(&album.writer, writer_id, &outcome);
    assert_eq!(writer.epoch_ceiling(), owner.epoch_ceiling());
    assert!(owner.resume_rekey().unwrap().is_none());
}

/// A newcomer of a capped album is not given the old AMKs. A member who had them keeps them.
#[test]
fn a_member_comes_back_with_every_key_it_held() {
    let mut owner = OpenMlsAuthority::create_album(
        Device::new(1, 0x11, 1).identity(),
        Uuid::from_u128(0xCA9),
        HistoryPolicy::Capped(1),
    )
    .unwrap();
    let mut member = add_and_join(&mut owner, &Device::new(2, 0x22, 2));
    member.pending_writes.push(vec![1, 2, 3]);
    let joined_at = member.epoch_ceiling();
    let (identity, package) = fresh(&member);
    let outcome = rekey(&mut owner, &[package]).unwrap();
    let member = rejoin(&member, identity, &outcome);
    assert_eq!(member.amk(joined_at), owner.amk(joined_at));
    assert!(member.has_amk(joined_at));
    assert_eq!(member.amk(AmkVersion(1)), None);
    assert_eq!(member.pending_writes, [vec![1, 2, 3]]);
}
