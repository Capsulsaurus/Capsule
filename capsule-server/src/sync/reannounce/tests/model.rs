//! A rebuild as a property: whatever order the writes, crashes and refusals came in, the rebuilt
//! row is the one the live index holds.
//!
//! What a rebuild must equal, checked after every generated history:
//!
//! - its head is the live head, wherever the ledger decides that: once a later write has a recorded
//!   position, or when nothing since the last one that has was left unanswered. Otherwise the head
//!   is a write the ledger holds since then, and never a checkpoint judged stale;
//! - under the live head, the state, the retention floor, the named blobs and the position are the
//!   live row's, and everything the live row references is referenced;
//! - under any head, every record of that head's chain that the store still has is referenced, and
//!   nothing outside the chain is.

use capsule_core::crypto::provenance::Checkpoint;

use super::*;
use crate::index::ServingHold;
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

struct Model {
    server: Server,
    asset: Asset,
    rng: Rng,
    /// Every record signed so far, by its hash.
    signed: BTreeMap<Hash32, (Vec<u8>, ManifestCore)>,
    /// The owner's own chain, oldest first. The server may be behind it.
    chain: Vec<Hash32>,
    /// The heads the ledger leaves open, and whether it leaves more than the live one.
    open: BTreeSet<Hash32>,
    uncertain: bool,
    stale: BTreeSet<Hash32>,
    log: Vec<String>,
}

impl Model {
    async fn new(seed: u64) -> Self {
        let server = Server::new();
        let asset = Asset::new("modelled");
        asset.hold(&server).await;
        let mut model = Self {
            server,
            asset,
            rng: Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1),
            signed: BTreeMap::new(),
            chain: Vec::new(),
            open: BTreeSet::new(),
            uncertain: false,
            stale: BTreeSet::new(),
            log: vec![format!("seed {seed}")],
        };
        let create = model.sign(model.asset.core(Action::Create, None));
        model.chain.push(create);
        announce_all(&model.server, &[model.signed[&create].0.clone()]).await;
        model.open.insert(create);
        model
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

    /// An action on `prior`, with a metadata blob of its own when it is an edit.
    async fn act(&mut self, prior: Hash32, action: Action) -> Hash32 {
        let mut core = self.asset.core(action, Some(prior));
        if action == Action::MetadataUpdate {
            let metadata = format!("metadata {}", self.signed.len()).into_bytes();
            self.server.store(&metadata).await;
            core.metadata_blob_hash = Some(hash_bytes(&metadata));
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
            (false, 2) => self.act(tip, Action::Delete).await,
            (false, _) if run.is_empty() => self.act(tip, Action::MetadataUpdate).await,
            (false, _) => {
                let mut replaced = run;
                // A modified client leaves a record out, which is a checkpoint of its own.
                let gap = replaced.len() > 1 && self.rng.below(4) == 0;
                if gap {
                    let at = self.rng.pick(replaced.len() - 1);
                    replaced.remove(at);
                }
                let mut core = self.asset.core(Action::MetadataUpdate, Some(tip));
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

    /// Take `hash` as the ops route does: the bytes, the ledger entry, the index, the position.
    async fn send(&mut self, hash: Hash32, fate: Fate) {
        let (record, core) = self.signed[&hash].clone();
        let row = self.live().await;
        let action = match core.action {
            Action::Create => return,
            Action::Delete => OpAction::Delete,
            Action::TrashRestore => OpAction::TrashRestore,
            _ => OpAction::MetadataUpdate,
        };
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
        let linked = self.linked(&core);
        if stale && linked {
            // The ops route ledgers no checkpoint it judged stale. One whose run is not linked is
            // ledgered here all the same, because a replay can tell that by itself.
            return;
        }
        self.ledger(hash, action, None).await;
        if stale || fate == Fate::BeforeIndex {
            if stale {
                self.stale.insert(hash);
            } else {
                self.open.insert(hash);
            }
            self.uncertain = true;
            return;
        }
        let metadata = core
            .metadata_blob_hash
            .map(|metadata| OpBlob {
                address: ContentAddress::parse(&metadata.to_hex()).expect("an address"),
                size: 1,
            })
            .filter(|_| action == OpAction::MetadataUpdate);
        let outcome = self
            .server
            .index
            .apply_op(LifecycleOp {
                asset_id: row.asset_id.clone(),
                owner_id: row.owner_id.clone(),
                album_id: row.album_id.clone(),
                action,
                manifest_hash: hash,
                prior_provenance_hash: core.prior_provenance_hash,
                amk_version: 0,
                provenance: OpBlob {
                    address: address(&record),
                    size: record.len() as u64,
                },
                metadata,
                original: None,
                releases,
                retention_until: core
                    .retention_until
                    .as_ref()
                    .map(|until| until.parse().expect("an instant")),
                at: at(),
            })
            .await
            .expect("decided");
        self.log.push(format!(
            "  -> {}",
            match &outcome {
                OpOutcome::Applied { .. } => "applied",
                OpOutcome::Replayed { .. } => "replayed",
                _ => "refused",
            }
        ));
        let position = match &outcome {
            OpOutcome::Applied { row, .. } => row.position(),
            OpOutcome::Replayed {
                sync_seq,
                album_seq,
            } => Some(FeedPosition {
                owner: *sync_seq,
                album: *album_seq,
            }),
            _ => None,
        }
        .filter(|_| fate == Fate::Answered);
        if position.is_some() {
            self.ledger(hash, action, position).await;
        }
        if matches!(outcome, OpOutcome::Applied { .. }) {
            if position.is_some() {
                // The position does not say whether the index took it now or at an earlier try, so
                // what was tried after it then stays possible.
                let retried = self.open.contains(&hash);
                let after: BTreeSet<Hash32> = self
                    .open
                    .iter()
                    .copied()
                    .filter(|tried| retried && self.chain_of(*tried).contains(&hash))
                    .filter(|tried| *tried != hash)
                    .collect();
                self.uncertain = !after.is_empty();
                self.open = after;
            }
            if !self.chain.contains(&hash) {
                self.rebase(hash);
            }
        } else {
            self.uncertain = true;
        }
        // The index took one that leaves a record out, which it could not read then.
        self.uncertain |= !linked && position.is_none();
        self.open.insert(hash);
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

    /// The owner's device goes on from `head`, which another device's write made the server's.
    fn rebase(&mut self, head: Hash32) {
        let mut chain = vec![head];
        while let Some(prior) = self.core(chain[chain.len() - 1]).prior_provenance_hash {
            chain.push(prior);
        }
        chain.reverse();
        self.chain = chain;
    }

    async fn ledger(&self, hash: Hash32, action: OpAction, position: Option<FeedPosition>) {
        let event = LedgerEvent::Lifecycle {
            asset_id: self.asset.asset_id().as_str().to_owned(),
            action: action.as_str().to_owned(),
            manifest_hash: Some(hash),
            sync_seq: position.map(|position| position.owner),
            album_seq: position.map(|position| position.album),
        };
        let owner = OwnerId::new(alice().to_string());
        let ledger = &self.server.ledger;
        ledger
            .append(&owner, event, at(), self.server.signer.as_ref())
            .await
            .expect("ledgered");
    }

    async fn step(&mut self) {
        let fate = match self.rng.below(5) {
            0 => Fate::BeforeIndex,
            1 => Fate::BeforePosition,
            _ => Fate::Answered,
        };
        match self.rng.below(12) {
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
                let action = if self.rng.below(2) == 0 {
                    Action::MetadataUpdate
                } else {
                    Action::Delete
                };
                let rival = self.act(head, action).await;
                self.send(rival, fate).await;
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

    async fn check(&self) {
        let live = self.live().await;
        let rebuilt = row_of(&*self.server.rebuilt().await, &self.asset).await;
        let history = || {
            format!(
                "{}\nlive {live:#?}\nrebuilt {rebuilt:#?}",
                self.log.join("\n")
            )
        };
        let head = rebuilt.chain_head.expect("a head");
        if self.uncertain {
            assert!(self.open.contains(&head), "a wrong head: {}", history());
        } else {
            assert_eq!(rebuilt.chain_head, live.chain_head, "head: {}", history());
        }

        let chain: BTreeSet<ContentAddress> = self
            .chain_of(head)
            .into_iter()
            .map(|hash| ContentAddress::parse(&hash.to_hex()).expect("an address"))
            .collect();
        let referenced: BTreeSet<&ContentAddress> = rebuilt.chain().collect();
        for address in &chain {
            let stored = self.server.blobs.stat(address).await.expect("stat");
            assert!(
                stored.is_none() || referenced.contains(address),
                "{address} of the head's chain is collectable: {}",
                history()
            );
        }
        for address in referenced {
            assert!(chain.contains(address), "{address} strays: {}", history());
        }

        if rebuilt.chain_head == live.chain_head {
            assert_eq!(
                (rebuilt.state, rebuilt.retention_until, &rebuilt.named),
                (live.state, live.retention_until, &live.named),
                "{}",
                history()
            );
            assert_eq!(roles(&rebuilt), roles(&live), "{}", history());
            for address in live.references() {
                assert!(
                    rebuilt.references().any(|held| held == address),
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

async fn run(seed: u64) {
    let mut model = Model::new(seed).await;
    for _ in 0..=model.rng.below(STEPS) {
        model.step().await;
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
    let histories: Vec<_> = (1..=HISTORIES)
        .map(|seed| (seed, tokio::spawn(run(seed))))
        .collect();
    let mut failed = Vec::new();
    for (seed, history) in histories {
        if history.await.is_err() {
            failed.push(seed);
        }
    }
    assert!(failed.is_empty(), "each printed its history: {failed:?}");
}
