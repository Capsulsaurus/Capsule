//! The offline copies of the account's recovery backup, and checking its secret (SSoT: [Backup —
//! Recovery Kit] and [§ Recovery Verification Cadence]).
//!
//! [Backup — Recovery Kit]: https://docs/design/backup-recovery/#recovery-kit
//! [§ Recovery Verification Cadence]: https://docs/design/backup-recovery/#recovery-verification-cadence

use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::backup::VerifyOutcome;
use capsule_core::backup::kit::{KitAlbum, KitContents, RecoveryKit};
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::MasterKey;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::notify::RecoveryFacts;
use capsule_library::library::tmp_path;
use capsule_library::lifecycle::{LifecycleError, SeenEscrow, Workspace};
use capsule_sdk::directory::DirectoryClient;
use capsule_sdk::recovery::{
    EscrowStanding, EscrowedAlbumKeys, RearmTrigger, RecoveryCadence, RecoveryClient,
    VerificationState,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tracing::instrument;

use super::{
    RemoteConfig, RemoteError, account_id, checkpoint, discard_new_library,
    ensure_identity_anchors_account, join_account_directory, open_escrow,
    recovery_secret_candidates, resume_session, settle_account_id,
};
use crate::session::SessionStore;

/// The file under `.library/` that remembers the checks of the recovery secret.
const CHECK_FILE: &str = "recovery-check.json";

/// What this device remembers of the checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Checks {
    /// The hash of the backup the schedule is for. Another backup starts it again.
    digest: String,
    cadence: RecoveryCadence,
    /// The hash of the kit written last.
    kit: Option<String>,
    /// The last backup the account's keys do not vouch for.
    #[serde(default)]
    refused: Option<Refused>,
}

/// A backup that is not fetched again while the account's directory is the one it was judged by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Refused {
    digest: String,
    directory_version: u64,
}

impl Refused {
    fn of(library: &Workspace, seen: &SeenEscrow) -> Self {
        Self {
            digest: seen.digest.clone(),
            directory_version: library.device_directory().core.directory_version,
        }
    }
}

impl Checks {
    fn new(seen: &SeenEscrow, now: Timestamp) -> Self {
        Self {
            digest: seen.digest.clone(),
            cadence: RecoveryCadence::armed_at_setup(now),
            kit: None,
            refused: None,
        }
    }
}

/// Whether the person should check their recovery secret now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretCheck {
    /// Not yet.
    Scheduled,
    /// Yes.
    Due,
    /// It failed several times: they need a new one.
    Failing,
}

/// How the last recovery kit written here compares with the account's backup now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KitStanding {
    /// None was written from this library.
    None,
    /// It holds everything.
    Current,
    /// The recovery secret changed since, or an album or its keys did.
    Outdated,
}

/// The checks as `capsule auth recovery` and `capsule sync` report them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    /// Whether the person should check the secret now.
    pub secret: SecretCheck,
    /// When the next check is due, RFC 3339.
    pub next_due: String,
    /// How the kit stands.
    pub kit: KitStanding,
}

impl CheckReport {
    /// What the person should be told. Empty when no check is due. An outdated kit is not here: a
    /// kit ages with every new epoch, and a warning at each sync would be ignored.
    pub(super) fn warnings(&self) -> Vec<String> {
        match self.secret {
            SecretCheck::Scheduled => Vec::new(),
            SecretCheck::Due => vec![
                "It is time to check that you still have your recovery secret: run 'capsule auth \
                 recovery --check'."
                    .to_owned(),
            ],
            SecretCheck::Failing => vec![
                "Your recovery secret failed several checks. Store a new one with 'capsule auth \
                 escrow --replace'."
                    .to_owned(),
            ],
        }
    }
}

fn check_path(library: &Workspace) -> PathBuf {
    library.root().join(".library").join(CHECK_FILE)
}

fn load(library: &Workspace) -> Result<Option<Checks>, RemoteError> {
    match fs::read(check_path(library)) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(checks) => Ok(Some(checks)),
            Err(error) => {
                // Only a schedule is lost, and starting it again asks sooner rather than later.
                tracing::warn!(%error, "the record of the recovery checks does not read; started again");
                Ok(None)
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(LifecycleError::Io(error.to_string()).into()),
    }
}

fn save(library: &Workspace, checks: &Checks) -> Result<(), RemoteError> {
    let bytes =
        serde_json::to_vec_pretty(checks).map_err(|error| LifecycleError::Io(error.to_string()))?;
    let path = check_path(library);
    let staged = tmp_path(&path);
    fs::write(&staged, bytes)
        .and_then(|()| fs::rename(&staged, &path))
        .map_err(|error| LifecycleError::Io(error.to_string()).into())
}

/// The schedule for the backup `seen`, started when there is none or it is another backup's.
fn scheduled(
    library: &Workspace,
    seen: &SeenEscrow,
    now: Timestamp,
) -> Result<Checks, RemoteError> {
    let mut checks = load(library)?.unwrap_or_else(|| Checks::new(seen, now));
    if checks.digest != seen.digest {
        checks.digest.clone_from(&seen.digest);
        checks.cadence.rearm(now, RearmTrigger::SecretRotated);
    }
    Ok(checks)
}

/// The schedule of the checks as an alert is decided from it. `None` when no sync has seen a
/// recovery backup of this account.
pub(crate) fn facts(
    library: &Workspace,
    now: Timestamp,
) -> Result<Option<RecoveryFacts>, RemoteError> {
    Ok(load(library)?.map(|checks| checks.cadence.notify_facts(now)))
}

fn report(checks: &Checks, copy: Option<&RecoveryKit>, now: Timestamp) -> CheckReport {
    CheckReport {
        secret: match checks.cadence.state(now) {
            VerificationState::Verified { .. } | VerificationState::Snoozed { .. } => {
                SecretCheck::Scheduled
            }
            VerificationState::Due | VerificationState::Badge => SecretCheck::Due,
            VerificationState::RewrapDue => SecretCheck::Failing,
        },
        next_due: checks.cadence.next_due().to_string(),
        kit: match (&checks.kit, copy) {
            (None, _) => KitStanding::None,
            (Some(written), Some(copy)) if *written == kit_digest(copy) => KitStanding::Current,
            (Some(_), _) => KitStanding::Outdated,
        },
    }
}

fn kit_digest(kit: &RecoveryKit) -> String {
    hash_bytes(&kit.to_bytes()).to_hex()
}

/// Whether this device fetched the backup `seen` before and does not trust it.
pub(super) fn is_refused(library: &Workspace, seen: &SeenEscrow) -> Result<bool, RemoteError> {
    let refused = load(library)?.and_then(|checks| checks.refused);
    Ok(refused == Some(Refused::of(library, seen)))
}

/// Do not fetch the backup `seen` again.
pub(super) fn refuse(library: &Workspace, seen: &SeenEscrow) -> Result<(), RemoteError> {
    let mut checks = load(library)?.unwrap_or_else(|| Checks::new(seen, Timestamp::now()));
    checks.refused = Some(Refused::of(library, seen));
    save(library, &checks)
}

/// Bring the copy level with the backup in force and say how the checks stand. A `dry_run` writes
/// nothing. A backup that is unsigned, or under another key than the account's directory names,
/// cannot be kept, so it is not fetched.
pub(super) async fn watch(
    recovery: &RecoveryClient,
    library: &Workspace,
    standing: &EscrowStanding,
    dry_run: bool,
) -> Result<CheckReport, RemoteError> {
    let seen = &standing.current.seen;
    let now = Timestamp::now();
    let checks = scheduled(library, seen, now)?;
    if !dry_run {
        save(library, &checks)?;
        let level = || {
            library
                .recovery_copy()
                .map(|copy| copy.is_some_and(|copy| SeenEscrow::of(&copy.root) == *seen))
        };
        let named = library.device_directory().core.recovery.as_ref();
        let keepable = standing.recovery.is_some()
            && named.map(|named| &named.anchor) == standing.recovery.as_ref();
        if keepable && checks.refused != Some(Refused::of(library, seen)) && !level()? {
            refresh(recovery, library).await?;
            if !level()? {
                refuse(library, seen)?;
            }
        }
    }
    Ok(report(&checks, library.recovery_copy()?.as_ref(), now))
}

/// Fetch every escrow of the account and keep them.
async fn refresh(recovery: &RecoveryClient, library: &Workspace) -> Result<(), RemoteError> {
    let root = recovery.fetch_escrow().await?;
    let albums = recovery.list_album_keys().await?;
    library.keep_recovery_copy(root.escrow(), albums.into_iter().map(kit_album).collect())?;
    Ok(())
}

/// Bring the albums of the copy level after a push stored some. A library with no copy yet gets one
/// at its next sync.
pub(super) async fn refresh_albums(
    recovery: &RecoveryClient,
    library: &Workspace,
) -> Result<(), RemoteError> {
    if library.recovery_copy()?.is_none() {
        return Ok(());
    }
    keep_albums(library, recovery.list_album_keys().await?)
}

/// Bring the albums of the copy, if there is one, level with those the server `listed`.
pub(super) fn keep_albums(
    library: &Workspace,
    listed: Vec<EscrowedAlbumKeys>,
) -> Result<(), RemoteError> {
    if let Some(copy) = library.recovery_copy()? {
        library.keep_recovery_copy(&copy.root, listed.into_iter().map(kit_album).collect())?;
    }
    Ok(())
}

fn kit_album(escrowed: EscrowedAlbumKeys) -> KitAlbum {
    KitAlbum {
        album_id: escrowed.album_id,
        generation: escrowed.generation,
        sealed: escrowed.blob,
    }
}

/// A recovery kit written to a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KitWritten {
    /// The generation of the backup in it.
    pub generation: u64,
    /// How many albums' keys it holds.
    pub albums: usize,
    /// Whether the server was asked first. `false` when it could not be reached, and the kit is of
    /// what this library knew.
    pub up_to_date: bool,
    /// The part to print.
    pub printed: String,
}

/// Write the account's recovery kit to `out`, which must not exist.
///
/// # Errors
///
/// [`RemoteError::Lifecycle`] when `out` cannot be written, and [`RemoteError::NoRecoveryCopy`]
/// when there is no backup: none is set up, or the server cannot be asked and this library has no
/// copy.
#[instrument(skip_all, fields(out = %out.display()))]
pub async fn write_kit(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: &Workspace,
    out: &Path,
) -> Result<KitWritten, RemoteError> {
    let up_to_date = match asked(remote, store, library).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "the recovery kit is made from this library's own copy");
            false
        }
    };
    let copy = library
        .recovery_copy()?
        .ok_or(RemoteError::NoRecoveryCopy)?;
    let io = |error: std::io::Error| LifecycleError::Io(format!("{}: {error}", out.display()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(out).map_err(io)?;
    std::io::Write::write_all(&mut file, &copy.to_bytes()).map_err(io)?;
    file.sync_all().map_err(io)?;

    let mut checks = scheduled(library, &SeenEscrow::of(&copy.root), Timestamp::now())?;
    checks.kit = Some(kit_digest(&copy));
    save(library, &checks)?;
    tracing::info!(
        albums = copy.albums.len(),
        up_to_date,
        "recovery kit written"
    );
    Ok(KitWritten {
        generation: copy.root.generation(),
        albums: copy.albums.len(),
        up_to_date,
        printed: copy.printed(),
    })
}

async fn asked(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: &Workspace,
) -> Result<(), RemoteError> {
    let session = resume_session(remote, store).await?;
    let recovery = RecoveryClient::new(session.clone(), &remote.sync_endpoint)?;
    let outcome = refresh(&recovery, library).await;
    checkpoint(store, &session).await;
    outcome
}

/// `capsule auth recovery --check`: whether `typed` opens the account's backup, tried on this
/// device. A copy that may be out of date is refreshed before a failure counts.
///
/// # Errors
///
/// [`RemoteError::WrongRecoverySecret`] when it does not, which is counted towards
/// [`SecretCheck::Failing`]; [`RemoteError::NoRecoveryCopy`] with nothing to check against; and
/// what refreshing the copy fails with, which counts nothing.
#[instrument(skip_all)]
pub async fn check(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: &Workspace,
    typed: &str,
) -> Result<CheckReport, RemoteError> {
    let mut opened = opens(library, typed)?;
    if opened != Some(true) {
        asked(remote, store, library).await?;
        opened = opens(library, typed)?;
    }
    let (Some(opened), Some(copy)) = (opened, library.recovery_copy()?) else {
        return Err(RemoteError::NoRecoveryCopy);
    };
    let now = Timestamp::now();
    let mut checks = scheduled(library, &SeenEscrow::of(&copy.root), now)?;
    if opened {
        checks.cadence.record_success(now);
    } else {
        // Each run of the command is a session of its own.
        let session = u64::try_from(now.as_second()).unwrap_or_default();
        checks.cadence.record_failure(now, session);
    }
    save(library, &checks)?;
    if opened {
        Ok(report(&checks, Some(&copy), now))
    } else {
        Err(RemoteError::WrongRecoverySecret)
    }
}

/// The recovery secret `typed` stands for, proven to be the one in force, and whether the server
/// was asked which one that is.
///
/// A server that is gone or does not answer is when a backup matters most, so then the copy this
/// library keeps decides.
///
/// # Errors
///
/// [`RemoteError::NoRecoveryCopy`] and [`RemoteError::WrongRecoverySecret`].
#[instrument(skip_all)]
pub async fn secret_in_force(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: &mut Workspace,
    typed: &str,
) -> Result<(zeroize::Zeroizing<Vec<u8>>, bool), RemoteError> {
    let asked = match super::auth_recovery(remote, store, Some(library)).await {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(%error, "the server was not asked for the recovery backup in force");
            false
        }
    };
    for candidate in recovery_secret_candidates(typed) {
        let candidate = zeroize::Zeroizing::new(candidate);
        match library.check_recovery_secret(&candidate)? {
            None => return Err(RemoteError::NoRecoveryCopy),
            Some(VerifyOutcome::Verified) => return Ok((candidate, asked)),
            Some(VerifyOutcome::NotVerified | VerifyOutcome::CostRefused) => {}
        }
    }
    Err(RemoteError::WrongRecoverySecret)
}

fn opens(library: &Workspace, typed: &str) -> Result<Option<bool>, RemoteError> {
    let mut opened = None;
    for candidate in recovery_secret_candidates(typed) {
        match library.check_recovery_secret(&zeroize::Zeroizing::new(candidate))? {
            None => return Ok(None),
            Some(VerifyOutcome::Verified) => return Ok(Some(true)),
            Some(VerifyOutcome::NotVerified | VerifyOutcome::CostRefused) => opened = Some(false),
        }
    }
    Ok(opened)
}

/// What `capsule auth recovery --restore` stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Restored {
    /// Whether the server had lost the backup, or gone back to an older one, and took it again.
    pub backup: bool,
    /// The seconds until the backup is in force, when it waits. The server went back to one under
    /// another recovery secret, and that one opens the account there until then.
    pub backup_effective_in: Option<u64>,
    /// How many albums' keys it had lost and took again.
    pub albums: usize,
}

/// Store what the server lost again, from this library's copy.
///
/// A server that lost the whole account has a new one by now. That takes the id this library signs
/// under and its directory first, as a setup does, because the server knows the backup's recovery
/// key from there.
///
/// # Errors
///
/// [`RemoteError::NoRecoveryCopy`] without one, and [`RemoteError::Recovery`] when the server
/// refuses: the backup needs a password presented in the last few minutes.
#[instrument(skip_all)]
pub async fn restore(
    remote: &RemoteConfig,
    store: &SessionStore,
    library: &mut Workspace,
) -> Result<Restored, RemoteError> {
    let copy = library
        .recovery_copy()?
        .ok_or(RemoteError::NoRecoveryCopy)?;
    let session = resume_session(remote, store).await?;
    let outcome = async {
        let recovery = RecoveryClient::new(session.clone(), &remote.sync_endpoint)?;
        // Gone, or an older one, as a server restored from its own backup has. One under another key
        // is somebody's newer setup, unless the directory names ours: then it is from before the
        // secret was replaced, and the server says whether our copy may follow it.
        let ours = copy.root.write.as_ref().map(|write| &write.recovery);
        let named = library.device_directory().core.recovery.as_ref();
        let is_named = ours.is_some() && named.map(|named| &named.anchor) == ours;
        let standing = recovery.standing().await?;
        // Our copy may wait there from an earlier run. Storing it again would start the wait again.
        let mut waits = standing
            .as_ref()
            .and_then(|held| held.pending.as_ref())
            .filter(|(pending, _)| pending.seen == SeenEscrow::of(&copy.root))
            .map(|(_, seconds)| *seconds);
        let lost = waits.is_none()
            && standing.is_none_or(|held| {
                held.current.seen.generation < copy.root.generation()
                    && (held.recovery.is_none() || is_named || held.recovery.as_ref() == ours)
            });
        if lost {
            let user_id = account_id(&remote.sync_endpoint, session.clone()).await?;
            let directory = DirectoryClient::new(session.clone(), &remote.auth_endpoint);
            ensure_identity_anchors_account(&directory, user_id, library).await?;
            recovery.ensure_fresh().await?;
            settle_account_id(remote, &session, user_id, library).await?;
            join_account_directory(&directory, library).await?;
            waits = recovery.store_escrow(&copy.root).await?.effective_in;
            if waits.is_none() {
                library.remember_own_escrow(&copy.root)?;
            }
        }
        let held = recovery.list_album_keys().await?;
        let held: Vec<_> = held.into_iter().map(kit_album).collect();
        let restored = library.restored_album_escrows(&held)?;
        let albums = restored.len();
        for (album_id, escrow) in restored {
            recovery.store_album_keys(album_id, &escrow).await?;
        }
        if albums > 0 {
            refresh_albums(&recovery, library).await?;
        }
        tracing::info!(
            backup = lost,
            backup_waits = ?waits,
            albums,
            "recovery: what the server lost is stored again"
        );
        Ok(Restored {
            backup: lost,
            backup_effective_in: waits,
            albums,
        })
    }
    .await;
    checkpoint(store, &session).await;
    outcome
}

/// Recover the account into a new library from a kit, with no server.
///
/// The new device is in no published directory yet: `capsule push`, once signed in to a server that
/// has the account, puts it there. From the printed part no album comes back until then.
///
/// # Errors
///
/// [`RemoteError::Kit`] when the file is no kit, [`RemoteError::WrongRecoverySecret`], and
/// [`RemoteError::Lifecycle`] when the library cannot be created. Nothing is left behind.
#[instrument(skip_all, fields(library = %library.display()))]
pub fn recover_from_kit(
    kit: &[u8],
    library: &Path,
    recovery_secret: &str,
    passphrase: &[u8],
    params: Argon2Params,
) -> Result<(Workspace, KitContents), RemoteError> {
    let contents = KitContents::read(kit)?;
    let wrapped = capsule_core::cbor::from_slice(&contents.blobs.wrapped_master)
        .map_err(|error| LifecycleError::Cbor(error.to_string()))?;
    let master = open_escrow(&wrapped, recovery_secret)?;
    let existed = library.exists();
    let mut workspace = Workspace::create_from_master(
        library,
        passphrase,
        params,
        MasterKey::from_bytes(*master),
        contents.user_id,
        &contents.blobs.sealed_identity,
    )?;
    let albums: Vec<_> = contents
        .albums
        .iter()
        .flatten()
        .map(|album| (album.album_id, album.sealed.clone()))
        .collect();
    match workspace.adopt_album_key_escrows(&albums) {
        Ok(adopted) => {
            tracing::info!(albums = adopted.adopted, "recovered from a kit");
            Ok((workspace, contents))
        }
        Err(error) => {
            drop(workspace);
            discard_new_library(library, existed);
            Err(error.into())
        }
    }
}

#[cfg(test)]
mod tests;
