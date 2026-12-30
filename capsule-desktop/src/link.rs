//! Linking an open library to a new account on a server.
//!
//! Three steps, in this order: the account is registered under the library's identity key, this
//! device is put in the account's directory, and a recovery key that the user saved is stored. They
//! are the CLI's (`capsule auth register --library`, then `capsule auth escrow`). No photo is
//! uploaded by any of them.
//!
//! The server deletes an account that stays without a directory for 7 days, so a link that stops
//! after the first step has a time limit. A note of how far it got lies beside the CLI's
//! configuration, with a session of its own for each library. Doing a step again is always safe, and
//! so the way to go on is to do them again.
//!
//! Everything here reaches the network or the disk: hand it to the library's thread with
//! [`on_session`].

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Duration;
use std::{fs, io};

use capsule_app::session::Session;
use capsule_cli::remote::{self, LoginStep, RemoteConfig, RemoteError};
use capsule_cli::session::{SessionStore, library_accounts_dir};
use capsule_core::crypto::primitives::DeviceTier;
use capsule_i18n::error_codes as codes;
use capsule_library::library::tmp_path;
use capsule_library::lifecycle::Workspace;
use capsule_sdk::auth::AuthError;
use capsule_sdk::directory::DirectoryError;
use capsule_sdk::push::custody::server_origin;
use capsule_sdk::recovery::{MintedSecret, RecoveryError};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::oneshot;
use zeroize::Zeroizing;

/// How long the server keeps an account that has no directory
/// ([Authentication, I6](https://docs/design/authentication/#the-identity-anchor)).
const UNPUBLISHED_LIMIT: SignedDuration = SignedDuration::from_hours(7 * 24);

/// Taken off the time that is left, so that a clock that is a little off promises nothing.
const MARGIN: SignedDuration = SignedDuration::from_hours(1);

/// The codes that say that the account belongs to something else than this library.
const IN_USE: [&str; 3] = [
    codes::AUTH_ACCOUNT_IN_USE,
    codes::DIRECTORY_IDENTITY_MISMATCH,
    codes::DIRECTORY_UNTRUSTED_SIGNATURE,
];

/// An account, as a person names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// The server's origin.
    pub server: String,
    /// The address the account signs in with.
    pub email: String,
}

impl Account {
    /// The account that was typed. A server without a scheme is reached over HTTPS.
    ///
    /// # Errors
    ///
    /// [`Refusal::BadServer`].
    pub fn typed(server: &str, email: &str) -> Result<Self, Refusal> {
        let server = server.trim();
        let url = if server.contains("://") {
            server.to_owned()
        } else {
            format!("https://{server}")
        };
        let known = url.starts_with("https://") || url.starts_with("http://");
        let origin = server_origin(&url).ok().filter(|_| known);
        Ok(Self {
            server: origin.ok_or(Refusal::BadServer)?,
            email: email.trim().to_owned(),
        })
    }
}

/// How long is left until the server may delete the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// Whole days, two or more.
    Days(i64),
    /// Hours, begun ones counted.
    Hours(i64),
    /// Nothing: it may be deleted already.
    Nothing,
}

impl Left {
    fn at(now: Timestamp, registered: Timestamp) -> Self {
        let left = UNPUBLISHED_LIMIT - MARGIN - now.duration_since(registered);
        match left.as_secs() {
            ..=0 => Self::Nothing,
            secs if secs < 48 * 3_600 => Self::Hours((secs + 3_599) / 3_600),
            secs => Self::Days(secs / (24 * 3_600)),
        }
    }
}

/// Where a library stands with a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// It has no account. With the one that was tried, when nobody knows whether it was made.
    Unlinked(Option<Account>),
    /// Its account exists, and the recovery key is not stored yet.
    Unfinished {
        /// The account.
        account: Account,
        /// The time to finish, or `None` once there is no limit any more.
        left: Option<Left>,
    },
    /// It has an account and a recovery key. Without a name when the CLI linked it, also after a
    /// try here that made no account.
    Linked(Option<Account>),
}

/// What comes after the password.
#[derive(Debug)]
pub enum Next {
    /// The user saves this recovery key and types it back, and [`Linker::finish`] stores it.
    SaveKey(MintedSecret),
    /// Nothing: a key that the user confirmed earlier is stored.
    Linked,
}

/// Why a library is not linked.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum Refusal {
    /// No Capsule server is at the address.
    #[error("there is no Capsule server at the address")]
    BadServer,
    /// The server does not answer.
    #[error("the server was not reached")]
    Unreachable,
    /// The address has an account, and the password is not that account's.
    #[error("the address has an account with another password")]
    AddressTaken,
    /// The password is not the account's.
    #[error("the password is not the account's")]
    WrongPassword,
    /// The time to finish is over, and the server does not know the account any more.
    #[error("the account was deleted before the link was finished")]
    Expired,
    /// The account asks for a second factor.
    #[error("the account asks for a second factor")]
    SecondFactor,
    /// The account holds something, or belongs to another library.
    #[error("the account is in use already")]
    AccountInUse,
    /// The server knows the library by another account, which alone can take it.
    #[error("the library belongs to another account on the server")]
    OtherAccount,
    /// Another reason of the server, by its code in the catalogs.
    #[error("the server refused: {0}")]
    Server(String),
    /// The window went away, or the library with it. What was done stays done.
    #[error("the link was interrupted")]
    Interrupted,
    /// Anything else, in English.
    #[error("{0}")]
    Other(String),
}

impl From<RemoteError> for Refusal {
    fn from(error: RemoteError) -> Self {
        tracing::warn!(%error, code = error.error_code(), "a step of the link failed");
        match &error {
            RemoteError::Auth(AuthError::InvalidCredentials) => Self::WrongPassword,
            RemoteError::Auth(AuthError::InvalidBaseUrl { .. }) => Self::BadServer,
            RemoteError::Auth(AuthError::Network { .. })
            | RemoteError::Directory(DirectoryError::Auth(AuthError::Network { .. }))
            | RemoteError::Recovery(RecoveryError::Transport(_)) => Self::Unreachable,
            RemoteError::EscrowAlreadyStored => Self::AccountInUse,
            _ => match error.error_code() {
                Some(code) if IN_USE.contains(&code) => Self::AccountInUse,
                Some(codes::AUTH_ACCOUNT_ID_USED) => Self::OtherAccount,
                Some(code) => Self::Server(code.to_owned()),
                None => Self::Other(error.to_string()),
            },
        }
    }
}

impl From<io::Error> for Refusal {
    fn from(error: io::Error) -> Self {
        Self::Other(error.to_string())
    }
}

/// How far a link got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Note {
    account: Account,
    /// When the account was asked for: never later than the server made it.
    asked_at: Timestamp,
    /// Whether the server is known to have made it.
    registered: bool,
    /// Whether it has a directory, and so no time limit.
    published: bool,
}

/// Links libraries, and remembers how far each got.
#[derive(Debug, Clone)]
pub struct Linker {
    dir: PathBuf,
    /// How long a server has to show that it is there.
    patience: Duration,
}

impl Linker {
    /// One that keeps its notes and sessions in `dir`.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            patience: remote::SIGN_IN_OPTIONS_TIMEOUT,
        }
    }

    /// The one of this user, or `None` on a system that has no place for configuration.
    #[must_use]
    pub fn of_this_user() -> Option<Self> {
        library_accounts_dir().map(Self::new)
    }

    /// Where `ws` stands. Reads the disk alone.
    #[must_use]
    pub fn status(&self, ws: &Workspace) -> Status {
        self.status_at(ws, Timestamp::now())
    }

    fn status_at(&self, ws: &Workspace, now: Timestamp) -> Status {
        let note = self.note(ws);
        if is_linked(ws) {
            let made = note.filter(|note| note.registered);
            return Status::Linked(made.map(|note| note.account));
        }
        match note {
            Some(note) if note.registered => Status::Unfinished {
                left: (!note.published).then(|| Left::at(now, note.asked_at)),
                account: note.account,
            },
            note => Status::Unlinked(note.map(|note| note.account)),
        }
    }

    /// Make `account` for the library, and put this device in its directory.
    ///
    /// An account that is there already is signed in to: it is the one of an earlier try whose
    /// answer was lost, or it is refused for what it holds.
    ///
    /// # Errors
    ///
    /// [`Refusal`]. Once the account exists [`status`](Self::status) says so, and
    /// [`resume`](Self::resume) goes on.
    #[tracing::instrument(skip_all, fields(server = %account.server))]
    pub async fn start(
        &self,
        ws: &mut Workspace,
        account: Account,
        password: &str,
    ) -> Result<Next, Refusal> {
        let remote = remote_of(&account);
        self.reach(&remote).await.map_err(|refusal| match refusal {
            // Something else than a Capsule server answered.
            Refusal::Other(_) | Refusal::Server(_) => Refusal::BadServer,
            refusal => refusal,
        })?;

        let now = Timestamp::now();
        // An earlier try for the same account may have made it then. What is known of it stays
        // noted, whatever becomes of this try.
        let earlier = self
            .note(ws)
            .filter(|note| note.account == account && !self.is_over(note));
        let is_tried = earlier.is_some();
        let mut note = earlier.unwrap_or(Note {
            account,
            asked_at: now,
            registered: false,
            published: false,
        });
        // Before the server hears of it, so that no account is left without a note.
        self.keep(ws, &note)?;
        let store = self.store(ws);
        store.clear().map_err(RemoteError::from)?;

        let email = note.account.email.clone();
        match remote::auth_register(&remote, &store, ws, &email, password).await {
            Ok(registered) => {
                tracing::info!(user_id = %registered.user_id, "the account is made");
                note.asked_at = now;
                note.registered = true;
                note.published = registered.directory_version.is_some();
                self.keep(ws, &note)?;
            }
            Err(error) if error.error_code() == Some(codes::AUTH_USER_ALREADY_EXISTS) => {
                tracing::info!("the address has an account; signing in to it");
                match sign_in(&remote, &store, &email, password).await {
                    Ok(()) => {}
                    Err(Refusal::WrongPassword) => return Err(Refusal::AddressTaken),
                    Err(refusal) => return Err(refusal),
                }
                note.registered = is_tried;
                self.keep(ws, &note)?;
            }
            Err(error @ RemoteError::Auth(_)) => return Err(error.into()),
            Err(error) => {
                // It failed after the account was made.
                note.asked_at = now;
                note.registered = true;
                note.published = false;
                self.keep(ws, &note)?;
                return Err(error.into());
            }
        }
        self.publish(ws, note).await
    }

    /// Go on with a link that was cut, after signing in with `password`.
    ///
    /// # Errors
    ///
    /// [`Refusal`].
    #[tracing::instrument(skip_all)]
    pub async fn resume(&self, ws: &mut Workspace, password: &str) -> Result<Next, Refusal> {
        let note = self.unfinished(ws)?;
        let remote = remote_of(&note.account);
        self.reach(&remote).await?;
        match sign_in(&remote, &self.store(ws), &note.account.email, password).await {
            Err(Refusal::WrongPassword) if self.is_over(&note) => return Err(Refusal::Expired),
            signed_in => signed_in?,
        }
        self.publish(ws, note).await
    }

    /// Put this device in the account's directory, and give the user a recovery key to save.
    async fn publish(&self, ws: &mut Workspace, mut note: Note) -> Result<Next, Refusal> {
        let remote = remote_of(&note.account);
        let store = self.store(ws);
        match remote::auth_escrow_begin(&remote, &store, ws).await {
            Ok(user_id) => {
                tracing::info!(%user_id, "this device is in the account's directory");
                note.registered = true;
                note.published = true;
                self.keep(ws, &note)?;
                Ok(Next::SaveKey(MintedSecret::generate()))
            }
            Err(RemoteError::EscrowAlreadyStored) => {
                if is_own_key_stored(&remote, &store, ws).await? {
                    tracing::info!("the recovery key was stored already");
                    note.registered = true;
                    note.published = true;
                    self.keep(ws, &note)?;
                    return Ok(Next::Linked);
                }
                self.leave(ws, &remote).await;
                Err(Refusal::AccountInUse)
            }
            Err(error) => {
                let refusal = Refusal::from(error);
                // Such an account can never take the library, so it is not noted as its own.
                if matches!(refusal, Refusal::AccountInUse | Refusal::OtherAccount) {
                    self.leave(ws, &remote).await;
                }
                Err(refusal)
            }
        }
    }

    /// Store the recovery key that the user saved and typed back. `password` signs in again: the
    /// server wants a recent sign-in, and writing a key down takes longer than that.
    ///
    /// # Errors
    ///
    /// [`Refusal`]. The same key can be tried again.
    #[tracing::instrument(skip_all)]
    pub async fn finish(
        &self,
        ws: &mut Workspace,
        password: &str,
        key: &MintedSecret,
    ) -> Result<(), Refusal> {
        let note = self.unfinished(ws)?;
        let remote = remote_of(&note.account);
        self.reach(&remote).await?;
        let store = self.store(ws);
        let tier = DeviceTier::Normal;
        let mut stored = remote::auth_escrow_confirmed(&remote, &store, ws, tier, key).await;
        if stored.as_ref().is_err_and(wants_sign_in) {
            tracing::info!("the sign-in is too old; signing in again");
            sign_in(&remote, &store, &note.account.email, password).await?;
            stored = remote::auth_escrow_confirmed(&remote, &store, ws, tier, key).await;
        }
        match stored {
            Ok(setup) => {
                tracing::info!(user_id = %setup.user_id, "the library is linked");
                Ok(())
            }
            // An earlier try stored it, and its answer was lost.
            Err(RemoteError::EscrowAlreadyStored) => {
                if is_own_key_stored(&remote, &store, ws).await? {
                    Ok(())
                } else {
                    Err(Refusal::AccountInUse)
                }
            }
            // The key is stored, and something after that was cut. The next `capsule sync` names it
            // in the directory, and the next `capsule push` stores the keys of the albums, which
            // open nothing before there are photos on the server.
            Err(error) if is_linked(ws) => {
                tracing::warn!(%error, "the library is linked; a later step was cut");
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Forget a link that is not finished, to start with another account.
    ///
    /// # Errors
    ///
    /// The note cannot be removed.
    pub fn forget(&self, ws: &Workspace) -> Result<(), Refusal> {
        tracing::info!("the unfinished link is forgotten");
        self.store(ws).clear().map_err(RemoteError::from)?;
        match fs::remove_file(self.note_path(ws)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    /// See that a server answers, before anything that has no time limit is asked of it: the page
    /// cannot be left while it waits.
    async fn reach(&self, remote: &RemoteConfig) -> Result<(), Refusal> {
        let asked = tokio::time::timeout(self.patience, remote::sign_in_options(remote));
        let Ok(options) = asked.await else {
            tracing::warn!(patience = ?self.patience, "the server did not answer in time");
            return Err(Refusal::Unreachable);
        };
        tracing::debug!(server_id = %options?.server_id, "a server answers");
        Ok(())
    }

    /// Sign out of an account that is not for this library, and forget it.
    async fn leave(&self, ws: &Workspace, remote: &RemoteConfig) {
        if let Err(error) = remote::auth_logout(remote, &self.store(ws)).await {
            tracing::warn!(%error, "the server was not told of the sign-out");
        }
        if let Err(error) = self.forget(ws) {
            tracing::warn!(%error, "the note of the link stays");
        }
    }

    fn unfinished(&self, ws: &Workspace) -> Result<Note, Refusal> {
        self.note(ws)
            .ok_or_else(|| Refusal::Other("there is no link to go on with".to_owned()))
    }

    fn is_over(&self, note: &Note) -> bool {
        !note.published && Left::at(Timestamp::now(), note.asked_at) == Left::Nothing
    }

    /// Each library has a session of its own, so linking one signs nothing else out.
    fn store(&self, ws: &Workspace) -> SessionStore {
        SessionStore::new(self.dir.join(format!("{}.session.json", ws.device_id())))
    }

    /// Named by the device, whose id stays when the account's id changes.
    fn note_path(&self, ws: &Workspace) -> PathBuf {
        self.dir.join(format!("{}.link.json", ws.device_id()))
    }

    /// The note of `ws`. One that does not read is none: signing in again finds the account.
    fn note(&self, ws: &Workspace) -> Option<Note> {
        let path = self.note_path(ws);
        let read = fs::read(&path).and_then(|bytes| Ok(serde_json::from_slice(&bytes)?));
        match read {
            Ok(note) => Some(note),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "the note of a link does not read");
                None
            }
        }
    }

    fn keep(&self, ws: &Workspace, note: &Note) -> Result<(), Refusal> {
        tracing::debug!(
            registered = note.registered,
            published = note.published,
            "link noted"
        );
        let bytes = serde_json::to_vec_pretty(note).map_err(io::Error::from)?;
        fs::create_dir_all(&self.dir)?;
        Ok(replace_file(&self.note_path(ws), &bytes)?)
    }
}

/// Write the file whole or not at all.
fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let new = tmp_path(path);
    fs::write(&new, bytes)?;
    fs::File::open(&new)?.sync_all()?;
    fs::rename(&new, path)
}

/// Whether the library's recovery key is on a server, as the library itself remembers it.
fn is_linked(ws: &Workspace) -> bool {
    ws.seen_escrow().is_ok_and(|seen| seen.is_some())
}

fn remote_of(account: &Account) -> RemoteConfig {
    let remote = RemoteConfig::for_server(&account.server);
    remote.trust_configured_ca();
    remote
}

/// Whether the key on the server is one that this library stored, when the answer to that was lost.
/// Only one that its own keys signed is taken, and then remembered.
async fn is_own_key_stored(
    remote: &RemoteConfig,
    store: &SessionStore,
    ws: &mut Workspace,
) -> Result<bool, Refusal> {
    let compared = remote::auth_recovery(remote, store, Some(ws)).await;
    match compared {
        Err(error) if !is_linked(ws) => Err(error.into()),
        _ => Ok(is_linked(ws)),
    }
}

async fn sign_in(
    remote: &RemoteConfig,
    store: &SessionStore,
    email: &str,
    password: &str,
) -> Result<(), Refusal> {
    match remote::auth_login(remote, store, email, password).await? {
        LoginStep::Complete => Ok(()),
        LoginStep::SecondFactorRequired { .. } => Err(Refusal::SecondFactor),
    }
}

/// Whether `error` goes away with a new sign-in.
fn wants_sign_in(error: &RemoteError) -> bool {
    matches!(
        error,
        RemoteError::NotAuthenticated
            | RemoteError::Auth(AuthError::SessionExpired | AuthError::NotAuthenticated)
            | RemoteError::Directory(DirectoryError::Auth(AuthError::SessionExpired))
            | RemoteError::Recovery(RecoveryError::Unauthorized { .. })
            // What a session that cannot be refreshed looks like to the first call of all.
            | RemoteError::Profile(_)
    ) || error.error_code() == Some(codes::AUTH_CREDENTIAL_STALE)
}

/// Whether `typed` is `key`, as it is shown: spaces around it and capitals do not matter.
#[must_use]
pub fn is_typed_back(key: &MintedSecret, typed: &str) -> bool {
    capsule_cli::typed_back_matches(key, typed)
}

/// `key` as the user saves it.
#[must_use]
pub fn shown(key: &MintedSecret) -> Zeroizing<String> {
    Zeroizing::new(key.to_hex())
}

/// Holds a task of [`on_session`] up. Dropping it cuts the task at its next network call.
#[derive(Debug)]
pub struct Hold(#[expect(dead_code, reason = "its drop is the signal")] oneshot::Sender<()>);

/// Do `work` with the library, on its own thread, in turn with everything else that is asked of it.
/// The answer comes from the receiver, which must not be read on the thread that draws.
///
/// Dropping the [`Hold`] ends the work with [`Refusal::Interrupted`], so that a window that closes
/// does not wait for a server.
pub fn on_session<T: Send + 'static>(
    session: &Session,
    work: impl AsyncFnOnce(&mut Workspace) -> Result<T, Refusal> + Send + 'static,
) -> (Hold, Receiver<Result<T, Refusal>>) {
    let (hold, dropped) = oneshot::channel();
    let (answer, answered) = sync_channel(1);
    let asked = session.run(move |ws| {
        let done = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(Refusal::from)
            .and_then(|runtime| {
                let done = runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = dropped => Err(Refusal::Interrupted),
                        done = work(ws) => done,
                    }
                });
                // A drop would wait for the lookup of a server's name, which cannot be cut.
                runtime.shutdown_background();
                done
            });
        // Nobody listens once the window is gone.
        let _ = answer.send(done);
    });
    if let Err(ended) = asked {
        // The receiver says it too: nothing is left to answer.
        tracing::warn!(%ended, "nothing was asked of the library");
    }
    (Hold(hold), answered)
}

#[cfg(test)]
mod tests;
