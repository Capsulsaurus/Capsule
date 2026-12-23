use super::*;
use crate::crypto::keys::HybridSigningKey;

const OWNER: Uuid = Uuid::from_u128(1);
const WRITER: Uuid = Uuid::from_u128(2);
const READER: Uuid = Uuid::from_u128(3);
const STRANGER: Uuid = Uuid::from_u128(4);

fn context(epoch: u8) -> AlbumContext {
    AlbumContext {
        owner: OWNER,
        roles: [(WRITER, MemberRole::Writer), (READER, MemberRole::Reader)].into(),
        history_policy: HistoryPolicy::Full,
        amk_version: epoch.into(),
        write_tier_pub: HybridSigningKey::from_seed_bytes(&[epoch; 32], &[epoch; 32])
            .verifying_key(),
        history: HistoryHeads::genesis(),
    }
}

fn device(user_id: Uuid, device: u128) -> LeafIdentity {
    LeafIdentity {
        user_id,
        device_id: Uuid::from_u128(device),
    }
}

#[test]
fn the_context_round_trips_and_nothing_travels_beside_it() {
    let extensions = context(1).to_extensions().unwrap();
    assert_eq!(AlbumContext::of(&extensions).unwrap(), context(1));

    let mut more = extensions;
    more.add(Extension::Unknown(0xF0CB, UnknownExtension(vec![1])))
        .unwrap();
    assert!(AlbumContext::of(&more).is_err());
    assert!(AlbumContext::of(&Extensions::empty()).is_err());
}

/// Every author against every subject. An account changes its own leaves, and the owner everyone's.
#[test]
fn only_the_owner_changes_the_devices_of_another_account() {
    for author in [OWNER, WRITER, READER, STRANGER] {
        for subject in [OWNER, WRITER, READER, STRANGER] {
            for kind in [ChangeKind::Add(subject), ChangeKind::Remove(subject)] {
                let change = Change {
                    author: device(author, 9),
                    kind,
                };
                let allowed = author == OWNER || (author == subject && author != STRANGER);
                assert_eq!(
                    context(1).judge_change(&change).is_ok(),
                    allowed,
                    "{change:?}"
                );
            }
        }
    }
}

#[test]
fn an_update_keeps_the_leaf_with_its_device() {
    let update = |to| Change {
        author: device(READER, 9),
        kind: ChangeKind::Update(to),
    };
    assert!(context(1).judge_change(&update(device(READER, 9))).is_ok());
    assert!(context(1).judge_change(&update(device(READER, 8))).is_err());
}

#[test]
fn a_successor_is_judged_by_the_role_of_its_committer() {
    let everyone = [OWNER, WRITER, READER];
    let judge = |next: &AlbumContext, by| {
        context(1)
            .judge_successor(next, device(by, 9), everyone)
            .is_ok()
    };
    // An unchanged role map: whoever may write.
    assert!(judge(&context(2), OWNER));
    assert!(judge(&context(2), WRITER));
    assert!(!judge(&context(2), READER));
    assert!(!judge(&context(2), STRANGER));

    // A changed one: the owner alone.
    let mut promoted = context(2);
    promoted.roles.insert(READER, MemberRole::Writer);
    assert!(judge(&promoted, OWNER));
    assert!(!judge(&promoted, WRITER));

    // Nobody: another owner, another policy, the old write key, a leaf with no role.
    let mut usurped = context(2);
    usurped.owner = WRITER;
    let mut reopened = context(2);
    reopened.history_policy = HistoryPolicy::Capped(1);
    let mut stale = context(2);
    stale.write_tier_pub = context(1).write_tier_pub;
    let mut forgotten = context(2);
    forgotten.roles.remove(&READER);
    for next in [usurped, reopened, stale, forgotten] {
        assert!(!judge(&next, OWNER), "{next:?}");
    }
}
