//! `capsule contact`: other accounts' identity keys, and comparing them by safety number (SSoT:
//! [Cryptography — Devices § Safety Numbers]).
//!
//! [Cryptography — Devices § Safety Numbers]: https://docs/design/cryptography/devices/#safety-numbers

use capsule_library::lifecycle::{ContactStanding, LifecycleError, Workspace};
use capsule_sdk::directory::DirectoryClient;
use serde::Serialize;
use tracing::instrument;
use uuid::Uuid;

use super::{RemoteConfig, RemoteError, checkpoint, resume_session};
use crate::session::SessionStore;

/// What this library knows of another account's identity key, and the number to compare it by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Contact {
    /// The account.
    pub user_id: Uuid,
    /// The safety number of the key the server gives now. The other person sees the same one.
    pub safety_number: String,
    /// How sure this library is of that key.
    pub standing: ContactStanding,
}

/// Look `user_id` up, and with `number`, the safety number the other person reads out, confirm the
/// key.
///
/// # Errors
///
/// [`RemoteError::Directory`] when the server serves no directory of that account, which it does
/// only to accounts that share an album with it, and [`RemoteError::Lifecycle`] when the number is
/// another one or the directory is older than one seen.
#[instrument(skip(remote, store, workspace, number))]
pub async fn contact(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    user_id: Uuid,
    number: Option<&str>,
) -> Result<Contact, RemoteError> {
    if user_id == workspace.user_id() {
        return Err(LifecycleError::NotFound("another account of that id".to_owned()).into());
    }
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let client = DirectoryClient::new(session.clone(), &remote.auth_endpoint);
        let (identity, directory) = client.fetch_author(user_id).await?;
        if let Some(number) = number {
            workspace.verify_contact(user_id, &identity, &directory, number)?;
        }
        Ok(Contact {
            user_id,
            safety_number: workspace.safety_number(user_id, &identity),
            standing: workspace.contact_standing(&user_id, &identity)?,
        })
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}
