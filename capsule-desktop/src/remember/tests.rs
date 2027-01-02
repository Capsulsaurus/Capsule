use std::path::PathBuf;

use capsule_app::remember::testing::MockKeyStore;
use tempfile::TempDir;

use super::*;
use crate::library::{Step, enter};

const PASSPHRASE: &str = "correct horse";

struct Computer {
    store: Arc<MockKeyStore>,
    keys: Keys,
    scratch: TempDir,
}

impl Computer {
    fn new() -> Self {
        let scratch = TempDir::new().unwrap();
        let store = Arc::new(MockKeyStore::new());
        let notes = Notes::new(scratch.path().join("notes"));
        let keys = Keys::new(Arc::clone(&store) as Arc<dyn KeyStore>, notes);
        Self {
            store,
            keys,
            scratch,
        }
    }

    fn library(&self) -> (PathBuf, Uuid) {
        let path = self.scratch.path().join("Photos");
        let opened = enter(&path, Step::Create, PASSPHRASE).unwrap();
        (path, opened.id)
    }

    fn asks(&self, path: &Path) -> Question {
        match self.keys.find(path) {
            Found::Nothing(question) => question,
            found => panic!("{found:?}"),
        }
    }
}

#[test]
fn a_library_that_is_remembered_opens_without_its_passphrase_until_it_is_forgotten() {
    let computer = Computer::new();
    let (path, id) = computer.library();
    let offered = Question {
        why: None,
        offer: Some(Offer::Remember),
    };
    assert_eq!(computer.asks(&path), offered);
    assert!(!computer.keys.is_noted(id));

    computer.keys.keep(id, &path, PASSPHRASE).unwrap();
    assert!(computer.keys.is_noted(id));
    let Found::Key(key) = computer.keys.find(&path) else {
        panic!("it is remembered");
    };
    let opened = enter(&path, Step::Unlock, &key).unwrap();
    assert_eq!(opened.id, id);
    drop(opened);

    computer.keys.forget(id).unwrap();
    assert!(!computer.keys.is_noted(id));
    assert_eq!(computer.asks(&path), offered);
}

#[test]
fn a_key_that_does_not_fit_is_told_and_can_be_replaced() {
    let computer = Computer::new();
    let (path, id) = computer.library();
    computer.store.add(id, &[7; 32]);
    let told = Question {
        why: Some(NotOpened::DoesNotFit),
        offer: Some(Offer::Replace),
    };
    assert_eq!(computer.asks(&path), told);
    assert_eq!(computer.store.state().items.len(), 1, "it is left there");

    computer.keys.keep(id, &path, PASSPHRASE).unwrap();
    assert!(matches!(computer.keys.find(&path), Found::Key(_)));
    assert_eq!(computer.store.state().items.len(), 1);
}

#[test]
fn a_key_store_that_does_not_answer_is_told_only_of_a_remembered_library() {
    let computer = Computer::new();
    let (path, id) = computer.library();
    computer.store.state().down = Some(KeyStoreError::Absent);
    assert_eq!(computer.asks(&path), Question::default());

    computer.store.state().down = None;
    computer.keys.keep(id, &path, PASSPHRASE).unwrap();
    computer.store.state().down = Some(KeyStoreError::Absent);
    let told = Question {
        why: Some(NotOpened::KeyStore(KeyStoreError::Absent)),
        offer: None,
    };
    assert_eq!(computer.asks(&path), told);
    assert_eq!(computer.keys.forget(id), Err(KeyStoreError::Absent));
    assert!(computer.keys.is_noted(id), "it is still remembered");
}

#[test]
fn a_locked_key_store_asks_the_person() {
    let computer = Computer::new();
    let (path, id) = computer.library();
    computer.keys.keep(id, &path, PASSPHRASE).unwrap();
    computer.store.state().locked = true;
    let told = NotOpened::KeyStore(KeyStoreError::Locked);
    assert_eq!(computer.asks(&path).why, Some(told));

    computer.store.state().person_unlocks = true;
    assert!(matches!(computer.keys.find(&path), Found::Key(_)));
    assert_eq!(computer.store.state().asked, 2);
}

#[test]
fn a_library_that_cannot_be_read_says_so_and_asks_for_no_passphrase() {
    let computer = Computer::new();
    let (path, _) = computer.library();
    std::fs::write(path.join(".library/account.cbor"), b"no account").unwrap();
    let found = computer.keys.find(&path);
    assert!(
        matches!(found, Found::Unreadable(Refusal::Other(_))),
        "{found:?}"
    );
    assert_eq!(computer.store.state().calls, 0);
}

#[test]
fn a_folder_without_an_account_asks_no_key_store() {
    let computer = Computer::new();
    assert_eq!(computer.asks(computer.scratch.path()), Question::default());
    assert_eq!(computer.store.state().calls, 0);
}
