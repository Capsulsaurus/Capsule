use std::path::Path;

use capsule_core::crypto::primitives::DeviceTier;
use capsule_library::lifecycle::Workspace;
use jiff::civil::date;

use super::testing::MockKeyStore;
use super::*;
use crate::testing::{PASSPHRASE, Scratch};

const NAME: &str = "Holidays";

fn today() -> Date {
    date(2026, 12, 30)
}

/// No place for notes, as on a system that has none.
fn nowhere() -> &'static Notes {
    static NOWHERE: Notes = Notes(None);
    &NOWHERE
}

fn id(root: &Path) -> Uuid {
    Workspace::library_id(root).unwrap().unwrap()
}

fn key(root: &Path) -> UnlockKey {
    Workspace::unlock_key(root, PASSPHRASE.as_bytes()).unwrap()
}

/// Open the library at `root` from `store`, and say who it is.
fn open(store: &MockKeyStore, asks: bool, root: &Path) -> Result<Uuid, NotOpened> {
    let found = Remembered::new(store, asks, nowhere())
        .key(id(root), |key| Workspace::key_fits(root, key))
        .unwrap();
    let params = DeviceTier::Normal.params();
    found.map(|key| {
        Workspace::open_with_key(root, &key, params, &mut |_| ())
            .unwrap()
            .device_id()
    })
}

fn remember(store: &MockKeyStore, root: &Path) {
    Remembered::new(store, false, nowhere())
        .remember(id(root), NAME, &key(root), today())
        .unwrap();
}

#[test]
fn a_remembered_library_opens_until_it_is_forgotten() {
    let (scratch, store) = (Scratch::new(), MockKeyStore::new());
    drop(scratch.create());
    let root = scratch.library();
    let library = id(&root);
    assert_eq!(open(&store, true, &root), Err(NotOpened::NotRemembered));

    remember(&store, &root);
    let listed = Remembered::new(&store, false, nowhere()).list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].library_id, Some(library));
    assert_eq!(
        listed[0].label,
        format!("Capsule library: Holidays ({library}, remembered 2026-12-30)")
    );
    assert_eq!(open(&store, false, &root), Ok(library));

    let remembered = Remembered::new(&store, false, nowhere());
    assert_eq!(remembered.forget(library), Ok(1));
    assert_eq!(remembered.forget(library), Ok(0));
    assert!(store.state().items.is_empty());
    assert_eq!(open(&store, true, &root), Err(NotOpened::NotRemembered));
}

/// The key store never has the passphrase, and what is shown has nothing of the key.
#[test]
fn only_the_unlock_key_is_stored() {
    let (scratch, store) = (Scratch::new(), MockKeyStore::new());
    drop(scratch.create());
    remember(&store, &scratch.library());
    let state = store.state();
    let (_, label, secret) = state.items.values().next().unwrap();
    assert_eq!(secret, key(&scratch.library()).as_bytes());
    assert!(!label.contains(PASSPHRASE));
    assert!(!label.contains(&hex::encode(secret)));
}

#[test]
fn a_moved_library_opens_and_another_at_its_place_does_not() {
    let (scratch, store) = (Scratch::new(), MockKeyStore::new());
    drop(scratch.create());
    let (root, moved) = (scratch.library(), scratch.path("elsewhere"));
    let library = id(&root);
    remember(&store, &root);
    std::fs::rename(&root, &moved).unwrap();
    drop(scratch.create());

    assert_eq!(open(&store, false, &moved), Ok(library));
    assert_eq!(open(&store, false, &root), Err(NotOpened::NotRemembered));
}

/// An item that does not fit, one that is no key and one that does: the last opens the library, and
/// remembering it anew leaves one.
#[test]
fn every_item_of_a_library_is_tried_and_only_one_is_left() {
    let (scratch, store) = (Scratch::new(), MockKeyStore::new());
    drop(scratch.create());
    let root = scratch.library();
    let library = id(&root);
    store.add(library, &[7; 32]);
    assert_eq!(open(&store, false, &root), Err(NotOpened::DoesNotFit));
    store.add(library, b"no key");
    assert_eq!(open(&store, false, &root), Err(NotOpened::DoesNotFit));
    assert_eq!(store.state().items.len(), 2, "nothing is deleted by itself");
    store.add(library, key(&root).as_bytes());
    assert_eq!(open(&store, false, &root), Ok(library));

    let stranger = store.add(Uuid::now_v7(), &[1; 32]);
    store.state().adds_beside = true;
    remember(&store, &root);
    let mut state = store.state();
    assert!(state.items.remove(&stranger).is_some(), "not touched");
    let left: Vec<_> = state.items.values().collect();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].2, key(&root).as_bytes());
}

#[test]
fn a_locked_key_store_asks_once_and_only_where_it_may() {
    let (scratch, store) = (Scratch::new(), MockKeyStore::new());
    drop(scratch.create());
    let root = scratch.library();
    let library = id(&root);
    let locked = || Err(NotOpened::KeyStore(KeyStoreError::Locked));
    // Nobody is asked for a library that is not remembered.
    store.state().locked = true;
    assert_eq!(open(&store, true, &root), Err(NotOpened::NotRemembered));
    store.add(library, &[7; 32]);
    store.add(library, key(&root).as_bytes());

    assert_eq!(open(&store, false, &root), locked());
    assert_eq!(store.state().asked, 0);
    assert_eq!(open(&store, true, &root), locked());
    assert_eq!(store.state().asked, 1, "the person said no once");
    let refused = Remembered::new(&store, false, nowhere());
    assert_eq!(refused.forget(library), Err(KeyStoreError::Locked));
    let put = refused.remember(library, NAME, &key(&root), today());
    assert_eq!(put, Err(NotRemembered::Nothing(KeyStoreError::Locked)));
    assert_eq!(store.state().items.len(), 2);

    store.state().person_unlocks = true;
    assert_eq!(open(&store, true, &root), Ok(library));
    assert_eq!(store.state().asked, 2);
}

#[test]
fn a_key_store_that_does_not_work_says_why() {
    let (scratch, store) = (Scratch::new(), MockKeyStore::new());
    drop(scratch.create());
    let root = scratch.library();
    let library = id(&root);
    remember(&store, &root);
    for why in [
        KeyStoreError::Absent,
        KeyStoreError::Locked,
        KeyStoreError::NoCollection,
        KeyStoreError::TimedOut,
        KeyStoreError::Refused("for a reason".to_owned()),
    ] {
        store.state().down = Some(why.clone());
        assert_eq!(
            open(&store, true, &root),
            Err(NotOpened::KeyStore(why.clone()))
        );
        let remembered = Remembered::new(&store, true, nowhere());
        assert_eq!(remembered.forget(library), Err(why.clone()));
        assert_eq!(remembered.list(), Err(why.clone()));
        let put = remembered.remember(library, NAME, &key(&root), today());
        let told = match why {
            KeyStoreError::TimedOut => NotRemembered::Unsure(why),
            why => NotRemembered::Nothing(why),
        };
        assert_eq!(put, Err(told));
        store.state().down = None;
        assert_eq!(open(&store, false, &root), Ok(library), "it is untouched");
    }
}

#[test]
fn forgetting_fails_while_an_item_is_left() {
    let store = MockKeyStore::new();
    let library = Uuid::now_v7();
    let stuck = store.add(library, &[1; 32]);
    store.add(library, &[2; 32]);
    store.state().stuck = vec![stuck.clone()];
    let forgotten = Remembered::new(&store, true, nowhere()).forget(library);
    assert!(matches!(forgotten, Err(KeyStoreError::Refused(_))));
    let state = store.state();
    assert_eq!(state.items.keys().collect::<Vec<_>>(), [&stuck]);
}

/// Another passphrase would not help against a library that does not open for another reason.
#[test]
fn a_library_that_is_damaged_is_not_taken_for_a_wrong_key() {
    let store = MockKeyStore::new();
    let library = Uuid::now_v7();
    store.add(library, &[1; 32]);
    let mut tried = 0;
    let opened = Remembered::new(&store, true, nowhere()).key(library, |_| {
        tried += 1;
        Err(LifecycleError::Io("the disk is gone".to_owned()))
    });
    assert!(matches!(opened, Err(LifecycleError::Io(_))));
    assert_eq!(tried, 1);
}

#[test]
fn a_label_is_one_line() {
    let label = label("a\nb\u{1b}[31m", Uuid::nil(), today());
    assert!(!label.contains(char::is_control), "{label:?}");
}

/// The note says only which library, comes with remembering and goes with forgetting. Without it
/// nothing else changes.
#[test]
fn a_remembered_library_is_noted_by_its_id_until_it_is_forgotten() {
    let (scratch, store) = (Scratch::new(), MockKeyStore::new());
    drop(scratch.create());
    let root = scratch.library();
    let library = id(&root);
    let dir = scratch.path("notes");
    let notes = Notes::new(&dir);
    let remembered = Remembered::new(&store, false, &notes);
    assert!(!remembered.is_noted(library));

    store.state().down = Some(KeyStoreError::Absent);
    let keep = || remembered.remember(library, NAME, &key(&root), today());
    let absent = NotRemembered::Nothing(KeyStoreError::Absent);
    assert_eq!(keep(), Err(absent));
    assert!(!remembered.is_noted(library), "it was not remembered");
    store.state().down = None;
    keep().unwrap();
    assert!(remembered.is_noted(library));
    let files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].file_name().to_str(), Some(&*library.to_string()));
    assert_eq!(files[0].metadata().unwrap().len(), 0);

    store.state().down = Some(KeyStoreError::Locked);
    assert!(remembered.forget(library).is_err());
    assert!(remembered.is_noted(library), "it may still be remembered");
    store.state().down = None;
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(open(&store, false, &root), Ok(library), "a lost note");
    keep().unwrap();
    assert_eq!(remembered.forget(library), Ok(1));
    assert!(!remembered.is_noted(library));
}

/// The new key is stored and an old one cannot be deleted: that is not told as if nothing were there.
#[test]
fn a_key_that_may_be_stored_is_told_so_and_noted() {
    let (scratch, store) = (Scratch::new(), MockKeyStore::new());
    drop(scratch.create());
    let root = scratch.library();
    let library = id(&root);
    let stuck = store.add(library, &[7; 32]);
    store.state().stuck = vec![stuck];
    store.state().adds_beside = true;
    let notes = Notes::new(scratch.path("notes"));
    let remembered = Remembered::new(&store, false, &notes);
    let put = remembered.remember(library, NAME, &key(&root), today());
    assert!(matches!(put, Err(NotRemembered::Unsure(_))), "{put:?}");
    assert!(remembered.is_noted(library));
    assert_eq!(open(&store, false, &root), Ok(library));
}
