//! A library that this computer remembers, as the app meets it
//! ([Keys — A Library Remembered on a Computer](https://docs/design/cryptography/keys/#a-library-remembered-on-a-computer)).
//!
//! What is stored and how is in [`capsule_app::remember`], which the CLI shares. Every call to a key
//! store here can take [`QUESTION_LIMIT`](capsule_app::remember::QUESTION_LIMIT), because the key
//! store may ask the person first: never make one on the thread that draws.

use std::path::Path;
use std::sync::Arc;

use capsule_app::remember::{
    self, KeyStore, KeyStoreError, NotOpened, NotRemembered, Notes, Remembered,
};
use capsule_core::crypto::pwkdf::UnlockKey;
use capsule_library::lifecycle::Workspace;
use jiff::ZonedDateTime;
use uuid::Uuid;

use crate::library::{Refusal, name_of};

/// The key store of a computer, and the notes of which libraries are in it.
#[derive(Clone)]
pub struct Keys {
    store: Arc<dyn KeyStore>,
    notes: Notes,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Keys(..)")
    }
}

/// What the page that asks for a passphrase offers beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offer {
    /// To remember the library.
    Remember,
    /// To replace what is remembered, which does not open it.
    Replace,
}

/// What is to be said when the passphrase is asked for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Question {
    /// Why a library that is remembered did not open by itself. Nothing for one that never was.
    pub why: Option<NotOpened>,
    /// Nothing where no key store can be used.
    pub offer: Option<Offer>,
}

/// What this computer has for a library.
#[derive(Debug)]
pub enum Found {
    /// What opens it.
    Key(UnlockKey),
    /// Nothing that does, so its passphrase is needed.
    Nothing(Question),
    /// The library cannot be read, and no passphrase changes that.
    Unreadable(Refusal),
}

impl Keys {
    /// Those in `store`, with `notes`.
    #[must_use]
    pub fn new(store: Arc<dyn KeyStore>, notes: Notes) -> Self {
        Self { store, notes }
    }

    /// Those of this user, or `None` on a system whose key store Capsule does not know.
    #[must_use]
    pub fn of_this_user() -> Option<Self> {
        let store = remember::system()?;
        Some(Self::new(Arc::from(store), Notes::of_this_user()))
    }

    fn remembered(&self) -> Remembered<'_> {
        // The app has a screen of the person's own, so the key store may ask there.
        Remembered::new(&*self.store, true, &self.notes)
    }

    /// What there is for the library at `path`.
    #[must_use]
    pub fn find(&self, path: &Path) -> Found {
        let library = match Workspace::library_id(path) {
            Ok(Some(library)) => library,
            // It went away meanwhile, which opening it says.
            Ok(None) => return Found::Nothing(Question::default()),
            Err(error) => return Found::Unreadable(error.into()),
        };
        let remembered = self.remembered();
        let found = match remembered.key(library, |key| Workspace::key_fits(path, key)) {
            Ok(found) => found,
            Err(error) => return Found::Unreadable(error.into()),
        };
        Found::Nothing(match found {
            Ok(key) => return Found::Key(key),
            Err(NotOpened::NotRemembered) => Question {
                why: None,
                offer: Some(Offer::Remember),
            },
            Err(why @ NotOpened::DoesNotFit) => Question {
                why: Some(why),
                offer: Some(Offer::Replace),
            },
            // Of no concern to who never had this library remembered.
            Err(why @ NotOpened::KeyStore(_)) => Question {
                why: remembered.is_noted(library).then_some(why),
                offer: None,
            },
        })
    }

    /// Whether `library` was remembered here, as far as the notes tell. It asks no key store.
    #[must_use]
    pub fn is_noted(&self, library: Uuid) -> bool {
        self.remembered().is_noted(library)
    }

    /// Remember `library`, which `passphrase` has opened at `path`.
    ///
    /// # Errors
    ///
    /// [`NotRemembered`].
    pub fn keep(&self, library: Uuid, path: &Path, passphrase: &str) -> Result<(), NotRemembered> {
        let key = Workspace::unlock_key(path, passphrase.as_bytes()).map_err(|error| {
            tracing::error!(%error, "no key can be made for a library that is open");
            NotRemembered::Nothing(KeyStoreError::Refused(error.to_string()))
        })?;
        let today = ZonedDateTime::now().date();
        self.remembered()
            .remember(library, &name_of(path), &key, today)
    }

    /// Forget `library`.
    ///
    /// # Errors
    ///
    /// [`KeyStoreError`] when it may still be remembered.
    pub fn forget(&self, library: Uuid) -> Result<(), KeyStoreError> {
        self.remembered().forget(library).map(drop)
    }
}

#[cfg(test)]
mod tests;
