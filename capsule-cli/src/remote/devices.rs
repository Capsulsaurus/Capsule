//! `capsule device add` and `capsule device join`: the two sides of admitting a device to an
//! account (SSoT: [Device Enrollment — Cross-Device Add]).
//!
//! The device that has the account issues a code, the new one redeems it, and the two talk through a
//! relay that neither trusts. What makes it sound is the safety code both derive from what they
//! received, which the user compares: before that nothing is signed, and after it the relay can
//! only stop the ceremony. Nothing is signed before the user confirmed on both.
//!
//! The device that has the account publishes the new directory before it sends the keys. A ceremony
//! that stops between the two leaves an entry for a device that never got a library and whose own
//! keys are gone, which opens nothing and which `capsule device remove` revokes.
//!
//! [Device Enrollment — Cross-Device Add]: https://docs/design/device-enrollment/#cross-device-add

use std::path::Path;

use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::enrollment::{
    EnrolleeKeys, EnrollmentPayload, InitiatorKeys, enrollment_safety_code,
};
use capsule_library::lifecycle::{NewDevice, Workspace};
use capsule_sdk::auth::Session;
use capsule_sdk::directory::DirectoryClient;
use capsule_sdk::enrollment::{EnrollmentChannel, EnrollmentClient};
use capsule_sdk::recovery::RecoveryClient;
use serde::Serialize;
use tracing::instrument;
use uuid::Uuid;

use super::{
    RemoteConfig, RemoteError, account_id, checkpoint, discard_new_library, join_account_directory,
    resume_session,
};
use crate::session::SessionStore;

/// What `capsule device add` shows before the other device answers.
///
/// `Debug` is hand-written so the code never reaches a log line.
#[derive(Clone, Serialize)]
pub struct JoinCode {
    /// The code to paste on the other device.
    pub code: String,
    /// The eight digits to type instead.
    pub digits: String,
}

impl std::fmt::Debug for JoinCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinCode")
            .field("code", &"<redacted>")
            .field("digits", &"<redacted>")
            .finish()
    }
}

/// What both devices show for the user to compare.
#[derive(Debug, Clone, Serialize)]
pub struct Comparison {
    /// The safety code.
    pub safety_code: String,
    /// The device at the other end.
    pub other_device: Uuid,
}

/// What `capsule device add` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DeviceAdded {
    /// The new device, which the account's directory lists.
    pub device_id: Uuid,
    /// Whether the new device said that it has its library. When it did not, it may have none.
    pub joined: bool,
}

/// Admit another device to the account of `workspace`. `show` is given the code to join with, and
/// `confirm` asks the user whether both devices show the same one.
///
/// # Errors
///
/// [`RemoteError::CodeNotConfirmed`] and [`RemoteError::BrokenCeremony`], after which nothing is
/// signed; [`RemoteError::Enrollment`] for a sign-in that is too old, or a device that does not
/// answer; [`RemoteError::Lifecycle`] and [`RemoteError::Directory`] when the directory cannot be
/// extended or published.
#[instrument(skip_all, fields(user_id = %workspace.user_id()))]
pub async fn device_add(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    show: impl FnOnce(&JoinCode),
    confirm: impl FnOnce(&Comparison) -> bool,
) -> Result<DeviceAdded, RemoteError> {
    if workspace.key_replacement_unfinished() {
        return Err(capsule_library::lifecycle::LifecycleError::KeysUnfinished.into());
    }
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let relay = EnrollmentClient::new(session.clone(), &remote.sync_endpoint)?;
        let issued = relay.issue().await?;
        let mut channel = issued.channel;
        show(&JoinCode {
            code: issued.code,
            digits: issued.text_fallback,
        });
        let directory = DirectoryClient::new(session.clone(), &remote.auth_endpoint);
        let added = admit(&mut channel, &directory, workspace, confirm).await;
        channel.close().await;
        added
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}

async fn admit(
    channel: &mut EnrollmentChannel,
    directory: &DirectoryClient,
    workspace: &mut Workspace,
    confirm: impl FnOnce(&Comparison) -> bool,
) -> Result<DeviceAdded, RemoteError> {
    let EnrollmentPayload::Commitment(commitment) = channel.receive().await? else {
        return Err(broken("it did not commit to its keys first"));
    };
    let own = workspace.enrollment_initiator_keys();
    channel
        .send(&EnrollmentPayload::InitiatorKeys(own.clone()))
        .await?;
    let EnrollmentPayload::EnrolleeKeys(new) = channel.receive().await? else {
        return Err(broken("it did not reveal its keys"));
    };
    if !new.matches_commitment(&commitment) {
        return Err(broken("its keys are not the ones it committed to"));
    }
    ask(&own, &new, new.device_id, confirm)?;
    if channel.receive().await? != EnrollmentPayload::Confirmed {
        return Err(broken("its user did not confirm the code"));
    }

    // The account's newest directory first: the entry goes on top of every other device's.
    join_account_directory(directory, workspace).await?;
    let identity = workspace.user_ik_public();
    let sealed = workspace.seal_account_keys(&own, &new)?;
    let entry = new
        .clone()
        .into_device_entry(jiff::Timestamp::now().to_string());
    let next = workspace.directory_with_device(workspace.device_directory(), entry)?;
    directory.publish(&next, &identity).await?;
    workspace.extend_account_directory(&next)?;
    tracing::info!(device_id = %new.device_id, "device add: the directory lists the new device");

    let delivered = async {
        channel.send(&EnrollmentPayload::Directory(next)).await?;
        channel.send(&EnrollmentPayload::Keys(sealed)).await?;
        channel.receive().await
    }
    .await;
    let joined = matches!(delivered, Ok(EnrollmentPayload::Done));
    if !joined {
        tracing::warn!(
            ?delivered,
            "device add: the new device did not say it has its library"
        );
    }
    Ok(DeviceAdded {
        device_id: new.device_id,
        joined,
    })
}

/// Create a library at `library` for this device as a new one of the signed-in account, which
/// another device admits. `code` is what that device shows, and `confirm` asks the user whether
/// both show the same safety code.
///
/// # Errors
///
/// [`RemoteError::OtherAccount`], [`RemoteError::CodeNotConfirmed`] and
/// [`RemoteError::BrokenCeremony`], after which nothing is written; [`RemoteError::Enrollment`] for
/// a refused code or a device that does not answer; [`RemoteError::Lifecycle`] for keys or a
/// directory that are not the account's. A library that was created and could not be completed is
/// removed again.
#[instrument(skip_all, fields(library = %library.display()))]
pub async fn device_join(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: &Path,
    passphrase: &[u8],
    params: Argon2Params,
    code: &str,
    confirm: impl FnOnce(&Comparison) -> bool,
) -> Result<Workspace, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = join(
        remote,
        session.clone(),
        (library, passphrase, params),
        code,
        confirm,
    )
    .await;
    checkpoint(store, &session).await;
    outcome
}

async fn join(
    remote: &RemoteConfig,
    session: Session,
    (library, passphrase, params): (&Path, &[u8], Argon2Params),
    code: &str,
    confirm: impl FnOnce(&Comparison) -> bool,
) -> Result<Workspace, RemoteError> {
    let user_id = account_id(&remote.sync_endpoint, session.clone()).await?;
    let relay = EnrollmentClient::new(session.clone(), &remote.sync_endpoint)?;
    let mut channel = relay.redeem(code).await?;
    let joined = take_part(
        remote,
        session,
        &mut channel,
        user_id,
        (library, passphrase, params),
        confirm,
    )
    .await;
    match &joined {
        // The other device only waits for this to close the channel.
        Ok(_) => {
            if let Err(error) = channel.send(&EnrollmentPayload::Done).await {
                tracing::debug!(%error, "device join: the other device was not told");
            }
        }
        Err(_) => channel.close().await,
    }
    joined
}

async fn take_part(
    remote: &RemoteConfig,
    session: Session,
    channel: &mut EnrollmentChannel,
    user_id: Uuid,
    (library, passphrase, params): (&Path, &[u8], Argon2Params),
    confirm: impl FnOnce(&Comparison) -> bool,
) -> Result<Workspace, RemoteError> {
    let device = NewDevice::generate();
    let commitment = device.advertised().commitment();
    channel
        .send(&EnrollmentPayload::Commitment(commitment))
        .await?;
    let EnrollmentPayload::InitiatorKeys(other) = channel.receive().await? else {
        return Err(broken("it did not send its keys"));
    };
    if other.user_id != user_id {
        tracing::warn!(other = %other.user_id, %user_id, "device join: another account's device");
        return Err(RemoteError::OtherAccount);
    }
    channel
        .send(&EnrollmentPayload::EnrolleeKeys(
            device.advertised().clone(),
        ))
        .await?;
    ask(&other, device.advertised(), other.device_id, confirm)?;
    channel.send(&EnrollmentPayload::Confirmed).await?;

    let EnrollmentPayload::Directory(directory) = channel.receive().await? else {
        return Err(broken("it did not send the account's directory"));
    };
    let EnrollmentPayload::Keys(keys) = channel.receive().await? else {
        return Err(broken("it did not send the account's keys"));
    };
    let existed = library.exists();
    let mut workspace =
        device.create_library(library, passphrase, params, &other, &directory, &keys)?;
    match complete(remote, session, &mut workspace).await {
        Ok(()) => Ok(workspace),
        Err(error) => {
            tracing::warn!(%error, "device join: the new library is removed again");
            drop(workspace);
            discard_new_library(library, existed);
            Err(error)
        }
    }
}

/// A device of the account, as its published directory lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedDevice {
    /// Its id.
    pub device_id: Uuid,
    /// Whether it is the one asking.
    pub this_device: bool,
    /// When it was added, by the clock of the device that added it, RFC 3339.
    pub added_at: String,
    /// When it was removed, or `null`.
    pub removed_at: Option<String>,
}

/// The account's devices, removed ones included, in the order they were added.
///
/// # Errors
///
/// [`RemoteError::Directory`] when the directory cannot be fetched, and [`RemoteError::Lifecycle`]
/// when it is older than one this library has seen.
#[instrument(skip_all, fields(user_id = %workspace.user_id()))]
pub async fn device_list(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &Workspace,
) -> Result<Vec<ListedDevice>, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let directory = DirectoryClient::new(session.clone(), &remote.auth_endpoint);
        let published = directory
            .fetch(workspace.user_id(), &workspace.user_ik_public())
            .await?;
        workspace.note_published_directory(&published)?;
        let own = workspace.device_id();
        Ok(published
            .core
            .devices
            .into_iter()
            .map(|device| ListedDevice {
                device_id: device.device_id,
                this_device: device.device_id == own,
                added_at: device.added_at,
                removed_at: device.revoked_at,
            })
            .collect())
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}

/// What `capsule device remove` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DeviceRemoved {
    /// The device.
    pub device_id: Uuid,
    /// Whether this run removed it. `false` when it was removed before.
    pub removed: bool,
    /// Whether the albums get new keys with the next push. They do not while the account has
    /// another device besides this one.
    pub new_album_keys: bool,
}

/// Remove the device `device_id` from the account: the server and every reader refuse what it signs
/// from then on. The albums are made due for new keys first, so a run that stops leaves nothing
/// undone that the next one would skip.
///
/// This does not cut off somebody who has the device's keys: it holds the account's own, with which
/// it can open the backup of every album and add itself again. [`super::new_keys`] is for that.
///
/// # Errors
///
/// [`RemoteError::Lifecycle`] for this very device or one the account never had, and
/// [`RemoteError::Directory`] when the directory cannot be fetched or published.
#[instrument(skip_all, fields(user_id = %workspace.user_id(), %device_id))]
pub async fn device_remove(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    device_id: Uuid,
) -> Result<DeviceRemoved, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let directory = DirectoryClient::new(session.clone(), &remote.auth_endpoint);
        join_account_directory(&directory, workspace).await?;
        let published = workspace.device_directory().clone();
        let next = workspace.directory_without_device(&published, &device_id)?;
        if let Some(next) = &next {
            workspace.make_albums_due()?;
            directory.publish(next, &workspace.user_ik_public()).await?;
            workspace.extend_account_directory(next)?;
        }
        Ok(DeviceRemoved {
            device_id,
            removed: next.is_some(),
            new_album_keys: !workspace.has_another_device(),
        })
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}

/// Give a new device's library the account's albums and newest directory.
async fn complete(
    remote: &RemoteConfig,
    session: Session,
    workspace: &mut Workspace,
) -> Result<(), RemoteError> {
    let recovery = RecoveryClient::new(session.clone(), &remote.sync_endpoint)?;
    let albums: Vec<_> = recovery
        .list_album_keys()
        .await?
        .into_iter()
        .map(|escrowed| (escrowed.album_id, escrowed.blob))
        .collect();
    let adopted = workspace.adopt_album_key_escrows(&albums)?;
    let directory = DirectoryClient::new(session, &remote.auth_endpoint);
    let version = join_account_directory(&directory, workspace).await?;
    tracing::info!(
        albums = adopted.adopted,
        directory_version = version,
        "device join: the library has the account's albums"
    );
    Ok(())
}

/// Have the user compare the code of the two bundles.
fn ask(
    initiator: &InitiatorKeys,
    enrollee: &EnrolleeKeys,
    other_device: Uuid,
    confirm: impl FnOnce(&Comparison) -> bool,
) -> Result<(), RemoteError> {
    let comparison = Comparison {
        safety_code: enrollment_safety_code(initiator, enrollee),
        other_device,
    };
    if confirm(&comparison) {
        return Ok(());
    }
    tracing::warn!("device enrollment: the safety code was not confirmed; nothing is signed");
    Err(RemoteError::CodeNotConfirmed)
}

fn broken(what: &'static str) -> RemoteError {
    tracing::warn!(
        what,
        "device enrollment: the other device broke the ceremony"
    );
    RemoteError::BrokenCeremony(what)
}
