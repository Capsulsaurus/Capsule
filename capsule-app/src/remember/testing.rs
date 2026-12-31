//! A key store in memory, for tests.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use uuid::Uuid;
use zeroize::Zeroizing;

use super::{Item, KeyStore, KeyStoreError};

/// What a [`MockKeyStore`] has and how it behaves.
#[derive(Debug, Default)]
pub struct State {
    /// Its items by place: the library, the label and the secret.
    pub items: BTreeMap<String, (Uuid, String, Vec<u8>)>,
    /// Whether it has to be unlocked before a secret is read, added or deleted.
    pub locked: bool,
    /// Whether the person unlocks it when they are asked.
    pub person_unlocks: bool,
    /// How often the person was asked.
    pub asked: usize,
    /// What every call fails with.
    pub down: Option<KeyStoreError>,
    /// The places of the items it does not delete.
    pub stuck: Vec<String>,
    /// Whether it adds an item beside one that is there, and not in its place.
    pub adds_beside: bool,
    /// How many calls it got.
    pub calls: usize,
    added: usize,
}

/// A key store in memory.
#[derive(Debug, Default)]
pub struct MockKeyStore(Mutex<State>);

impl MockKeyStore {
    /// One that is unlocked and has nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Its state, to look at or to change.
    ///
    /// # Panics
    ///
    /// When a test panicked while it had it.
    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().expect("no test panicked with it")
    }

    /// Give it an item with `secret` for `library`.
    pub fn add(&self, library: Uuid, secret: &[u8]) -> String {
        let mut state = self.state();
        state.added += 1;
        let place = format!("/{}", state.added);
        let item = (library, "a label".to_owned(), secret.to_vec());
        state.items.insert(place.clone(), item);
        place
    }

    fn call(&self) -> Result<MutexGuard<'_, State>, KeyStoreError> {
        let mut state = self.state();
        state.calls += 1;
        match state.down.clone() {
            Some(why) => Err(why),
            None => Ok(state),
        }
    }

    fn unlocked_call(&self) -> Result<MutexGuard<'_, State>, KeyStoreError> {
        let state = self.call()?;
        if state.locked {
            return Err(KeyStoreError::Locked);
        }
        Ok(state)
    }
}

fn gone() -> KeyStoreError {
    KeyStoreError::Refused("no such item".to_owned())
}

impl KeyStore for MockKeyStore {
    fn items(&self, library: Option<Uuid>) -> Result<Vec<Item>, KeyStoreError> {
        let state = self.call()?;
        let all = state.items.iter().map(|(place, (id, label, _))| Item {
            library_id: Some(*id),
            label: label.clone(),
            place: place.clone(),
        });
        Ok(all
            .filter(|item| library.is_none() || item.library_id == library)
            .collect())
    }

    fn unlock(&self, _: Option<&Item>) -> Result<(), KeyStoreError> {
        let mut state = self.call()?;
        state.asked += 1;
        if !state.person_unlocks {
            return Err(KeyStoreError::Locked);
        }
        state.locked = false;
        Ok(())
    }

    fn secret(&self, item: &Item) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
        let state = self.unlocked_call()?;
        let (_, _, secret) = state.items.get(&item.place).ok_or_else(gone)?;
        Ok(Zeroizing::new(secret.clone()))
    }

    fn put(&self, library: Uuid, label: &str, secret: &[u8]) -> Result<(), KeyStoreError> {
        let mut state = self.unlocked_call()?;
        if !state.adds_beside {
            let first = state.items.iter().find(|(_, item)| item.0 == library);
            if let Some(place) = first.map(|(place, _)| place.clone()) {
                state.items.remove(&place);
            }
        }
        state.added += 1;
        let place = format!("/{}", state.added);
        let item = (library, label.to_owned(), secret.to_vec());
        state.items.insert(place, item);
        Ok(())
    }

    fn delete(&self, item: &Item) -> Result<(), KeyStoreError> {
        let mut state = self.unlocked_call()?;
        if state.stuck.contains(&item.place) {
            return Err(KeyStoreError::Refused("not this one".to_owned()));
        }
        state.items.remove(&item.place).map(drop).ok_or_else(gone)
    }
}

/// One that a test keeps while the code under test has it too.
impl KeyStore for Arc<MockKeyStore> {
    fn items(&self, library: Option<Uuid>) -> Result<Vec<Item>, KeyStoreError> {
        self.as_ref().items(library)
    }

    fn unlock(&self, item: Option<&Item>) -> Result<(), KeyStoreError> {
        self.as_ref().unlock(item)
    }

    fn secret(&self, item: &Item) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
        self.as_ref().secret(item)
    }

    fn put(&self, library: Uuid, label: &str, secret: &[u8]) -> Result<(), KeyStoreError> {
        self.as_ref().put(library, label, secret)
    }

    fn delete(&self, item: &Item) -> Result<(), KeyStoreError> {
        self.as_ref().delete(item)
    }
}
