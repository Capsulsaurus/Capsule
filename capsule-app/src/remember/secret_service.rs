//! The freedesktop [Secret Service](https://specifications.freedesktop.org/secret-service-spec/latest/),
//! which GNOME Keyring and KWallet provide, over the session bus.

use std::collections::HashMap;
use std::future::Future;
use std::thread;
use std::time::Duration;

use secret_service::{Collection, EncryptionType, Error, SecretService as Service};
use tokio::time::timeout;
use uuid::Uuid;
use zbus::OwnedObjectPath;
use zeroize::Zeroizing;

use super::{CALL_LIMIT, Item, KeyStore, KeyStoreError, QUESTION_LIMIT, SCHEMA};

/// The attribute that names the schema of an item, as libsecret has it.
const SCHEMA_ATTRIBUTE: &str = "xdg:schema";

/// The attribute that names the library.
const LIBRARY_ATTRIBUTE: &str = "library";

/// The media type the secret is given. It is bytes.
const CONTENT_TYPE: &str = "application/octet-stream";

/// The key store of the session. Each call makes a connection of its own, with a key exchange of its
/// own, so nothing of it is held between two calls.
#[derive(Debug, Clone, Copy)]
pub(super) struct SecretService;

/// Run `call` against the service on a thread with its own runtime, because a client may call from
/// inside one, and end it after `limit`.
fn within<T, F>(limit: Duration, call: impl FnOnce() -> F + Send) -> Result<T, KeyStoreError>
where
    T: Send,
    F: Future<Output = Result<T, Error>>,
{
    let run = || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| KeyStoreError::Refused(error.to_string()))?;
        let ended = runtime.block_on(async { timeout(limit, call()).await });
        ended
            .map_err(|_| KeyStoreError::TimedOut)?
            .map_err(|error| told(&error))
    };
    thread::scope(|scope| scope.spawn(run).join())
        .unwrap_or_else(|_| Err(KeyStoreError::Refused("the call broke off".to_owned())))
}

async fn connect<'a>() -> Result<Service<'a>, Error> {
    Service::connect(EncryptionType::Dh).await
}

/// `error` as a client tells it.
fn told(error: &Error) -> KeyStoreError {
    let why = match error {
        Error::Unavailable => KeyStoreError::Absent,
        Error::Locked | Error::Prompt => KeyStoreError::Locked,
        Error::NoResult => KeyStoreError::NoCollection,
        Error::Zbus(error) => told_by_the_bus(error),
        Error::ZbusFdo(zbus::fdo::Error::ZBus(error)) => told_by_the_bus(error),
        Error::ZbusFdo(
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_),
        ) => KeyStoreError::Absent,
        other => KeyStoreError::Refused(other.to_string()),
    };
    tracing::debug!(%error, %why, "the key store");
    why
}

fn told_by_the_bus(error: &zbus::Error) -> KeyStoreError {
    match error {
        zbus::Error::MethodError(name, ..) => match name.as_str() {
            "org.freedesktop.Secret.Error.IsLocked" => KeyStoreError::Locked,
            "org.freedesktop.DBus.Error.ServiceUnknown"
            | "org.freedesktop.DBus.Error.NameHasNoOwner" => KeyStoreError::Absent,
            // One is installed and does not start.
            name if name.starts_with("org.freedesktop.DBus.Error.Spawn.") => KeyStoreError::Absent,
            _ => KeyStoreError::Refused(error.to_string()),
        },
        // No bus: no address, or nobody at the address.
        zbus::Error::Address(_) | zbus::Error::Connection(..) | zbus::Error::InputOutput(_) => {
            KeyStoreError::Absent
        }
        zbus::Error::FDO(error) => match **error {
            zbus::fdo::Error::ServiceUnknown(_) | zbus::fdo::Error::NameHasNoOwner(_) => {
                KeyStoreError::Absent
            }
            _ => KeyStoreError::Refused(error.to_string()),
        },
        _ => KeyStoreError::Refused(error.to_string()),
    }
}

/// The items of `library` in `collection`, or all of [`SCHEMA`].
async fn items_in(collection: &Collection<'_>, library: Option<Uuid>) -> Result<Vec<Item>, Error> {
    let id = library.map(|id| id.to_string());
    let mut wanted = HashMap::from([(SCHEMA_ATTRIBUTE, SCHEMA)]);
    if let Some(id) = &id {
        wanted.insert(LIBRARY_ATTRIBUTE, id);
    }
    let mut items = Vec::new();
    for found in collection.search_items(wanted).await? {
        let library_id = match library {
            Some(id) => Some(id),
            None => {
                let attributes = found.get_attributes().await?;
                attributes
                    .get(LIBRARY_ATTRIBUTE)
                    .and_then(|id| Uuid::parse_str(id).ok())
            }
        };
        items.push(Item {
            library_id,
            label: found.get_label().await?,
            place: found.item_path.as_str().to_owned(),
        });
    }
    Ok(items)
}

fn place_of(item: &Item) -> Result<OwnedObjectPath, Error> {
    OwnedObjectPath::try_from(item.place.as_str()).map_err(Error::Zbus)
}

impl KeyStore for SecretService {
    fn items(&self, library: Option<Uuid>) -> Result<Vec<Item>, KeyStoreError> {
        within(CALL_LIMIT, || async move {
            let service = connect().await?;
            let collection = service.get_default_collection().await?;
            items_in(&collection, library).await
        })
    }

    fn unlock(&self, item: Option<&Item>) -> Result<(), KeyStoreError> {
        within(QUESTION_LIMIT, || async {
            let service = connect().await?;
            service.get_default_collection().await?.unlock().await?;
            // KeePassXC asks for each item too.
            if let Some(item) = item {
                let found = service.get_item_by_path(place_of(item)?).await?;
                found.unlock().await?;
            }
            Ok(())
        })
    }

    fn secret(&self, item: &Item) -> Result<Zeroizing<Vec<u8>>, KeyStoreError> {
        within(CALL_LIMIT, || async {
            let service = connect().await?;
            let found = service.get_item_by_path(place_of(item)?).await?;
            found.ensure_unlocked().await?;
            found.get_secret().await.map(Zeroizing::new)
        })
    }

    fn put(&self, library: Uuid, label: &str, secret: &[u8]) -> Result<(), KeyStoreError> {
        within(QUESTION_LIMIT, || async {
            let service = connect().await?;
            let collection = service.get_default_collection().await?;
            collection.ensure_unlocked().await?;
            let id = library.to_string();
            let attributes = HashMap::from([(SCHEMA_ATTRIBUTE, SCHEMA), (LIBRARY_ATTRIBUTE, &id)]);
            collection
                .create_item(label, attributes, secret, true, CONTENT_TYPE)
                .await
                .map(drop)
        })
    }

    fn delete(&self, item: &Item) -> Result<(), KeyStoreError> {
        within(QUESTION_LIMIT, || async {
            let service = connect().await?;
            let found = service.get_item_by_path(place_of(item)?).await?;
            found.delete().await
        })
    }
}

#[cfg(test)]
mod tests;
