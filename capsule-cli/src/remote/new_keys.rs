//! `capsule auth rotate-keys`: replace the account's identity key and master key, for an owner whose
//! device somebody copied (SSoT: [Keys — Replacing the Account's Keys]).
//!
//! The run is a row of steps, each of which leaves the account usable and says on the server or on
//! disk that it was done:
//!
//! 1. the recovery backup holds the new keys;
//! 2. the account's directory is under the new identity key, and lists no other device;
//! 3. the library has the new keys;
//! 4. every album key escrow is sealed under the new master key;
//! 5. the recovery backup and the library no longer name the replaced identity key.
//!
//! A run that stops anywhere is finished by the next one, from whichever library of the account, or
//! by a recovery onto a new device up to step 3. Two runs at once cannot both pass step 1, because
//! the server takes one backup of each generation.
//!
//! [Keys — Replacing the Account's Keys]: https://docs/design/cryptography/keys/#replacing-the-accounts-keys

use capsule_core::crypto::escrow_write::RootEscrow;
use capsule_core::crypto::keys::HybridSigningKey;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::lifecycle::{EscrowChange, LifecycleError, RootKeys, SeenEscrow, Workspace};
use capsule_sdk::auth::Session;
use capsule_sdk::directory::{DirectoryClient, DirectoryError};
use capsule_sdk::recovery::RecoveryClient;
use serde::Serialize;
use tracing::instrument;
use zeroize::Zeroizing;

use super::{
    RemoteConfig, RemoteError, checkpoint, join_account_directory, name_recovery_key,
    open_recovery_key, recovery_kit, resume_session,
};
use crate::session::SessionStore;

/// What `capsule auth rotate-keys` did, in this run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct KeysReplaced {
    /// Whether the run finished one that had stopped.
    pub resumed: bool,
    /// How many other devices the account no longer has.
    pub devices_removed: usize,
    /// How many album key escrows were sealed again.
    pub albums_resealed: usize,
}

/// A step a [`KeyReplacement`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The recovery backup holds the new keys.
    Escrowed,
    /// The account's directory is under the new identity key.
    Published,
    /// The library has the new keys.
    Taken,
    /// The album key escrows are under the new master key.
    Resealed,
    /// Nothing is left to do.
    Finished,
}

/// Replace the account's identity key and master key, or finish doing so. `recovery_secret` stays
/// as it is.
///
/// # Errors
///
/// [`RemoteError::WrongRecoverySecret`], [`RemoteError::NoRecoveryKey`],
/// [`RemoteError::Recovery`] when the account has no recovery backup, the sign-in is too old or
/// another device stored one meanwhile, and [`RemoteError::Lifecycle`] for a wrong library
/// passphrase or a library the account went on without. The steps done stay done.
#[instrument(skip_all, fields(library_user = %workspace.user_id()))]
pub async fn auth_rotate_keys(
    remote: &RemoteConfig,
    store: &SessionStore,
    workspace: &mut Workspace,
    recovery_secret: &str,
    passphrase: &[u8],
    params: Argon2Params,
) -> Result<KeysReplaced, RemoteError> {
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let mut run = KeyReplacement::begin(
            remote,
            session.clone(),
            workspace,
            recovery_secret,
            passphrase,
            params,
        )
        .await?;
        while run.step(workspace).await? != Step::Finished {}
        Ok(run.done)
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}

/// One run, step by step.
pub struct KeyReplacement {
    recovery: RecoveryClient,
    directory: DirectoryClient,
    escrow: RootEscrow,
    secret: Zeroizing<Vec<u8>>,
    key: HybridSigningKey,
    passphrase: Zeroizing<Vec<u8>>,
    params: Argon2Params,
    /// New keys that the recovery backup holds and the library does not have.
    next: Option<RootKeys>,
    resealed: bool,
    done: KeysReplaced,
}

impl KeyReplacement {
    /// Read how far the account is. Nothing is changed, and everything a person can get wrong is
    /// refused here.
    ///
    /// # Errors
    ///
    /// Those of [`auth_rotate_keys`].
    pub async fn begin(
        remote: &RemoteConfig,
        session: Session,
        workspace: &Workspace,
        recovery_secret: &str,
        passphrase: &[u8],
        params: Argon2Params,
    ) -> Result<Self, RemoteError> {
        workspace.check_passphrase(passphrase)?;
        let recovery = RecoveryClient::new(session.clone(), &remote.sync_endpoint)?;
        recovery.ensure_fresh().await?;
        let escrow = recovery.fetch_escrow().await?.escrow().clone();
        // The new keys go on top of it, and an old one has what the account no longer uses.
        if workspace.compare_escrow(&SeenEscrow::of(&escrow))? == EscrowChange::RolledBack {
            return Err(LifecycleError::UntrustedEscrow(
                "the server went back to an older one than this device saw".to_owned(),
            )
            .into());
        }
        let (secret, key) = open_recovery_key(workspace, &escrow, recovery_secret)?
            .ok_or(RemoteError::NoRecoveryKey)?;
        let next = workspace.escrowed_root_keys(&escrow, &secret)?;
        let resumed = next.is_some() || workspace.key_replacement_unfinished();
        tracing::info!(
            resumed,
            "rotate-keys: the account's keys are to be replaced"
        );
        Ok(Self {
            recovery,
            directory: DirectoryClient::new(session, &remote.auth_endpoint),
            escrow,
            secret,
            key,
            passphrase: Zeroizing::new(passphrase.to_vec()),
            params,
            next,
            resealed: false,
            done: KeysReplaced {
                resumed,
                ..KeysReplaced::default()
            },
        })
    }

    /// Do the next step.
    ///
    /// # Errors
    ///
    /// Those of [`auth_rotate_keys`].
    pub async fn step(&mut self, workspace: &mut Workspace) -> Result<Step, RemoteError> {
        let step = if let Some(next) = self.next.clone() {
            self.put_in_force(workspace, next).await?
        } else if !workspace.key_replacement_unfinished() {
            self.escrow_new(workspace).await?
        } else if self.resealed {
            self.finish(workspace).await?
        } else {
            self.reseal_albums(workspace).await?
        };
        tracing::info!(?step, "rotate-keys: a step is done");
        Ok(step)
    }

    async fn escrow_new(&mut self, workspace: &mut Workspace) -> Result<Step, RemoteError> {
        // The server and every peer follow the change from the recovery key the directory names.
        join_account_directory(&self.directory, workspace).await?;
        name_recovery_key(&self.directory, workspace, &self.escrow, Some(&self.key)).await?;
        let next = workspace.new_root_keys();
        self.store(workspace, &next).await?;
        self.next = Some(next);
        Ok(Step::Escrowed)
    }

    async fn put_in_force(
        &mut self,
        workspace: &mut Workspace,
        next: RootKeys,
    ) -> Result<Step, RemoteError> {
        match self
            .directory
            .fetch(workspace.user_id(), &next.identity())
            .await
        {
            Ok(published) => {
                workspace.take_root_keys(&self.passphrase, next, &published)?;
                self.next = None;
                Ok(Step::Taken)
            }
            Err(DirectoryError::UntrustedSignature) => {
                self.done.devices_removed =
                    publish_rotated(&self.directory, workspace, &next, &self.key).await?;
                Ok(Step::Published)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn reseal_albums(&mut self, workspace: &mut Workspace) -> Result<Step, RemoteError> {
        // A library that stopped inside step 3 has the keys and not the directory.
        join_account_directory(&self.directory, workspace).await?;
        for held in self.recovery.list_album_keys().await? {
            let next = workspace.next_album_generation(&held.album_id, held.generation)?;
            if let Some(sealed) = workspace.reseal_album_escrow(held.album_id, &held.blob, next)? {
                self.recovery
                    .store_album_keys(held.album_id, &sealed)
                    .await?;
                self.done.albums_resealed += 1;
            }
        }
        self.resealed = true;
        Ok(Step::Resealed)
    }

    async fn finish(&mut self, workspace: &mut Workspace) -> Result<Step, RemoteError> {
        self.store(workspace, &workspace.finished_root_keys())
            .await?;
        workspace.finish_key_replacement()?;
        // The copy from before opens to the old keys.
        recovery_kit::refresh_albums(&self.recovery, workspace).await?;
        Ok(Step::Finished)
    }

    async fn store(&mut self, workspace: &Workspace, keys: &RootKeys) -> Result<(), RemoteError> {
        let escrow =
            workspace.escrow_root_keys(keys, &self.escrow, &self.secret, &self.key, self.params)?;
        self.recovery.store_escrow(&escrow).await?;
        workspace.remember_own_escrow(&escrow)?;
        workspace.keep_recovery_copy(&escrow, Vec::new())?;
        self.escrow = escrow;
        Ok(())
    }
}

/// Publish the directory that puts the identity key `workspace` already has in force, and adopt it.
/// Returns its version.
pub(super) async fn publish_own(
    directory: &DirectoryClient,
    workspace: &mut Workspace,
    recovery: &HybridSigningKey,
) -> Result<u64, RemoteError> {
    let keys = workspace.root_keys();
    publish_rotated(directory, workspace, &keys, recovery).await?;
    join_account_directory(directory, workspace).await
}

/// Publish the directory that puts the identity key of `keys` in the place of the one before.
/// Returns how many devices it revoked.
async fn publish_rotated(
    directory: &DirectoryClient,
    workspace: &Workspace,
    keys: &RootKeys,
    recovery: &HybridSigningKey,
) -> Result<usize, RemoteError> {
    let before = keys.replaces().ok_or(DirectoryError::UntrustedSignature)?;
    let published = directory.fetch(workspace.user_id(), before).await?;
    let rotated = workspace.rotated_directory(&published, keys, recovery)?;
    directory.publish(&rotated, &keys.identity()).await?;
    let own = workspace.device_id();
    let removed = published
        .core
        .devices
        .iter()
        .filter(|device| device.device_id != own && device.revoked_at.is_none())
        .count();
    tracing::info!(
        directory_version = rotated.core.directory_version,
        removed,
        "rotate-keys: the directory is under the new identity key"
    );
    Ok(removed)
}
