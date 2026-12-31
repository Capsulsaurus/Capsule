//! A library that a computer remembers
//! ([Keys — A Library Remembered on a Computer](https://docs/design/cryptography/keys/#a-library-remembered-on-a-computer)).
//!
//! What is remembered is the library's [`UnlockKey`], in the key store of the system, which is reached
//! through a [`KeyStore`]. An item of it is found by the library's id
//! ([`Workspace::library_id`](capsule_library::lifecycle::Workspace::library_id)) and by nothing else.
//! Nothing here writes a file, and neither a key nor anything made of it is logged.

use std::time::Duration;

use capsule_core::crypto::CryptoError;
use capsule_core::crypto::pwkdf::UnlockKey;
use capsule_library::lifecycle::LifecycleError;
use jiff::civil::Date;
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;
use zeroize::Zeroizing;

#[cfg(target_os = "linux")]
mod secret_service;
#[cfg(any(test, feature = "test-support"))]
pub mod testing;

/// The schema every item of Capsule has, which tells it from those of other programs. Never change
/// it: an item under another one is not found again.
pub const SCHEMA: &str = "com.justin13888.capsule.UnlockKey";

/// How long a call that asks nobody may take.
pub const CALL_LIMIT: Duration = Duration::from_secs(10);

/// How long a call may take while the key store asks the person.
pub const QUESTION_LIMIT: Duration = Duration::from_mins(2);

/// What a library costs that is remembered. Said wherever it is offered.
pub const COST: &str = "Any program you run on this computer, and anyone who can sign in as you, \
                        could then open this library.";

/// Why the key store did not do what it was asked.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum KeyStoreError {
    /// Nothing answers for a key store in this session.
    #[error("no key store answers in this session")]
    Absent,
    /// It is locked, and nobody was asked or the person did not unlock it.
    #[error("the key store is locked")]
    Locked,
    /// It has no collection that new items go to.
    #[error("the key store has no default collection")]
    NoCollection,
    /// It did not answer in time.
    #[error("the key store did not answer in time")]
    TimedOut,
    /// It refused, for this reason.
    #[error("the key store refused: {0}")]
    Refused(String),
}

/// One item of the key store: a library that is remembered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Item {
    /// The library's id. `None` for an item of this schema whose id does not read.
    pub library_id: Option<Uuid>,
    /// What the key store shows for it. Anybody could have written it.
    pub label: String,
    /// Where the key store has it.
    #[serde(skip)]
    pub place: String,
}

/// The key store of the system, its default collection, and in it the items of [`SCHEMA`].
///
/// A call waits at most [`CALL_LIMIT`], or [`QUESTION_LIMIT`] where the key store can ask the person:
/// that is [`unlock`](Self::unlock), and [`put`](Self::put) and [`delete`](Self::delete), which some
/// have confirmed. Never make a call on a thread that draws.
pub trait KeyStore: Send + Sync {
    /// The items of `library`, or all. It asks nobody, and finds the items of a locked key store too
    /// where that store shows them.
    ///
    /// # Errors
    ///
    /// [`KeyStoreError`].
    fn items(&self, library: Option<Uuid>) -> Result<Vec<Item>, KeyStoreError>;

    /// Let the key store ask the person to unlock it, and `item` in it where that is locked by itself.
    ///
    /// # Errors
    ///
    /// [`KeyStoreError::Locked`] when the person did not.
    fn unlock(&self, item: Option<&Item>) -> Result<(), KeyStoreError>;

    /// The secret of `item`.
    ///
    /// # Errors
    ///
    /// [`KeyStoreError::Locked`] when it has to be unlocked first.
    fn secret(&self, item: &Item) -> Result<Zeroizing<Vec<u8>>, KeyStoreError>;

    /// Add an item for `library`, in place of one that is there.
    ///
    /// # Errors
    ///
    /// As [`secret`](Self::secret).
    fn put(&self, library: Uuid, label: &str, secret: &[u8]) -> Result<(), KeyStoreError>;

    /// Delete `item`.
    ///
    /// # Errors
    ///
    /// As [`secret`](Self::secret).
    fn delete(&self, item: &Item) -> Result<(), KeyStoreError>;
}

/// The key store of this system, or `None` where Capsule knows none.
#[must_use]
pub fn system() -> Option<Box<dyn KeyStore>> {
    #[cfg(target_os = "linux")]
    return Some(Box::new(secret_service::SecretService));
    #[cfg(not(target_os = "linux"))]
    None
}

/// Why a library was not opened with a key the key store has.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NotOpened {
    /// It has none for this library.
    #[error("this library is not remembered on this computer")]
    NotRemembered,
    /// What it has does not open the library, whose passphrase or keys changed since.
    #[error("what this computer remembers does not open this library any more")]
    DoesNotFit,
    /// It could not be asked.
    #[error(transparent)]
    KeyStore(#[from] KeyStoreError),
}

/// The items a computer has of libraries.
#[derive(Clone, Copy)]
pub struct Remembered<'a> {
    store: &'a dyn KeyStore,
    /// Whether the key store may ask the person to unlock it.
    asks: bool,
}

impl<'a> Remembered<'a> {
    /// Those in `store`, which may ask the person to unlock it only with `asks`.
    #[must_use]
    pub fn new(store: &'a dyn KeyStore, asks: bool) -> Self {
        Self { store, asks }
    }

    /// Open `library` through `open`, with each key the store has for it until one fits.
    ///
    /// # Errors
    ///
    /// What `open` refused for another reason than a key that does not fit: the passphrase would not
    /// open the library either.
    #[tracing::instrument(skip_all, fields(library = %library))]
    pub fn open<T>(
        &self,
        library: Uuid,
        mut open: impl FnMut(&UnlockKey) -> Result<T, LifecycleError>,
    ) -> Result<Result<T, NotOpened>, LifecycleError> {
        let not_opened = |why: NotOpened| {
            tracing::info!(reason = %why, "the library is not opened from the key store");
            Ok(Err(why))
        };
        let items = match self.store.items(Some(library)) {
            Ok(items) if items.is_empty() => return not_opened(NotOpened::NotRemembered),
            Ok(items) => items,
            Err(why) => return not_opened(why.into()),
        };
        let mut unread = None;
        for item in &items {
            let secret = match self.unlocked(Some(item), |store| store.secret(item)) {
                Ok(secret) => secret,
                // One question is enough.
                Err(why @ (KeyStoreError::Locked | KeyStoreError::Absent)) => {
                    return not_opened(why.into());
                }
                Err(why) => {
                    tracing::warn!(%why, "an item of the key store does not read");
                    unread = Some(why);
                    continue;
                }
            };
            let Some(key) = UnlockKey::from_slice(&secret) else {
                tracing::warn!("an item of the key store is not a key");
                continue;
            };
            match open(&key) {
                Ok(opened) => {
                    tracing::info!("the library is opened from the key store");
                    return Ok(Ok(opened));
                }
                Err(LifecycleError::Crypto(CryptoError::Auth(_))) => {
                    tracing::warn!("an item of the key store does not open the library");
                }
                Err(error) => return Err(error),
            }
        }
        not_opened(unread.map_or(NotOpened::DoesNotFit, NotOpened::KeyStore))
    }

    /// Remember `library` by `key`, which must have opened it, in place of every item it has. `name` and
    /// `today` are for the person who reads the label.
    ///
    /// # Errors
    ///
    /// [`KeyStoreError`]. The new item can then be there beside an old one that could not be deleted.
    #[tracing::instrument(skip_all, fields(library = %library))]
    pub fn remember(
        &self,
        library: Uuid,
        name: &str,
        key: &UnlockKey,
        today: Date,
    ) -> Result<(), KeyStoreError> {
        let label = label(name, library, today);
        self.unlocked(None, |store| store.put(library, &label, key.as_bytes()))?;
        // A store may add in place of one item of several, or of none. Only one is left, and none goes
        // before the new one is seen to be there.
        let mut items = self.store.items(Some(library))?;
        let is_kept = |item: &Item| {
            let secret = self.store.secret(item);
            secret.is_ok_and(|secret| secret.as_slice() == key.as_bytes())
        };
        let Some(kept) = items.iter().position(is_kept) else {
            return Err(KeyStoreError::Refused("it did not keep the key".to_owned()));
        };
        items.swap_remove(kept);
        for item in &items {
            self.store.delete(item)?;
        }
        tracing::info!("the library is remembered");
        Ok(())
    }

    /// Delete every item of `library`, and say how many there were.
    ///
    /// # Errors
    ///
    /// [`KeyStoreError`] when one is still there. The others are deleted.
    #[tracing::instrument(skip_all, fields(library = %library))]
    pub fn forget(&self, library: Uuid) -> Result<usize, KeyStoreError> {
        let items = self.store.items(Some(library))?;
        let mut failed = None;
        for item in &items {
            if let Err(why) = self.unlocked(Some(item), |store| store.delete(item)) {
                tracing::warn!(%why, "an item of the key store is not deleted");
                if why == KeyStoreError::Locked {
                    return Err(why);
                }
                failed = Some(why);
            }
        }
        if let Some(why) = failed {
            return Err(why);
        }
        if !self.store.items(Some(library))?.is_empty() {
            return Err(KeyStoreError::Refused("it kept the key".to_owned()));
        }
        tracing::info!(items = items.len(), "the library is forgotten");
        Ok(items.len())
    }

    /// Every library this computer remembers, by label.
    ///
    /// # Errors
    ///
    /// [`KeyStoreError`].
    pub fn list(&self) -> Result<Vec<Item>, KeyStoreError> {
        let mut items = self.store.items(None)?;
        items.sort_by(|a, b| (&a.label, a.library_id).cmp(&(&b.label, b.library_id)));
        Ok(items)
    }

    /// `call` the store, and once more after the person unlocked it.
    fn unlocked<T>(
        &self,
        item: Option<&Item>,
        call: impl Fn(&dyn KeyStore) -> Result<T, KeyStoreError>,
    ) -> Result<T, KeyStoreError> {
        match call(self.store) {
            Err(KeyStoreError::Locked) if self.asks => {
                tracing::info!("the key store asks to be unlocked");
                self.store.unlock(item)?;
                call(self.store)
            }
            done => done,
        }
    }
}

/// What the system's password app shows for `library`.
fn label(name: &str, library: Uuid, today: Date) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    format!("Capsule library: {name} ({library}, remembered {today})")
}

#[cfg(test)]
mod tests;
