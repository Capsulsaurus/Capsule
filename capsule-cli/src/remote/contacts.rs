//! `capsule contact`: other accounts' identity keys, and comparing them by safety number (SSoT:
//! [Cryptography — Devices § Safety Numbers]).
//!
//! [Cryptography — Devices § Safety Numbers]: https://docs/design/cryptography/devices/#safety-numbers

use capsule_core::crypto::account_revocation::AccountRevocation;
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
        let certificate = client.account_revocation(user_id).await?;
        let judge = |workspace: &mut Workspace| match &certificate {
            Some(certificate) => believe(workspace, user_id, certificate),
            None => Ok(()),
        };
        judge(workspace)?;
        if let Some(number) = number {
            workspace.verify_contact(user_id, &identity, &directory, number)?;
            // The key it is judged by may be the one just confirmed.
            judge(workspace)?;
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

/// Take a certificate that ended `user_id`, when the key held here for that account signed it.
fn believe(
    workspace: &mut Workspace,
    user_id: Uuid,
    certificate: &AccountRevocation,
) -> Result<(), RemoteError> {
    match workspace.note_revocation(user_id, certificate) {
        Ok(_) => Ok(()),
        // Nothing is pinned here for the account, or another key is.
        Err(LifecycleError::NotFound(_) | LifecycleError::UntrustedAuthor { .. }) => {
            tracing::warn!("the server's revocation of this account is not believed");
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

/// End the signed-in account for good: contacts and servers take nothing new from it.
///
/// # Errors
///
/// [`RemoteError::Directory`] when the server refuses or cannot be reached. Nothing changed then,
/// and running it again is safe.
#[instrument(skip_all, fields(user_id = %workspace.user_id()))]
pub async fn end_account(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
) -> Result<(), RemoteError> {
    let session = resume_session(remote, store).await?;
    let client = DirectoryClient::new(session.clone(), &remote.auth_endpoint);
    let outcome = client.revoke_account(&workspace.revoke_own_account()).await;
    checkpoint(store, &session).await;
    Ok(outcome?)
}
