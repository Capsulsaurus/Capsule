//! What a member refuses from another member, and that a refusal costs nothing. The hostile
//! commits are built on the MLS group itself, because [`OpenMlsAuthority::stage`] judges its own.

use std::collections::BTreeMap;

use openmls::prelude::{BasicCredential, KeyPackage, LeafNodeParameters};
use uuid::Uuid;

use super::super::super::admission::Admission;
use super::super::messages::HistoryPolicy;
use super::super::tests::{
    Device, add_and_join_relaying, album, known, known_except, leaf_of, to_in,
};
use super::super::{
    AlbumAuthority as _, OwnChange, PINNED_CIPHERSUITE, SignedKeyPackage, pinned_capabilities,
};
use super::*;
use crate::crypto::hash::Hash32;
use crate::crypto::keys::{HybridSignature, HybridSigningKey};
use crate::crypto::membership::MemberRole;

/// A commit no honest client makes.
#[derive(Default)]
struct Hostile {
    adds: Vec<(KeyPackage, (Hash32, HybridSignature))>,
    removals: Vec<LeafNodeIndex>,
    tombstone: Option<TombstoneMark>,
}

impl Hostile {
    fn commit(
        self,
        by: &mut OpenMlsAuthority,
        edit: impl FnOnce(&mut AlbumContext),
    ) -> SignedHandshake {
        self.commit_and_welcome(by, edit).0
    }

    /// Commit it from `by`, with the context `edit` makes of the honest next one. `by` is left
    /// where it was.
    fn commit_and_welcome(
        self,
        by: &mut OpenMlsAuthority,
        edit: impl FnOnce(&mut AlbumContext),
    ) -> (SignedHandshake, Option<SignedHandshake>) {
        let closing = by.admissions.open().closing();
        let mut context = AlbumContext {
            amk_version: by.next_version().unwrap(),
            write_tier_pub: HybridSigningKey::generate().verifying_key(),
            history: by.history_after(closing).unwrap(),
            ..by.context.clone()
        };
        edit(&mut context);
        let mut leaves = LeafSignatures::default();
        let mut adds = Vec::new();
        for (key_package, leaf_sig) in self.adds {
            leaves.extend([leaf_sig]);
            adds.push(key_package);
        }
        let aad = crate::cbor::to_canonical_vec(&CommitAad {
            closing,
            tombstone: self.tombstone,
        })
        .unwrap();
        let provider = &by.identity.provider;
        let bundle = by
            .group
            .commit_builder()
            .with_aad(aad)
            .force_self_update(true)
            .propose_adds(adds)
            .propose_removals(self.removals)
            .propose_group_context_extensions(context.to_extensions().unwrap())
            .unwrap()
            .load_psks(provider.storage())
            .unwrap()
            .build(
                openmls_traits::OpenMlsProvider::rand(provider),
                openmls_traits::OpenMlsProvider::crypto(provider),
                &by.identity.mls_signer,
                |_| true,
            )
            .unwrap()
            .stage_commit(provider)
            .unwrap();
        let own = by
            .group
            .pending_commit()
            .and_then(StagedCommit::update_path_leaf_node)
            .unwrap();
        leaves.extend([by.identity.sign_leaf(own).unwrap()]);
        by.group
            .clear_pending_commit(by.identity.provider.storage())
            .unwrap();
        let (commit, welcome, _) = bundle.into_messages();
        let mut every_leaf = by.leaf_sigs.clone();
        every_leaf.extend(leaves.clone().into_entries());
        (
            to_in(SignedHandshake::new(&commit, leaves).unwrap()),
            welcome.map(|welcome| to_in(SignedHandshake::new(&welcome, every_leaf).unwrap())),
        )
    }
}

/// What a [`Hostile`] commit adds for an honest device.
fn added(package: &SignedKeyPackage) -> (KeyPackage, (Hash32, HybridSignature)) {
    let provider = Device::new(9, 0x99, 9).identity().provider;
    let add = identity::verify_key_package(package, &provider, &known()).unwrap();
    (add.key_package, add.leaf_sig)
}

/// `commit` is refused by `member`, whose state is byte for byte what it was.
fn refused_for_nothing(
    member: &mut OpenMlsAuthority,
    commit: &SignedHandshake,
) -> OpenMlsAuthorityError {
    let before = member.export_state().unwrap();
    let refusal = member.process_commit(commit, &known()).unwrap_err();
    assert_eq!(member.export_state().unwrap(), before, "{refusal}");
    refusal
}

fn role_change(user: u128, role: MemberRole) -> impl FnOnce(&mut AlbumContext) {
    move |context| {
        context.roles.insert(Uuid::from_u128(user), role);
    }
}

#[test]
fn a_commit_beyond_the_role_of_its_committer_changes_nothing() {
    let mut album = album();
    let stranger = Device::new(4, 0x44, 4).identity().key_package().unwrap();

    let removes_reader = Hostile {
        removals: vec![leaf_of(&album.writer, 0x33)],
        ..Hostile::default()
    }
    .commit(&mut album.writer, |_| {});
    let adds_stranger = Hostile {
        adds: vec![added(&stranger)],
        ..Hostile::default()
    }
    .commit(&mut album.writer, role_change(4, MemberRole::Reader));
    let promotes = Hostile::default().commit(&mut album.writer, role_change(3, MemberRole::Writer));
    let usurps = Hostile::default().commit(&mut album.writer, |context| {
        context.owner = Uuid::from_u128(2);
    });
    let by_a_reader = Hostile::default().commit(&mut album.reader, |_| {});
    let by_the_owner = Hostile::default().commit(&mut album.owner, |context| {
        context.history_policy = HistoryPolicy::Capped(1);
    });
    for commit in [
        &removes_reader,
        &adds_stranger,
        &promotes,
        &usurps,
        &by_a_reader,
    ] {
        let refusal = refused_for_nothing(&mut album.owner, commit);
        assert!(
            matches!(refusal, OpenMlsAuthorityError::NotEntitled(_)),
            "{refusal}"
        );
    }

    assert!(matches!(
        refused_for_nothing(&mut album.writer, &by_the_owner),
        OpenMlsAuthorityError::NotEntitled(_)
    ));

    // The group goes on: nobody was moved by any of them.
    let rotation = album.writer.rotate_epoch().unwrap();
    let commit = to_in(rotation.commit);
    for member in [&mut album.owner, &mut album.reader] {
        member.process_commit(&commit, &known()).unwrap();
        assert_eq!(member.epoch_ceiling(), album.writer.epoch_ceiling());
    }
}

/// The epoch a commit attests is compared before the merge, for a commit that removes and for one
/// that freezes as for a plain one.
#[test]
fn a_commit_that_attests_another_epoch_is_refused_before_it_is_merged() {
    let mut album = album();
    let leaf = leaf_of(&album.owner, 0x33);
    let skewed = |context: &mut AlbumContext| context.amk_version += 1;
    let plain = Hostile::default().commit(&mut album.owner, skewed);
    let removing = Hostile {
        removals: vec![leaf],
        ..Hostile::default()
    }
    .commit(&mut album.owner, skewed);
    for commit in [plain, removing] {
        let refusal = refused_for_nothing(&mut album.writer, &commit);
        assert!(
            matches!(refusal, OpenMlsAuthorityError::Context(_)),
            "{refusal}"
        );
    }

    let summary = AlbumStateSummary::default();
    let mark = TombstoneMark {
        intent_id: Uuid::from_u128(7),
        frozen_state_hash: album.owner.frozen_state_hash(&summary).unwrap(),
    };
    let freeze = Hostile {
        tombstone: Some(mark),
        ..Hostile::default()
    }
    .commit(&mut album.owner, skewed);
    let before = album.writer.export_state().unwrap();
    assert!(matches!(
        album
            .writer
            .process_tombstone(&freeze, &summary, &known())
            .unwrap_err(),
        OpenMlsAuthorityError::Context(_)
    ));
    assert_eq!(album.writer.export_state().unwrap(), before);
    assert_eq!(album.writer.is_tombstoned(), None);
}

/// The context a commit leaves behind has to carry on both chains, whoever opens the epoch.
#[test]
fn a_commit_that_does_not_carry_on_the_history_is_refused() {
    let mut album = album();
    let forged = Hash32::from_bytes([7; 32]);
    let keys = Hostile::default().commit(&mut album.owner, |context| context.history.keys = forged);
    let closings = Hostile::default().commit(&mut album.owner, |context| {
        context.history.closings = forged;
    });
    let kept = album.owner.context.history;
    let stale = Hostile::default().commit(&mut album.owner, |context| context.history = kept);
    for commit in [keys, closings, stale] {
        let refusal = refused_for_nothing(&mut album.writer, &commit);
        assert!(
            matches!(refusal, OpenMlsAuthorityError::Context(_)),
            "{refusal}"
        );
    }
}

/// The commit closes the epoch over what its committer saw. A member that saw the same holds the
/// set. One that saw something else knows only that it does not, until it is told.
#[test]
fn a_commit_closes_the_epoch_it_leaves_over_what_its_committer_saw() {
    let mut album = album();
    let create = |n: u8| (Uuid::from_u128(n.into()), Hash32::from_bytes([n; 32]));
    let epoch = album.owner.epoch_ceiling();
    album.owner.admissions.record([create(1), create(2)]);
    album.writer.admissions.record([create(2), create(1)]);
    album.reader.admissions.record([create(1), create(3)]);
    let commit = to_in(album.owner.rotate_epoch().unwrap().commit);
    album.writer.process_commit(&commit, &known()).unwrap();
    album.reader.process_commit(&commit, &known()).unwrap();

    let dsk = album.writer.identity.dsk.clone();
    let writer =
        OpenMlsAuthority::import_state(&album.writer.export_state().unwrap(), dsk).unwrap();
    let judge = |member: &OpenMlsAuthority, n| member.admission(epoch, &create(n).0, &create(n).1);
    for member in [&album.owner, &writer] {
        // Nobody recorded a create in the two epochs before, whose members closed them alike.
        assert_eq!(judge(member, 1), Admission::Admitted);
        assert_eq!(judge(member, 3), Admission::Late);
    }
    assert_eq!(judge(&album.reader, 3), Admission::Unknown);
    let records = album.owner.admissions.records_of(epoch.0).unwrap().clone();
    assert!(album.reader.admissions.learn(epoch.0, records));
    assert_eq!(judge(&album.reader, 1), Admission::Admitted);
    assert_eq!(judge(&album.reader, 3), Admission::Late);
}

#[test]
fn only_the_owner_freezes_an_album_and_the_freeze_does_nothing_else() {
    let mut album = album();
    let summary = AlbumStateSummary::default();
    let mark = |frozen_state_hash| TombstoneMark {
        intent_id: Uuid::from_u128(7),
        frozen_state_hash,
    };
    let honest: Hash32 = album.owner.frozen_state_hash(&summary).unwrap();
    let by_a_writer = Hostile {
        tombstone: Some(mark(honest)),
        ..Hostile::default()
    }
    .commit(&mut album.writer, |_| {});
    assert!(matches!(
        album
            .owner
            .process_tombstone(&by_a_writer, &summary, &known()),
        Err(OpenMlsAuthorityError::NotEntitled(_))
    ));
    let and_removes = Hostile {
        tombstone: Some(mark(honest)),
        removals: vec![leaf_of(&album.owner, 0x33)],
        ..Hostile::default()
    }
    .commit(&mut album.owner, |_| {});
    assert!(matches!(
        album
            .writer
            .process_tombstone(&and_removes, &summary, &known()),
        Err(OpenMlsAuthorityError::Upgrade(_))
    ));
    assert_eq!(album.owner.is_tombstoned(), None);
    assert_eq!(album.writer.is_tombstoned(), None);
}

/// A commit refused for a directory the caller had not fetched is accepted once it has it.
#[test]
fn a_refused_commit_can_be_presented_again() {
    let mut album = album();
    let commit = to_in(album.owner.rotate_epoch().unwrap().commit);
    let without_the_owner = known_except(|e| (e.device_id != Uuid::from_u128(0x11)).then_some(e));
    let before = album.writer.export_state().unwrap();
    assert!(matches!(
        album.writer.process_commit(&commit, &without_the_owner),
        Err(OpenMlsAuthorityError::NoDirectory(_))
    ));
    assert_eq!(album.writer.export_state().unwrap(), before);
    album.writer.process_commit(&commit, &known()).unwrap();
    assert_eq!(album.writer.epoch_ceiling(), album.owner.epoch_ceiling());
}

#[test]
fn a_writer_adds_and_removes_only_its_own_devices() {
    let mut album = album();
    let second = Device::new(2, 0x23, 5);
    let identity = second.identity();
    let added = album
        .writer
        .add_device(&identity.key_package().unwrap(), &known())
        .unwrap();
    let commit = to_in(added.commit);
    album.owner.process_commit(&commit, &known()).unwrap();
    album.reader.process_commit(&commit, &known()).unwrap();
    let joined = OpenMlsAuthority::join_via_welcome(
        identity,
        &to_in(added.welcome),
        added.key_delivery.into_iter().map(to_in).collect(),
        &known(),
    )
    .unwrap();
    assert_eq!(joined.role_of(second.user_id), Some(MemberRole::Writer));

    // This device refuses to build what the others would refuse.
    let stranger = Device::new(4, 0x44, 4).identity().key_package().unwrap();
    let epoch = album.writer.epoch_ceiling();
    for refused in [
        album
            .writer
            .add_member(&stranger, MemberRole::Reader, &known())
            .err(),
        album.writer.add_device(&stranger, &known()).err(),
        album.writer.block_user(Uuid::from_u128(3)).err(),
        album
            .writer
            .set_role(Uuid::from_u128(3), MemberRole::Writer)
            .err(),
        album.reader.rotate_epoch().err(),
    ] {
        assert!(matches!(
            refused,
            Some(OpenMlsAuthorityError::NotEntitled(_))
        ));
    }
    assert_eq!(album.writer.epoch_ceiling(), epoch);

    let own = leaf_of(&album.writer, 0x23);
    let removed = to_in(album.writer.remove_member(own).unwrap().commit);
    album.owner.process_commit(&removed, &known()).unwrap();
    assert_eq!(album.owner.member_count(), 3);
}

/// A reader's own devices change through a proposal, which a writer commits.
#[test]
fn a_writer_commits_a_readers_change_to_its_own_devices() {
    let mut album = album();
    let second = Device::new(3, 0x34, 6);
    let identity = second.identity();
    let package = identity.key_package().unwrap();
    let add = to_in(
        album
            .reader
            .propose_own_change(OwnChange::Add(&package), &known())
            .unwrap(),
    );
    let refresh = to_in(
        album
            .reader
            .propose_own_change(OwnChange::Refresh, &known())
            .unwrap(),
    );
    for proposal in [&add, &refresh] {
        album.owner.receive_proposal(proposal, &known()).unwrap();
        album.writer.receive_proposal(proposal, &known()).unwrap();
    }
    let committed = album.writer.commit_proposals().unwrap();
    let commit = to_in(committed.commit);
    album.owner.process_commit(&commit, &known()).unwrap();
    album.reader.process_commit(&commit, &known()).unwrap();
    let joined = OpenMlsAuthority::join_via_welcome(
        identity,
        &to_in(committed.welcome.expect("a device joins")),
        committed.key_delivery.into_iter().map(to_in).collect(),
        &known(),
    )
    .unwrap();
    assert_eq!(joined.role_of(second.user_id), Some(MemberRole::Reader));
    for member in [&album.owner, &album.reader, &joined] {
        assert_eq!(
            member.export_current_amk().unwrap(),
            album.writer.export_current_amk().unwrap()
        );
    }

    let remove = to_in(
        album
            .reader
            .propose_own_change(OwnChange::Remove(second.device_id), &known())
            .unwrap(),
    );
    album.writer.receive_proposal(&remove, &known()).unwrap();
    album.owner.receive_proposal(&remove, &known()).unwrap();
    let commit = to_in(album.owner.commit_proposals().unwrap().commit);
    album.writer.process_commit(&commit, &known()).unwrap();
    assert_eq!(album.writer.member_count(), 3);
}

#[test]
fn a_proposal_about_another_account_is_refused() {
    let mut album = album();
    assert!(matches!(
        album
            .reader
            .propose_own_change(OwnChange::Remove(Uuid::from_u128(0x22)), &known()),
        Err(OpenMlsAuthorityError::NotEntitled(_))
    ));
    // Proposed all the same, by a client that asks nobody.
    let target = leaf_of(&album.reader, 0x22);
    let reader = &mut album.reader;
    let (message, _) = reader
        .group
        .propose_remove_member(
            &reader.identity.provider,
            &reader.identity.mls_signer,
            target,
        )
        .unwrap();
    let proposal = to_in(SignedHandshake::new(&message, LeafSignatures::default()).unwrap());
    let before = album.owner.export_state().unwrap();
    assert!(matches!(
        album.owner.receive_proposal(&proposal, &known()),
        Err(OpenMlsAuthorityError::NotEntitled(_))
    ));
    assert_eq!(album.owner.export_state().unwrap(), before);
}

/// A refresh whose new leaf no device signed is refused, as such a leaf is in a commit.
#[test]
fn a_proposed_leaf_without_its_hybrid_signature_is_refused() {
    let mut album = album();
    let reader = &mut album.reader;
    let (message, _) = reader
        .group
        .propose_self_update(
            &reader.identity.provider,
            &reader.identity.mls_signer,
            LeafNodeParameters::default(),
        )
        .unwrap();
    let proposal = to_in(SignedHandshake::new(&message, LeafSignatures::default()).unwrap());
    assert!(matches!(
        album.owner.receive_proposal(&proposal, &known()),
        Err(OpenMlsAuthorityError::Binding(_))
    ));
}

/// A blocked account's open proposal does not bring it back.
#[test]
fn a_block_leaves_out_the_proposals_of_the_account_it_removes() {
    let mut album = album();
    let package = Device::new(3, 0x34, 6).identity().key_package().unwrap();
    let add = to_in(
        album
            .reader
            .propose_own_change(OwnChange::Add(&package), &known())
            .unwrap(),
    );
    album.owner.receive_proposal(&add, &known()).unwrap();
    album.writer.receive_proposal(&add, &known()).unwrap();
    let block = album.owner.block_user(Uuid::from_u128(3)).unwrap();
    let commit = to_in(block.removal.unwrap().commit);
    album.writer.process_commit(&commit, &known()).unwrap();
    assert!(matches!(
        album.reader.process_commit(&commit, &known()),
        Err(OpenMlsAuthorityError::Evicted)
    ));
    assert_eq!(album.owner.member_count(), 2);
    assert_eq!(
        album.owner.context.roles,
        BTreeMap::from([(Uuid::from_u128(2), MemberRole::Writer)])
    );
    // The epoch after it is as good as any.
    album.owner.rotate_epoch().unwrap();
}

#[test]
fn a_demoted_writer_commits_no_more() {
    let mut album = album();
    let demoted = album
        .owner
        .set_role(Uuid::from_u128(2), MemberRole::Reader)
        .unwrap();
    let commit = to_in(demoted.commit);
    album.writer.process_commit(&commit, &known()).unwrap();
    album.reader.process_commit(&commit, &known()).unwrap();
    assert_eq!(album.owner.writers(), vec![leaf_of(&album.owner, 0x11)]);
    let by_the_demoted = Hostile::default().commit(&mut album.writer, |_| {});
    assert!(matches!(
        refused_for_nothing(&mut album.reader, &by_the_demoted),
        OpenMlsAuthorityError::NotEntitled(_)
    ));
}

/// The last device of an account takes its role with it when the owner removes it, and an account
/// with another device keeps its role.
#[test]
fn a_role_lasts_as_long_as_the_account_has_a_device() {
    let mut album = album();
    let second = Device::new(2, 0x23, 5);
    add_and_join_relaying(
        &mut album.owner,
        &second,
        &mut [&mut album.writer, &mut album.reader],
    );
    let writer = second.user_id;
    for (device, role) in [(0x23, Some(MemberRole::Writer)), (0x22, None)] {
        let leaf = leaf_of(&album.owner, device);
        album.owner.remove_member(leaf).unwrap();
        assert_eq!(album.owner.role_of(writer), role);
    }
}

/// A leaf whose credential is no binding at all is refused by a member and by a joiner.
#[test]
fn a_leaf_without_a_binding_is_refused_on_both_paths() {
    let mut album = album();
    let bare = Device::new(0x6, 0x66, 6).identity();
    bare.store_signer().unwrap();
    let mut credential = bare.credential_with_key().unwrap();
    credential.credential = BasicCredential::new(b"mallory".to_vec()).into();
    let bundle = KeyPackage::builder()
        .leaf_node_capabilities(pinned_capabilities())
        .build(
            PINNED_CIPHERSUITE,
            &bare.provider,
            &bare.mls_signer,
            credential,
        )
        .unwrap();
    let key_package = bundle.key_package().clone();
    let leaf_sig = bare.sign_leaf(key_package.leaf_node()).unwrap();
    let (commit, welcome) = Hostile {
        adds: vec![(key_package, leaf_sig)],
        ..Hostile::default()
    }
    .commit_and_welcome(&mut album.owner, |_| {});
    assert!(matches!(
        refused_for_nothing(&mut album.writer, &commit),
        OpenMlsAuthorityError::Binding(_)
    ));
    let joined = OpenMlsAuthority::join_via_welcome(bare, &welcome.unwrap(), Vec::new(), &known());
    assert!(matches!(
        joined.err(),
        Some(OpenMlsAuthorityError::Binding(_))
    ));
}

/// A joiner has no group to judge a commit by, so it judges the group it is put in.
#[test]
fn a_joiner_refuses_an_inviter_who_may_not_invite_and_an_account_with_no_role() {
    let device = Device::new(4, 0x44, 4);
    for by_the_reader in [true, false] {
        let mut album = album();
        let identity = device.identity();
        let package = identity.key_package().unwrap();
        let inviter = if by_the_reader {
            &mut album.reader
        } else {
            &mut album.owner
        };
        let (_, welcome) = Hostile {
            adds: vec![added(&package)],
            ..Hostile::default()
        }
        .commit_and_welcome(inviter, |context| {
            if by_the_reader {
                role_change(4, MemberRole::Reader)(context);
            }
        });
        let joined =
            OpenMlsAuthority::join_via_welcome(identity, &welcome.unwrap(), Vec::new(), &known());
        assert!(matches!(
            joined.err(),
            Some(OpenMlsAuthorityError::NotEntitled(_))
        ));
    }
}
