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

fn id(root: &Path) -> Uuid {
    Workspace::library_id(root).unwrap().unwrap()
}

fn key(root: &Path) -> UnlockKey {
    Workspace::unlock_key(root, PASSPHRASE.as_bytes()).unwrap()
}

/// Open the library at `root` from `store`, and say who it is.
fn open(store: &MockKeyStore, asks: bool, root: &Path) -> Result<Uuid, NotOpened> {
    let found = Remembered::new(store, asks)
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
    Remembered::new(store, false)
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
    let listed = Remembered::new(&store, false).list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].library_id, Some(library));
    assert_eq!(
        listed[0].label,
        format!("Capsule library: Holidays ({library}, remembered 2026-12-30)")
    );
    assert_eq!(open(&store, false, &root), Ok(library));

    let remembered = Remembered::new(&store, false);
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
    let refused = Remembered::new(&store, false);
    assert_eq!(refused.forget(library), Err(KeyStoreError::Locked));
    let put = refused.remember(library, NAME, &key(&root), today());
    assert_eq!(put, Err(KeyStoreError::Locked));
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
        let remembered = Remembered::new(&store, true);
        assert_eq!(remembered.forget(library), Err(why.clone()));
        assert_eq!(remembered.list(), Err(why.clone()));
        let put = remembered.remember(library, NAME, &key(&root), today());
        assert_eq!(put, Err(why));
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
    let forgotten = Remembered::new(&store, true).forget(library);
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
    let opened = Remembered::new(&store, true).key(library, |_| {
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
