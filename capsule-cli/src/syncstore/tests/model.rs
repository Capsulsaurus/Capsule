//! Walks of the table in [`held`](super::super::held): any order of pages, resyncs, updates, keys,
//! lost histories and syncs, over one asset whose chain is `0..RECORDS`. The verdicts are those the
//! judge gives of such a chain, and the store under them is the real one.

use proptest::prelude::*;

use super::*;
use crate::syncverify::Claim;

const RECORDS: usize = 6;
/// Written by a newer version, so not read before the update.
const NEWER: [usize; 2] = [2, 4];
/// Of an epoch whose key comes later.
const SEALED: usize = 3;

/// What the server answers for the earlier records of the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum History {
    Served,
    /// It answers that it has none.
    Gone,
    /// It does not answer, or refuses for now.
    Unreachable,
}

impl History {
    /// The hold of an entry whose history is not served.
    fn hold(self) -> Option<Hold> {
        let reason = match self {
            Self::Served => return None,
            Self::Gone => Hold::HISTORY_GONE,
            Self::Unreachable => Hold::HISTORY_UNAVAILABLE,
        };
        Some(Hold::pending(reason, ""))
    }
}

/// What the verdicts depend on.
#[derive(Debug, Clone, Copy)]
struct World {
    updated: bool,
    has_key: bool,
    history: History,
}

#[derive(Debug, Clone, Copy)]
enum Event {
    /// The feed serves a record, by a sync with the library or without. The server may be hostile,
    /// so it is any record.
    Page {
        record: usize,
        library: bool,
    },
    /// A resync begins.
    Resync,
    /// It is over.
    Finish,
    Update,
    KeyArrives,
    /// The server loses the earlier records, cannot be asked for them, or has them again.
    History(History),
    /// A sync with the library that is served nothing.
    Judge,
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        6 => (0..RECORDS, any::<bool>())
            .prop_map(|(record, library)| Event::Page { record, library }),
        1 => Just(Event::Resync),
        1 => Just(Event::Finish),
        1 => Just(Event::Update),
        1 => Just(Event::KeyArrives),
        3 => prop_oneof![Just(History::Served), Just(History::Gone), Just(History::Unreachable)]
            .prop_map(Event::History),
        2 => Just(Event::Judge),
    ]
}

struct Chain {
    asset: Uuid,
    records: Vec<Vec<u8>>,
}

impl Chain {
    fn new() -> Self {
        let asset = Uuid::from_u128(0x77);
        let mut records: Vec<Vec<u8>> = Vec::new();
        for _ in 0..RECORDS {
            let mut core = core(asset, Action::MetadataUpdate, None);
            core.prior_provenance_hash = records.last().map(|record| hash_bytes(record));
            records.push(capsule_core::cbor::to_canonical_vec(&signed(core)).expect("encodes"));
        }
        Self { asset, records }
    }

    fn at(&self, record: &[u8]) -> usize {
        self.records.iter().position(|r| r == record).expect("ours")
    }

    fn at_hash(&self, hash: Hash32) -> usize {
        self.records
            .iter()
            .position(|record| hash_bytes(record) == hash)
            .expect("ours")
    }

    /// The verdict on record `at` from the verified head `from`.
    fn judge(&self, world: World, at: usize, from: Option<usize>) -> Result<(), Hold> {
        let unread = |at: &usize| NEWER.contains(at) && !world.updated;
        if unread(&at) {
            return Err(Hold::pending(Hold::NEWER, ""));
        }
        if from == Some(at) {
            return Ok(());
        }
        let after = from.map_or(0, |from| from + 1);
        if at != after
            && let Some(hold) = world.history.hold()
        {
            return Err(hold);
        }
        if at < after {
            return Err(Hold {
                state: HoldState::Quarantined,
                reason: "stale",
                detail: String::new(),
            });
        }
        if (after..at).any(|at| unread(&at)) {
            return Err(Hold::pending(Hold::NEWER, ""));
        }
        if at >= SEALED && !world.has_key {
            return Err(Hold::pending(Hold::AWAITING_KEYS, ""));
        }
        Ok(())
    }

    async fn head(&self, db: &LocalDb) -> Option<usize> {
        let heads = verified_heads(db).await.unwrap();
        let head = heads.get(self.asset.as_bytes().as_slice())?;
        Some(self.at_hash(head.record))
    }

    /// The records held and not judged yet.
    async fn waiting(&self, db: &LocalDb) -> Vec<usize> {
        let held = unverified(db).await.unwrap();
        held.iter()
            .filter(|held| held.state == HoldState::Pending)
            .map(|held| {
                let hash = Hash32::from_hex(held.entry.as_ref().unwrap()).unwrap();
                self.at_hash(hash)
            })
            .collect()
    }

    async fn judge_held(&self, db: &LocalDb, world: World, which: Which) {
        judge_held(db, which, async |claim: &Claim, head| {
            let from = head.map(|head| self.at_hash(head.record));
            self.judge(world, self.at(&claim.record), from)
        })
        .await
        .unwrap();
    }

    /// A sync that is served `at` at `seq`, as `remote::sync_with` does it.
    async fn page(&self, db: &LocalDb, world: World, at: usize, seq: u64, library: bool) {
        if library {
            self.judge_held(db, world, Which::All).await;
        }
        let head = self.head(db).await;
        let entry = FeedEntry {
            manifest_cbor: self.records[at].clone(),
            ..entry(b"album", self.asset.as_bytes(), seq, ChangeKind::Updated)
        };
        let id = entry.asset_id.clone();
        let (mut kept, mut held) = (HashSet::new(), HashMap::new());
        let unread = NEWER.contains(&at) && !world.updated;
        // What `held_against` answers in a resync.
        let unproven = head.is_some_and(|head| at != head && at != head + 1) && !unread;
        if is_resyncing(db).await.unwrap() && unproven {
            if let Some(hold) = world.history.hold() {
                kept.insert(id.clone());
                held.insert(id.clone(), hold);
            } else if head.is_some_and(|head| at < head) {
                kept.insert(id.clone());
            }
        }
        if !kept.contains(&id) {
            let verdict = if library || unread {
                self.judge(world, at, head)
            } else {
                Err(Hold::no_library())
            };
            if let Err(hold) = verdict {
                held.insert(id, hold);
            }
        }
        persist_page(db, &page(vec![entry], seq as u8), &kept, &held)
            .await
            .unwrap();
        if library {
            self.judge_held(db, world, Which::Passed).await;
        }
    }
}

async fn walk(chain: &Chain, events: Vec<Event>) {
    let (db, path) = temp_db().await;
    let mut world = World {
        updated: false,
        has_key: false,
        history: History::Served,
    };
    let mut seq = 0;
    // Whether an entry was dropped because the server said it no longer has what it follows.
    let mut unprovable = false;
    let mut furthest = None;
    // When each record was last served: in which numbering, and where. And whether the head moved
    // to one served after it since.
    let mut served = [None::<(u64, u64)>; RECORDS];
    let mut passed = [false; RECORDS];
    let mut numbering = 0;
    for event in &events {
        let (before, waiting) = (chain.head(&db).await, chain.waiting(&db).await);
        match *event {
            Event::Page { record, library } => {
                seq += 1;
                furthest = furthest.max(Some(record));
                served[record] = Some((numbering, seq));
                passed[record] = false;
                chain.page(&db, world, record, seq, library).await;
            }
            Event::Resync => {
                begin_resync(&db, seq).await.unwrap();
                seq = 0;
                numbering += 1;
            }
            Event::Finish => finish_resync(&db).await.unwrap(),
            Event::Update => world.updated = true,
            Event::KeyArrives => world.has_key = true,
            Event::History(history) => world.history = history,
            Event::Judge => chain.judge_held(&db, world, Which::All).await,
        }
        let (head, now) = (chain.head(&db).await, chain.waiting(&db).await);
        assert!(head >= before, "the head went back: {events:?}");
        let resyncing = is_resyncing(&db).await.unwrap();
        for moved in (0..RECORDS).filter(|at| Some(*at) > before && Some(*at) <= head) {
            for at in 0..RECORDS {
                let (Some(then), Some(to)) = (served[at], served[moved]) else {
                    continue;
                };
                // Across a resync, only a page that lands after it is known to be later.
                let lands = matches!(event, Event::Page { .. }) && !resyncing;
                passed[at] |= then < to && (then.0 == to.0 || lands);
            }
        }
        for record in waiting {
            // Settled by the head, or refused as older than it.
            if now.contains(&record) || Some(record) <= head {
                continue;
            }
            let read = world.updated || !NEWER.contains(&record);
            assert!(
                read && world.history == History::Gone && passed[record],
                "record {record} was dropped by {event:?}: {events:?}"
            );
            unprovable = true;
        }
        let marked = unverified(&db).await.unwrap();
        for held in marked.iter().filter(|held| held.reason == Hold::NEWER) {
            assert!(held.newer_version, "{events:?}");
        }
        let mark = load_sync_state(&db).await.unwrap().high_water(b"album");
        assert_eq!(mark.unwrap_or(0), seq, "{events:?}");
    }

    // Everything arrived: nothing waits any more, and nothing that was served is lost.
    let world = World {
        updated: true,
        has_key: true,
        history: History::Served,
    };
    chain.judge_held(&db, world, Which::All).await;
    chain.judge_held(&db, world, Which::All).await;
    assert_eq!(chain.waiting(&db).await, [] as [usize; 0], "{events:?}");
    if !unprovable {
        assert_eq!(chain.head(&db).await, furthest, "{events:?}");
    }
    let _ = std::fs::remove_file(path);
}

/// No order of events drops an entry that could still verify, takes the head back or lowers a mark,
/// and once everything needed is there the last record served is the head.
#[test]
fn no_order_of_events_loses_an_entry_or_takes_the_head_back() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    let chain = Chain::new();
    let config = ProptestConfig {
        cases: 96,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(events in prop::collection::vec(event(), 1..14))| {
        runtime.block_on(walk(&chain, events));
    });
}

/// While a resync runs, and for what it served, nothing says that an entry it did not serve again
/// is older: the server may be going through what came before it.
#[tokio::test]
async fn a_resync_passes_nothing_it_has_not_served_again() {
    let chain = Chain::new();
    let page = |record, library| Event::Page { record, library };
    let held = [
        page(0, true),
        Event::Update,
        Event::KeyArrives,
        Event::History(History::Gone),
        page(5, true),
        Event::Resync,
    ];
    for resync in [
        vec![page(1, true), Event::Finish],
        vec![page(1, false), Event::Finish, Event::Judge],
    ] {
        walk(&chain, held.iter().copied().chain(resync).collect()).await;
    }
}
