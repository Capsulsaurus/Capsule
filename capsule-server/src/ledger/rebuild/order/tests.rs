//! Which of the writes a ledger holds decide the row, given nothing but the entries.

use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::AmkVersion;
use capsule_core::crypto::provenance::{ASSET_MANIFEST_VERSION, Checkpoint, KeyMode};
use uuid::Uuid;

use super::*;

fn hash(name: &str) -> Hash32 {
    hash_bytes(name.as_bytes())
}

fn address(name: &str) -> ContentAddress {
    ContentAddress::parse(&hash(name).to_hex()).expect("a digest is an address")
}

fn core(action: Action, prior: Option<&str>, run: Option<(&str, &[&str])>) -> ManifestCore {
    ManifestCore {
        version: ASSET_MANIFEST_VERSION.to_owned(),
        crypto_suite_id: 1,
        protocol_version: "2026-01-01".to_owned(),
        file_id: Uuid::nil(),
        album_id: Uuid::nil(),
        amk_version: AmkVersion(0),
        ciphertext_hash: hash("original"),
        plaintext_size: 1,
        chunk_size: 65_536,
        nonce_prefix: [0; 7],
        key_commitment: Hash32([0; 32]),
        chunk_root: Hash32([0; 32]),
        key_mode: KeyMode::Derived,
        wrapped_file_key: None,
        key_epoch: None,
        sealed_epoch: None,
        departed: None,
        metadata_blob_hash: None,
        metadata_key_commitment: None,
        created_by_user: Uuid::nil(),
        created_by_device: Uuid::nil(),
        client_version: String::new(),
        timestamp: "2026-01-01T00:00:00Z".to_owned(),
        action,
        prior_provenance_hash: prior.map(hash),
        upgraded_from: None,
        checkpoint: run.map(|(after, replaced)| Checkpoint {
            after: hash(after),
            replaced: replaced.iter().map(|name| hash(name)).collect(),
        }),
        unknown: Default::default(),
        retention_until: None,
    }
}

/// The entries of one asset, each ledgered after the last.
#[derive(Default)]
struct Ledger {
    entries: Entries,
    next: u64,
}

impl Ledger {
    /// One whose create was answered.
    fn created() -> Self {
        let mut ledger = Self::default();
        let create = core(Action::Create, None, None);
        ledger.add("create", &create, Some(1), Some("upload"));
        ledger
    }

    /// An entry of `name`, with the number the index gave it when it answered.
    fn add(&mut self, name: &str, core: &ManifestCore, number: Option<u64>, upload: Option<&str>) {
        let seq = self.next + 1;
        self.next = seq + 1;
        let answer = number.map(|number| Answer {
            seq: seq + 1,
            number: Some(number),
        });
        let state = match core.action {
            Action::Delete => Some(AssetState::Tombstoned),
            Action::Create | Action::TrashRestore => Some(AssetState::Visible),
            _ => core.checkpoint.is_some().then_some(AssetState::Visible),
        };
        if let Some(upload) = upload {
            self.entries.brought(upload, hash(name), seq);
        }
        self.entries.push(Entry {
            seq,
            answer,
            upload: upload.map(str::to_owned),
            key: hash(name),
            address: address(name),
            hash: Some(hash(name)),
            core: Some(core.clone()),
            size: 1,
            names: NamedBlobs::default(),
            state: state.map(|state| (state, None)),
            lacks: None,
            linked: true,
            terms: None,
            asked: None,
            maker: None,
            refusal: None,
            at: None,
            anew: false,
        });
        if let Some(answer) = answer {
            self.entries.numbered(answer);
        }
    }

    /// A lifecycle write.
    fn op(&mut self, name: &str, core: &ManifestCore, number: Option<u64>) {
        self.add(name, core, number, None);
    }

    fn decided(&self) -> Decided<'_> {
        self.entries.decide().expect("a row")
    }

    /// The head and what it goes back through, oldest first.
    fn chain(&self) -> Vec<ContentAddress> {
        let below = self.decided().below;
        below.iter().rev().map(|it| it.address.clone()).collect()
    }
}

fn owner() -> OwnerId {
    OwnerId::new("owner")
}

fn chain(names: &[&str]) -> Vec<ContentAddress> {
    names.iter().map(|name| address(name)).collect()
}

fn edit(prior: &str) -> ManifestCore {
    core(Action::MetadataUpdate, Some(prior), None)
}

#[test]
fn a_write_the_index_did_not_answer_is_ruled_out_by_a_later_answer() {
    let mut ledger = Ledger::created();
    let delete = core(Action::Delete, Some("create"), None);
    ledger.op("refused", &delete, None);
    assert_eq!(ledger.decided().state(&owner()).0, AssetState::Tombstoned);
    assert!(ledger.decided().unanswered);
    ledger.op("a", &edit("create"), Some(2));
    assert_eq!(ledger.chain(), chain(&["create", "a"]));
    assert_eq!(ledger.decided().state(&owner()).0, AssetState::Visible);
    assert!(!ledger.decided().unanswered, "every write was numbered");
}

#[test]
fn writes_without_an_answer_follow_the_head_in_turn() {
    let mut ledger = Ledger::created();
    for (name, prior) in [("a", "create"), ("b", "create"), ("c", "b")] {
        ledger.op(name, &edit(prior), None);
    }
    assert_eq!(ledger.chain(), chain(&["create", "a"]));
    // What the index took names the one before it, which it therefore took too.
    ledger.op("d", &edit("c"), Some(4));
    assert_eq!(ledger.chain(), chain(&["create", "b", "c", "d"]));
    assert!(ledger.decided().unanswered);
    ledger.op("late", &edit("create"), None);
    assert_eq!(ledger.decided().head().address, address("d"));
}

#[test]
fn an_answered_retry_moves_nothing_and_a_number_given_again_does() {
    let mut ledger = Ledger::created();
    ledger.op("a", &edit("create"), Some(2));
    ledger.op("b", &edit("a"), Some(3));
    ledger.op("a", &edit("create"), Some(2));
    assert_eq!(ledger.decided().head().address, address("b"));
    // The asset never had 5, so an older index took `a` again.
    ledger.op("a", &edit("create"), Some(5));
    assert_eq!(ledger.chain(), chain(&["create", "a"]));
    let decided = ledger.decided();
    assert_eq!(decided.number(&[(1, 9), (decided.since, 5)]), Some(5));
}

#[test]
fn a_retry_may_bring_the_number_an_earlier_try_was_given() {
    let mut ledger = Ledger::created();
    ledger.op("a", &edit("create"), Some(2));
    // The index lost it and took it again as 4, and that answer never came.
    ledger.op("a", &edit("create"), None);
    ledger.op("b", &edit("a"), Some(6));
    ledger.op("a", &edit("create"), Some(4));
    assert_eq!(ledger.decided().head().address, address("b"));
}

#[test]
fn a_lower_number_wins_only_when_it_was_sent_after_the_higher_was_answered() {
    let mut ledger = Ledger::created();
    ledger.op("a", &edit("create"), Some(7));
    ledger.op("b", &edit("create"), Some(4));
    assert_eq!(ledger.chain(), chain(&["create", "b"]));
    let roots = ledger.decided().roots();
    assert!(roots.iter().any(|root| root.address == address("a")));

    let mut ledger = Ledger::created();
    ledger.op("a", &edit("create"), Some(7));
    ledger.op("b", &edit("create"), Some(4));
    ledger.entries.held[2].seq = ledger.entries.held[1].seq;
    assert_eq!(ledger.chain(), chain(&["create", "a"]));
}

#[test]
fn a_checkpoint_without_an_answer_is_followed_only_when_nothing_else_is() {
    let run = Some(("create", &["a", "b"][..]));
    let checkpoint = core(Action::MetadataUpdate, Some("b"), run);
    let mut ledger = Ledger::created();
    ledger.op("a", &edit("create"), Some(2));
    ledger.op("checkpoint", &checkpoint, None);
    assert_eq!(ledger.decided().head().address, address("checkpoint"));
    assert!(!ledger.decided().released(&address("a")));
    ledger.op("b", &edit("a"), None);
    assert_eq!(ledger.decided().head().address, address("b"));
    // One the index took goes on from the checkpoint, so it took that as well.
    ledger.op("c", &edit("checkpoint"), Some(6));
    assert!(ledger.decided().released(&address("a")));

    let mut gap = Ledger::created();
    gap.op("checkpoint", &checkpoint, None);
    gap.entries.held[1].linked = false;
    assert_eq!(gap.decided().head().address, address("create"));
    // Unless the record it goes on from is gone, which only its being taken explains.
    let mut swept = Ledger::created();
    swept.op("a", &edit("create"), Some(2));
    swept.op("b", &edit("a"), Some(3));
    swept.op("checkpoint", &checkpoint, None);
    swept.entries.held[2].core = None;
    swept.entries.held[3].linked = false;
    assert_eq!(swept.decided().head().address, address("checkpoint"));
}

/// The store has lost the head, a delete, and no purge took it. Only the checkpoint after its restore
/// lets go of it, so the photo is live and not in the trash under a second delete (#1849).
#[test]
fn a_head_that_is_lost_shows_the_checkpoint_that_let_go_of_it() {
    let mut ledger = Ledger::created();
    let delete = |prior: &str| core(Action::Delete, Some(prior), None);
    ledger.op("delete", &delete("create"), Some(2));
    ledger.op("again", &delete("delete"), None);
    let run = Some(("create", &["delete", "restore"][..]));
    let checkpoint = core(Action::MetadataUpdate, Some("restore"), run);
    ledger.op("checkpoint", &checkpoint, None);
    assert_eq!(ledger.decided().head().address, address("again"));
    ledger.entries.held[1].core = None;
    assert_eq!(ledger.chain(), chain(&["create", "checkpoint"]));
    assert_eq!(ledger.decided().state(&owner()).0, AssetState::Visible);

    // What the index had on top of the checkpoint before an older one came back is there again.
    ledger.op("edit", &edit("checkpoint"), Some(4));
    ledger.op("delete", &delete("create"), Some(5));
    ledger.entries.held[5].core = None;
    assert_eq!(ledger.chain(), chain(&["create", "checkpoint", "edit"]));
}

/// Two edits on one head and a checkpoint after the second, none of them answered. The store has lost
/// the second edit, so the index took the checkpoint and not the first edit. That says nothing where a
/// checkpoint the index is known to have taken let go of the edit.
#[test]
fn a_record_that_is_lost_shows_the_checkpoint_that_nothing_answered() {
    let mut ledger = Ledger::created();
    let run = Some(("create", &["b"][..]));
    let checkpoint = core(Action::MetadataUpdate, Some("b"), run);
    for (name, core) in [
        ("a", edit("create")),
        ("b", edit("create")),
        ("checkpoint", checkpoint.clone()),
    ] {
        ledger.op(name, &core, None);
    }
    assert_eq!(ledger.decided().head().address, address("a"));
    ledger.entries.held[2].core = None;
    assert_eq!(ledger.chain(), chain(&["create", "checkpoint"]));

    let mut ledger = Ledger::created();
    ledger.op("b", &edit("create"), Some(2));
    ledger.op("known", &checkpoint, Some(3));
    ledger.entries.held[1].core = None;
    ledger.op("a", &edit("known"), None);
    ledger.op("checkpoint", &checkpoint, None);
    assert_eq!(ledger.decided().head().address, address("a"));
}

#[test]
fn a_confirmed_purge_proves_a_delete_and_rules_out_a_restore() {
    let mut ledger = Ledger::created();
    let delete = core(Action::Delete, Some("create"), None);
    let restore = core(Action::TrashRestore, Some("delete"), None);
    ledger.op("edit", &edit("create"), None);
    ledger.op("delete", &delete, None);
    ledger.op("restore", &restore, None);
    ledger.entries.purge(ledger.next + 1, None, true);
    ledger.next += 1;
    let decided = ledger.decided();
    assert_eq!(decided.head().address, address("delete"));
    assert!(decided.purged.is_some() && decided.roots().is_empty());
    // A later write is referenced again, and what the purge ended is not.
    let again = core(Action::Delete, Some("delete"), None);
    ledger.op("again", &again, Some(4));
    let roots = ledger.decided().roots();
    let roots: Vec<_> = roots.iter().map(|root| root.address.clone()).collect();
    assert_eq!(roots, [address("again")]);
}

#[test]
fn an_unvouched_record_marks_only_the_chain_it_is_in() {
    let mut ledger = Ledger::created();
    ledger.op("bad", &edit("create"), None);
    ledger.entries.held[1].refusal = Some(Refusal::NoDirectory);
    assert_eq!(ledger.decided().refused().len(), 1);
    ledger.op("a", &edit("create"), Some(2));
    assert!(ledger.decided().refused().is_empty());
}

#[test]
fn a_delete_lost_after_its_purge_keeps_the_asset_in_the_trash() {
    let mut ledger = Ledger::created();
    ledger.op("a", &edit("create"), Some(2));
    let delete = core(Action::Delete, Some("a"), None);
    ledger.op("delete", &delete, Some(3));
    let at = "2026-02-01T00:00:00Z".parse().ok();
    ledger.entries.purge(ledger.next + 1, at, true);
    ledger.next += 1;
    for entry in &mut ledger.entries.held[1..] {
        entry.core = None;
    }
    // The answered retry of an earlier record moves nothing, though no record says it is one.
    ledger.op("a", &edit("create"), Some(2));
    assert_eq!(ledger.decided().head().address, address("delete"));
    assert_eq!(
        ledger.decided().state(&owner()),
        (AssetState::Tombstoned, at)
    );
    ledger.op("delete", &delete, Some(3));
    ledger.entries.held[4].core = None;
    ledger.op("edit", &edit("delete"), Some(4));
    let decided = ledger.decided();
    assert_eq!(decided.head().address, address("edit"));
    assert_eq!(decided.state(&owner()), (AssetState::Tombstoned, at));
    assert!(decided.purged.is_some());
    // Trashed again and restored since. An index from before the purge reads the same, and there the
    // photo is live, so the purge ends nothing.
    ledger.op("again", &core(Action::Delete, Some("edit"), None), Some(5));
    ledger.op(
        "back",
        &core(Action::TrashRestore, Some("again"), None),
        Some(6),
    );
    let decided = ledger.decided();
    assert_eq!(decided.head().address, address("back"));
    assert_eq!(decided.state(&owner()).0, AssetState::Visible);
    assert!(decided.purged.is_none());
}

#[test]
fn a_lost_record_that_no_purge_explains_is_not_the_head() {
    let mut ledger = Ledger::created();
    ledger.op("a", &edit("create"), Some(2));
    ledger.op("lost", &edit("a"), Some(3));
    ledger.entries.held[2].core = None;
    assert_eq!(ledger.decided().head().address, address("a"));
    ledger.op("b", &edit("lost"), Some(4));
    assert_eq!(ledger.chain(), chain(&["create", "a", "lost", "b"]));
}

#[test]
fn a_retry_does_not_hide_what_was_tried_after_writes_entered_in_reverse() {
    let mut ledger = Ledger::created();
    ledger.op("b", &edit("a"), Some(3));
    ledger.op("a", &edit("create"), Some(2));
    ledger.op("c", &edit("b"), None);
    ledger.op("b", &edit("a"), Some(3));
    assert_eq!(ledger.decided().head().address, address("c"));
}

#[test]
fn a_lost_record_is_placed_below_what_was_taken_after_it() {
    let mut ledger = Ledger::created();
    ledger.op("lost", &edit("create"), None);
    ledger.op("a", &edit("lost"), Some(3));
    ledger.op("delete", &core(Action::Delete, Some("a"), None), Some(4));
    ledger.entries.purge(ledger.next + 1, None, true);
    ledger.next += 1;
    for entry in &mut ledger.entries.held[1..] {
        entry.core = None;
    }
    // An index from before `a` came back, and gave out the number of `a` again.
    ledger.op("b", &edit("lost"), Some(3));
    assert_eq!(ledger.chain(), chain(&["create", "lost", "b"]));
    assert_eq!(ledger.decided().state(&owner()).0, AssetState::Visible);
}

/// A row that was announced again brings its deletes as ops, which are answered after it. With the
/// records gone, only their place between the announced records says they were not the last write.
#[test]
fn a_delete_in_an_announced_chain_is_not_the_last_write() {
    let mut ledger = Ledger::created();
    let add = |ledger: &mut Ledger, name: &str, core: &ManifestCore| {
        ledger.add(name, core, Some(5), Some("again"));
    };
    add(&mut ledger, "create", &core(Action::Create, None, None));
    ledger.op(
        "delete",
        &core(Action::Delete, Some("create"), None),
        Some(5),
    );
    add(
        &mut ledger,
        "replace",
        &core(Action::Replace, Some("delete"), None),
    );
    let last = ledger.next;
    for entry in &mut ledger.entries.held[1..] {
        entry.core = None;
        let later = u64::from(entry.upload.is_none());
        entry.answer = entry.answer.map(|answer| Answer {
            seq: last + later,
            ..answer
        });
    }
    ledger.next = last + 2;
    ledger.op("edit", &edit("replace"), Some(6));
    ledger.entries.close();
    assert_eq!(
        ledger.chain(),
        chain(&["create", "delete", "replace", "edit"])
    );
}

#[test]
fn a_restore_that_left_no_record_or_answer_keeps_the_photo_live() {
    let build = |restored: bool| {
        let mut ledger = Ledger::created();
        ledger.op(
            "delete",
            &core(Action::Delete, Some("create"), None),
            Some(2),
        );
        if restored {
            let restore = core(Action::TrashRestore, Some("delete"), None);
            ledger.op("restore", &restore, None);
        }
        ledger.op("lost", &edit("restore"), Some(4));
        for entry in &mut ledger.entries.held[1..] {
            entry.core = None;
        }
        ledger.op("edit", &edit("lost"), Some(5));
        ledger
    };
    let state = |ledger: Ledger| ledger.decided().state(&owner()).0;
    assert_eq!(state(build(true)), AssetState::Visible);
    assert_eq!(state(build(false)), AssetState::Tombstoned);
}

/// A checkpoint stood for an edit the server never had. An older index then takes that edit.
#[test]
fn an_edit_a_checkpoint_stood_for_wins_when_an_older_index_takes_it() {
    let mut ledger = Ledger::created();
    ledger.op(
        "checkpoint",
        &core(
            Action::MetadataUpdate,
            Some("edit"),
            Some(("create", &["edit"])),
        ),
        Some(3),
    );
    ledger.op("edit", &edit("create"), Some(2));
    assert_eq!(ledger.decided().head().address, address("edit"));
}

/// The delete is answered, and announced again after an older index came back. An edit that index
/// numbered below the second answer went on from the first try, whose window is the later one.
#[test]
fn an_op_goes_on_from_the_try_with_a_lower_number() {
    let mut ledger = Ledger::created();
    let delete = core(Action::Delete, Some("create"), None);
    ledger.op("delete", &delete, Some(2));
    ledger.op("delete", &delete, Some(8));
    ledger.op("edit", &edit("delete"), Some(3));
    let below = ledger.decided().below;
    let seqs: Vec<u64> = below.iter().map(|entry| entry.seq).collect();
    assert_eq!(below[0].address, address("edit"));
    assert_eq!(seqs[1], ledger.entries.held[1].seq, "the first try");
}

/// A delete that is ledgered twice under one number is a retry, or was taken again by an older index.
/// The later window counts, whichever try has it.
#[test]
fn a_delete_answered_twice_counts_from_its_latest_try() {
    let utc = |day: u8| -> Timestamp {
        let instant = format!("2026-02-{day:02}T00:00:00Z").parse();
        instant.expect("an instant")
    };
    for windows in [[utc(1), utc(15)], [utc(15), utc(1)]] {
        let mut ledger = Ledger::created();
        let delete = core(Action::Delete, Some("create"), None);
        for until in windows {
            ledger.op("delete", &delete, Some(2));
            let last = ledger.entries.held.last_mut().expect("an entry");
            last.state = Some((AssetState::Tombstoned, Some(until)));
        }
        let state = ledger.decided().state(&owner());
        assert_eq!(state, (AssetState::Tombstoned, Some(utc(15))));
    }
}

/// An entry no signature covers may restore, and neither trashes a photo nor brings its purge forward.
#[test]
fn what_no_signature_covers_takes_nothing_from_the_photo() {
    let utc = |day: u8| -> Option<Timestamp> { format!("2026-02-{day:02}T00:00:00Z").parse().ok() };
    let delete = |prior: &str| core(Action::Delete, Some(prior), None);
    let restore = |prior: &str| core(Action::TrashRestore, Some(prior), None);
    // Deleted until the 1st, restored, and deleted again until the 15th.
    let build = |deleted_again: bool| {
        let mut ledger = Ledger::created();
        ledger.op("delete", &delete("create"), Some(2));
        ledger.op("restore", &restore("delete"), Some(3));
        ledger.entries.held[1].state = Some((AssetState::Tombstoned, utc(1)));
        if deleted_again {
            ledger.op("again", &delete("restore"), Some(4));
            ledger.entries.held[3].state = Some((AssetState::Tombstoned, utc(15)));
        }
        let signed = ledger.next;
        assert!(ledger.entries.covered(signed).is_none());
        (ledger, signed)
    };
    let takes = |ledger: &Ledger, signed: u64| {
        let covered = ledger.entries.covered(signed).expect("more was ledgered");
        let covered = covered.decide().expect("a row");
        ledger.decided().takes_from(&covered, &owner())
    };
    for deleted_again in [false, true] {
        let (mut ledger, signed) = build(deleted_again);
        ledger.op("edit", &edit("delete"), Some(9));
        assert_eq!(ledger.decided().state(&owner()).1, utc(1));
        assert!(takes(&ledger, signed), "deleted again: {deleted_again}");
    }
    let (mut ledger, signed) = build(true);
    ledger.op("back", &restore("again"), Some(5));
    assert!(!takes(&ledger, signed), "it restores");

    // The answer alone may be what no signature covers.
    let (mut ledger, _) = build(false);
    ledger.op("again", &delete("restore"), Some(4));
    let covered = ledger.entries.covered(ledger.next - 1).expect("an answer");
    assert_eq!(covered.held.len(), 4);
    assert!(covered.held[3].answer.is_none() && covered.held[2].answer.is_some());

    // Nor does a later blob make an earlier upload that of a row the index had lost.
    let (mut ledger, signed) = build(false);
    ledger.entries.brought("upload", hash("later"), signed + 1);
    assert!(ledger.entries.is_whole(&ledger.entries.held[0]));
    let covered = ledger.entries.covered(signed - 1).expect("an answer");
    assert!(!covered.is_whole(&covered.held[0]));
}
