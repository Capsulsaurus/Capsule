//! Upload hand-offs: which device of an account is uploading another's bundle, and whether it
//! still is (design/peering-delegation.md, Hand-off Registration).
//!
//! The origin registers a hand-off, the courier starts it, and both are proven by device
//! signatures ([`capsule_core::crypto::hand_off`]). This is coordination and no access control: a
//! create that names no hand-off is judged as it always was, and none of this decides whether bytes
//! are admitted.
//!
//! # Judged when somebody looks
//!
//! No worker closes a hand-off. [`current`] decides, on this server's clock, whether one lapsed,
//! and writes down what it decided, so that a hand-off once reported as forfeited stays so. One
//! that nobody looked at may still complete.
//!
//! # What counts as progress
//!
//! A member that finalizes, or that the asset turns out to hold already, is written to the record
//! by [`member_held`]. Ranges are not: their time is on the upload session, where [`current`] reads
//! it, so a chunk costs no write for a feature it knows nothing of.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use capsule_core::crypto::hand_off::is_live;
use capsule_core::crypto::hash::Hash32;
use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{AuthorityError, UploadContext};
use crate::blob::ContentAddress;
use crate::store::{AssetId, StoreError, StoreFuture, UserId};

pub mod conformance;
pub mod postgres;

/// How long a record is kept past its final state.
pub const RETENTION: SignedDuration = SignedDuration::from_hours(30 * 24);

/// The most records one account has. A record of the largest bundle is about 8 KiB until its
/// members arrive, and one of a photo a few hundred bytes.
pub const MAX_RECORDS: u64 = 50_000;

/// Where a hand-off stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandOffState {
    /// The origin signed it in, and the courier has not started.
    Registered,
    /// The courier holds the bundle and uploads it.
    Started,
    /// Every member is held.
    Completed,
    /// The courier did not start in time, made no progress for the liveness window, or was revoked.
    Forfeited,
    /// The origin took it back.
    Withdrawn,
}

impl HandOffState {
    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Forfeited => "forfeited",
            Self::Withdrawn => "withdrawn",
        }
    }

    /// The state a stored spelling names.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::Registered,
            Self::Started,
            Self::Completed,
            Self::Forfeited,
            Self::Withdrawn,
        ]
        .into_iter()
        .find(|state| state.as_str() == text)
    }

    /// Whether it can still change.
    #[must_use]
    pub const fn is_open(self) -> bool {
        matches!(self, Self::Registered | Self::Started)
    }
}

/// One hand-off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandOffRecord {
    /// The account both devices belong to.
    pub user_id: UserId,
    /// The hand-off, as the origin named it.
    pub hand_off_id: Uuid,
    /// The hash of the registration's signed bytes, by which a repeat is told from another
    /// registration under the same id.
    pub registration: Hash32,
    /// The asset it uploads.
    pub asset_id: AssetId,
    /// The device that registered it.
    pub origin: Uuid,
    /// The device it was sealed for.
    pub courier: Uuid,
    /// The bundle's content address.
    pub address: ContentAddress,
    /// How many members it has.
    pub members: u32,
    /// Those not yet held.
    pub remaining: Vec<ContentAddress>,
    /// When the courier has to have started.
    pub start_by: Timestamp,
    /// How long it may go without progress once started.
    pub liveness: SignedDuration,
    /// When it was registered, started, last known to progress, or closed.
    pub progress_at: Timestamp,
    /// Where it stands.
    pub state: HandOffState,
}

impl HandOffRecord {
    /// When it is forfeited if nothing happens, for an open one.
    #[must_use]
    pub fn lapses_at(&self) -> Option<Timestamp> {
        match self.state {
            HandOffState::Registered => Some(self.start_by),
            HandOffState::Started => Some(later(self.progress_at, self.liveness)),
            _ => None,
        }
    }

    /// When the record is deleted.
    #[must_use]
    pub fn expires_at(&self) -> Timestamp {
        later(self.lapses_at().unwrap_or(self.progress_at), RETENTION)
    }

    /// The record in `state` since `at`.
    #[must_use]
    pub fn moved(&self, state: HandOffState, at: Timestamp) -> Self {
        Self {
            state,
            progress_at: at,
            ..self.clone()
        }
    }
}

/// `at` plus `by`, held at the last instant there is.
fn later(at: Timestamp, by: SignedDuration) -> Timestamp {
    at.saturating_add(by).unwrap_or(Timestamp::MAX)
}

/// What registering did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registered {
    /// It is recorded.
    New,
    /// The same registration was already recorded, and is as it was.
    Same,
    /// The id names another registration.
    Conflict,
    /// The account has [`MAX_RECORDS`].
    Full,
}

/// Where hand-offs are kept.
///
/// A record past its [`HandOffRecord::expires_at`] is absent to every method.
pub trait HandOffStore: fmt::Debug + Send + Sync {
    /// Record `record`, unless its id is taken or the account already has `limit`.
    fn register(
        &self,
        record: HandOffRecord,
        limit: u64,
        now: Timestamp,
    ) -> StoreFuture<'_, Registered>;

    /// The account's hand-off `id`.
    fn find<'a>(
        &'a self,
        user: &'a UserId,
        id: Uuid,
        now: Timestamp,
    ) -> StoreFuture<'a, Option<HandOffRecord>>;

    /// Put `to` in the place of `from`, if the stored state and progress are still `from`'s.
    /// Returns whether they were. Only [`HandOffRecord::moved`] makes a `to`.
    fn replace<'a>(
        &'a self,
        from: &'a HandOffRecord,
        to: &'a HandOffRecord,
    ) -> StoreFuture<'a, bool>;

    /// Take `member` off what remains of every started hand-off of `asset`, as progress at `at`,
    /// and complete each that has nothing left. Returns how many had it.
    fn member_held<'a>(
        &'a self,
        user: &'a UserId,
        asset: &'a AssetId,
        member: &'a ContentAddress,
        at: Timestamp,
    ) -> StoreFuture<'a, u64>;
}

/// The deterministic store.
#[derive(Debug, Default)]
pub struct InMemoryHandOffs(Mutex<BTreeMap<(UserId, Uuid), HandOffRecord>>);

impl InMemoryHandOffs {
    fn held(&self) -> MutexGuard<'_, BTreeMap<(UserId, Uuid), HandOffRecord>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl HandOffStore for InMemoryHandOffs {
    fn register(
        &self,
        record: HandOffRecord,
        limit: u64,
        now: Timestamp,
    ) -> StoreFuture<'_, Registered> {
        Box::pin(async move {
            let mut held = self.held();
            held.retain(|_, record| record.expires_at() > now);
            let key = (record.user_id.clone(), record.hand_off_id);
            if let Some(existing) = held.get(&key) {
                return Ok(if existing.registration == record.registration {
                    Registered::Same
                } else {
                    Registered::Conflict
                });
            }
            let of_account = held.keys().filter(|(user, _)| *user == key.0).count();
            if of_account as u64 >= limit {
                return Ok(Registered::Full);
            }
            held.insert(key, record);
            Ok(Registered::New)
        })
    }

    fn find<'a>(
        &'a self,
        user: &'a UserId,
        id: Uuid,
        now: Timestamp,
    ) -> StoreFuture<'a, Option<HandOffRecord>> {
        Box::pin(async move {
            Ok(self
                .held()
                .get(&(user.clone(), id))
                .filter(|record| record.expires_at() > now)
                .cloned())
        })
    }

    fn replace<'a>(
        &'a self,
        from: &'a HandOffRecord,
        to: &'a HandOffRecord,
    ) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            let mut held = self.held();
            let stored = held.get_mut(&(from.user_id.clone(), from.hand_off_id));
            let Some(stored) = stored.filter(|stored| {
                stored.state == from.state && stored.progress_at == from.progress_at
            }) else {
                return Ok(false);
            };
            stored.state = to.state;
            stored.progress_at = to.progress_at;
            Ok(true)
        })
    }

    fn member_held<'a>(
        &'a self,
        user: &'a UserId,
        asset: &'a AssetId,
        member: &'a ContentAddress,
        at: Timestamp,
    ) -> StoreFuture<'a, u64> {
        Box::pin(async move {
            let mut found = 0;
            for record in self.held().values_mut().filter(|record| {
                record.user_id == *user
                    && record.asset_id == *asset
                    && record.state == HandOffState::Started
                    && record.remaining.contains(member)
            }) {
                found += 1;
                record.remaining.retain(|remaining| remaining != member);
                record.progress_at = at;
                if record.remaining.is_empty() {
                    record.state = HandOffState::Completed;
                }
            }
            Ok(found)
        })
    }
}

/// Why a hand-off could not be judged.
#[derive(Debug, thiserror::Error)]
pub enum JudgeError {
    /// A store did not answer.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The directory did not answer.
    #[error(transparent)]
    Authority(#[from] AuthorityError),
    /// Something else moved the hand-off every time it was tried.
    #[error("the hand-off kept changing")]
    Contended,
}

/// How often a judgement or a move that lost a race is made again.
pub const ATTEMPTS: usize = 4;

/// A hand-off as it stands now, beside the record it was judged from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judged {
    /// The stored record, which is what [`HandOffStore::replace`] compares.
    pub stored: HandOffRecord,
    /// The same with the progress its upload sessions show, which no store holds.
    pub record: HandOffRecord,
}

impl Judged {
    fn as_stored(record: HandOffRecord) -> Self {
        Self {
            stored: record.clone(),
            record,
        }
    }
}

/// The record of [`judged`], for a caller that changes nothing.
///
/// # Errors
///
/// [`JudgeError`] when a store or the directory did not answer.
pub async fn current(
    upload: &UploadContext,
    user: &UserId,
    id: Uuid,
) -> Result<Option<HandOffRecord>, JudgeError> {
    Ok(judged(upload, user, id).await?.map(|judged| judged.record))
}

/// The account's hand-off `id` as it stands now: a lapsed one, or one whose courier was revoked, is
/// forfeited first. `None` when there is none, or it was let go [`RETENTION`] after its end.
///
/// # Errors
///
/// [`JudgeError`] when a store or the directory did not answer.
pub async fn judged(
    upload: &UploadContext,
    user: &UserId,
    id: Uuid,
) -> Result<Option<Judged>, JudgeError> {
    let now = upload.clock().now();
    let mut last = None;
    for _ in 0..ATTEMPTS {
        let Some(mut record) = upload.hand_offs().find(user, id, now).await? else {
            return Ok(None);
        };
        let stored = record.clone();
        if !record.state.is_open() {
            return Ok(Some(Judged { stored, record }));
        }
        if record.state == HandOffState::Started {
            let sessions = upload.sessions().sessions_for_uploader(user).await?;
            record.progress_at = sessions
                .iter()
                .filter(|session| {
                    session.asset_id == record.asset_id
                        && record
                            .remaining
                            .iter()
                            .any(|member| member.as_str() == session.expected_hash)
                })
                .map(|session| session.last_progress_at)
                .fold(record.progress_at, Timestamp::max);
        }
        let lapsed = record.lapses_at().filter(|lapse| *lapse <= now);
        let directory = upload.authority().device_directory(user).await?;
        let courier_is_live =
            directory.is_some_and(|directory| is_live(&directory, &record.courier));
        let ended = match lapsed {
            Some(lapse) => Some((lapse, "no progress in time")),
            None if !courier_is_live => Some((now, "the courier is not a live device")),
            None => None,
        };
        let Some((at, reason)) = ended else {
            return Ok(Some(Judged { stored, record }));
        };
        let forfeited = record.moved(HandOffState::Forfeited, at);
        if upload.hand_offs().replace(&stored, &forfeited).await? {
            tracing::info!(%user, hand_off = %id, asset = %record.asset_id, courier = %record.courier, reason, "a hand-off was forfeited");
            return Ok(Some(Judged::as_stored(forfeited)));
        }
        last = Some(Judged { stored, record });
    }
    // Something else moved it every time, which is progress.
    Ok(last)
}

/// Note that `asset` holds `member`, for the hand-off that may be waiting for it.
///
/// Never fails an upload: the bytes are held whatever this says, and a hand-off that misses one is
/// at worst forfeited late.
pub async fn member_held(
    upload: &UploadContext,
    user: &UserId,
    asset: &AssetId,
    member: &ContentAddress,
) {
    let at = crate::postgres::time::stored(upload.clock().now());
    match upload
        .hand_offs()
        .member_held(user, asset, member, at)
        .await
    {
        Ok(0) => {}
        Ok(_) => tracing::debug!(%user, %asset, %member, "a hand-off progressed"),
        Err(error) => {
            tracing::error!(%error, %user, %asset, %member, "a hand-off's progress was not recorded");
        }
    }
}

#[cfg(test)]
mod tests;
