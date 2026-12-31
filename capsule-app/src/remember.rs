//! A library that a computer remembers
//! ([Keys — A Library Remembered on a Computer](https://docs/design/cryptography/keys/#a-library-remembered-on-a-computer)).
//!
//! What is remembered is the library's [`UnlockKey`], in the key store of the system, which is reached
//! through a [`KeyStore`]. An item of it is found by the library's id
//! ([`Workspace::library_id`](capsule_library::lifecycle::Workspace::library_id)) and by nothing else.
//! No key is written to a file, and neither a key nor anything made of it is logged. [`Notes`] keeps
//! the ids alone.

use std::path::PathBuf;
use std::time::Duration;
use std::{fs, io};

use capsule_core::crypto::pwkdf::UnlockKey;
use capsule_library::lifecycle::LifecycleError;
use directories::ProjectDirs;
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

/// Why a library is not remembered, or perhaps is.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum NotRemembered {
    /// Nothing was stored.
    #[error(transparent)]
    Nothing(KeyStoreError),
    /// The key may be stored, and an older one beside it. [`Remembered::forget`] ends that.
    #[error(transparent)]
    Unsure(KeyStoreError),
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

/// Which libraries this user let the computer remember: an empty file for each, named by its id. When
/// the key store does not answer, this alone tells whom that concerns. A note that is lost or stale
/// costs or adds that one notice and nothing else, so no failure to keep it is one of the caller.
#[derive(Debug, Clone)]
pub struct Notes(Option<PathBuf>);

impl Notes {
    /// Those in the folder `dir`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self(Some(dir.into()))
    }

    /// Those of this user, whichever client asks. Empty on a system that has no place for them.
    #[must_use]
    pub fn of_this_user() -> Self {
        let dirs = ProjectDirs::from("com", "Capsule", "Capsule CLI");
        Self(dirs.map(|dirs| dirs.data_dir().join("remembered")))
    }

    fn path(&self, library: Uuid) -> Option<PathBuf> {
        Some(self.0.as_ref()?.join(library.to_string()))
    }

    fn has(&self, library: Uuid) -> bool {
        self.path(library).is_some_and(|path| path.exists())
    }

    fn add(&self, library: Uuid) {
        let Some((dir, path)) = self.0.as_ref().zip(self.path(library)) else {
            return;
        };
        if let Err(error) = fs::create_dir_all(dir).and_then(|()| fs::write(path, [])) {
            tracing::warn!(%error, "that the library is remembered is not noted");
        }
    }

    fn remove(&self, library: Uuid) {
        let removed = self.path(library).map(fs::remove_file);
        if let Some(Err(error)) = removed
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "the note of a remembered library is not removed");
        }
    }
}

/// The items a computer has of libraries.
#[derive(Clone, Copy)]
pub struct Remembered<'a> {
    store: &'a dyn KeyStore,
    /// Whether the key store may ask the person to unlock it.
    asks: bool,
    notes: &'a Notes,
}

impl<'a> Remembered<'a> {
    /// Those in `store`, which may ask the person to unlock it only with `asks`, and the `notes` about
    /// them.
    #[must_use]
    pub fn new(store: &'a dyn KeyStore, asks: bool, notes: &'a Notes) -> Self {
        Self { store, asks, notes }
    }

    /// Whether `library` was remembered here, as far as the notes tell. It asks no key store.
    #[must_use]
    pub fn is_noted(&self, library: Uuid) -> bool {
        self.notes.has(library)
    }

    /// The first key the store has for `library` that `fits` it.
    ///
    /// # Errors
    ///
    /// What `fits` failed with: whether a key fits cannot be told, so none is tried further.
    #[tracing::instrument(skip_all, fields(library = %library))]
    pub fn key(
        &self,
        library: Uuid,
        mut fits: impl FnMut(&UnlockKey) -> Result<bool, LifecycleError>,
    ) -> Result<Result<UnlockKey, NotOpened>, LifecycleError> {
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
            if fits(&key)? {
                tracing::info!("the key store has the library's key");
                return Ok(Ok(key));
            }
            tracing::warn!("an item of the key store does not open the library");
        }
        not_opened(unread.map_or(NotOpened::DoesNotFit, NotOpened::KeyStore))
    }

    /// Whether the store answers for `library` at all.
    ///
    /// # Errors
    ///
    /// Why it does not.
    pub fn can_be_asked(&self, library: Uuid) -> Result<(), KeyStoreError> {
        self.store.items(Some(library)).map(drop)
    }

    /// Remember `library` by `key`, which must have opened it, in place of every item it has. `name` and
    /// `today` are for the person who reads the label.
    ///
    /// # Errors
    ///
    /// [`NotRemembered`]. It is noted as remembered when it may be.
    #[tracing::instrument(skip_all, fields(library = %library))]
    pub fn remember(
        &self,
        library: Uuid,
        name: &str,
        key: &UnlockKey,
        today: Date,
    ) -> Result<(), NotRemembered> {
        let label = label(name, library, today);
        let put = self.unlocked(None, |store| store.put(library, &label, key.as_bytes()));
        put.map_err(|why| match why {
            // The person can still say yes to a question that nobody waits for any more.
            KeyStoreError::TimedOut => {
                self.notes.add(library);
                NotRemembered::Unsure(why)
            }
            why => NotRemembered::Nothing(why),
        })?;
        self.notes.add(library);
        self.leave_only(library, key).map_err(|why| {
            tracing::warn!(%why, "the key is stored, and it is not known that it is the only one");
            NotRemembered::Unsure(why)
        })?;
        tracing::info!("the library is remembered");
        Ok(())
    }

    /// See that the item of `library` with `key` is there, and delete the others.
    fn leave_only(&self, library: Uuid, key: &UnlockKey) -> Result<(), KeyStoreError> {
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
        self.notes.remove(library);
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
