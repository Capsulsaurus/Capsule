//! Random histories of one photo on three devices and in three albums: edits, moves, adds,
//! deletes and restores, each asset pushed and pulled on its own in any order, and a crash at any
//! write. Once everything has synced, what each entry says is checked against what the users did.
//!
//! Not covered: a purge, a merge of duplicates, and a second user in an album.

use std::collections::{BTreeMap, BTreeSet};

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::keys::MasterKey;
use capsule_core::metadata::crdt::Lww;
use capsule_core::sidecar::{SidecarV1, StackMembership, StackRole};
use proptest::prelude::*;

use super::*;
use crate::lifecycle::sync_apply::tests::Wire;

const DEVICES: usize = 3;
const ALBUMS: usize = 3;

/// What one device does to one of the entries it holds, picked by number.
#[derive(Debug, Clone)]
enum Act {
    Caption,
    Rate(u8),
    Cull(bool),
    Hide(bool),
    Place,
    Label,
    /// Remove the live label with this number, or add back one that was removed.
    Unlabel(usize),
    Relabel(usize),
    Mark,
    Unmark(usize),
    LabelMark(usize),
    UnlabelMark(usize),
    Stack(bool),
    Move(usize),
    Add(usize),
    Delete,
    Restore,
    Push,
    /// Of any asset the server has.
    Pull,
}

#[derive(Debug, Clone)]
struct Step {
    device: usize,
    entry: usize,
    act: Act,
    /// Crash at this write, and open the library again.
    cut: Option<u32>,
}

fn act() -> impl Strategy<Value = Act> {
    let n = 0..4usize;
    prop_oneof![
        2 => Just(Act::Caption),
        2 => (1..=5u8).prop_map(Act::Rate),
        1 => any::<bool>().prop_map(Act::Cull),
        1 => any::<bool>().prop_map(Act::Hide),
        1 => Just(Act::Place),
        2 => Just(Act::Label),
        2 => n.clone().prop_map(Act::Unlabel),
        1 => n.clone().prop_map(Act::Relabel),
        2 => Just(Act::Mark),
        1 => n.clone().prop_map(Act::Unmark),
        2 => n.clone().prop_map(Act::LabelMark),
        1 => n.prop_map(Act::UnlabelMark),
        1 => any::<bool>().prop_map(Act::Stack),
        5 => (0..ALBUMS).prop_map(Act::Move),
        2 => (0..ALBUMS).prop_map(Act::Add),
        1 => Just(Act::Delete),
        1 => Just(Act::Restore),
        6 => Just(Act::Push),
        8 => Just(Act::Pull),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    let cut = prop_oneof![7 => Just(None), 1 => (0..8u32).prop_map(Some)];
    (0..DEVICES, 0..6usize, act(), cut).prop_map(|(device, entry, act, cut)| Step {
        device,
        entry,
        act,
        cut,
    })
}

/// What the server holds of an asset: the accepted records and the live metadata.
struct Held {
    album: Uuid,
    records: Vec<(Hash32, Vec<u8>)>,
    metadata: Vec<u8>,
    ciphertext: Vec<u8>,
}

/// What the users did to one entry, and what it was made with.
#[derive(Debug, Default)]
struct Did {
    from: Option<Uuid>,
    copied: BTreeSet<String>,
    /// Whether the entry it was made from ever departed to it.
    heir: bool,
    /// Labels, and marks and their labels, each with a name of its own.
    added: BTreeSet<String>,
    removed: BTreeSet<String>,
    captions: BTreeSet<String>,
    places: BTreeSet<String>,
    /// Every rating, by number, and those whose device rated again with it in its history.
    ratings: Vec<u8>,
    rated_over: BTreeSet<usize>,
    culls: BTreeSet<String>,
    hides: BTreeSet<bool>,
    stacked: bool,
}

struct World {
    devices: Vec<Option<Workspace>>,
    libs: Vec<TempDir>,
    original: std::path::PathBuf,
    _staging: TempDir,
    albums: Vec<Uuid>,
    server: BTreeMap<Uuid, Held>,
    /// Each original as it was sealed, which only the device that has its create uploads.
    sealed: BTreeMap<Hash32, Vec<u8>>,
    did: BTreeMap<Uuid, Did>,
    /// The ratings of each entry, by number, that are in the history a device holds, or the server
    /// where there is none.
    knows: BTreeMap<(Option<usize>, Uuid), BTreeSet<usize>>,
    /// Names that were removed and added again: whose copy lives on is not one thing.
    again: BTreeSet<String>,
    next: u32,
}

const PASSWORDS: [&[u8]; DEVICES] = [b"passphrase", b"device b", b"device c"];

/// Every name live on `sidecar`: its labels, its marks by where they are, and theirs.
fn names(sidecar: &SidecarV1) -> BTreeSet<String> {
    let mut names = sidecar.tags_user.value();
    for region in sidecar.regions.values().filter_map(live_region) {
        names.insert(mark_name(&region.shape));
        names.extend(region.labels.value());
    }
    names
}

fn mark_name(shape: &RegionShape) -> String {
    let RegionShape::Circle { cx, .. } = shape else {
        unreachable!("only circles are marked")
    };
    format!("m{cx}")
}

/// `name`, or the mark it is a label on.
fn mark_of(sidecar: &SidecarV1, name: &str) -> Option<String> {
    let mut live = sidecar.regions.values().filter_map(live_region);
    live.find(|region| region.labels.value().contains(name))
        .map(|region| mark_name(&region.shape))
}

impl Did {
    /// The lowest of the latest ratings: more than one where devices rated apart.
    fn latest_rating(&self) -> Option<u8> {
        let ratings = self.ratings.iter().enumerate();
        let latest = ratings.filter(|(number, _)| !self.rated_over.contains(number));
        latest.map(|(_, stars)| *stars).min()
    }
}

impl World {
    fn new() -> Self {
        let staging = TempDir::new().unwrap();
        let libs: Vec<TempDir> = (0..DEVICES).map(|_| TempDir::new().unwrap()).collect();
        let original = staging.path().join("photo.jpg");
        std::fs::write(&original, b"\xFF\xD8\xFF a photo of everybody").unwrap();
        let mut a = fast_workspace(libs[0].path());
        let albums: Vec<Uuid> = ["Trip", "Work", "Family"]
            .map(|name| a.create_album(name).unwrap())
            .to_vec();
        let photo = a.import_asset(albums[0], &original).unwrap();
        // The same file, imported a second time: an entry nothing was copied to.
        let elsewhere = a.import_asset(albums[1], &original).unwrap();
        let sealed = [photo, elsewhere].map(|id| {
            let head = a.asset(&id).unwrap().chain.records().last().unwrap();
            let original = a.upload_bundle(&id).unwrap().original;
            (
                head.manifest.core.ciphertext_hash,
                original.to_vec().unwrap(),
            )
        });
        let sealed = BTreeMap::from(sealed);
        let mut devices = vec![a];
        for at in 1..DEVICES {
            let mut ws = Workspace::create_from_master(
                libs[at].path(),
                PASSWORDS[at],
                FAST_PARAMS,
                MasterKey::from_bytes(*devices[0].account.master.as_bytes()),
                devices[0].user_id(),
                &devices[0].sealed_identity(),
            )
            .unwrap();
            ws.apply_album_store(&devices[0].album_store_snapshot().unwrap());
            ws.persist_albums().unwrap();
            let all = ws
                .extend_account_directory(devices[0].device_directory())
                .unwrap()
                .expect("it joins the directory");
            for other in &mut devices {
                assert!(other.extend_account_directory(&all).unwrap().is_none());
            }
            devices.push(ws);
        }
        let mut world = Self {
            devices: devices.into_iter().map(Some).collect(),
            libs,
            original,
            _staging: staging,
            albums,
            server: BTreeMap::new(),
            sealed,
            did: BTreeMap::from([(photo, Did::default()), (elsewhere, Did::default())]),
            knows: BTreeMap::new(),
            again: BTreeSet::new(),
            next: 0,
        };
        world.sync();
        world
    }

    fn ws(&self, device: usize) -> &Workspace {
        self.devices[device].as_ref().expect("the library is open")
    }

    fn ws_mut(&mut self, device: usize) -> &mut Workspace {
        self.devices[device].as_mut().expect("the library is open")
    }

    fn held(&self, device: usize) -> Vec<Uuid> {
        self.did
            .keys()
            .copied()
            .filter(|id| self.ws(device).asset(id).is_some())
            .collect()
    }

    /// Whether the server took `device`'s records of `asset`: only ones that follow its own.
    fn push(&mut self, device: usize, asset: Uuid) -> bool {
        let state = self.ws(device).asset(&asset).unwrap();
        let records: Vec<(Hash32, Vec<u8>)> = state
            .chain
            .records()
            .iter()
            .map(|r| {
                let bytes = capsule_core::cbor::to_canonical_vec(r).unwrap();
                (r.record_hash(), bytes)
            })
            .collect();
        let taken = self
            .server
            .get(&asset)
            .map_or(&[][..], |held| &held.records);
        if records.len() <= taken.len() || records[..taken.len()] != *taken {
            return false;
        }
        let last = state.chain.records().last().unwrap();
        let ciphertext = self.sealed[&last.manifest.core.ciphertext_hash].clone();
        let album = state.album_id;
        let metadata = self.ws(device).sealed_metadata(&asset).unwrap();
        self.server.insert(
            asset,
            Held {
                album,
                records,
                metadata,
                ciphertext,
            },
        );
        self.learn(None, Some(device), asset);
        true
    }

    /// `to` has the history of `asset` that `from` holds.
    fn learn(&mut self, to: Option<usize>, from: Option<usize>, asset: Uuid) {
        let known = self.knows.get(&(from, asset)).cloned().unwrap_or_default();
        self.knows.entry((to, asset)).or_default().extend(known);
    }

    fn pull(&mut self, device: usize, asset: Uuid) -> crate::lifecycle::Result<bool> {
        let held = &self.server[&asset];
        let (head, bytes) = held.records.last().unwrap();
        let here = self.devices[device].as_mut().unwrap();
        if here
            .asset(&asset)
            .is_some_and(|a| a.chain.records().iter().any(|r| r.record_hash() == *head))
        {
            self.learn(Some(device), None, asset);
            return Ok(false);
        }
        let wire = Wire {
            manifest_cbor: bytes.clone(),
            metadata_blob: held.metadata.clone(),
            ciphertext: held.ciphertext.clone(),
        };
        let (_, earlier) = held.records.split_last().unwrap();
        let history: Vec<Vec<u8>> = earlier.iter().map(|(_, bytes)| bytes.clone()).collect();
        let feed = sent(held.album, &wire, earlier.last().map(|(hash, _)| *hash));
        let (outcome, adoption) =
            here.adopt_remote_history(feed.head(), &history, &self.original)?;
        assert!(outcome.facts().is_some(), "{outcome:?}");
        assert!(
            matches!(
                adoption,
                Some(Adoption::Adopted | Adoption::Advanced | Adoption::Rebased)
            ),
            "{adoption:?}"
        );
        self.learn(Some(device), None, asset);
        Ok(true)
    }

    /// Push and pull everything everywhere until nothing changes. It must come to an end: devices
    /// that answer each other's records for ever would show here.
    fn sync(&mut self) {
        for _ in 0..24 {
            let mut changed = false;
            for device in 0..DEVICES {
                for asset in self.server.keys().copied().collect::<Vec<_>>() {
                    changed |= self.pull(device, asset).unwrap();
                }
                for asset in self.held(device) {
                    changed |= self.push(device, asset);
                }
            }
            if !changed {
                return;
            }
        }
        panic!("the devices never agree");
    }

    fn name(&mut self, kind: char) -> String {
        self.next += 1;
        format!("{kind}{}", self.next)
    }

    fn step(&mut self, step: &Step) {
        let device = step.device;
        let held = self.held(device);
        let entry = held[step.entry % held.len()];
        let before = self.ws(device).asset(&entry).unwrap().sidecar.clone();
        let live = names(&before);
        let pick = |names: Vec<String>, at: usize| {
            let len = names.len();
            names.into_iter().nth(at % len.max(1))
        };
        let mark_at = |ws: &Workspace, at: usize| {
            let marks = ws.regions(&entry);
            let len = marks.len();
            marks.into_iter().nth(at % len.max(1))
        };
        let tag = self.name('t');
        #[expect(clippy::cast_precision_loss, reason = "a few hundred steps")]
        let cx = 0.2 + self.next as f32 / 10_000.0;
        let act = step.act.clone();
        let albums = self.albums.clone();
        let pulled = {
            let keys: Vec<Uuid> = self.server.keys().copied().collect();
            keys[step.entry % keys.len()]
        };
        let removed: Vec<String> = self.did[&entry]
            .removed
            .iter()
            .filter(|name| name.starts_with('t') && !live.contains(*name))
            .cloned()
            .collect();
        if let Act::Relabel(at) = act
            && let Some(name) = pick(removed.clone(), at)
        {
            self.again.insert(name);
        }
        let run = |world: &mut Self| -> crate::lifecycle::Result<()> {
            if matches!(act, Act::Pull) {
                return world.pull(device, pulled).map(|_| ());
            }
            if matches!(act, Act::Push) {
                world.push(device, entry);
                return Ok(());
            }
            let ws = world.ws_mut(device);
            match act {
                Act::Caption => ws.set_caption(&entry, &tag),
                Act::Rate(stars) => ws.set_rating(&entry, stars),
                Act::Cull(pick) => ws.set_cull(
                    &entry,
                    if pick {
                        CullFlag::Pick
                    } else {
                        CullFlag::Reject
                    },
                ),
                Act::Hide(hide) => ws.set_hidden(&entry, hide),
                Act::Place => ws.set_location(&entry, f64::from(cx), 1.0, GpsDatum::Wgs84),
                Act::Label => ws.tag_add(&entry, &tag),
                Act::Unlabel(at) => {
                    let tags = before.tags_user.value().into_iter().collect();
                    pick(tags, at).map_or(Ok(()), |tag| ws.tag_remove(&entry, &tag).map(|_| ()))
                }
                Act::Relabel(at) => {
                    pick(removed, at).map_or(Ok(()), |tag| ws.tag_add(&entry, &tag))
                }
                Act::Mark => ws.add_region(&entry, circle(cx)).map(|_| ()),
                Act::Unmark(at) => {
                    mark_at(ws, at).map_or(Ok(()), |(id, _)| ws.delete_region(&entry, &id))
                }
                Act::LabelMark(at) => {
                    mark_at(ws, at).map_or(Ok(()), |(id, _)| ws.add_region_label(&entry, &id, &tag))
                }
                Act::UnlabelMark(at) => mark_at(ws, at).map_or(Ok(()), |(id, region)| {
                    region.labels.value().first().map_or(Ok(()), |label| {
                        ws.remove_region_label(&entry, &id, label).map(|_| ())
                    })
                }),
                Act::Stack(on) => {
                    let membership = on.then(|| StackMembership {
                        stack_id: Uuid::now_v7(),
                        stack_type: capsule_core::domain::StackType::Custom,
                        role: StackRole::Primary,
                        member_index: None,
                        unknown: capsule_core::cbor::Unknown::default(),
                    });
                    ws.set_stack_membership(&entry, membership)
                }
                Act::Move(album) => ws.move_to_album(&entry, albums[album]).map(|_| ()),
                Act::Add(album) => ws.add_to_album(&entry, albums[album]).map(|_| ()),
                Act::Delete => ws.soft_delete(&entry, 30),
                Act::Restore => ws.restore(&entry),
                Act::Push | Act::Pull => unreachable!("done above"),
            }
        };
        // Some are refused, as a restore of a photo that is not in the trash is.
        if let Some(cut) = step.cut {
            let result = with_write_fault(WriteFault::Crash, cut, || run(self));
            drop(result);
            drop(self.devices[device].take());
            let root = self.libs[device].path();
            let ws = Workspace::open(root, PASSWORDS[device], FAST_PARAMS).unwrap();
            self.devices[device] = Some(ws);
        } else if let Err(error) = run(self) {
            let refused = matches!(
                error,
                crate::lifecycle::LifecycleError::NotInTrash(_)
                    | crate::lifecycle::LifecycleError::InTrash(_)
            );
            assert!(refused, "{:?}: {error}", step.act);
        }
        if !matches!(step.act, Act::Pull | Act::Push) {
            self.note(device, entry, &before, &live, &step.act);
        }
    }

    /// Record what a user's step left on the device. A write that was cut may have done nothing.
    fn note(
        &mut self,
        device: usize,
        entry: Uuid,
        before: &SidecarV1,
        live: &BTreeSet<String>,
        act: &Act,
    ) {
        let ws = self.devices[device].as_ref().unwrap();
        let after = &ws.asset(&entry).unwrap().sidecar;
        let now = names(after);
        let did = self.did.get_mut(&entry).unwrap();
        did.added.extend(now.difference(live).cloned());
        let gone: Vec<String> = live.difference(&now).cloned().collect();
        did.removed.extend(gone);
        match act {
            Act::Caption if after.caption != before.caption => {
                did.captions.extend(after.caption.get().cloned());
            }
            Act::Rate(stars) if after.rating != before.rating => {
                let known = self.knows.entry((Some(device), entry)).or_default();
                did.rated_over.extend(known.iter());
                known.insert(did.ratings.len());
                did.ratings.push(*stars);
            }
            Act::Cull(_) if after.cull != before.cull => {
                did.culls.insert(format!("{:?}", after.cull.get()));
            }
            Act::Hide(_) if after.hidden != before.hidden => {
                did.hides.extend(after.hidden.get());
            }
            Act::Place if after.gps_user != before.gps_user => {
                did.places.insert(format!("{:?}", after.gps_user.get()));
            }
            Act::Stack(_) if after.stack_membership != before.stack_membership => {
                did.stacked = true;
            }
            _ => {}
        }
        // A move or an add made an entry, or finished one that was cut.
        let made: Vec<(Uuid, SidecarV1)> = ws
            .photo_entries(&entry)
            .into_iter()
            .filter(|made| !self.did.contains_key(&made.asset_id))
            .map(|made| {
                (
                    made.asset_id,
                    ws.asset(&made.asset_id).unwrap().sidecar.clone(),
                )
            })
            .collect();
        for (id, sidecar) in made {
            assert!(sidecar.is_copy_of(&entry));
            assert_eq!(
                names(&sidecar),
                now,
                "an entry starts with what the photo says"
            );
            let did = Did {
                from: Some(entry),
                copied: now.clone(),
                ..Did::default()
            };
            self.did.insert(id, did);
        }
        for asset in self.held(device) {
            let to = went_to(self.ws(device).asset(&asset).unwrap());
            for (id, did) in &mut self.did {
                did.heir |= did.from == Some(asset) && to == Some(link(&asset, id));
            }
        }
    }

    fn check(&self) {
        let ids: Vec<Uuid> = self.did.keys().copied().collect();
        for id in &ids {
            let states: Vec<_> = (0..DEVICES)
                .filter_map(|device| self.ws(device).asset(id))
                .collect();
            // One that was made in a library whose write was cut is there from the reopening on.
            assert_eq!(states.len(), DEVICES, "{id} is on every device");
            for state in &states[1..] {
                assert_eq!(
                    state.sidecar, states[0].sidecar,
                    "every device says the same of {id}"
                );
                assert_eq!(state.chain.head(), states[0].chain.head());
            }
        }
        for id in &ids {
            self.check_entry(id);
        }
        for device in 0..DEVICES {
            for id in &ids {
                assert!(
                    !self.ws(device).holds_a_waiting_edit(id),
                    "nothing waits for ever"
                );
            }
        }
    }

    fn check_entry(&self, id: &Uuid) {
        let ws = self.ws(0);
        let (state, did) = (ws.asset(id).unwrap(), &self.did[id]);
        let says = names(&state.sidecar);
        let source = did.from.map(|from| ws.asset(&from).unwrap());
        let heir = source.filter(|source| went_to(source) == Some(link(&source.asset_id, id)));
        let context = format!("{id} from {:?}, heir: {}", did.from, heir.is_some());

        for name in did.removed.difference(&self.again) {
            assert!(!says.contains(name), "{name} was removed from {context}");
        }
        // What a mark says goes with the mark.
        let unmarked = |sidecar: &SidecarV1, name: &str, says: &BTreeSet<String>| {
            name.starts_with('t')
                && mark_of(sidecar, name).is_none()
                && !sidecar.tags_user.value().contains(name)
                && self.on_mark(name).is_some_and(|mark| !says.contains(&mark))
        };
        for name in did.added.difference(&did.removed) {
            // A mark the source had may be deleted there, with whatever was said on it here.
            assert!(
                says.contains(name) || unmarked(&state.sidecar, name, &says),
                "{name} was added to {context}"
            );
        }
        if let Some(source) = heir {
            for name in names(&source.sidecar).difference(&did.removed) {
                assert!(
                    says.contains(name) || unmarked(&state.sidecar, name, &says),
                    "{name} is only on what {context} came from"
                );
            }
            let there = names(&source.sidecar);
            let own = did.added.union(&self.again).cloned().collect();
            for name in says.difference(&own) {
                assert!(
                    there.contains(name),
                    "{name} is gone from what {context} came from"
                );
            }
        } else if !did.heir {
            for name in did.copied.difference(&did.removed) {
                assert!(
                    says.contains(name) || unmarked(&state.sidecar, name, &says),
                    "{context} was made with {name}"
                );
            }
        }

        let (own, from) = (&state.sidecar, heir.map(|source| &source.sidecar));
        let shown = |value: &String| value.clone();
        register(
            &own.caption,
            from.map(|s| &s.caption),
            &did.captions,
            shown,
            &context,
        );
        let shown = |value: &Option<capsule_core::sidecar::Gps>| format!("{:?}", Some(value));
        register(
            &own.gps_user,
            from.map(|s| &s.gps_user),
            &did.places,
            shown,
            &context,
        );
        let shown = |value: &CullFlag| format!("{:?}", Some(value));
        register(
            &own.cull,
            from.map(|s| &s.cull),
            &did.culls,
            shown,
            &context,
        );
        register(
            &own.hidden,
            from.map(|s| &s.hidden),
            &did.hides,
            |v| *v,
            &context,
        );
        // A rating has no log, so of one that was written here only its height can be held to: the
        // entry it came from raises it and never takes it below the latest that was given here.
        if let Some(latest) = did.latest_rating() {
            let shows = own.rating.get();
            assert!(
                shows >= Some(&latest),
                "{context} was rated {:?}, {latest} last, and shows {shows:?}",
                did.ratings
            );
        } else if let Some(from) = from {
            assert_eq!(own.rating.get(), from.rating.get(), "{context}");
        }
        if !did.stacked {
            let stack = own.stack_membership.get();
            assert!(
                stack.is_none_or(Option::is_none),
                "{context}: a stack stays in its album"
            );
        }
    }

    /// The mark `name` was ever a label on, as any entry had it.
    fn on_mark(&self, name: &str) -> Option<String> {
        self.did
            .keys()
            .find_map(|id| {
                let sidecar = &self.ws(0).asset(id)?.sidecar;
                mark_of(sidecar, name)
            })
            .or_else(|| {
                let on_a_photo = self.did.keys().any(|id| {
                    let sidecar = &self.ws(0).asset(id).unwrap().sidecar;
                    sidecar.tags_user.value().contains(name)
                });
                (!on_a_photo).then(|| "a mark that is gone everywhere".to_owned())
            })
    }
}

/// What a register of an entry holds: one the user wrote there shows one of those values and has
/// the others in its log, one they did not shows what the entry it came from shows, and what that
/// one shows is never only there.
fn register<T: Clone + PartialEq, S: Ord + std::fmt::Debug>(
    own: &Lww<T>,
    from: Option<&Lww<T>>,
    wrote: &BTreeSet<S>,
    shown: impl Fn(&T) -> S,
    context: &str,
) {
    let full = own.superseded.len() == capsule_core::metadata::crdt::SUPERSEDED_CAP;
    let has: BTreeSet<S> = own.writes().map(|write| shown(&write.value)).collect();
    for value in wrote {
        assert!(
            full || has.contains(value),
            "{value:?} was written on {context}"
        );
    }
    let current = own.get().map(&shown);
    if let Some(from) = from {
        let theirs = from.get().map(&shown);
        if wrote.is_empty() {
            assert_eq!(current, theirs, "{context}");
        } else {
            assert!(
                wrote.contains(current.as_ref().unwrap()),
                "{context} shows its own"
            );
        }
        assert!(
            full || theirs.is_none_or(|value| has.contains(&value)),
            "{context}"
        );
    }
}

fn run(steps: &[Step]) {
    let mut world = World::new();
    for step in steps {
        world.step(step);
    }
    world.sync();
    world.check();

    // Everybody has everything. What is written on the live entries now is the last word, whatever
    // another device does meanwhile to something else of what a move left behind.
    let ids: Vec<Uuid> = world.did.keys().copied().collect();
    let live: Vec<Uuid> = ids
        .iter()
        .copied()
        .filter(|id| !world.ws(0).is_trashed(id))
        .collect();
    for id in &live {
        let tags = world.ws(0).asset(id).unwrap().sidecar.tags_user.value();
        let ws = world.ws_mut(0);
        ws.set_rating(id, 1).unwrap();
        ws.set_caption(id, "the last word").unwrap();
        for tag in tags {
            ws.tag_remove(id, &tag).unwrap();
        }
    }
    for id in ids.iter().filter(|id| !live.contains(id)) {
        world.ws_mut(1).set_cull(id, CullFlag::Neutral).unwrap();
    }
    world.sync();
    for id in &live {
        let sidecar = &world.ws(2).asset(id).unwrap().sidecar;
        assert_eq!(sidecar.rating.get(), Some(&1), "{id}");
        assert_eq!(sidecar.caption.get().unwrap(), "the last word", "{id}");
        assert!(sidecar.tags_user.value().is_empty(), "{id}");
    }
}

/// The photo is moved and rated where it went. What it came from is rated higher and then lower,
/// on the same device and on another that has not heard of the first rating.
#[test]
fn a_rating_never_falls_below_the_latest_that_was_given_on_the_entry() {
    let step = |device, entry, act| Step {
        device,
        entry,
        act,
        cut: None,
    };
    // By age: the photo, the one imported again, and what the move makes.
    let (photo, moved) = (0, 2);
    run(&[
        step(0, photo, Act::Move(2)),
        step(0, moved, Act::Rate(3)),
        step(0, photo, Act::Rate(5)),
        step(0, photo, Act::Rate(1)),
    ]);
    for first in [0, 1] {
        run(&[
            step(0, photo, Act::Move(2)),
            step(0, photo, Act::Push),
            step(0, moved, Act::Push),
            step(1, photo, Act::Pull),
            step(1, moved, Act::Pull),
            step(1, moved, Act::Rate(3)),
            step(0, photo, Act::Rate(5)),
            step(0, photo, Act::Rate(1)),
            step(first, moved, Act::Push),
        ]);
        // Rated before the devices part, so that what the source raises is above an own rating.
        run(&[
            step(0, photo, Act::Move(2)),
            step(0, moved, Act::Rate(1)),
            step(0, photo, Act::Push),
            step(0, moved, Act::Push),
            step(1, photo, Act::Pull),
            step(1, moved, Act::Pull),
            step(1, moved, Act::Rate(3)),
            step(0, photo, Act::Rate(2)),
            step(first, moved, Act::Push),
        ]);
    }
}

proptest! {
    // Each case is three libraries. `PROPTEST_CASES` runs more, up from what takes seconds.
    #![proptest_config(ProptestConfig {
        cases: std::env::var("PROPTEST_CASES").ok().and_then(|n| n.parse().ok()).unwrap_or(4),
        failure_persistence: None,
        max_shrink_iters: 400,
        ..ProptestConfig::default()
    })]

    /// Whatever three devices do to one photo in three albums, and wherever a write is cut: once
    /// they have synced they agree, no edit is only on an entry that left its album, nothing
    /// removed is back, and nothing an entry had of its own is lost.
    #[test]
    fn a_moved_photo_keeps_every_edit_and_takes_back_no_removal(
        steps in prop::collection::vec(step(), 1..45)
    ) {
        run(&steps);
    }
}
