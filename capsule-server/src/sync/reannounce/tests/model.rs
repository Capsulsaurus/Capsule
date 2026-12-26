//! A rebuild as a property: whatever order the writes, crashes and refusals came in, and whatever the
//! index lost on the way, the rebuilt row is the one the live index holds.
//!
//! What a rebuild must equal, checked during and after every generated history:
//!
//! - its head is the live head, wherever the ledger decides that: once a write signed since then has
//!   an answer, or a lost row was announced again. Otherwise the head is a write the ledger holds,
//!   and never a checkpoint judged stale;
//! - under a head the ledger decides, the state, the retention floor, the named blobs and the
//!   position are the live row's, and everything the live row references is referenced;
//! - under any head, every record of its chain and of every write the index ever took is referenced
//!   while the store has it, and nothing else is.
//!
//! `CAPSULE_MODEL_HISTORIES` and `CAPSULE_MODEL_STEPS` make the run longer than the committed one,
//! `CAPSULE_MODEL_FIRST` starts it at another seed, and `CAPSULE_MODEL_SEED` runs one history alone.

use capsule_core::crypto::provenance::Checkpoint;

use super::*;
use crate::index::{Released, ServingHold};
use crate::ledger::rebuild::{PURGE, PURGED};
use crate::upload::checkpoint::judge;

/// How many histories are generated, and the most steps in one.
const HISTORIES: u64 = 64;
const STEPS: u64 = 16;

/// Where the server stops while it takes a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// It answers.
    Answered,
    /// After the ledger entry. The index never hears of the write, as when it refuses it.
    BeforeIndex,
    /// After the index took it, so its position is never recorded.
    BeforePosition,
}

/// A small deterministic generator, so that a failing history is named by its seed.
struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound
    }

    fn pick(&mut self, len: usize) -> usize {
        usize::try_from(self.below(len as u64)).expect("a small index")
    }
}

/// How far the index had come at a backup, and how to put it back.
type Backup = Box<dyn Fn(&InMemoryAssetIndex) + Send + Sync>;

struct Model {
    server: Server,
    asset: Asset,
    /// Another asset of the same owner, which takes numbers in between.
    beside: Asset,
    beside_head: Vec<u8>,
    rng: Rng,
    /// Every record signed so far, by its hash.
    signed: BTreeMap<Hash32, (Vec<u8>, ManifestCore)>,
    /// The owner's own chain, oldest first. The server may be behind it.
    chain: Vec<Hash32>,
    /// The heads the ledger leaves open, and whether it leaves more than the live one.
    open: BTreeSet<Hash32>,
    uncertain: bool,
    /// Every record the index has had, before it lost any.
    taken: BTreeSet<Hash32>,
    /// Every number the ledger has recorded for the asset.
    given: BTreeSet<u64>,
    /// Every record that has an entry.
    entered: BTreeSet<Hash32>,
    stale: BTreeSet<Hash32>,
    /// Each with how many purges the row had been through by then.
    backups: Vec<(Backup, u32)>,
    purges: u32,
    /// Whether the photo was uploaded or announced again after its row was lost.
    came_back: bool,
    /// Whether the index lost something, and whether it purged.
    disturbed: bool,
    purged: bool,
    /// Whether an older index came back from before a purge. The ledger cannot tell until a number
    /// is given out again, and the row stays in the trash either way.
    unpurged: bool,
    /// What the delete of this step is judged with.
    terms: DeleteTerms,
    /// How often each record was entered before an answer to it.
    tries: BTreeMap<Hash32, u32>,
    /// Whether the last purge has no answer in the ledger.
    unconfirmed: bool,
    log: Vec<String>,
}

impl Model {
    async fn new(seed: u64) -> Self {
        let server = Server::new();
        let asset = Asset::new("modelled");
        let beside = Asset::new("beside");
        asset.hold(&server).await;
        beside.hold(&server).await;
        let backups: Vec<(Backup, u32)> = vec![(Box::new(server.index.backup()), 0)];
        let beside_head = beside.create();
        announce_all(&server, std::slice::from_ref(&beside_head)).await;
        let mut model = Self {
            server,
            asset,
            beside,
            beside_head,
            rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            signed: BTreeMap::new(),
            chain: Vec::new(),
            open: BTreeSet::new(),
            uncertain: false,
            taken: BTreeSet::new(),
            given: BTreeSet::new(),
            entered: BTreeSet::new(),
            stale: BTreeSet::new(),
            backups,
            purges: 0,
            came_back: false,
            disturbed: false,
            purged: false,
            unpurged: false,
            terms: alices_terms(),
            tries: BTreeMap::new(),
            unconfirmed: false,
            log: vec![format!("seed {seed}")],
        };
        let create = model.sign(model.asset.core(Action::Create, None));
        model.chain.push(create);
        announce_all(&model.server, &[model.signed[&create].0.clone()]).await;
        model.decided(create);
        model
    }

    /// The ledger decides that `head` is the live head.
    fn decided(&mut self, head: Hash32) {
        self.open = BTreeSet::from([head]);
        self.uncertain = false;
        self.taken.insert(head);
    }

    fn sign(&mut self, mut core: ManifestCore) -> Hash32 {
        let nth = self.signed.len();
        core.timestamp = format!("2026-01-01T00:{:02}:{:02}Z", nth / 60, nth % 60);
        let record = self.asset.record(core.clone());
        let hash = hash_bytes(&record);
        self.log
            .push(format!("sign {} {:?}", short(hash), core.action));
        self.signed.insert(hash, (record, core));
        hash
    }

    fn core(&self, hash: Hash32) -> &ManifestCore {
        &self.signed[&hash].1
    }

    async fn live(&self) -> AssetRow {
        row_of(&self.server.index, &self.asset).await
    }

    /// What the owner signs after `prior`, whose original it is still about.
    fn after(&self, prior: Hash32, action: Action) -> ManifestCore {
        let mut core = self.asset.core(action, Some(prior));
        core.ciphertext_hash = self.core(prior).ciphertext_hash;
        core
    }

    /// An action on `prior`, with a metadata blob of its own when it is an edit, and an original too
    /// when it is a replace.
    async fn act(&mut self, prior: Hash32, action: Action) -> Hash32 {
        let mut core = self.after(prior, action);
        if matches!(action, Action::MetadataUpdate | Action::Replace) {
            let metadata = format!("metadata {}", self.signed.len()).into_bytes();
            self.server.store(&metadata).await;
            core.metadata_blob_hash = Some(hash_bytes(&metadata));
        }
        if action == Action::Replace {
            let original = format!("original {}", self.signed.len()).into_bytes();
            self.server.store(&original).await;
            core.ciphertext_hash = hash_bytes(&original);
        }
        self.sign(core)
    }

    fn trashed(&self) -> bool {
        let last = self.chain.iter().rev().map(|hash| self.core(*hash));
        last.into_iter()
            .find(|core| {
                core.checkpoint.is_some()
                    || matches!(core.action, Action::Delete | Action::TrashRestore)
            })
            .is_some_and(|core| core.action == Action::Delete)
    }

    /// Sign the next record of the owner's chain.
    async fn extend(&mut self) -> Hash32 {
        let tip = *self.chain.last().expect("a create");
        let kept = self
            .chain
            .iter()
            .rposition(|hash| !self.core(*hash).is_replaceable())
            .expect("a create is kept");
        let run = self.chain[kept + 1..].to_vec();
        let next = match (self.trashed(), self.rng.below(4)) {
            (true, 0) | (false, 0 | 1) => self.act(tip, Action::MetadataUpdate).await,
            (true, _) => self.act(tip, Action::TrashRestore).await,
            (false, 2) => match self.rng.below(4) {
                0 => self.act(tip, Action::Replace).await,
                1 => self.act(tip, Action::DerivativeAdd).await,
                _ => self.act(tip, Action::Delete).await,
            },
            (false, _) if run.is_empty() => self.act(tip, Action::MetadataUpdate).await,
            (false, _) => {
                let mut replaced = run;
                // A modified client leaves a record out, which is a checkpoint of its own.
                let gap = replaced.len() > 1 && self.rng.below(4) == 0;
                if gap {
                    let at = self.rng.pick(replaced.len() - 1);
                    replaced.remove(at);
                }
                let mut core = self.after(tip, Action::MetadataUpdate);
                core.checkpoint = Some(Checkpoint {
                    after: self.chain[kept],
                    replaced,
                });
                let checkpoint = self.sign(core);
                if gap {
                    // The owner's own chain goes on without it.
                    return checkpoint;
                }
                checkpoint
            }
        };
        self.chain.push(next);
        next
    }

    /// Take `hash` as the server does: the bytes, the ledger entry, the index, the position.
    async fn send(&mut self, hash: Hash32, fate: Fate) {
        let (record, core) = self.signed[&hash].clone();
        if core.action == Action::Create {
            return;
        }
        let row = self.live().await;
        let held = row.chain().any(|held| *held == address(&record));
        let mut stale = false;
        let releases = match &core.checkpoint {
            Some(checkpoint) if !held => {
                let manifest = manifest::parse_valid(&record).expect("a record");
                match judge(&self.server.upload, &row, &manifest, checkpoint)
                    .await
                    .expect("decided")
                {
                    Verdict::Releases(released) => Some(released),
                    Verdict::Stale => {
                        stale = true;
                        None
                    }
                    Verdict::Refused(_) => return,
                }
            }
            _ => None,
        };
        self.log.push(format!(
            "send {} {fate:?} stale={stale} releases={}",
            short(hash),
            releases.is_some()
        ));
        self.server.store(&record).await;
        if stale && (self.linked(&core) || !self.stores_run(&core).await) {
            // The ops route ledgers no checkpoint it judged stale. One whose run is not linked is
            // ledgered here all the same, because a replay that has the run can tell that by itself.
            return;
        }
        self.enter(hash).await;
        if stale || fate == Fate::BeforeIndex {
            if stale {
                self.stale.insert(hash);
                self.uncertain = true;
            } else {
                self.unanswered(hash).await;
            }
            return;
        }
        let outcome = self.apply(hash, releases).await;
        self.settle(hash, &outcome, fate == Fate::Answered).await;
    }

    /// The index decides on `hash`.
    async fn apply(&mut self, hash: Hash32, releases: Option<Released>) -> OpOutcome {
        let (record, core) = &self.signed[&hash];
        let row = self.live().await;
        let action = action_of(core);
        let blob = |hash: Hash32| OpBlob {
            address: ContentAddress::parse(&hash.to_hex()).expect("an address"),
            size: 1,
        };
        let moves_metadata = matches!(action, OpAction::MetadataUpdate | OpAction::Replace);
        let op = LifecycleOp {
            asset_id: row.asset_id.clone(),
            owner_id: row.owner_id.clone(),
            album_id: row.album_id.clone(),
            action,
            manifest_hash: hash,
            prior_provenance_hash: core.prior_provenance_hash,
            amk_version: 0,
            provenance: OpBlob {
                address: address(record),
                size: record.len() as u64,
            },
            metadata: core.metadata_blob_hash.filter(|_| moves_metadata).map(blob),
            original: (action == OpAction::Replace).then(|| blob(core.ciphertext_hash)),
            releases,
            retention_until: asked_until(core, self.now()),
            terms: self.terms.clone(),
            at: self.now(),
        };
        let outcome = self.server.index.apply_op(op).await.expect("decided");
        self.log.push(format!(
            "  -> {}",
            match &outcome {
                OpOutcome::Applied { sync_seq, .. } => format!("applied at {sync_seq}"),
                OpOutcome::Replayed { sync_seq, .. } => format!("replayed at {sync_seq}"),
                _ => "refused".to_owned(),
            }
        ));
        outcome
    }

    /// Ledger what the index answered, when the server lives to, and note what that decides.
    async fn settle(&mut self, hash: Hash32, outcome: &OpOutcome, lives: bool) {
        let position = match outcome {
            OpOutcome::Applied { row, .. } => row.position(),
            OpOutcome::Replayed {
                sync_seq,
                album_seq,
            } => Some(FeedPosition {
                owner: *sync_seq,
                album: *album_seq,
            }),
            _ => None,
        };
        let applied = matches!(outcome, OpOutcome::Applied { .. });
        let known = self.taken.contains(&hash);
        let tried = !self.entered.insert(hash);
        if applied {
            self.taken.insert(hash);
        }
        let replaces = self.core(hash).action == Action::Replace;
        if lives && (position.is_some() || replaces) {
            self.answer(hash, position).await;
        }
        let again = lives && position.is_some_and(|it| !self.given.insert(it.owner));
        if !lives || position.is_none() && !replaces {
            self.unanswered(hash).await;
        } else if applied && !known {
            // An answer does not say whether the index took it now or when it was first tried, so
            // what was tried after it then stays possible.
            let after: BTreeSet<Hash32> = (self.open.iter().copied())
                .filter(|open| tried && *open != hash && self.reach_of(*open).contains(&hash))
                .collect();
            // Neither does a number that the asset has had already say that a record which the head
            // goes back to is not just sent again.
            let before: BTreeSet<Hash32> = (self.open.iter().copied())
                .filter(|open| again && *open != hash && self.reach_of(*open).contains(&hash))
                .collect();
            self.decided(hash);
            self.uncertain = !after.is_empty() || !before.is_empty();
            self.open.extend(after);
            self.open.extend(before);
        } else if applied {
            // The index had this write, lost it and took it again. Where its number is the one it
            // had, the ledger reads as if the answer to it had been asked for twice.
            self.open.insert(hash);
            self.uncertain = true;
        }
        if lives && self.uncertain && matches!(outcome, OpOutcome::Replayed { .. }) {
            // An index that came back holds this write, and the ledger does not say what after it.
            self.open.insert(hash);
        }
        if applied && !self.chain.contains(&hash) {
            self.rebase(hash);
        }
    }

    /// `hash` has an entry that no answer follows, which says nothing of a record the row holds.
    async fn unanswered(&mut self, hash: Hash32) {
        self.entered.insert(hash);
        let head = self.live().await.chain_head.expect("a head");
        let held = !self.uncertain && self.open.contains(&head);
        if !(held
            && self
                .open
                .iter()
                .any(|open| self.chain_of(*open).contains(&hash)))
        {
            self.open.insert(hash);
            self.uncertain = true;
        }
    }

    /// Whether every record of the run `core` stands for follows the one listed before it.
    fn linked(&self, core: &ManifestCore) -> bool {
        core.checkpoint.as_ref().is_none_or(|checkpoint| {
            let before = std::iter::once(&checkpoint.after).chain(&checkpoint.replaced);
            checkpoint
                .replaced
                .iter()
                .zip(before)
                .all(|(hash, before)| self.core(*hash).prior_provenance_hash == Some(*before))
        })
    }

    /// Whether the store has every record of the run `core` stands for.
    async fn stores_run(&self, core: &ManifestCore) -> bool {
        let run = core.checkpoint.iter().flat_map(|it| &it.replaced);
        for hash in run {
            let address = address_of(*hash).expect("an address");
            let stored = self.server.blobs.stat(&address).await.expect("stat");
            if stored.is_none() {
                return false;
            }
        }
        true
    }

    /// The owner's device goes on from `head`, which another device's write made the server's.
    fn rebase(&mut self, head: Hash32) {
        let mut chain = vec![head];
        while let Some(prior) = self.core(chain[chain.len() - 1]).prior_provenance_hash {
            chain.push(prior);
        }
        chain.reverse();
        self.chain = chain;
    }

    async fn ledger(&self, event: LedgerEvent) -> u64 {
        self.ledger_at(event, self.now()).await
    }

    async fn ledger_at(&self, event: LedgerEvent, at: Timestamp) -> u64 {
        let owner = OwnerId::new(alice().to_string());
        let ledger = &self.server.ledger;
        let entry = ledger.append(&owner, event, at, self.server.signer.as_ref());
        entry.await.expect("ledgered").core.seq
    }

    fn lifecycle(&self, hash: Hash32, position: Option<FeedPosition>) -> LedgerEvent {
        LedgerEvent::Lifecycle {
            asset_id: self.asset.asset_id().as_str().to_owned(),
            action: action_of(self.core(hash)).as_str().to_owned(),
            manifest_hash: Some(hash),
            sync_seq: position.map(|position| position.owner),
            album_seq: position.map(|position| position.album),
            terms: (self.core(hash).action == Action::Delete).then(|| self.terms.clone()),
        }
    }

    /// Ledger `hash` before the index is asked: a replace as the uploads it is, each its own.
    async fn enter(&mut self, hash: Hash32) {
        *self.tries.entry(hash).or_default() += 1;
        let core = self.core(hash);
        if core.action != Action::Replace {
            self.ledger(self.lifecycle(hash, None)).await;
            return;
        }
        let metadata = core.metadata_blob_hash.expect("a replace names metadata");
        for (role, blob) in [
            (BlobRole::Original, core.ciphertext_hash),
            (BlobRole::Metadata, metadata),
            (BlobRole::Provenance, hash),
        ] {
            self.ledger(LedgerEvent::Custody {
                upload_id: blob.to_hex(),
                asset_id: self.asset.asset_id().as_str().to_owned(),
                blob_role: role.as_str().to_owned(),
                content_hash: blob,
                size: 1,
                manifest_sha256: (role == BlobRole::Provenance).then_some(blob),
                upload_user_id: alice().to_string(),
                uploader_device: None,
                received_at: self.now().to_string(),
                reannounced: false,
            })
            .await;
            if role != BlobRole::Provenance {
                self.indexed(blob, None).await;
            }
        }
    }

    async fn indexed(&self, blob: Hash32, position: Option<FeedPosition>) {
        self.ledger(LedgerEvent::Indexed {
            upload_id: blob.to_hex(),
            asset_id: self.asset.asset_id().as_str().to_owned(),
            sync_seq: position.map(|position| position.owner),
            album_seq: position.map(|position| position.album),
            receipt: None,
        })
        .await;
    }

    /// Ledger the index's answer to `hash`. Only a replace has an entry for a refusal.
    async fn answer(&self, hash: Hash32, position: Option<FeedPosition>) {
        match (self.core(hash).action, position) {
            (Action::Replace, None) => {
                self.ledger(LedgerEvent::Refused {
                    upload_id: hash.to_hex(),
                    asset_id: self.asset.asset_id().as_str().to_owned(),
                    reason: "refused".to_owned(),
                })
                .await;
            }
            (Action::Replace, _) => self.indexed(hash, position).await,
            _ => {
                self.ledger(self.lifecycle(hash, position)).await;
            }
        }
    }

    /// Two writes of this asset at once: `second` follows `first`, their entries and the answers to
    /// them come in any order, and the index takes them in theirs.
    async fn side_by_side(&mut self) {
        let head = self.live().await.chain_head.expect("a head");
        let (one, two) = match self.rng.below(3) {
            0 => (Action::Delete, Action::TrashRestore),
            1 => (Action::MetadataUpdate, Action::Delete),
            _ => (Action::MetadataUpdate, Action::MetadataUpdate),
        };
        let first = self.act(head, one).await;
        let second = self.act(first, two).await;
        for hash in [first, second] {
            self.server.store(&self.signed[&hash].0).await;
        }
        let mut entered = [first, second];
        let mut answered = [first, second];
        if self.rng.below(2) == 0 {
            entered.reverse();
        }
        if self.rng.below(2) == 0 {
            answered.reverse();
        }
        self.log.push(format!(
            "side by side {} {}",
            short(entered[0]),
            short(entered[1])
        ));
        for hash in entered {
            self.enter(hash).await;
        }
        let outcomes = BTreeMap::from([
            (first, self.apply(first, None).await),
            (second, self.apply(second, None).await),
        ]);
        for hash in answered {
            self.settle(hash, &outcomes[&hash], true).await;
        }
        if matches!(outcomes[&second], OpOutcome::Applied { .. }) {
            self.decided(second);
        }
    }

    /// The index loses the row, or all it took since a backup, and gets the row back from a client
    /// where nothing else has it.
    async fn lose(&mut self) {
        self.disturbed = true;
        let before = self.live().await.chain_head.expect("a head");
        if self.rng.below(2) == 0 {
            self.log.push("lose the row".to_owned());
            self.server.index.lose(&self.asset.asset_id());
        } else {
            let at = self.rng.pick(self.backups.len());
            self.put_back(at);
        }
        self.open.insert(before);
        self.uncertain = true;
        let index = &self.server.index;
        let back = index.read(&self.asset.asset_id()).await.expect("read");
        if let Some(back) = back {
            // What shows that this index is here is a record that only it let go of.
            self.open.insert(back.chain_head.expect("a head"));
            return;
        }
        if self.rng.below(3) == 0 {
            self.upload_anew().await;
            return;
        }
        let at = self.rng.pick(self.chain.len());
        for hash in [self.chain[at], self.chain[0]] {
            for held in self.chain_of(hash) {
                self.server.store(&self.signed[&held].0).await;
            }
            let answer = self.server.reannounce(alice(), &self.signed[&hash].0).await;
            self.log
                .push(format!("announce {} -> {answer:?}", short(hash)));
            if matches!(answer, Answer::Restored { .. }) {
                let chain = self.chain_of(hash);
                for held in &chain {
                    *self.tries.entry(*held).or_default() += 1;
                }
                self.taken.extend(chain);
                self.came_back = true;
                self.decided(hash);
                self.purged = false;
                self.unpurged = false;
                let trashed = self.live().await.state == AssetState::Tombstoned;
                assert_eq!(trashed, self.trashes(hash), "{}", self.log.join("\n"));
                return;
            }
        }
        panic!("a create is restored: {}", self.log.join("\n"));
    }

    /// An older index comes back.
    fn put_back(&mut self, at: usize) {
        self.disturbed = true;
        self.log.push(format!("restore backup {at}"));
        let (restore, purges) = &self.backups[at];
        restore(&self.server.index);
        self.unpurged |= self.purged && *purges < self.purges;
        self.purged |= *purges > 0;
    }

    fn back_up(&mut self) {
        self.log.push(format!("backup {}", self.backups.len()));
        let backup = Box::new(self.server.index.backup());
        self.backups
            .push((backup, if self.purged { self.purges } else { 0 }));
    }

    /// A device pushes the photo as it did the first time, and the server may stop before it ledgers
    /// the last answer.
    async fn upload_anew(&mut self) {
        let mut roles = vec![BlobRole::Provenance, BlobRole::Metadata, BlobRole::Original];
        let first = self.rng.pick(roles.len());
        roles.swap(0, first);
        let is_answered = self.rng.below(4) != 0;
        self.log
            .push(format!("upload anew {roles:?} answered={is_answered}"));
        upload_anew(&self.server, &self.asset, &roles, is_answered).await;
        let create = self.chain[0];
        self.taken.insert(create);
        self.came_back = true;
        self.purged = false;
        self.unpurged = false;
        self.unconfirmed = false;
        if is_answered {
            self.decided(create);
        } else {
            self.open.insert(create);
            self.uncertain = true;
        }
    }

    /// The retention worker purges, and may stop before it confirms that.
    async fn purge(&mut self, fate: Fate) {
        self.log.push(format!("purge {fate:?}"));
        let asset = self.asset.asset_id();
        let event = |action: &str, sync_seq| LedgerEvent::Lifecycle {
            asset_id: asset.as_str().to_owned(),
            action: action.to_owned(),
            manifest_hash: None,
            sync_seq,
            album_seq: None,
            terms: None,
        };
        // After any window of the model, which is when the worker looks.
        let late = "2026-03-01T00:00:00Z".parse().expect("an instant");
        let entry = self.ledger_at(event(PURGE, None), late).await;
        if fate == Fate::BeforeIndex {
            return;
        }
        let outcome = self
            .server
            .index
            .purge(&asset, late)
            .await
            .expect("decided");
        if matches!(outcome, crate::index::PurgeOutcome::Purged(_)) {
            self.log.push("  -> purged".to_owned());
            self.purged = true;
            self.purges += 1;
            self.unconfirmed = fate != Fate::Answered;
            if fate == Fate::Answered {
                self.ledger_at(event(PURGED, Some(entry)), late).await;
            }
        }
    }

    fn now(&self) -> Timestamp {
        crate::store::Clock::now(self.server.clock.as_ref())
    }

    async fn step(&mut self) {
        self.server
            .clock
            .advance(jiff::SignedDuration::from_mins(1));
        self.terms = alices_terms();
        if self.rng.below(3) == 0 {
            // Another member's delete, whose window is the album's at least.
            self.terms.by = Some(UserId::new(bob().to_string()));
            self.terms.album_retention_secs = 45 * 24 * 60 * 60;
        }
        let fate = match self.rng.below(5) {
            0 => Fate::BeforeIndex,
            1 => Fate::BeforePosition,
            _ => Fate::Answered,
        };
        match self.rng.below(18) {
            0..=3 => {
                let next = self.extend().await;
                self.send(next, fate).await;
            }
            // The device is ahead of the server for a while.
            4 | 5 => {
                self.extend().await;
            }
            // The rest of the chain, one record at a time.
            6 | 7 => {
                let head = self.live().await.chain_head;
                let at = self.chain.iter().position(|hash| Some(*hash) == head);
                if let Some(next) = at.and_then(|at| self.chain.get(at + 1)) {
                    self.send(*next, fate).await;
                }
            }
            // A late arrival, or a retry.
            8 | 9 => {
                let at = self.rng.pick(self.signed.len());
                let hash = *self.signed.keys().nth(at).expect("in range");
                self.send(hash, fate).await;
            }
            // Another device writes on the server's head.
            10 => {
                let head = self.live().await.chain_head.expect("a head");
                let action = match self.rng.below(5) {
                    0 | 1 => Action::MetadataUpdate,
                    2 => Action::Replace,
                    _ => Action::Delete,
                };
                let rival = self.act(head, action).await;
                self.send(rival, fate).await;
            }
            11 => self.side_by_side().await,
            12 => self.lose().await,
            13 => {
                self.back_up();
            }
            14 => self.purge(fate).await,
            // Another asset of the owner moves on.
            15 => {
                let next = self.beside.after(&self.beside_head, Action::DerivativeAdd);
                self.server.store(&next).await;
                self.server.reannounce(alice(), &next).await;
                self.beside_head = next;
            }
            _ if self.rng.below(3) == 0 => {
                self.log.push("hold".to_owned());
                let hold = Some(ServingHold::LegalHold);
                let asset = self.asset.asset_id();
                let held = self.server.index.set_hold(&asset, hold).await;
                held.expect("held");
            }
            _ => self.collect().await,
        }
    }

    /// Remove what the index let go of. Not once a stale checkpoint is in the ledger: what shows
    /// that it was stale is a record, and the ops route ledgers none.
    async fn collect(&mut self) {
        if !self.stale.is_empty() {
            return;
        }
        for (record, _) in self.signed.values() {
            let address = address(record);
            let index = &self.server.index;
            if index.let_go(&address).await.expect("read")
                && index.reference_count(&address).await.expect("counted") == 0
            {
                self.log
                    .push(format!("collect {}", short(hash_bytes(record))));
                self.server.blobs.remove(&address).await.expect("removed");
            }
        }
    }

    /// Every record of `head`'s chain, back to the create.
    fn chain_of(&self, head: Hash32) -> BTreeSet<Hash32> {
        let mut chain = BTreeSet::from([head]);
        let mut next = Some(head);
        while let Some(hash) = next {
            let core = self.core(hash);
            chain.insert(hash);
            chain.extend(core.predecessors());
            next = core.kept_prior();
        }
        chain
    }

    /// Whether `head`'s own chain leaves the asset in the trash.
    fn trashes(&self, head: Hash32) -> bool {
        let mut below = std::iter::successors(Some(head), |hash| self.core(*hash).kept_prior());
        let moved = below.find_map(|hash| {
            let core = self.core(hash);
            match core.action {
                Action::Delete => Some(true),
                Action::Create | Action::TrashRestore => Some(false),
                _ => core.checkpoint.as_ref().map(|_| false),
            }
        });
        moved == Some(true)
    }

    /// Every record `head` leads to, those included that only a checkpoint's run leads to.
    fn reach_of(&self, head: Hash32) -> BTreeSet<Hash32> {
        let mut reach = BTreeSet::new();
        let mut open = vec![head];
        while let Some(hash) = open.pop() {
            if reach.insert(hash) {
                open.extend(self.core(hash).predecessors());
            }
        }
        reach
    }

    /// Whether only the live checkpoint `head` explains what the store has lost: it stands for a record
    /// that was the last head the ledger knows, and that is gone.
    async fn is_told_by_a_loss(&self, head: Hash32) -> bool {
        let run = self
            .core(head)
            .checkpoint
            .iter()
            .flat_map(|it| &it.replaced);
        let known = |hash: &&Hash32| self.open.contains(hash) && self.entered.contains(hash);
        for hash in run.filter(known) {
            let record = address(&self.signed[hash].0);
            let stored = self.server.blobs.stat(&record).await.expect("stat");
            if stored.is_none() {
                return true;
            }
        }
        false
    }

    async fn check(&self) {
        let live = self.live().await;
        let rebuilt = self.server.rebuilt().await;
        let rebuilt = rebuilt.read(&self.asset.asset_id()).await.expect("read");
        let has_original = (live.blobs.iter()).any(|blob| blob.role == BlobRole::Original);
        let Some(rebuilt) = rebuilt else {
            // Only a purge lets go of the create, and nothing else says which album it was in. One
            // that emptied a row which was trashed and restored again since left nothing to show. The
            // live row may have a record or a metadata blob more, of an older index, but no original.
            let create = address(&self.signed[&self.chain[0]].0);
            let stored = self.server.blobs.stat(&create).await.expect("stat");
            assert!(
                stored.is_none() || self.purged && !(live.is_publishable() && has_original),
                "no row: {}",
                self.log.join("\n")
            );
            return;
        };
        let history = || {
            format!(
                "{}\nlive {live:#?}\nrebuilt {rebuilt:#?}",
                self.log.join("\n")
            )
        };
        // Of a purged row whose records are no longer stored nothing is left to lose, and the ledger may
        // place an older head or not say that it was purged. An index from before the purge still
        // names them, and then the row may come back live. So it may where the ledger has not seen that
        // the index which had the photo again is gone.
        let mut is_stored = false;
        let head = live.chain_head.and_then(|head| address_of(head).ok());
        let named = live.chain().filter(|_| self.unpurged);
        for address in head.iter().chain(named) {
            let stored = self.server.blobs.stat(address).await.expect("stat");
            is_stored |= stored.is_some();
        }
        let is_empty = live.references().next().is_none();
        let create = address(&self.signed[&self.chain[0]].0);
        let created = self.server.blobs.stat(&create).await.expect("stat");
        let is_gone = created.is_none() && !has_original;
        let emptied = self.purged && (is_gone || !is_stored && (is_empty || self.unpurged));
        if emptied && rebuilt.chain_head != live.chain_head {
            let is_open =
                self.uncertain && self.open.contains(&rebuilt.chain_head.expect("a head"));
            assert!(
                rebuilt.state == AssetState::Tombstoned
                    || self.unconfirmed
                    || self.unpurged
                    || self.came_back
                    || is_open,
                "{}",
                history()
            );
            return;
        }
        let head = rebuilt.chain_head.expect("a head");
        // A purge that found the row of an older index reads as one that found the last delete, where
        // nothing answered that. Either way it let go of the photo.
        let is_untold = self.core(head).action == Action::Delete && !self.taken.contains(&head);
        let both_purged = self.purged && is_empty && rebuilt.references().next().is_none();
        if self.disturbed && both_purged && is_untold {
            assert_eq!(rebuilt.state, AssetState::Tombstoned, "{}", history());
            return;
        }
        if self.uncertain {
            assert!(self.open.contains(&head), "a wrong head: {}", history());
            // The record that a live checkpoint let go of shows that the index took it.
            let live_head = live.chain_head.expect("a head");
            assert!(
                self.purged
                    || !self.is_told_by_a_loss(live_head).await
                    || rebuilt
                        .chain()
                        .any(|held| *held == address(&self.signed[&live_head].0)),
                "the live checkpoint is collectable: {}",
                history()
            );
        } else {
            assert_eq!(rebuilt.chain_head, live.chain_head, "head: {}", history());
        }

        let chain: BTreeSet<ContentAddress> = self
            .chain_of(head)
            .into_iter()
            .map(|hash| ContentAddress::parse(&hash.to_hex()).expect("an address"))
            .collect();
        let referenced: BTreeSet<&ContentAddress> = rebuilt.chain().collect();
        let mut swept = false;
        // What the records that are left name, and what the index is known to have taken.
        let mut told = BTreeSet::from([address(&self.signed[&head].0)]);
        told.extend(self.taken.iter().map(|hash| address(&self.signed[hash].0)));
        for hash in self.chain_of(head) {
            let record = address(&self.signed[&hash].0);
            if self
                .server
                .blobs
                .stat(&record)
                .await
                .expect("stat")
                .is_some()
            {
                let named = self.core(hash).predecessors();
                told.extend(named.map(|hash| address(&self.signed[&hash].0)));
            }
        }
        for address in &chain {
            let stored = self.server.blobs.stat(address).await.expect("stat");
            swept |= stored.is_none();
            // A purge ends the references of the chain; what the live row has is asked below.
            assert!(
                self.purged
                    || stored.is_none()
                    || referenced.contains(address)
                    || !told.contains(address),
                "{address} of the head's chain is collectable: {}",
                history()
            );
        }
        let mut held = chain;
        for taken in &self.taken {
            for hash in self.reach_of(*taken) {
                let address = ContentAddress::parse(&hash.to_hex()).expect("an address");
                held.insert(address);
            }
        }
        for address in referenced {
            // Where no purge was confirmed, a restore that was refused may be what the row is rebuilt
            // live with. So it may where an older index came back and the delete is lost.
            let is_restore = |hash: &Hash32| {
                self.core(*hash).action == Action::TrashRestore && hash.to_hex() == address.as_str()
            };
            let is_unsaid = self.disturbed && live.state == AssetState::Tombstoned;
            let revived = (self.unconfirmed || is_unsaid)
                && rebuilt.state == AssetState::Visible
                && self.signed.keys().any(is_restore);
            assert!(
                revived || held.contains(address),
                "{address} strays: {}",
                history()
            );
        }

        // An index that lost something may hold a record the head goes back to as it once was.
        let same = rebuilt.chain_head == live.chain_head && !self.disturbed;
        if !self.uncertain || same {
            // A purge lets go of the records that said where the asset was. The ledger does not
            // either when the purge has no answer, or when an index from before it came back. The
            // asset is then rebuilt live.
            let unsaid = swept && (self.unpurged || self.unconfirmed);
            // Nor does it where an older index came back and the delete is gone from the store.
            let mut below =
                std::iter::successors(live.chain_head, |hash| self.core(*hash).kept_prior());
            let delete = below.find(|hash| self.core(*hash).action == Action::Delete);
            let is_lost = match delete.filter(|_| self.disturbed) {
                Some(delete) => {
                    let record = address(&self.signed[&delete].0);
                    let stored = self.server.blobs.stat(&record).await.expect("stat");
                    stored.is_none()
                }
                None => false,
            };
            let unsaid = (unsaid || is_lost) && live.state == AssetState::Tombstoned;
            if unsaid && rebuilt.state != live.state {
                return;
            }
            assert_eq!(rebuilt.state, live.state, "{}", history());
            // The delete may be gone too, and its floor with it. The row still has one. Where nothing
            // says which try of a delete the index took, or which of two writes, the rebuilt row may
            // be due later than the live one, and never earlier.
            let floor = (rebuilt.retention_until, live.retention_until);
            let tried_again = |hash: &Hash32| {
                self.core(*hash).action == Action::Delete && self.tries.get(hash) > Some(&1)
            };
            let unsaid = self.uncertain || self.chain_of(head).iter().any(tried_again);
            let later = floor.0.is_none_or(|floor_0| Some(floor_0) >= floor.1);
            // A lost delete whose window nothing says is never due by itself. A purge that let go of
            // the photo left nothing to keep until any deadline.
            let unsaid = unsaid || swept || self.purged && floor.0.is_some();
            assert!(
                floor.0 == floor.1 || unsaid && later || self.purged && is_gone,
                "{}",
                history()
            );
            // After a purge the record that named the original may be gone from the store.
            // What metadata a lost record named went with it.
            let unnamed = self.disturbed
                && swept
                && rebuilt.named.as_ref().map(|it| &it.original)
                    == live.named.as_ref().map(|it| &it.original);
            assert!(
                self.purged || unnamed || rebuilt.named == live.named,
                "{}",
                history()
            );
            if self.unpurged && (swept || live.state == AssetState::Tombstoned) {
                return;
            }
            let (kept, mut needed) = (roles(&rebuilt), roles(&live));
            needed.retain(|(role, _)| !unnamed || *role != BlobRole::Metadata);
            assert!(
                kept == needed || (self.purged || self.disturbed) && kept.is_superset(&needed),
                "{}",
                history()
            );
            let unnamed = live.blobs.iter().filter(|_| unnamed);
            let unnamed = unnamed.filter(|blob| blob.role == BlobRole::Metadata);
            let unnamed: Vec<_> = unnamed.map(|blob| &blob.address).collect();
            for address in live.references().filter(|it| !unnamed.contains(it)) {
                let stored = self.server.blobs.stat(address).await.expect("stat");
                assert!(
                    stored.is_none() || rebuilt.references().any(|held| held == address),
                    "{address} is dropped: {}",
                    history()
                );
            }
        }
        if !self.uncertain && self.open.len() == 1 {
            assert_eq!(rebuilt.position(), live.position(), "{}", history());
        }
    }
}

fn short(hash: Hash32) -> String {
    hash.to_hex()[..8].to_owned()
}

/// The op a record is sent as.
fn action_of(core: &ManifestCore) -> OpAction {
    match core.action {
        Action::Delete => OpAction::Delete,
        Action::TrashRestore => OpAction::TrashRestore,
        Action::DerivativeAdd | Action::DerivativeReplace => OpAction::Derivative,
        Action::Replace => OpAction::Replace,
        Action::Create | Action::MetadataUpdate => OpAction::MetadataUpdate,
    }
}

/// The number `name` sets, or the committed one.
fn setting(name: &str, committed: u64) -> u64 {
    let set = std::env::var(name).ok();
    set.map_or(committed, |set| set.parse().expect("a number"))
}

async fn run(seed: u64, steps: u64) {
    let mut model = Model::new(seed).await;
    for _ in 0..=model.rng.below(steps) {
        model.step().await;
        if model.rng.below(8) == 0 {
            model.check().await;
        }
    }
    model.check().await;
    // One more answered write, and the ledger decides everything before it.
    let head = model.live().await.chain_head.expect("a head");
    let last = model.act(head, Action::MetadataUpdate).await;
    model.send(last, Fate::Answered).await;
    assert!(!model.uncertain, "{}", model.log.join("\n"));
    model.check().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rebuild_equals_the_live_row_whatever_the_history() {
    let steps = setting("CAPSULE_MODEL_STEPS", STEPS);
    let histories = setting("CAPSULE_MODEL_HISTORIES", HISTORIES);
    let first = setting("CAPSULE_MODEL_FIRST", 1);
    let seeds = match setting("CAPSULE_MODEL_SEED", 0) {
        0 => first..first + histories,
        only => only..only + 1,
    };
    let histories: Vec<_> = seeds
        .map(|seed| (seed, tokio::spawn(run(seed, steps))))
        .collect();
    let mut failed = Vec::new();
    for (seed, history) in histories {
        if history.await.is_err() {
            failed.push(seed);
        }
    }
    assert!(failed.is_empty(), "each printed its history: {failed:?}");
}

/// Histories of 40 steps that a rebuild once got wrong, or that the model once judged wrongly.
#[tokio::test(flavor = "multi_thread")]
async fn a_rebuild_equals_the_live_row_where_it_once_did_not() {
    let seeds = [
        19, 23, 109, 263, 270, 541, 920, 967, 1422, 1495, 1552, 3131, 7389, 12_353, 20209, 22424,
        22611, 22625, 22904, 22947, 23842, 23991, 24167, 24595, 24776, 25154, 25925, 25956, 31253,
        31638, 32953, 34458, 35723, 35959, 40024, 40472, 42390, 43092, 43701, 51566, 55365, 55694,
        62202, 70112, 81476, 95570, 104_890, 111_458, 120_889, 120_912, 122_913, 131_725, 141_262,
        143_884, 170_527, 171_430,
    ];
    let histories: Vec<_> = seeds
        .iter()
        .map(|seed| tokio::spawn(run(*seed, 40)))
        .collect();
    for history in histories {
        history.await.expect("it printed its history");
    }
}

/// The history of seed 1834 of the model as it was, at 30 steps: a replace whose answer was lost, and
/// after it an edit, a delete and a purge that let go of them all. An index from right after the
/// replace comes back and takes an edit on it. That edit goes on from before the delete, so the photo
/// is live and keeps its original.
#[tokio::test]
async fn a_lost_replace_is_not_placed_over_a_delete_that_came_after_it() {
    let mut model = Model::new(1834).await;
    let tip = model.chain[0];
    let replace = model.act(tip, Action::Replace).await;
    model.chain.push(replace);
    model.send(replace, Fate::BeforePosition).await;
    model.back_up();
    let edit = model.act(replace, Action::MetadataUpdate).await;
    model.send(edit, Fate::Answered).await;
    let delete = model.act(edit, Action::Delete).await;
    model.send(delete, Fate::Answered).await;
    model.purge(Fate::Answered).await;
    model.collect().await;
    model.put_back(1);
    let again = model.act(replace, Action::MetadataUpdate).await;
    model.send(again, Fate::Answered).await;

    let live = model.live().await;
    let rebuilt = row_of(&*model.server.rebuilt().await, &model.asset).await;
    assert_eq!(rebuilt.chain_head, Some(again));
    assert_eq!(rebuilt.state, AssetState::Visible, "{rebuilt:#?}");
    assert_eq!(live.state, AssetState::Visible);
    let original = address_of(model.core(replace).ciphertext_hash).expect("an address");
    assert!(rebuilt.references().any(|held| *held == original));
}

/// A checkpoint that leaves a record out, which the index took because it could not read the run, and
/// whose answer was lost (#1852). The record it let go of was the last head the ledger knows. By then
/// the store has the rest of the run and shows the gap, which must not hide that the index took it.
#[tokio::test]
async fn a_checkpoint_is_followed_when_the_head_it_let_go_of_is_lost() {
    let mut model = Model::new(1852).await;
    let create = model.chain[0];
    let first = model.act(create, Action::MetadataUpdate).await;
    model.chain.push(first);
    model.send(first, Fate::Answered).await;
    let left_out = model.act(first, Action::MetadataUpdate).await;
    let last = model.act(left_out, Action::MetadataUpdate).await;
    let mut core = model.after(last, Action::MetadataUpdate);
    core.checkpoint = Some(Checkpoint {
        after: create,
        replaced: vec![first, last],
    });
    let checkpoint = model.sign(core);
    model.send(checkpoint, Fate::BeforePosition).await;
    assert_eq!(model.live().await.chain_head, Some(checkpoint));
    model.server.store(&model.signed[&last].0).await;
    assert!(!model.linked(model.core(checkpoint)));
    model.collect().await;
    let let_go = address_of(first).expect("an address");
    let stored = model.server.blobs.stat(&let_go).await.expect("stat");
    assert_eq!(stored, None);

    model.check().await;
    let rebuilt = row_of(&*model.server.rebuilt().await, &model.asset).await;
    assert_eq!(rebuilt.chain_head, Some(checkpoint));
}
