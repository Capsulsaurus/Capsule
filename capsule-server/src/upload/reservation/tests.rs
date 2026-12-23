//! When an ended session's reservation goes back, and the two holders that keep it.

use std::sync::Arc;

use capsule_core::crypto::hash::hash_bytes;
use jiff::Timestamp;
use uuid::Uuid;

use super::*;
use crate::blob::InMemoryBlobStore;
use crate::drop::{
    Admission, InMemoryDrops, LinkCaps, LinkProvisionOutcome, PendingDeposit, UploadLinkRecord,
};
use crate::index::memory::InMemoryAssetIndex;
use crate::quota::{ChargeOutcome, InMemoryQuota, QuotaContext, QuotaLimits};
use crate::store::memory::{InMemoryUploadSessions, ManualClock};
use crate::store::{AlbumId, AssetId, BlobRole, OwnerId, UploadId, UploadSessionStatus, UserId};
use crate::upload::{
    AlbumWriteAccess, AuthorityError, AuthorityFuture, UploadPolicy, WriteAuthority,
};

/// The bytes every case reserves.
const BYTES: &[u8] = b"the bytes a session reserved";

/// An authority nothing here asks.
#[derive(Debug)]
struct Unasked;

impl WriteAuthority for Unasked {
    fn album_write_access<'a>(
        &'a self,
        _caller: &'a UserId,
        _album: &'a AlbumId,
    ) -> AuthorityFuture<'a, AlbumWriteAccess> {
        Box::pin(async { Err(AuthorityError::unavailable("not asked")) })
    }

    fn device_added_at<'a>(
        &'a self,
        _user: &'a UserId,
        _device: Uuid,
    ) -> AuthorityFuture<'a, Option<Timestamp>> {
        Box::pin(async { Err(AuthorityError::unavailable("not asked")) })
    }

    fn device_directory<'a>(
        &'a self,
        _user: &'a UserId,
    ) -> AuthorityFuture<'a, Option<capsule_core::crypto::keys::DeviceDirectory>> {
        Box::pin(async { Err(AuthorityError::unavailable("not asked")) })
    }
}

/// What lands in the middle of the next release, after the releaser's checks.
#[derive(Debug)]
enum Arrival {
    /// A create opens this session.
    Session(Box<UploadSessionRecord>),
    /// A finalizer commits [`BYTES`] at their address.
    Blob,
    /// Nothing lands, and every release and charge fails: a ledger that stopped answering.
    Refusal,
    /// Nothing lands in a release; the next settle fails, once, and the rest answers.
    SettleRefusal,
}

/// A ledger whose release lets another writer go first: what `arrival` holds becomes visible
/// after the releaser's checks and before the ledger releases.
#[derive(Debug)]
struct RacingQuota {
    inner: Arc<InMemoryQuota>,
    sessions: Arc<InMemoryUploadSessions>,
    blobs: Arc<InMemoryBlobStore>,
    arrival: std::sync::Mutex<Option<Arrival>>,
}

impl RacingQuota {
    /// Whether the ledger refuses: an [`Arrival::Refusal`] stays, so it refuses every time.
    fn refusing(&self) -> bool {
        matches!(
            *self
                .arrival
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(Arrival::Refusal)
        )
    }

    /// Let the arrival land, once, before a release goes through.
    async fn arrive(&self, address: &ContentAddress) -> Result<(), crate::store::StoreError> {
        if self.refusing() {
            return Err(crate::store::StoreError::Unavailable {
                store: "quota",
                detail: "refused by the test".to_owned(),
            });
        }
        let arrival = self
            .arrival
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        match arrival {
            Some(Arrival::Session(record)) => {
                crate::store::UploadSessionStore::open(self.sessions.as_ref(), *record).await?;
            }
            Some(Arrival::Blob) => {
                self.blobs.put(address, BYTES).await.expect("stored");
            }
            Some(Arrival::SettleRefusal) => {
                *self
                    .arrival
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(Arrival::SettleRefusal);
            }
            Some(Arrival::Refusal) | None => {}
        }
        Ok(())
    }

    /// Whether this settle fails: an [`Arrival::SettleRefusal`] is taken by the first settle.
    fn refuses_settle(&self) -> bool {
        let mut arrival = self
            .arrival
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*arrival, Some(Arrival::SettleRefusal)) {
            *arrival = None;
            return true;
        }
        false
    }
}

impl crate::quota::QuotaStore for RacingQuota {
    fn usage<'a>(
        &'a self,
        user: &'a UserId,
    ) -> crate::store::StoreFuture<'a, crate::quota::StoredUsage> {
        self.inner.usage(user)
    }

    fn charge<'a>(
        &'a self,
        user: &'a UserId,
        address: &'a ContentAddress,
        size: u64,
        at: Timestamp,
        limits: QuotaLimits,
    ) -> crate::store::StoreFuture<'a, ChargeOutcome> {
        Box::pin(async move {
            if self.refusing() {
                return Err(crate::store::StoreError::Unavailable {
                    store: "quota",
                    detail: "refused by the test".to_owned(),
                });
            }
            self.inner.charge(user, address, size, at, limits).await
        })
    }

    fn reserve<'a>(
        &'a self,
        user: &'a UserId,
        address: &'a ContentAddress,
        size: u64,
        at: Timestamp,
        until: Timestamp,
        limits: QuotaLimits,
    ) -> crate::store::StoreFuture<'a, ChargeOutcome> {
        self.inner.reserve(user, address, size, at, until, limits)
    }

    fn settle<'a>(&'a self, address: &'a ContentAddress) -> crate::store::StoreFuture<'a, bool> {
        if self.refuses_settle() {
            return Box::pin(async {
                Err(crate::store::StoreError::Unavailable {
                    store: "quota",
                    detail: "settle refused by the test".to_owned(),
                })
            });
        }
        self.inner.settle(address)
    }

    fn expired_reservations(
        &self,
        now: Timestamp,
        limit: usize,
    ) -> crate::store::StoreFuture<'_, Vec<crate::quota::ExpiredReservation>> {
        self.inner.expired_reservations(now, limit)
    }

    fn extend_reservation<'a>(
        &'a self,
        address: &'a ContentAddress,
        until: Timestamp,
    ) -> crate::store::StoreFuture<'a, bool> {
        self.inner.extend_reservation(address, until)
    }

    fn release_expired<'a>(
        &'a self,
        user: &'a UserId,
        address: &'a ContentAddress,
        now: Timestamp,
    ) -> crate::store::StoreFuture<'a, bool> {
        Box::pin(async move {
            self.arrive(address).await?;
            self.inner.release_expired(user, address, now).await
        })
    }

    fn release<'a>(
        &'a self,
        user: &'a UserId,
        address: &'a ContentAddress,
    ) -> crate::store::StoreFuture<'a, bool> {
        Box::pin(async move {
            self.arrive(address).await?;
            self.inner.release(user, address).await
        })
    }

    fn release_attribution<'a>(
        &'a self,
        address: &'a ContentAddress,
    ) -> crate::store::StoreFuture<'a, Option<(UserId, u64)>> {
        self.inner.release_attribution(address)
    }

    fn suspend<'a>(
        &'a self,
        user: &'a UserId,
        at: Timestamp,
    ) -> crate::store::StoreFuture<'a, bool> {
        self.inner.suspend(user, at)
    }

    fn unsuspend<'a>(&'a self, user: &'a UserId) -> crate::store::StoreFuture<'a, bool> {
        self.inner.unsuspend(user)
    }

    fn set_limits<'a>(
        &'a self,
        user: &'a UserId,
        own: Option<QuotaLimits>,
        defaults: QuotaLimits,
        at: Timestamp,
    ) -> crate::store::StoreFuture<'a, ()> {
        self.inner.set_limits(user, own, defaults, at)
    }

    fn pulled_drift(&self) -> crate::store::StoreFuture<'_, Vec<crate::quota::PulledDrift>> {
        self.inner.pulled_drift()
    }

    fn reconcile_pulled(&self) -> crate::store::StoreFuture<'_, Vec<crate::quota::PulledDrift>> {
        self.inner.reconcile_pulled()
    }
}

/// A harness whose ledger lets `arrival` land in the middle of the next release.
fn racing_harness(arrival: Arrival) -> Harness {
    let clock = Arc::new(ManualClock::new(
        Timestamp::from_second(1_800_000_000).expect("in range"),
    ));
    let quotas = Arc::new(InMemoryQuota::new());
    let sessions = Arc::new(InMemoryUploadSessions::with_default_ttl(clock.clone()));
    let blobs = Arc::new(InMemoryBlobStore::new());
    let racing = Arc::new(RacingQuota {
        inner: quotas.clone(),
        sessions: sessions.clone(),
        blobs: blobs.clone(),
        arrival: std::sync::Mutex::new(Some(arrival)),
    });
    let context = UploadContext::new(
        sessions.clone(),
        blobs.clone(),
        Arc::new(InMemoryAssetIndex::new()),
        Arc::new(Unasked),
        QuotaContext::new(racing.clone(), clock.clone(), QuotaLimits::unlimited()),
        Arc::new(InMemoryDrops::new()),
        clock.clone(),
        UploadPolicy::default(),
    );
    Harness {
        context,
        quotas,
        ledger: racing,
        blobs,
        sessions,
        clock,
    }
}

struct Harness {
    context: UploadContext,
    quotas: Arc<InMemoryQuota>,
    /// The ledger the context charges through: `quotas` itself, or a racing wrapper over it.
    ledger: Arc<dyn crate::quota::QuotaStore>,
    blobs: Arc<InMemoryBlobStore>,
    sessions: Arc<InMemoryUploadSessions>,
    clock: Arc<ManualClock>,
}

fn harness() -> Harness {
    limited_harness(QuotaLimits::unlimited())
}

/// [`harness`], under `limits` rather than none.
fn limited_harness(limits: QuotaLimits) -> Harness {
    let clock = Arc::new(ManualClock::new(
        Timestamp::from_second(1_800_000_000).expect("in range"),
    ));
    let quotas = Arc::new(InMemoryQuota::new());
    let blobs = Arc::new(InMemoryBlobStore::new());
    let sessions = Arc::new(InMemoryUploadSessions::with_default_ttl(clock.clone()));
    let context = UploadContext::new(
        sessions.clone(),
        blobs.clone(),
        Arc::new(InMemoryAssetIndex::new()),
        Arc::new(Unasked),
        QuotaContext::new(quotas.clone(), clock.clone(), limits),
        Arc::new(InMemoryDrops::new()),
        clock.clone(),
        UploadPolicy::default(),
    );
    Harness {
        context,
        ledger: quotas.clone(),
        quotas,
        blobs,
        sessions,
        clock,
    }
}

fn uploader() -> UserId {
    UserId::new("reservation-uploader".to_owned())
}

fn hash() -> String {
    hash_bytes(BYTES).to_hex()
}

fn address() -> ContentAddress {
    ContentAddress::parse(&hash()).expect("a content address")
}

/// A session `tag` of the uploader's declaring [`BYTES`], in `status`.
fn session(tag: &str, status: UploadSessionStatus) -> UploadSessionRecord {
    let now = Timestamp::from_second(1_800_000_000).expect("in range");
    UploadSessionRecord {
        upload_id: UploadId::new(format!("reservation-{tag}")),
        asset_id: AssetId::new(format!("reservation-asset-{tag}")),
        owner_id: OwnerId::new("reservation-uploader".to_owned()),
        upload_user_id: uploader(),
        album_id: None,
        content_type: Some("application/octet-stream".to_owned()),
        expected_hash: hash(),
        crypto_suite_id: 1,
        protocol_version: "2026-08-29".to_owned(),
        blob_role: BlobRole::Original,
        intent_id: None,
        manifest_envelope: "{}".to_owned(),
        committed: crate::store::CommittedSet::default(),
        in_flight_cap: 1,
        total_size: BYTES.len() as u64,
        status,
        failure_code: None,
        created_at: now,
        last_progress_at: now,
    }
}

impl Harness {
    /// Charge [`BYTES`] to `user`, as session creation does.
    async fn charge(&self, user: &UserId) {
        let outcome = self
            .quotas
            .charge(
                user,
                &address(),
                BYTES.len() as u64,
                Timestamp::from_second(1_800_000_000).expect("in range"),
                QuotaLimits::unlimited(),
            )
            .await
            .expect("the ledger answers");
        assert!(matches!(outcome, ChargeOutcome::Charged { .. }));
    }

    async fn used(&self, user: &UserId) -> u64 {
        self.quotas
            .usage(user)
            .await
            .expect("the ledger answers")
            .used
    }
}

#[tokio::test]
async fn an_ended_session_gives_its_reservation_back() {
    let h = harness();
    h.charge(&uploader()).await;
    let ended = session("ended", UploadSessionStatus::FailedProcessing);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Released
    );
    assert_eq!(h.used(&uploader()).await, 0);
}

#[tokio::test]
async fn stored_bytes_keep_the_reservation() {
    let h = harness();
    h.charge(&uploader()).await;
    h.blobs.put(&address(), BYTES).await.expect("stored");
    let ended = session("stored", UploadSessionStatus::FailedProcessing);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::BytesStored
    );
    assert_eq!(
        h.used(&uploader()).await,
        BYTES.len() as u64,
        "the attribution pays for the stored blob, and goes only when the collector removes it"
    );
}

#[tokio::test]
async fn another_live_session_of_the_uploader_keeps_the_reservation() {
    let h = harness();
    h.charge(&uploader()).await;
    h.context
        .sessions()
        .open(session("live", UploadSessionStatus::Uploading))
        .await
        .expect("opened");
    let ended = session("cancelled", UploadSessionStatus::Pending);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::StillReserved
    );
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
}

#[tokio::test]
async fn the_ended_session_itself_never_keeps_its_own_reservation() {
    let h = harness();
    h.charge(&uploader()).await;
    // Terminal, and still readable to its cap — the state `FailedProcessing` leaves.
    let failed = session("failed", UploadSessionStatus::FailedProcessing);
    h.context
        .sessions()
        .open(failed.clone())
        .await
        .expect("opened");

    assert_eq!(
        release(&h.context, &failed).await.expect("answers"),
        Released::Released
    );
}

#[tokio::test]
async fn another_accounts_attribution_is_never_given_back() {
    let h = harness();
    let other = UserId::new("reservation-other".to_owned());
    h.charge(&other).await;
    let ended = session("merged", UploadSessionStatus::FailedProcessing);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::NotHeld
    );
    assert_eq!(h.used(&other).await, BYTES.len() as u64);
}

#[tokio::test]
async fn a_declared_hash_that_is_no_address_releases_nothing() {
    let h = harness();
    let mut ended = session("malformed", UploadSessionStatus::FailedProcessing);
    ended.expected_hash = "not-an-address".to_owned();

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Unaddressable
    );
}

#[tokio::test]
async fn a_session_that_opens_during_the_release_gets_the_reservation_back() {
    let h = racing_harness(Arrival::Session(Box::new(session(
        "arrived",
        UploadSessionStatus::Pending,
    ))));
    h.charge(&uploader()).await;
    let ended = session("cancelled", UploadSessionStatus::Pending);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Restored
    );
    assert_eq!(
        h.used(&uploader()).await,
        BYTES.len() as u64,
        "the session that opened will store the bytes, so their reservation stands"
    );
}

/// `session`, uploaded by `user` instead — another account sending the same bytes.
fn session_of(user: &UserId, tag: &str, status: UploadSessionStatus) -> UploadSessionRecord {
    let mut record = session(tag, status);
    record.upload_user_id = user.clone();
    record.owner_id = OwnerId::new(user.as_str());
    record
}

#[tokio::test]
async fn another_accounts_live_session_is_charged_when_the_holder_lets_go() {
    let h = harness();
    let other = UserId::new("reservation-other".to_owned());
    h.charge(&uploader()).await;
    // Opened long before the holder's session ends, so its own post-open re-charge found the
    // holder's attribution and debited nothing; no race with the release is involved.
    h.context
        .sessions()
        .open(session_of(&other, "theirs", UploadSessionStatus::Uploading))
        .await
        .expect("opened");
    let ended = session("cancelled", UploadSessionStatus::Pending);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Restored
    );
    assert_eq!(
        h.used(&uploader()).await,
        0,
        "the holder gave up the bytes, so they stop paying for them"
    );
    assert_eq!(
        h.used(&other).await,
        BYTES.len() as u64,
        "the session still sending the bytes is charged for them"
    );
}

#[tokio::test]
async fn another_accounts_ended_session_is_not_charged() {
    let h = harness();
    let other = UserId::new("reservation-other".to_owned());
    h.charge(&uploader()).await;
    h.context
        .sessions()
        .open(session_of(
            &other,
            "theirs",
            UploadSessionStatus::FailedProcessing,
        ))
        .await
        .expect("opened");
    let ended = session("cancelled", UploadSessionStatus::Pending);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Released
    );
    assert_eq!(h.used(&other).await, 0, "a terminal session stores nothing");
}

/// Limits under which an account that already uses `BYTES.len()` cannot take `BYTES` again.
fn tight() -> QuotaLimits {
    let size = BYTES.len() as u64;
    QuotaLimits::new(size, size * 2 - 1, crate::quota::DEFAULT_GRACE_WINDOW)
}

impl Harness {
    /// Charge `user` for `BYTES.len()` bytes at an address of their own, filling their quota.
    async fn fill(&self, user: &UserId) {
        let filler =
            ContentAddress::parse(&hash_bytes(user.as_str().as_bytes()).to_hex()).expect("address");
        self.quotas
            .charge(
                user,
                &filler,
                BYTES.len() as u64,
                Timestamp::from_second(1_800_000_000).expect("in range"),
                tight(),
            )
            .await
            .expect("the ledger answers");
    }

    /// Open `record` with a stage, as session creation does.
    async fn open(&self, record: UploadSessionRecord) {
        self.blobs.begin(&record.upload_id).await.expect("staged");
        self.context.sessions().open(record).await.expect("opened");
    }

    async fn status(&self, upload: &UploadId) -> (UploadSessionStatus, Option<String>) {
        let record = self
            .context
            .sessions()
            .read(upload)
            .await
            .expect("the store answers")
            .expect("the session is still readable");
        (record.status, record.failure_code)
    }

    /// Suspend `user`'s quota, as an operator does.
    async fn suspend(&self, user: &UserId) {
        self.quotas
            .suspend(
                user,
                Timestamp::from_second(1_800_000_000).expect("in range"),
            )
            .await
            .expect("suspended");
    }

    /// Whether `upload`'s stage is gone: dropping it again finds nothing.
    async fn unstaged(&self, upload: &UploadId) -> bool {
        !self
            .blobs
            .abandon(upload)
            .await
            .expect("the blob store answers")
    }
}

#[tokio::test]
async fn another_accounts_uploading_session_is_charged_past_its_limit_and_keeps_running() {
    let h = limited_harness(tight());
    let other = UserId::new("reservation-other".to_owned());
    h.charge(&uploader()).await;
    h.fill(&other).await;
    let theirs = session_of(&other, "theirs", UploadSessionStatus::Uploading);
    h.open(theirs.clone()).await;
    let ended = session("cancelled", UploadSessionStatus::Pending);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Restored
    );
    assert_eq!(
        h.used(&other).await,
        2 * BYTES.len() as u64,
        "the session was admitted when it was created, so its bytes are charged"
    );
    assert_eq!(
        h.status(&theirs.upload_id).await,
        (UploadSessionStatus::Uploading, None),
        "and it goes on uploading"
    );
    assert!(!h.unstaged(&theirs.upload_id).await, "its stage is kept");
}

#[tokio::test]
async fn a_session_charged_past_its_limit_gives_the_charge_back_when_it_ends() {
    let h = limited_harness(tight());
    let other = UserId::new("reservation-other".to_owned());
    h.charge(&uploader()).await;
    h.fill(&other).await;
    let theirs = session_of(&other, "theirs", UploadSessionStatus::Uploading);
    h.open(theirs.clone()).await;
    let ended = session("cancelled", UploadSessionStatus::Pending);
    release(&h.context, &ended).await.expect("answers");

    h.context
        .sessions()
        .discard(&theirs.upload_id)
        .await
        .expect("answers");
    assert_eq!(
        release(&h.context, &theirs).await.expect("answers"),
        Released::Released
    );
    assert_eq!(h.used(&other).await, BYTES.len() as u64);
}

#[tokio::test]
async fn another_accounts_suspended_session_is_failed_with_its_quota_code() {
    let h = harness();
    let other = UserId::new("reservation-other".to_owned());
    h.charge(&uploader()).await;
    h.suspend(&other).await;
    let theirs = session_of(&other, "theirs", UploadSessionStatus::Pending);
    h.open(theirs.clone()).await;
    let ended = session("cancelled", UploadSessionStatus::Pending);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Released
    );
    assert_eq!(
        h.used(&other).await,
        0,
        "a suspended account is never charged"
    );
    assert_eq!(
        h.status(&theirs.upload_id).await,
        (
            UploadSessionStatus::FailedProcessing,
            Some(error_codes::QUOTA_SUSPENDED.to_owned())
        ),
        "its next request is told why, rather than that it never existed"
    );
    assert!(h.unstaged(&theirs.upload_id).await);
}

#[tokio::test]
async fn a_suspended_session_hands_the_charge_to_the_next_live_one() {
    let h = harness();
    let suspended = UserId::new("reservation-suspended".to_owned());
    let roomy = UserId::new("reservation-roomy".to_owned());
    h.charge(&uploader()).await;
    h.suspend(&suspended).await;
    // Listed smallest id first, so the suspended account's session is asked first.
    let refused = session_of(&suspended, "a-suspended", UploadSessionStatus::Uploading);
    let charged = session_of(&roomy, "b-roomy", UploadSessionStatus::Uploading);
    h.open(refused.clone()).await;
    h.open(charged.clone()).await;
    let ended = session("cancelled", UploadSessionStatus::Pending);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Restored
    );
    assert_eq!(h.used(&suspended).await, 0);
    assert_eq!(h.used(&roomy).await, BYTES.len() as u64);
    assert_eq!(
        h.status(&refused.upload_id).await.0,
        UploadSessionStatus::FailedProcessing
    );
    assert_eq!(
        h.status(&charged.upload_id).await.0,
        UploadSessionStatus::Uploading
    );
}

#[tokio::test]
async fn a_finalizing_session_is_charged_past_its_limit_and_left_to_its_finalizer() {
    let h = limited_harness(tight());
    let other = UserId::new("reservation-other".to_owned());
    h.charge(&uploader()).await;
    h.fill(&other).await;
    let theirs = session_of(&other, "theirs", UploadSessionStatus::WaitingForProcessing);
    h.open(theirs.clone()).await;
    let ended = session("cancelled", UploadSessionStatus::Pending);

    assert_eq!(
        release(&h.context, &ended).await.expect("answers"),
        Released::Restored
    );
    assert_eq!(
        h.used(&other).await,
        2 * BYTES.len() as u64,
        "every byte is already on the server, so it is charged rather than stored free"
    );
    assert_eq!(
        h.status(&theirs.upload_id).await,
        (UploadSessionStatus::WaitingForProcessing, None),
        "the finalizer owns the session's terminal write"
    );
}

// ===========================================================================================
// Expiry: the reservation sweep, and settling at `Completed` (#1059)
// ===========================================================================================

/// Past every reservation made at the harness's start.
fn past_the_cap() -> jiff::SignedDuration {
    crate::store::upload::LIFETIME_CAP + jiff::SignedDuration::from_secs(1)
}

impl Harness {
    /// Reserve [`BYTES`] for `user`, as session creation does.
    async fn reserve(&self, user: &UserId) {
        let outcome = crate::quota::reserve_upload(
            self.context.quota(),
            user,
            &address(),
            BYTES.len() as u64,
        )
        .await
        .expect("the ledger answers");
        assert_eq!(outcome, crate::quota::UploadCharge::Admitted);
    }

    /// The sweep over this harness's ledger, blobs and sessions.
    fn sweep(&self) -> ReservationSweep {
        ReservationSweep::new(
            self.ledger.clone(),
            self.blobs.clone(),
            self.sessions.clone(),
            QuotaLimits::unlimited(),
        )
    }

    /// Run the sweep at the harness clock's now.
    async fn swept(&self) -> SweepReport {
        self.sweep()
            .sweep(crate::store::Clock::now(self.clock.as_ref()))
            .await
            .expect("the sweep answers")
    }
}

#[tokio::test]
async fn an_expired_sessions_reservation_is_released_by_the_sweep() {
    let h = harness();
    h.open(session("expires", UploadSessionStatus::Uploading))
        .await;
    h.reserve(&uploader()).await;
    h.clock.advance(past_the_cap());

    let report = h.swept().await;
    assert_eq!(report.released, vec![address()]);
    assert_eq!(h.used(&uploader()).await, 0);

    assert_eq!(
        h.swept().await,
        SweepReport::default(),
        "a released reservation is gone, so a second pass releases nothing"
    );
    assert_eq!(h.used(&uploader()).await, 0);
}

#[tokio::test]
async fn a_reservation_inside_its_lifetime_is_not_swept() {
    let h = harness();
    h.reserve(&uploader()).await;
    h.clock
        .advance(crate::store::upload::LIFETIME_CAP - jiff::SignedDuration::from_secs(1));

    assert_eq!(h.swept().await, SweepReport::default());
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
}

#[tokio::test]
async fn a_completed_uploads_charge_is_never_swept() {
    let h = harness();
    h.reserve(&uploader()).await;
    settle(
        &h.context,
        &session("completed", UploadSessionStatus::Completed),
    )
    .await
    .expect("the ledger answers");
    h.clock.advance(past_the_cap());

    assert_eq!(
        h.swept().await,
        SweepReport::default(),
        "a settled charge is not a reservation, so the sweep never lists it"
    );
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
}

#[tokio::test]
async fn a_committed_blob_settles_a_reservation_its_finalizer_left() {
    let h = harness();
    h.reserve(&uploader()).await;
    // Committed, and the finalizer died before settling.
    h.blobs.put(&address(), BYTES).await.expect("stored");
    h.clock.advance(past_the_cap());

    assert_eq!(h.swept().await.settled, vec![address()]);
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
    h.clock.advance(past_the_cap());
    assert_eq!(
        h.swept().await,
        SweepReport::default(),
        "once settled it is an ordinary charge, which only the collector releases"
    );
}

#[tokio::test]
async fn a_live_session_admitted_later_extends_the_reservation() {
    let h = harness();
    h.reserve(&uploader()).await;
    // A second session for the same bytes, opened late in the first one's lifetime.
    h.clock.advance(jiff::SignedDuration::from_hours(20));
    let other = UserId::new("reservation-other".to_owned());
    h.open(session_of(&other, "late", UploadSessionStatus::Uploading))
        .await;
    h.clock.advance(jiff::SignedDuration::from_hours(5));

    assert_eq!(h.swept().await.extended, vec![address()]);
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);

    // The late session expires too, and nothing holds the reservation any more.
    h.clock.advance(past_the_cap());
    assert_eq!(h.swept().await.released, vec![address()]);
    assert_eq!(h.used(&uploader()).await, 0);
}

#[tokio::test]
async fn a_session_opening_as_the_sweep_releases_gets_the_reservation_back() {
    // Opened by the ledger after the sweep's live-session check and before its release.
    let late = Timestamp::from_second(1_800_000_000).expect("in range") + past_the_cap();
    let mut arrival = session("arrival", UploadSessionStatus::Pending);
    arrival.created_at = late;
    arrival.last_progress_at = late;
    let h = racing_harness(Arrival::Session(Box::new(arrival)));
    h.reserve(&uploader()).await;
    h.clock.advance(past_the_cap());

    assert_eq!(h.swept().await.restored, vec![address()]);
    assert_eq!(
        h.used(&uploader()).await,
        BYTES.len() as u64,
        "the session was admitted against the reservation, so it is put back"
    );
}

#[tokio::test]
async fn a_finalizer_whose_reservation_was_swept_charges_its_committed_bytes() {
    let h = harness();
    h.reserve(&uploader()).await;
    h.clock.advance(past_the_cap());
    // The sweep found no blob and released, and then the finalizer committed.
    assert_eq!(h.swept().await.released, vec![address()]);
    h.blobs.put(&address(), BYTES).await.expect("stored");

    settle(
        &h.context,
        &session("late-finalizer", UploadSessionStatus::WaitingForProcessing),
    )
    .await
    .expect("the ledger answers");
    assert_eq!(
        h.used(&uploader()).await,
        BYTES.len() as u64,
        "the committed bytes are charged, never stored free"
    );
    h.clock.advance(past_the_cap());
    assert_eq!(
        h.swept().await,
        SweepReport::default(),
        "and the charge is settled"
    );
}

#[tokio::test]
async fn a_blob_landing_as_the_sweep_releases_is_charged_back() {
    // Committed after the sweep's blob and live-session checks, before its release.
    let h = racing_harness(Arrival::Blob);
    h.reserve(&uploader()).await;
    h.clock.advance(past_the_cap());

    let report = h.swept().await;
    assert_eq!(report.restored, vec![address()]);
    assert!(report.released.is_empty(), "{report:?}");
    assert_eq!(
        h.used(&uploader()).await,
        BYTES.len() as u64,
        "the committed bytes stay charged to the uploader, never stored free"
    );
    h.clock.advance(past_the_cap());
    assert_eq!(
        h.swept().await,
        SweepReport::default(),
        "the charge put back is settled, so no later pass releases it"
    );
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
}

#[tokio::test]
async fn a_failing_ledger_stops_the_sweep_rather_than_reading_the_row_again() {
    let h = racing_harness(Arrival::Refusal);
    let other = UserId::new("reservation-other".to_owned());
    let theirs = ContentAddress::parse(&hash_bytes(b"other bytes").to_hex()).expect("address");
    h.reserve(&uploader()).await;
    crate::quota::reserve_upload(h.context.quota(), &other, &theirs, 7)
        .await
        .expect("the ledger answers");
    h.clock.advance(past_the_cap());

    // A full batch whose row stays expired: without the stop, the pass would list it forever.
    let report = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        h.sweep()
            .with_batch(1)
            .sweep(crate::store::Clock::now(h.clock.as_ref())),
    )
    .await
    .expect("the pass returns")
    .expect("the listing answers");
    assert_eq!(report.failed.len(), 1, "{report:?}");
    assert!(
        report.released.is_empty() && report.restored.is_empty(),
        "{report:?}"
    );
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
    assert_eq!(h.used(&other).await, 7, "the second batch was never read");
}

#[tokio::test]
async fn a_settle_whose_charge_fails_after_a_sweep_is_surfaced() {
    let h = racing_harness(Arrival::Refusal);
    h.reserve(&uploader()).await;
    // The sweep released before the commit: the address is attributed to nobody.
    h.quotas
        .release_attribution(&address())
        .await
        .expect("released");
    h.blobs.put(&address(), BYTES).await.expect("stored");

    assert!(
        settle(
            &h.context,
            &session("late-finalizer", UploadSessionStatus::WaitingForProcessing),
        )
        .await
        .is_err(),
        "bytes nobody is charged for must not complete as if they were"
    );
    assert_eq!(h.used(&uploader()).await, 0);
}

#[tokio::test]
async fn a_settle_the_ledger_cannot_answer_completes_and_leaves_the_reservation_to_the_sweep() {
    let h = racing_harness(Arrival::SettleRefusal);
    h.reserve(&uploader()).await;
    h.blobs.put(&address(), BYTES).await.expect("stored");

    settle(
        &h.context,
        &session("unsettled", UploadSessionStatus::WaitingForProcessing),
    )
    .await
    .expect("a reservation still held completes; the sweep settles it");
    assert_eq!(
        h.used(&uploader()).await,
        BYTES.len() as u64,
        "the reservation still charges the uploader"
    );
    h.clock.advance(past_the_cap());
    assert_eq!(
        h.swept().await.settled,
        vec![address()],
        "the sweep finds the blob and settles the reservation the finalizer could not"
    );
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
}

#[tokio::test]
async fn a_settle_is_idempotent() {
    let h = harness();
    h.reserve(&uploader()).await;
    h.blobs.put(&address(), BYTES).await.expect("stored");
    let record = session("settled-twice", UploadSessionStatus::WaitingForProcessing);

    settle(&h.context, &record)
        .await
        .expect("the ledger answers");
    settle(&h.context, &record)
        .await
        .expect("a re-driven settle answers");
    assert_eq!(
        h.used(&uploader()).await,
        BYTES.len() as u64,
        "settling twice charges once"
    );
}

#[tokio::test]
async fn the_sweep_reads_every_batch() {
    let h = harness();
    let other = UserId::new("reservation-other".to_owned());
    let theirs = ContentAddress::parse(&hash_bytes(b"other bytes").to_hex()).expect("address");
    h.reserve(&uploader()).await;
    crate::quota::reserve_upload(h.context.quota(), &other, &theirs, 7)
        .await
        .expect("the ledger answers");
    h.clock.advance(past_the_cap());

    let report = h
        .sweep()
        .with_batch(1)
        .sweep(crate::store::Clock::now(h.clock.as_ref()))
        .await
        .expect("the sweep answers");
    assert_eq!(report.released.len(), 2);
    assert_eq!(h.used(&uploader()).await, 0);
    assert_eq!(h.used(&other).await, 0);
}

#[tokio::test]
async fn an_applied_collection_pass_sweeps_expired_reservations() {
    let h = harness();
    h.reserve(&uploader()).await;
    h.clock.advance(past_the_cap());
    let housekeeping = UploadHousekeeping::new(h.sessions.clone(), h.sweep());

    crate::gc::ProgressSweep::sweep_progress(
        &housekeeping,
        crate::store::Clock::now(h.clock.as_ref()),
    )
    .await
    .expect("the housekeeping answers");
    assert_eq!(h.used(&uploader()).await, 0);
}

// ===========================================================================================
// Pressure discard
// ===========================================================================================

#[tokio::test]
async fn a_pressure_discard_releases_through_the_one_rule() {
    let h = harness();
    let victim = session("pressured", UploadSessionStatus::Uploading);
    h.open(victim.clone()).await;
    h.reserve(&uploader()).await;

    assert_eq!(
        discard_under_pressure(&h.context, &InMemoryDrops::new(), &victim.upload_id)
            .await
            .expect("answers"),
        Some(Released::Released)
    );
    assert_eq!(h.used(&uploader()).await, 0);
    assert!(
        h.context
            .sessions()
            .read(&victim.upload_id)
            .await
            .expect("answers")
            .is_none()
    );
    assert_eq!(
        discard_under_pressure(&h.context, &InMemoryDrops::new(), &victim.upload_id)
            .await
            .expect("answers"),
        None,
        "a session already discarded releases nothing a second time"
    );
}

/// Open a session `tag` that last progressed `minutes_ago` with `staged` bytes on the stage.
async fn stalled(h: &Harness, tag: &str, minutes_ago: i64, staged: u64) -> UploadId {
    let mut record = session(tag, UploadSessionStatus::Uploading);
    record.last_progress_at =
        crate::store::Clock::now(h.clock.as_ref()) - jiff::SignedDuration::from_mins(minutes_ago);
    record.committed = crate::store::CommittedSet::prefix_of(staged);
    h.open(record.clone()).await;
    h.blobs
        .write_staged(&record.upload_id, 0, &BYTES[..staged as usize])
        .await
        .expect("written");
    record.upload_id
}

/// L2: a full store takes the least recently progressed session first, and no more than the
/// space needs. The survival floor holds, and a session with nothing staged is no help.
#[tokio::test]
async fn pressure_discards_the_least_recently_progressed_until_writes_are_admitted() {
    let h = harness();
    let older = stalled(&h, "older", 180, 10).await;
    let oldest = stalled(&h, "oldest", 240, 10).await;
    let newer = stalled(&h, "newer", 90, 10).await;
    let recent = stalled(&h, "recent", 59, 10).await;
    let empty = stalled(&h, "empty", 300, 0).await;
    let relieve = async || {
        relieve_pressure(&h.context, &InMemoryDrops::new())
            .await
            .expect("answers")
    };

    assert!(
        relieve().await.is_empty(),
        "a store with room discards nothing"
    );

    h.blobs.fill_at(25);
    assert_eq!(relieve().await, [oldest, older]);
    assert!(relieve().await.is_empty(), "writes are admitted again");

    h.blobs.fill_at(1);
    assert_eq!(
        relieve().await,
        [newer],
        "and the floor keeps the last hour's"
    );
    for kept in [recent, empty] {
        assert!(
            h.sessions.read(&kept).await.expect("answers").is_some(),
            "{kept} survives"
        );
    }
}

#[tokio::test]
async fn a_pressure_discard_keeps_the_reservation_of_stored_bytes() {
    let h = harness();
    let victim = session("pressured-stored", UploadSessionStatus::Uploading);
    h.open(victim.clone()).await;
    h.reserve(&uploader()).await;
    h.blobs.put(&address(), BYTES).await.expect("stored");

    assert_eq!(
        discard_under_pressure(&h.context, &InMemoryDrops::new(), &victim.upload_id)
            .await
            .expect("answers"),
        Some(Released::BytesStored)
    );
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
}

#[tokio::test]
async fn a_pressure_discard_leaves_a_claimed_session_to_its_finalizer() {
    let h = harness();
    let claimed = session("pressured-claimed", UploadSessionStatus::Uploading);
    h.open(claimed.clone()).await;
    h.reserve(&uploader()).await;
    h.context
        .sessions()
        .claim_finalize(&claimed.upload_id)
        .await
        .expect("claimed");

    assert_eq!(
        discard_under_pressure(&h.context, &InMemoryDrops::new(), &claimed.upload_id)
            .await
            .expect("answers"),
        None
    );
    assert_eq!(h.used(&uploader()).await, BYTES.len() as u64);
}

/// A one-file link whose only slot a guest's admission spent on `record`, held as a pending
/// deposit, as the drop create route leaves it. Returns the link's opaque id.
async fn spent_link(drops: &dyn DropStore, record: &UploadSessionRecord) -> String {
    let opaque_id = "0123456789abcdef0123456789abcdef".to_owned();
    let provisioned = drops
        .provision(UploadLinkRecord {
            opaque_id: opaque_id.clone(),
            owner_id: uploader(),
            drop_pubkey: vec![1; 32],
            crypto_suite_id: 1,
            protocol_version: "2026-08-29".to_owned(),
            caps: LinkCaps {
                max_file_count: Some(1),
                ..LinkCaps::default()
            },
            passphrase_verifier: None,
            used_bytes: 0,
            used_files: 0,
            revoked_at: None,
        })
        .await
        .expect("the drop store answers");
    assert!(matches!(provisioned, LinkProvisionOutcome::Provisioned));
    let at = Timestamp::from_second(1_800_000_000).expect("in range");
    assert!(matches!(
        drops
            .charge(&opaque_id, record.total_size, at)
            .await
            .expect("answers"),
        Admission::Admitted { .. }
    ));
    drops
        .reserve(
            PendingDeposit {
                drop_id: format!("drop-{}", record.upload_id),
                opaque_id: opaque_id.clone(),
                owner_id: uploader(),
                kem_ct: vec![9; 64],
                content_type: "image/jpeg".to_owned(),
                suggested_filename: None,
                size: record.total_size,
            },
            &record.upload_id,
        )
        .await
        .expect("reserved");
    opaque_id
}

/// A suspended account's guest drop, failed when the holder of its address lets go, gives its
/// link the slot back with the quota: its stage goes, so no later pass would find it.
#[tokio::test]
async fn a_suspended_owners_guest_drop_gives_its_link_the_slot_back() {
    let h = harness();
    let other = UserId::new("reservation-other".to_owned());
    h.charge(&uploader()).await;
    h.suspend(&other).await;
    let mut theirs = session_of(&other, "their-drop", UploadSessionStatus::Uploading);
    theirs.manifest_envelope = String::new();
    h.open(theirs.clone()).await;
    let link = spent_link(h.context.drops(), &theirs).await;

    release(
        &h.context,
        &session("cancelled", UploadSessionStatus::Pending),
    )
    .await
    .expect("answers");

    assert_eq!(
        h.status(&theirs.upload_id).await.0,
        UploadSessionStatus::FailedProcessing
    );
    assert!(h.unstaged(&theirs.upload_id).await);
    let at = Timestamp::from_second(1_800_000_000).expect("in range");
    assert!(
        matches!(
            h.context
                .drops()
                .charge(&link, 1, at)
                .await
                .expect("answers"),
            Admission::Admitted { .. }
        ),
        "the link's one slot is usable again"
    );
}

/// A chunk refused after another one completed the drop leaves it to the deposit that was claimed:
/// its stage, its declaration and its link's slot are the depositor's to spend.
#[tokio::test]
async fn a_refused_chunk_leaves_a_claimed_drop_to_its_depositor() {
    let h = harness();
    let drops = crate::drop::DropContext::new(Arc::new(InMemoryDrops::new()), h.context.clone());
    let mut record = session("claimed-drop", UploadSessionStatus::Uploading);
    record.manifest_envelope = String::new();
    h.open(record.clone()).await;
    let link = spent_link(drops.drops(), &record).await;
    h.context
        .sessions()
        .claim_finalize(&record.upload_id)
        .await
        .expect("answers");

    crate::drop::deposit::refused(&drops, &record.upload_id, "error.upload.size_exceeded").await;

    assert_eq!(
        h.status(&record.upload_id).await,
        (UploadSessionStatus::WaitingForProcessing, None)
    );
    let at = Timestamp::from_second(1_800_000_000).expect("in range");
    assert_eq!(
        drops.drops().charge(&link, 1, at).await.expect("answers"),
        Admission::CapExhausted
    );
    assert!(!h.unstaged(&record.upload_id).await, "its stage is kept");
}

#[tokio::test]
async fn a_pressure_discarded_guest_drop_gives_its_link_the_slot_back() {
    let h = harness();
    let drops = InMemoryDrops::new();
    let mut victim = session("pressured-drop", UploadSessionStatus::Uploading);
    victim.manifest_envelope = String::new();
    h.open(victim.clone()).await;
    h.reserve(&uploader()).await;
    let link = spent_link(&drops, &victim).await;
    let at = Timestamp::from_second(1_800_000_000).expect("in range");
    assert_eq!(
        drops.charge(&link, 1, at).await.expect("answers"),
        Admission::CapExhausted,
        "the link's one slot is spent"
    );

    assert_eq!(
        discard_under_pressure(&h.context, &drops, &victim.upload_id)
            .await
            .expect("answers"),
        Some(Released::Released)
    );
    assert_eq!(
        h.used(&uploader()).await,
        0,
        "the owner's quota is given back"
    );
    assert_eq!(
        drops
            .take_reservation(&victim.upload_id)
            .await
            .expect("answers"),
        None,
        "the held declaration is taken"
    );
    assert!(
        matches!(
            drops.charge(&link, 1, at).await.expect("answers"),
            Admission::Admitted { .. }
        ),
        "the link's one slot is usable again"
    );
}

#[tokio::test]
async fn a_pressure_discarded_album_session_asks_nothing_of_the_drop_store() {
    let h = harness();
    let drops = InMemoryDrops::new();
    let victim = session("pressured-album", UploadSessionStatus::Uploading);
    h.open(victim.clone()).await;
    h.reserve(&uploader()).await;
    let link = spent_link(&drops, &victim).await;

    discard_under_pressure(&h.context, &drops, &victim.upload_id)
        .await
        .expect("answers");
    assert!(
        drops
            .take_reservation(&victim.upload_id)
            .await
            .expect("answers")
            .is_some(),
        "an album session's discard leaves the drop store alone"
    );
    let at = Timestamp::from_second(1_800_000_000).expect("in range");
    assert_eq!(
        drops.charge(&link, 1, at).await.expect("answers"),
        Admission::CapExhausted
    );
}
