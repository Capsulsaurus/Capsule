//! The one suite every adapter must pass.
//!
//! # Why this is the deliverable, not the tests
//!
//! It lives in `src/`, not in `tests/`, because it is part of the contract: a port is only
//! worth having if "the in-memory double behaves like Postgres" is *asserted* rather than
//! assumed, and an assertion that lives in one crate's test directory cannot be run against an
//! adapter written elsewhere. Everything here is generic over [`Harness`], so it costs nothing
//! in a binary that never instantiates it, and a container-backed smoke test is one
//! [`run_all`] call.
//!
//! It is also what lets the rest of the Kynos rebuild be tested without live infrastructure —
//! the framework's acceptance gap. The in-memory adapter is
//! only a legitimate stand-in for Postgres to the extent it passes this.
//!
//! # What is asserted, and what cannot be
//!
//! Two of the three properties are *type-level* and have no runtime case here, by
//! design — a test for them would be a test that the code compiles:
//!
//! - **No operation takes an arbitrary serializable payload.** There is no `T: Serialize` in
//!   [`super`]; a violation is a compile error in the port, not a failure here.
//! - **TTL is not an argument.** No method accepts one. What *is* asserted is the consequence:
//!   every store expires its records at its own `ttl()`, so an adapter that quietly ignores
//!   TTL — as the Salvo in-memory double did — fails.
//!
//! The third is asserted here, repeatedly and from both directions: a session record and its
//! per-user index entry are one fact. See
//! [`closing_one_session_removes_it_from_the_user_listing`],
//! [`revoke_all_reports_only_sessions_actually_removed`] and
//! [`an_expired_session_leaves_no_listing_entry_behind`].
//!
//! # Reusing a harness
//!
//! Every case scopes its identifiers to itself, so cases may share one harness and
//! [`run_all`] does. A case may move the harness clock forward and never moves it back.

use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::auth::{AuthStateStore, CohortStore, SessionRecord};
use super::ceremony::{
    ChallengeStore, ChannelStore, DEVICE_SLOW_DOWN_STEP, DevicePollSlot, Direction, DrainOutcome,
    EnrollmentStore, MAILBOX_CAPACITY, OidcAuthorizationStore, OidcDeviceStore,
    PendingAuthorization, PendingDeviceAuthorization, PendingEnrollment, RelayChannel,
    RelayOutcome, RelayPayload, RevokeAllChallenge,
};
use super::ids::{
    AssetId, ChallengeToken, ChannelId, DeviceCode, EnrollmentCode, LineageId, OidcDeviceHandle,
    OidcNonce, OidcState, OwnerId, PkceVerifier, SessionId, UploadId, UserId,
};
use super::upload::{
    BlobRole, CommittedRange, CommittedSet, FinalizeClaim, UnclaimedDiscard, UnclaimedFail,
    UploadSessionRecord, UploadSessionStatus, UploadSessionStore,
};
use super::{StoreError, StoreFuture, deadline};

/// The durable device-cohort map, on its own.
///
/// Split out of [`Harness`] because [`CohortStore`] is the one port in this module that does
/// **not** expire. Everything else here is expiring state — sessions, upload progress, four
/// ceremonies — and the cohort map deliberately outlives all of it: a cohort becomes worth
/// knowing exactly when the sessions that carried it have expired. A harness for the cohort map
/// alone therefore needs no expiring store at all.
///
/// `advance` rides along rather than staying on [`Harness`], for the same reason: a cohort case
/// asserts the map does *not* expire, and a suite that could not move time could not assert it.
pub trait CohortHarness: Send + Sync {
    /// The durable device-cohort map under test.
    fn cohorts(&self) -> &dyn CohortStore;

    /// Move every store in this harness `by` forward in its own time.
    ///
    /// The seam that keeps the suite backend-agnostic. The deterministic double advances a
    /// manual clock; a Postgres-backed harness does too, or sleeps, or resets its stores with a
    /// lifetime short enough to wait out — and for a store with no TTL at all it is legitimately
    /// a no-op, because there is nothing to move.
    fn advance(&self, by: SignedDuration) -> StoreFuture<'_, ()>;
}

/// The six volatile stores under test, plus the time seam it inherits.
///
/// `Harness` extends [`CohortHarness`] rather than restating `advance`, so one deterministic
/// double still implements both and [`run_all`] still runs every case in this module against it.
pub trait Harness: CohortHarness {
    /// The authentication-state store under test.
    fn auth(&self) -> &dyn AuthStateStore;
    /// The upload-session store under test.
    fn uploads(&self) -> &dyn UploadSessionStore;
    /// The revoke-all challenge store under test.
    fn challenges(&self) -> &dyn ChallengeStore;
    /// The device-enrollment store under test.
    fn enrollments(&self) -> &dyn EnrollmentStore;
    /// The enrollment relay-channel store under test.
    fn channels(&self) -> &dyn ChannelStore;
    /// The pending OIDC authorization store under test.
    fn oidc_authorizations(&self) -> &dyn OidcAuthorizationStore;
    /// The pending OIDC device authorization store under test (issue #635).
    fn oidc_devices(&self) -> &dyn OidcDeviceStore;

    /// The instant the stores under test currently read as now.
    ///
    /// For the one case whose deadline is measured from a record's own timestamp rather than
    /// from the store's clock: [`restoring_a_session_keeps_its_original_deadline`] must stamp
    /// its record with the instant it is opened at, or the restore would compute a deadline
    /// unrelated to the window the open granted.
    fn now(&self) -> Timestamp;
}

/// Unwrap a store result, failing with the operation that was expected to work.
fn ok<T>(result: Result<T, StoreError>, operation: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming adapter must succeed at {operation}: {error}"),
    }
}

/// Unwrap an expected-present value.
fn present<T>(value: Option<T>, what: &str) -> T {
    match value {
        Some(value) => value,
        None => panic!("{what} must be present"),
    }
}

/// A readable base instant for record timestamps, independent of the harness clock.
fn base() -> Timestamp {
    deadline(
        Timestamp::UNIX_EPOCH,
        SignedDuration::from_secs(1_700_000_000),
    )
}

/// One nanosecond — the smallest step either side of an expiry boundary.
fn tick() -> SignedDuration {
    SignedDuration::from_nanos(1)
}

/// A session for `user` opened `offset` seconds after [`base`].
fn session(case: &str, tag: &str, user: &str, offset: i64) -> SessionRecord {
    let created_at = deadline(base(), SignedDuration::from_secs(offset));
    SessionRecord {
        session_id: SessionId::new(format!("{case}-sid-{tag}")),
        user_id: UserId::new(format!("{case}-{user}")),
        lineage: LineageId::new(format!("{case}-lineage-{tag}")),
        rotated_from: Some(SessionId::new(format!("{case}-sid-before-{tag}"))),
        created_at,
        authenticated_at: created_at,
        signed_in_at: created_at,
        last_active_at: created_at,
        user_agent: Some(format!("agent-{tag}")),
        ip_address: Some("203.0.113.7".to_owned()),
        cohort_hash: Some(format!("cohort-{tag}")),
        device_id: Some(Uuid::from_u128(0x1f2e_3d4c_5b6a_4978_8899_aabb_ccdd_eeff)),
    }
}

/// An upload session for `uploader` created `offset` seconds after [`base`].
fn upload(case: &str, tag: &str, uploader: &str, offset: i64) -> UploadSessionRecord {
    let created_at = deadline(base(), SignedDuration::from_secs(offset));
    UploadSessionRecord {
        upload_id: UploadId::new(format!("{case}-up-{tag}")),
        asset_id: AssetId::new(format!("{case}-asset-{tag}")),
        owner_id: OwnerId::new(format!("{case}-owner")),
        upload_user_id: UserId::new(format!("{case}-{uploader}")),
        album_id: None,
        content_type: Some("application/octet-stream".to_owned()),
        expected_hash: "a".repeat(64),
        crypto_suite_id: 1,
        protocol_version: "2026-08-29".to_owned(),
        blob_role: BlobRole::Original,
        intent_id: None,
        manifest_envelope: format!("{{\"tag\":\"{tag}\"}}"),
        committed: CommittedSet::default(),
        in_flight_cap: 4,
        total_size: 8192,
        status: UploadSessionStatus::Pending,
        failure_code: None,
        created_at,
        last_progress_at: created_at,
    }
}

/// A pending authorization for `case`, begun `offset` seconds after [`base`].
fn pending(case: &str, offset: i64) -> PendingAuthorization {
    PendingAuthorization {
        nonce: OidcNonce::new(format!("{case}-nonce")),
        verifier: PkceVerifier::new(format!("{case}-verifier")),
        redirect_uri: format!("http://127.0.0.1:4242/{case}"),
        binding_challenge: format!("{case}-binding"),
        reauthenticates: Some(LineageId::new(format!("{case}-lineage"))),
        issued_at: deadline(base(), SignedDuration::from_secs(offset)),
    }
}

/// The interval every device case polls at: well inside the one-minute harness lifetime with
/// room for a `slow_down` or two on top.
const DEVICE_INTERVAL: SignedDuration = SignedDuration::from_secs(5);

/// A pending device authorization for `case`.
fn device(case: &str) -> PendingDeviceAuthorization {
    PendingDeviceAuthorization {
        device_code: DeviceCode::new(format!("{case}-device-code")),
        binding_challenge: format!("{case}-binding"),
        interval: DEVICE_INTERVAL,
        issued_at: base(),
    }
}

/// Begin `case`'s device authorization and return its handle.
async fn begin_device(h: &dyn Harness, case: &str) -> OidcDeviceHandle {
    let handle = OidcDeviceHandle::new(format!("{case}-handle"));
    ok(
        h.oidc_devices().begin(&handle, device(case)).await,
        "begin a device authorization",
    );
    handle
}

// ===========================================================================================
// AuthStateStore
// ===========================================================================================

/// Every field of a session survives a write and a read.
pub async fn session_round_trips_every_field(h: &dyn Harness) {
    let store = h.auth();
    let record = session("round-trip", "a", "user", 0);

    ok(store.open_session(record.clone()).await, "open_session");
    let read = present(
        ok(store.read_session(&record.session_id).await, "read_session"),
        "a session just opened",
    );

    assert_eq!(read, record, "a session must round-trip unchanged");
}

/// An id that was never opened reads as absent, not as an error.
pub async fn reading_an_unknown_session_is_none(h: &dyn Harness) {
    let missing = SessionId::new("unknown-sid-never-opened");
    assert_eq!(
        ok(h.auth().read_session(&missing).await, "read_session"),
        None,
        "an unknown session is absent, not a failure"
    );
}

/// A user's listing is ordered oldest-first and contains only that user's sessions.
pub async fn user_listing_is_ordered_and_scoped(h: &dyn Harness) {
    let store = h.auth();
    let later = session("listing", "later", "user-a", 200);
    let earlier = session("listing", "earlier", "user-a", 100);
    let other = session("listing", "other", "user-b", 150);

    // Written newest-first so a store that simply echoes insertion order fails.
    ok(store.open_session(later.clone()).await, "open_session");
    ok(store.open_session(earlier.clone()).await, "open_session");
    ok(store.open_session(other.clone()).await, "open_session");

    let listed = ok(
        store.sessions_for_user(&earlier.user_id).await,
        "sessions_for_user",
    );
    assert_eq!(
        listed,
        vec![earlier, later],
        "a user's sessions list oldest-first and never include another user's"
    );

    let listed_other = ok(
        store.sessions_for_user(&other.user_id).await,
        "sessions_for_user",
    );
    assert_eq!(
        listed_other,
        vec![other],
        "the other user sees only its own"
    );
}

/// Closing a session removes it from the user's listing too.
///
/// This is the bug the port exists to make unrepresentable: the Salvo `revoke_session` deleted
/// the record and left the id in `capsule:user_sessions:<user>`.
pub async fn closing_one_session_removes_it_from_the_user_listing(h: &dyn Harness) {
    let store = h.auth();
    let kept = session("close-one", "kept", "user", 0);
    let closed = session("close-one", "closed", "user", 10);

    ok(store.open_session(kept.clone()).await, "open_session");
    ok(store.open_session(closed.clone()).await, "open_session");

    let removed = ok(
        store.close_session(&closed.session_id).await,
        "close_session",
    );
    assert_eq!(
        removed,
        Some(closed.clone()),
        "closing returns the record it removed"
    );

    assert_eq!(
        ok(store.read_session(&closed.session_id).await, "read_session"),
        None,
        "the closed session's record is gone"
    );
    assert_eq!(
        ok(
            store.sessions_for_user(&kept.user_id).await,
            "sessions_for_user"
        ),
        vec![kept],
        "and so is its entry in the user's listing — the record and the index are one fact"
    );
}

/// A revoke-all reports exactly the sessions it removed.
///
/// The Salvo shape counted index entries, so every prior refresh added a phantom device to the
/// "signed out N devices" the user was shown.
pub async fn revoke_all_reports_only_sessions_actually_removed(h: &dyn Harness) {
    let store = h.auth();
    let first = session("revoke-all", "first", "user-a", 0);
    let second = session("revoke-all", "second", "user-a", 10);
    let refreshed_away = session("revoke-all", "stale", "user-a", 20);
    let untouched = session("revoke-all", "other-user", "user-b", 30);

    for record in [&first, &second, &refreshed_away, &untouched] {
        ok(store.open_session(record.clone()).await, "open_session");
    }
    let signed_in = ok(store.users_with_sessions().await, "users_with_sessions");
    for user in [&first.user_id, &untouched.user_id] {
        assert_eq!(
            signed_in.iter().filter(|held| *held == user).count(),
            1,
            "an account with a live session is listed once"
        );
    }
    // The refresh path: one session closed individually before the revoke-all runs.
    ok(
        store.close_session(&refreshed_away.session_id).await,
        "close_session",
    );

    let revoked = ok(
        store.close_all_for_user(&first.user_id).await,
        "close_all_for_user",
    );
    assert_eq!(
        revoked,
        vec![first.clone(), second],
        "a revoke-all returns the sessions it actually removed, not index residue"
    );

    assert!(
        ok(
            store.sessions_for_user(&first.user_id).await,
            "sessions_for_user"
        )
        .is_empty(),
        "nothing is left for the user"
    );
    assert!(
        ok(
            store.close_all_for_user(&first.user_id).await,
            "close_all_for_user"
        )
        .is_empty(),
        "a second revoke-all removes nothing and reports nothing"
    );
    let signed_in = ok(store.users_with_sessions().await, "users_with_sessions");
    assert!(!signed_in.contains(&first.user_id));
    assert!(signed_in.contains(&untouched.user_id));
    assert_eq!(
        ok(
            store.sessions_for_user(&untouched.user_id).await,
            "sessions_for_user"
        ),
        vec![untouched],
        "another user's sessions are untouched"
    );
}

/// Closing an id that is not open removes nothing and reports nothing.
pub async fn closing_an_unknown_session_removes_nothing(h: &dyn Harness) {
    let store = h.auth();
    let live = session("close-unknown", "live", "user", 0);
    ok(store.open_session(live.clone()).await, "open_session");

    let missing = SessionId::new("close-unknown-sid-never-opened");
    assert_eq!(
        ok(store.close_session(&missing).await, "close_session"),
        None,
        "closing an unknown session removes nothing"
    );
    assert_eq!(
        ok(
            store.sessions_for_user(&live.user_id).await,
            "sessions_for_user"
        ),
        vec![live],
        "and disturbs nothing"
    );
}

/// Re-opening a live session id replaces the record without duplicating the listing.
pub async fn reopening_a_session_id_does_not_duplicate_the_listing(h: &dyn Harness) {
    let store = h.auth();
    let first = session("reopen", "a", "user", 0);
    let mut again = first.clone();
    again.user_agent = Some("a-different-agent".to_owned());

    ok(store.open_session(first.clone()).await, "open_session");
    ok(store.open_session(again.clone()).await, "open_session");

    assert_eq!(
        ok(
            store.sessions_for_user(&first.user_id).await,
            "sessions_for_user"
        ),
        vec![again],
        "one id is one session however many times it is written"
    );
}

/// A touch records activity and does not extend the session's life.
pub async fn touching_a_session_records_activity_without_extending_its_life(h: &dyn Harness) {
    let store = h.auth();
    let record = session("touch", "a", "user", 0);
    let ttl = store.ttl();
    ok(store.open_session(record.clone()).await, "open_session");

    ok(
        h.advance(ttl - tick()).await,
        "advance to just inside the window",
    );

    let seen_at = deadline(base(), SignedDuration::from_secs(5));
    let touched = present(
        ok(
            store.touch_session(&record.session_id, seen_at).await,
            "touch_session",
        ),
        "a live session",
    );
    assert_eq!(touched.last_active_at, seen_at, "activity is recorded");
    assert_eq!(
        touched.created_at, record.created_at,
        "a touch does not rewrite when the session opened"
    );

    ok(h.advance(tick()).await, "advance past the window");
    assert_eq!(
        ok(store.read_session(&record.session_id).await, "read_session"),
        None,
        "the lifetime is absolute: a touch must not slide the expiry"
    );
    assert_eq!(
        ok(
            store.touch_session(&record.session_id, seen_at).await,
            "touch_session"
        ),
        None,
        "and touching an expired session finds nothing"
    );
}

/// An expired session leaves neither a record nor a listing entry.
///
/// The two halves had independent TTLs in the Salvo adapter — the record's `SET EX` and the
/// index's `EXPIRE`, refreshed on different events — so this is where the split leaked even
/// when every call site was correct.
pub async fn an_expired_session_leaves_no_listing_entry_behind(h: &dyn Harness) {
    let store = h.auth();
    let record = session("expiry", "a", "user", 0);
    let ttl = store.ttl();
    ok(store.open_session(record.clone()).await, "open_session");

    ok(h.advance(ttl).await, "advance to the expiry");

    assert_eq!(
        ok(store.read_session(&record.session_id).await, "read_session"),
        None,
        "an expired session's record is gone"
    );
    assert!(
        ok(
            store.sessions_for_user(&record.user_id).await,
            "sessions_for_user"
        )
        .is_empty(),
        "an expired session leaves no listing entry"
    );
    assert!(
        ok(
            store.close_all_for_user(&record.user_id).await,
            "close_all_for_user"
        )
        .is_empty(),
        "and a revoke-all cannot count one"
    );
}

/// A lineage past its hard cap, re-opened beside a live one of the same user, leaves the live
/// one listed and revocable.
///
/// The two lineages carry different caps, so the past-cap record's remaining life is nil while
/// the live one has a whole window. The per-user listing is shared by both: the one opened last
/// must not shorten it, or `sessions_for_user` and `close_all_for_user` (revoke-all, a password
/// change) would miss a session that is still honoured.
pub async fn a_past_cap_lineage_does_not_hide_a_live_one(h: &dyn Harness) {
    let store = h.auth();
    let live = session("cap-index", "live", "user", 0);
    let mut past_cap = session("cap-index", "past", "user", 1);
    // Before any harness clock: the cap has passed whatever "now" the store reads.
    past_cap.signed_in_at = Timestamp::MIN;
    past_cap.authenticated_at = Timestamp::MIN;

    ok(store.open_session(live.clone()).await, "open_session");
    ok(store.open_session(past_cap.clone()).await, "open_session");

    assert_eq!(
        ok(
            store.read_session(&past_cap.session_id).await,
            "read_session"
        ),
        None,
        "a lineage past its cap is stored already expired"
    );
    assert_eq!(
        ok(
            store.sessions_for_user(&live.user_id).await,
            "sessions_for_user"
        ),
        vec![live.clone()],
        "the live lineage is still listed"
    );
    assert_eq!(
        ok(
            store.close_all_for_user(&live.user_id).await,
            "close_all_for_user"
        ),
        vec![live],
        "and a revoke-all still reaches it"
    );
}

/// `successor` takes `record`'s place in its lineage.
fn successor_of(record: &SessionRecord, tag: &str) -> SessionRecord {
    SessionRecord {
        session_id: SessionId::new(format!("{}-{tag}", record.session_id)),
        rotated_from: Some(record.session_id.clone()),
        ..record.clone()
    }
}

/// A rotation swaps one session for its successor, once: a second one on the same session opens
/// nothing.
pub async fn a_session_rotates_once(h: &dyn Harness) {
    let store = h.auth();
    let first = session("rotate", "a", "user", 0);
    ok(store.open_session(first.clone()).await, "open it");
    let (one, two) = tokio::join!(
        store.rotate_session(&first.session_id, successor_of(&first, "one")),
        store.rotate_session(&first.session_id, successor_of(&first, "two")),
    );
    let (one, two) = (ok(one, "rotate it"), ok(two, "rotate it again"));
    assert!(one ^ two, "exactly one of two racing rotations lands");
    let winner = successor_of(&first, if one { "one" } else { "two" });
    assert_eq!(
        ok(store.sessions_for_user(&first.user_id).await, "list them"),
        vec![winner.clone()],
        "the presented session is gone and one successor stands"
    );
    assert_eq!(
        ok(store.read_session(&winner.session_id).await, "read it"),
        Some(winner)
    );
}

/// A re-authentication that lands after a refresh read the session, and before it rotates it,
/// survives the rotation.
pub async fn a_rotation_keeps_a_re_authentication_it_did_not_read(h: &dyn Harness) {
    let store = h.auth();
    let read = session("rotate-fresh", "a", "user", 0);
    ok(store.open_session(read.clone()).await, "open it");
    let proved = read.authenticated_at + SignedDuration::from_secs(90);
    present(
        ok(
            store.mark_authenticated(&read.session_id, proved).await,
            "re-authenticate",
        ),
        "the live session it marks",
    );

    let successor = successor_of(&read, "next");
    assert!(ok(
        store
            .rotate_session(&read.session_id, successor.clone())
            .await,
        "rotate it"
    ));
    assert_eq!(
        ok(store.read_session(&successor.session_id).await, "read it"),
        Some(SessionRecord {
            authenticated_at: proved,
            ..successor
        })
    );
}

/// Closing a lineage ends every session of it and no other sign-in's, and a rotation that lost
/// to it opens nothing.
pub async fn closing_a_lineage_ends_its_sessions_and_no_others(h: &dyn Harness) {
    let store = h.auth();
    let first = session("close-lineage", "a", "user", 0);
    let other = session("close-lineage", "b", "user", 1);
    ok(store.open_session(first.clone()).await, "open it");
    ok(store.open_session(other.clone()).await, "open another");

    let successor = successor_of(&first, "next");
    let (closed, rotated) = tokio::join!(
        store.close_lineage(&first.lineage),
        store.rotate_session(&first.session_id, successor.clone()),
    );
    let (closed, rotated) = (ok(closed, "close the lineage"), ok(rotated, "rotate it"));
    let expected = if rotated { successor } else { first.clone() };
    assert_eq!(closed, vec![expected], "whichever came first, it is ended");
    assert_eq!(
        ok(store.sessions_for_user(&first.user_id).await, "list them"),
        vec![other]
    );
    assert_eq!(
        ok(store.close_lineage(&first.lineage).await, "close it again"),
        vec![]
    );
}

/// A lineage is found by its id through a rotation, and by nothing once it has ended.
pub async fn a_lineage_is_read_through_its_live_session(h: &dyn Harness) {
    let store = h.auth();
    let first = session("lineage", "a", "user", 0);
    let stranger = session("lineage", "b", "user", 0);
    ok(store.open_session(first.clone()).await, "open the first");
    ok(store.open_session(stranger).await, "open another sign-in");
    assert_eq!(
        ok(
            store.session_of_lineage(&first.lineage).await,
            "read the lineage"
        ),
        Some(first.clone())
    );

    ok(store.close_session(&first.session_id).await, "close it");
    let successor = SessionRecord {
        session_id: SessionId::new("lineage-sid-successor"),
        ..first.clone()
    };
    ok(
        store.open_session(successor.clone()).await,
        "open its successor",
    );
    assert_eq!(
        ok(
            store.session_of_lineage(&first.lineage).await,
            "read the rotated lineage"
        ),
        Some(successor.clone())
    );

    ok(store.close_session(&successor.session_id).await, "end it");
    assert_eq!(
        ok(
            store.session_of_lineage(&first.lineage).await,
            "read the ended lineage"
        ),
        None,
        "another sign-in of the same account is not this lineage"
    );
}

/// A session closed and restored dies when the window it was opened under closes, not a
/// window after the restore.
///
/// A restore is not an issuance — a password change closes every session of the account and
/// puts the caller's back — so it must not slide the window: the record lives exactly as long
/// as the refresh token minted when it was opened. The step is a microsecond rather than a
/// nanosecond tick because the Postgres read gate compares microseconds, and the harness clock may
/// sit between two of them by the time this case runs.
pub async fn restoring_a_session_keeps_its_original_deadline(h: &dyn Harness) {
    let store = h.auth();
    let ttl = store.ttl();
    let step = SignedDuration::from_micros(1);
    let opened_at = h.now();
    let record = SessionRecord {
        created_at: opened_at,
        authenticated_at: opened_at,
        signed_in_at: opened_at,
        last_active_at: opened_at,
        ..session("restore", "a", "user", 0)
    };
    ok(store.open_session(record.clone()).await, "open_session");

    let elapsed = ttl / 2;
    ok(h.advance(elapsed).await, "advance into the window");
    let closed = present(
        ok(
            store.close_session(&record.session_id).await,
            "close_session",
        ),
        "the live session it closes",
    );
    ok(store.restore_session(closed).await, "restore_session");
    assert_eq!(
        ok(store.read_session(&record.session_id).await, "read_session"),
        Some(record.clone()),
        "a restored session is the record that was closed"
    );

    ok(
        h.advance(ttl - elapsed - step).await,
        "advance to just inside the original window",
    );
    assert_eq!(
        ok(store.read_session(&record.session_id).await, "read_session"),
        Some(record.clone()),
        "just inside the original window the restored session is live"
    );

    ok(h.advance(step).await, "advance to the original deadline");
    assert_eq!(
        ok(store.read_session(&record.session_id).await, "read_session"),
        None,
        "a restore must not slide the window it was opened under"
    );
    assert!(
        ok(
            store.sessions_for_user(&record.user_id).await,
            "sessions_for_user"
        )
        .is_empty(),
        "and the expired restore leaves no listing entry"
    );
}

// ===========================================================================================
// UploadSessionStore
// ===========================================================================================

/// Every field of an upload session survives a write and a read.
pub async fn upload_session_round_trips_every_field(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("up-round-trip", "a", "uploader", 0);

    ok(store.open(record.clone()).await, "open");
    let read = present(
        ok(store.read(&record.upload_id).await, "read"),
        "an upload session just opened",
    );

    assert_eq!(read, record, "an upload session must round-trip unchanged");
    assert_eq!(
        ok(
            store
                .read(&UploadId::new("up-round-trip-never-opened"))
                .await,
            "read"
        ),
        None,
        "an unknown upload session is absent, not a failure"
    );
}

/// The uploader listing is ordered oldest-first and scoped to the resuming party.
pub async fn uploader_listing_is_ordered_and_scoped(h: &dyn Harness) {
    let store = h.uploads();
    let later = upload("up-listing", "later", "uploader-a", 200);
    let earlier = upload("up-listing", "earlier", "uploader-a", 100);
    let other = upload("up-listing", "other", "uploader-b", 150);

    ok(store.open(later.clone()).await, "open");
    ok(store.open(earlier.clone()).await, "open");
    ok(store.open(other.clone()).await, "open");

    assert_eq!(
        ok(
            store.sessions_for_uploader(&earlier.upload_user_id).await,
            "sessions_for_uploader"
        ),
        vec![earlier, later],
        "an uploader's resumable sessions list oldest-first"
    );
    assert_eq!(
        ok(
            store.sessions_for_uploader(&other.upload_user_id).await,
            "sessions_for_uploader"
        ),
        vec![other],
        "and never include another uploader's"
    );
}

/// An active session is the promise that bytes are coming; a terminal one is not.
///
/// The promise belongs to the **uploader** (#462). The helper files every session under a
/// `{case}-owner` distinct from its `{case}-{uploader}`, which is the shape of a writer member's
/// upload into the album owner's album — and the owner is not the one whose device waits.
pub async fn a_pending_address_is_uploader_scoped_and_ends_with_the_session(h: &dyn Harness) {
    let store = h.uploads();
    let mine = upload("pending-addr", "mine", "uploader-a", 0);
    let hash = mine.expected_hash.clone();
    let uploader = mine.upload_user_id.clone();
    ok(store.open(mine.clone()).await, "open");

    assert_eq!(
        ok(
            store.pending_for_address(&uploader, &hash).await,
            "pending_for_address"
        ),
        Some(mine.upload_id.clone()),
        "an active session declaring the hash is the promise that its bytes are coming"
    );

    // The owner the session is filed under is not the uploader, and is not answered: it is
    // another account's transfer, however much the owner will end up holding its result.
    let filed_under = UserId::new(mine.owner_id.as_str());
    assert_ne!(
        filed_under, uploader,
        "the case needs owner and uploader apart"
    );
    assert_eq!(
        ok(
            store.pending_for_address(&filed_under, &hash).await,
            "pending_for_address"
        ),
        None,
        "the promise is keyed on the uploader, not on the owner the session is filed under"
    );

    // Another account uploading the same bytes is not this account's answer. The scope is what
    // keeps the serve path's transient status from reporting on somebody else's upload.
    let stranger = UserId::new("someone-else");
    assert_eq!(
        ok(
            store.pending_for_address(&stranger, &hash).await,
            "pending_for_address"
        ),
        None,
        "the promise is scoped to the account that made it"
    );

    // A hash nobody declared was never promised.
    assert_eq!(
        ok(
            store.pending_for_address(&uploader, &"f".repeat(64)).await,
            "pending_for_address"
        ),
        None,
        "an undeclared hash is not pending"
    );

    // And the promise ends when the session leaves the active states — a completed session's
    // bytes are committed, a failed one's are not coming, and neither is "still uploading".
    present(
        ok(
            store
                .set_status(&mine.upload_id, UploadSessionStatus::Completed)
                .await,
            "set_status",
        ),
        "set_status",
    );
    assert_eq!(
        ok(
            store.pending_for_address(&uploader, &hash).await,
            "pending_for_address"
        ),
        None,
        "a terminal session promises nothing"
    );
}

/// A discarded session takes its promise with it.
pub async fn discarding_a_session_withdraws_its_pending_address(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("pending-discard", "a", "uploader", 0);
    let hash = record.expected_hash.clone();
    let uploader = record.upload_user_id.clone();
    ok(store.open(record.clone()).await, "open");
    assert_eq!(
        ok(
            store.pending_for_address(&uploader, &hash).await,
            "pending_for_address"
        ),
        Some(record.upload_id.clone()),
        "the open session is pending before it is discarded"
    );
    present(
        ok(store.discard(&record.upload_id).await, "discard"),
        "discard",
    );

    assert_eq!(
        ok(
            store.pending_for_address(&uploader, &hash).await,
            "pending_for_address"
        ),
        None,
        "an abandoned upload's promise expires with it, which is why the promise does not need          a lifetime of its own"
    );
}

/// Every active session declaring a hash is live for it, whoever uploads it, until the session
/// ends, is discarded, or is re-opened declaring other bytes.
///
/// The question quota release asks after giving an attribution back (#1064), so unlike
/// [`a_pending_address_is_uploader_scoped_and_ends_with_the_session`] it crosses accounts.
pub async fn a_live_address_spans_every_uploader_and_ends_with_the_session(h: &dyn Harness) {
    let store = h.uploads();
    // A hash of its own, so sessions other cases leave behind on a shared backend never match.
    let hash = "c".repeat(64);
    let mut first = upload("live-addr", "a", "uploader-a", 0);
    first.expected_hash.clone_from(&hash);
    let mut second = upload("live-addr", "b", "uploader-b", 0);
    second.expected_hash.clone_from(&hash);
    assert_ne!(first.upload_user_id, second.upload_user_id);
    ok(store.open(second.clone()).await, "open");
    ok(store.open(first.clone()).await, "open");

    assert_eq!(
        ok(store.live_for_address(&hash).await, "live_for_address"),
        vec![first.upload_id.clone(), second.upload_id.clone()],
        "both accounts' sessions declare the bytes, smallest id first"
    );
    assert_eq!(
        ok(
            store.live_for_address(&"d".repeat(64)).await,
            "live_for_address"
        ),
        Vec::<UploadId>::new(),
        "an undeclared hash has no live session"
    );

    present(
        ok(
            store
                .set_status(&first.upload_id, UploadSessionStatus::FailedProcessing)
                .await,
            "set_status",
        ),
        "set_status",
    );
    assert_eq!(
        ok(store.live_for_address(&hash).await, "live_for_address"),
        vec![second.upload_id.clone()],
        "a terminal session is no longer live"
    );

    let mut moved = second.clone();
    moved.expected_hash = "e".repeat(64);
    ok(store.open(moved.clone()).await, "open");
    assert_eq!(
        ok(store.live_for_address(&hash).await, "live_for_address"),
        Vec::<UploadId>::new(),
        "a session re-opened declaring other bytes leaves the old address"
    );
    assert_eq!(
        ok(
            store.live_for_address(&moved.expected_hash).await,
            "live_for_address"
        ),
        vec![moved.upload_id.clone()],
        "and is live for the bytes it now declares"
    );

    present(
        ok(store.discard(&moved.upload_id).await, "discard"),
        "discard",
    );
    assert_eq!(
        ok(
            store.live_for_address(&moved.expected_hash).await,
            "live_for_address"
        ),
        Vec::<UploadId>::new(),
        "a discarded session takes its place in the index with it"
    );
}

/// A range at `start..end` recorded at [`base`].
fn range(start: u64, end: u64) -> CommittedRange {
    CommittedRange {
        start,
        end,
        accepted_at: base(),
    }
}

/// Recording a range merges it into the committed set and moves the progress clock and the
/// status with it — one operation, because they describe one event.
pub async fn recording_a_range_moves_set_clock_and_status_together(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("progress", "a", "uploader", 0);
    ok(store.open(record.clone()).await, "open");

    let accepted_at = deadline(base(), SignedDuration::from_secs(60));
    let updated = present(
        ok(
            store
                .record_range(
                    &record.upload_id,
                    CommittedRange {
                        start: 4096,
                        end: 8192,
                        accepted_at,
                    },
                )
                .await,
            "record_range",
        ),
        "a live session",
    );

    assert_eq!(
        updated.committed.ranges(),
        &[(4096, 8192)],
        "a range past a gap is committed where it lies"
    );
    assert_eq!(
        updated.committed.prefix(),
        0,
        "the gap holds the prefix at zero"
    );
    assert_eq!(
        updated.last_progress_at, accepted_at,
        "the progress clock advances"
    );
    assert_eq!(
        updated.status,
        UploadSessionStatus::Uploading,
        "the first committed range moves a pending session to uploading"
    );
    assert_eq!(
        ok(store.read(&record.upload_id).await, "read"),
        Some(updated),
        "the persisted record matches what the write returned"
    );

    let filled = present(
        ok(
            store.record_range(&record.upload_id, range(0, 4096)).await,
            "record_range",
        ),
        "a live session",
    );
    assert!(
        filled.committed.is_full(8192),
        "filling the gap coalesces the set into one range: {:?}",
        filled.committed
    );
    assert_eq!(filled.committed.prefix(), 8192);

    let missing = UploadId::new("progress-never-opened");
    assert_eq!(
        ok(
            store.record_range(&missing, range(0, 4096)).await,
            "record_range"
        ),
        None,
        "a range against an unknown session records nothing"
    );
}

/// Ranges recorded at once all land: the merge happens inside the store, never as a read the
/// caller writes back over a concurrent one.
pub async fn ranges_recorded_concurrently_all_land(h: &dyn Harness) {
    let store = h.uploads();
    let mut record = upload("concurrent-ranges", "a", "uploader", 0);
    record.total_size = 16 * 4096;
    ok(store.open(record.clone()).await, "open");

    // Out of order and four lanes in flight together, as a client with a wide window sends them.
    let lane = |blocks: [u64; 4]| {
        let id = record.upload_id.clone();
        async move {
            for block in blocks {
                let recorded = store
                    .record_range(&id, range(block * 4096, (block + 1) * 4096))
                    .await;
                present(ok(recorded, "record_range"), "a live session");
            }
        }
    };
    tokio::join!(
        lane([9, 3, 15, 0]),
        lane([7, 12, 1, 4]),
        lane([14, 8, 2, 11]),
        lane([5, 13, 10, 6]),
    );

    let after = present(
        ok(store.read(&record.upload_id).await, "read"),
        "the session",
    );
    assert!(
        after.committed.is_full(16 * 4096),
        "every concurrently recorded range is in the set: {:?}",
        after.committed
    );
}

/// A range recorded after its session was discarded is lost, and resurrects nothing.
pub async fn a_range_recorded_against_a_discarded_session_is_lost(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("record-after-discard", "a", "uploader", 0);
    ok(store.open(record.clone()).await, "open");
    ok(store.discard(&record.upload_id).await, "discard");

    assert_eq!(
        ok(
            store.record_range(&record.upload_id, range(0, 4096)).await,
            "record_range"
        ),
        None,
        "the write it records is discarded with its session"
    );
    assert_eq!(
        ok(store.read(&record.upload_id).await, "read"),
        None,
        "and the session stays gone"
    );
}

/// Exactly one caller wins the right to finalize.
pub async fn finalization_is_claimed_exactly_once(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("finalize", "a", "uploader", 0);
    ok(store.open(record.clone()).await, "open");

    let won = ok(
        store.claim_finalize(&record.upload_id).await,
        "claim_finalize",
    );
    match won {
        FinalizeClaim::Won(claimed) => assert_eq!(
            claimed.upload_id, record.upload_id,
            "the winner is handed the session it claimed"
        ),
        other => panic!("the first claim must win, got {other:?}"),
    }

    assert_eq!(
        ok(
            store.claim_finalize(&record.upload_id).await,
            "claim_finalize"
        ),
        FinalizeClaim::AlreadyClaimed,
        "a second claim loses — two finalizers cannot both win"
    );
    assert_eq!(
        present(
            ok(store.read(&record.upload_id).await, "read"),
            "the session"
        )
        .status,
        UploadSessionStatus::WaitingForProcessing,
        "the claim is what moved the status"
    );
    assert_eq!(
        ok(
            store
                .claim_finalize(&UploadId::new("finalize-never-opened"))
                .await,
            "claim_finalize"
        ),
        FinalizeClaim::NotFound,
        "claiming an unknown session is distinguishable from losing the race"
    );
}

/// An unclaimed discard takes a `Pending` or `Uploading` session, and leaves a claimed or
/// terminal one exactly as it is.
pub async fn an_unclaimed_discard_never_takes_a_claimed_session(h: &dyn Harness) {
    let store = h.uploads();
    let open = upload("unclaimed-open", "a", "uploader", 0);
    let claimed = upload("unclaimed-claimed", "a", "uploader", 0);
    let failed = upload("unclaimed-failed", "a", "uploader", 0);
    for record in [&open, &claimed, &failed] {
        ok(store.open(record.clone()).await, "open");
    }
    ok(
        store.claim_finalize(&claimed.upload_id).await,
        "claim_finalize",
    );
    ok(
        store
            .fail_processing(&failed.upload_id, "error.upload.hash_mismatch")
            .await,
        "fail_processing",
    );

    let refused = upload("unclaimed-refused", "a", "uploader", 0);
    ok(store.open(refused.clone()).await, "open");
    match ok(
        store
            .fail_unclaimed(&refused.upload_id, "error.quota.suspended")
            .await,
        "fail_unclaimed",
    ) {
        UnclaimedFail::Failed(record) => {
            assert_eq!(record.status, UploadSessionStatus::FailedProcessing);
            assert_eq!(
                record.failure_code.as_deref(),
                Some("error.quota.suspended")
            );
            assert_eq!(
                present(
                    ok(store.read(&refused.upload_id).await, "read"),
                    "a failed session keeps its record"
                ),
                *record
            );
        }
        other => panic!("an open session must be failed, got {other:?}"),
    }
    for (record, status) in [
        (&claimed, UploadSessionStatus::WaitingForProcessing),
        (&failed, UploadSessionStatus::FailedProcessing),
        (&refused, UploadSessionStatus::FailedProcessing),
    ] {
        assert_eq!(
            ok(
                store.fail_unclaimed(&record.upload_id, "error.other").await,
                "fail_unclaimed"
            ),
            UnclaimedFail::Claimed,
            "a {status:?} session is not failed again"
        );
        let held = present(
            ok(store.read(&record.upload_id).await, "read"),
            "the session",
        );
        assert_eq!(held.status, status);
        assert_ne!(held.failure_code.as_deref(), Some("error.other"));
    }
    assert_eq!(
        ok(
            store
                .fail_unclaimed(&UploadId::new("unclaimed-unknown"), "error.other")
                .await,
            "fail_unclaimed"
        ),
        UnclaimedFail::NotFound
    );

    match ok(
        store.discard_unclaimed(&open.upload_id).await,
        "discard_unclaimed",
    ) {
        UnclaimedDiscard::Discarded(removed) => assert_eq!(
            removed.upload_id, open.upload_id,
            "the discard hands back the session it removed"
        ),
        other => panic!("an open session must be discarded, got {other:?}"),
    }
    assert_eq!(
        ok(store.read(&open.upload_id).await, "read"),
        None,
        "the discarded session is gone"
    );
    assert_eq!(
        ok(
            store.discard_unclaimed(&open.upload_id).await,
            "discard_unclaimed"
        ),
        UnclaimedDiscard::NotFound,
        "discarding it again finds nothing"
    );

    for (record, status) in [
        (&claimed, UploadSessionStatus::WaitingForProcessing),
        (&failed, UploadSessionStatus::FailedProcessing),
    ] {
        assert_eq!(
            ok(
                store.discard_unclaimed(&record.upload_id).await,
                "discard_unclaimed"
            ),
            UnclaimedDiscard::Claimed,
            "a {status:?} session is not discarded"
        );
        assert_eq!(
            present(
                ok(store.read(&record.upload_id).await, "read"),
                "the session"
            )
            .status,
            status,
            "the refused discard left the session as it was"
        );
        ok(store.discard(&record.upload_id).await, "discard");
    }
}

/// A claimed session does not expire at the lifetime cap, so a finalization that outlasts it
/// still reaches its terminal state; leaving the claim starts the clock again, with time left
/// to read the outcome.
pub async fn a_claimed_session_outlives_the_lifetime_cap(h: &dyn Harness) {
    let store = h.uploads();
    let ended: [(&str, Option<&str>); 2] = [("completed", None), ("failed", Some("error.code"))];
    for (tag, _) in ended {
        let record = upload("outlives", tag, "uploader", 0);
        ok(store.open(record.clone()).await, "open");
        assert!(matches!(
            ok(
                store.claim_finalize(&record.upload_id).await,
                "claim_finalize"
            ),
            FinalizeClaim::Won(_)
        ));
    }
    let unclaimed = upload("outlives", "unclaimed", "uploader", 0);
    ok(store.open(unclaimed.clone()).await, "open");

    ok(h.advance(store.ttl()).await, "advance to the cap");
    ok(h.advance(store.ttl()).await, "and well past it");
    assert!(
        ok(store.read(&unclaimed.upload_id).await, "read").is_none(),
        "an unclaimed session still ends at the cap"
    );
    for (tag, failure) in ended {
        let id = UploadId::new(format!("outlives-up-{tag}"));
        assert!(
            mine_claimed(store, &id).await,
            "{tag} is still claimed past the cap"
        );
        let ended = match failure {
            Some(code) => ok(store.fail_processing(&id, code).await, "fail_processing"),
            None => ok(
                store.set_status(&id, UploadSessionStatus::Completed).await,
                "set_status",
            ),
        };
        assert!(ended.is_some(), "{tag} takes its terminal status");
        assert!(
            ok(store.read(&id).await, "read").is_some(),
            "{tag}'s outcome can be read"
        );
    }
    let last = SignedDuration::from_secs(1);
    let grace = crate::store::upload::OUTCOME_GRACE;
    assert!(grace >= SignedDuration::from_hours(1));
    ok(h.advance(grace - last).await, "advance to the last second");
    for (tag, _) in ended {
        let id = UploadId::new(format!("outlives-up-{tag}"));
        assert!(
            ok(store.read(&id).await, "read").is_some(),
            "{tag}'s outcome stays readable for the whole grace"
        );
    }
    ok(h.advance(last).await, "advance past the grace");
    ok(h.advance(store.ttl()).await, "and the cap");
    for (tag, _) in ended {
        let id = UploadId::new(format!("outlives-up-{tag}"));
        assert!(
            ok(store.read(&id).await, "read").is_none(),
            "{tag} does not stay for ever"
        );
    }
}

/// A claimed session is no longer an eviction candidate — the promise the claim makes.
///
/// The winner finalizes from the record it was handed and must not have the bytes discarded
/// out from under it by the pressure sweep. `WaitingForProcessing` is in flight for every other
/// purpose, so this is asserted through the eviction view specifically. Works in its own band
/// of progress time, below every other case's, and clears up after itself.
pub async fn a_claimed_session_leaves_the_eviction_view(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("claimed", "a", "uploader", -20_000);
    ok(store.open(record.clone()).await, "open");

    let horizon = deadline(base(), SignedDuration::from_secs(-19_000));
    assert_eq!(
        ok(
            store.least_recently_progressed(horizon, 10).await,
            "least_recently_progressed"
        ),
        vec![record.upload_id.clone()],
        "an unclaimed, stalled session is a candidate"
    );

    match ok(
        store.claim_finalize(&record.upload_id).await,
        "claim_finalize",
    ) {
        FinalizeClaim::Won(_) => {}
        other => panic!("the first claim must win, got {other:?}"),
    }
    assert!(
        ok(
            store.least_recently_progressed(horizon, 10).await,
            "least_recently_progressed"
        )
        .is_empty(),
        "a claimed session has left the eviction view"
    );
    assert_eq!(
        present(
            ok(store.read(&record.upload_id).await, "read"),
            "the session"
        )
        .status,
        UploadSessionStatus::WaitingForProcessing,
        "and is still in flight for every other purpose"
    );

    ok(store.discard(&record.upload_id).await, "discard");
}

/// A terminal session's committed set is settled: a range recorded late changes nothing.
pub async fn a_terminal_session_takes_no_range(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("terminal-range", "a", "uploader", 0);
    ok(store.open(record.clone()).await, "open");
    ok(
        store
            .set_status(&record.upload_id, UploadSessionStatus::Completed)
            .await,
        "set_status",
    );

    assert_eq!(
        ok(
            store.record_range(&record.upload_id, range(0, 4096)).await,
            "record_range"
        ),
        None,
        "a completed session records no range"
    );
    let after = present(
        ok(store.read(&record.upload_id).await, "read"),
        "the terminal record",
    );
    assert_eq!(after.committed, record.committed, "its set is unchanged");
    assert_eq!(
        after.last_progress_at, record.last_progress_at,
        "and a refused record is not progress"
    );
}

/// A session that reached a terminal state is never offered for pressure eviction.
///
/// The eviction view is global rather than per-uploader, so this case and
/// [`eviction_candidates_are_ordered_by_progress_and_bounded`] each work in their own band of
/// progress time and clear up after themselves. That is what keeps them meaningful when the
/// suite shares one harness.
pub async fn a_terminal_session_is_not_an_eviction_candidate(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("terminal", "a", "uploader", -10_000);
    ok(store.open(record.clone()).await, "open");

    let horizon = deadline(base(), SignedDuration::from_secs(-9_000));
    assert_eq!(
        ok(
            store.least_recently_progressed(horizon, 10).await,
            "least_recently_progressed"
        ),
        vec![record.upload_id.clone()],
        "an active, stalled session is a candidate"
    );

    let completed = present(
        ok(
            store
                .set_status(&record.upload_id, UploadSessionStatus::Completed)
                .await,
            "set_status",
        ),
        "a live session",
    );
    assert_eq!(completed.status, UploadSessionStatus::Completed);
    assert!(
        ok(
            store.least_recently_progressed(horizon, 10).await,
            "least_recently_progressed"
        )
        .is_empty(),
        "a terminal session's bytes are already committed, so it is exempt from eviction"
    );
    assert!(
        ok(store.read(&record.upload_id).await, "read").is_some(),
        "and its receipt is retained until the lifetime cap"
    );

    ok(store.discard(&record.upload_id).await, "discard");
}

/// Failing a session records its `error.*` code with the status, and both read back: the code is
/// what `HEAD` and the session list report once no request waits on finalization.
pub async fn a_failed_session_carries_its_failure_code(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("failure-code", "a", "uploader", 0);
    ok(store.open(record.clone()).await, "open");
    assert_eq!(
        present(
            ok(store.read(&record.upload_id).await, "read"),
            "a live session"
        )
        .failure_code,
        None,
        "a session that has not failed carries no failure code"
    );
    match ok(
        store.claim_finalize(&record.upload_id).await,
        "claim_finalize",
    ) {
        FinalizeClaim::Won(_) => {}
        other => panic!("the first claim must win, got {other:?}"),
    }

    let failed = present(
        ok(
            store
                .fail_processing(&record.upload_id, "error.upload.content_hash_mismatch")
                .await,
            "fail_processing",
        ),
        "a live session",
    );
    assert_eq!(failed.status, UploadSessionStatus::FailedProcessing);
    assert_eq!(
        failed.failure_code.as_deref(),
        Some("error.upload.content_hash_mismatch")
    );
    let reread = present(
        ok(store.read(&record.upload_id).await, "read"),
        "a live session",
    );
    assert_eq!(
        reread, failed,
        "the code reads back with the status it explains"
    );
    assert!(
        !mine_claimed(store, &record.upload_id).await,
        "a failed session has left the claimed listing"
    );
    assert_eq!(
        ok(
            store
                .fail_processing(
                    &UploadId::new("failure-code-unknown"),
                    "error.upload.unavailable"
                )
                .await,
            "fail_processing",
        ),
        None,
        "failing an unknown session touches nothing"
    );

    ok(store.discard(&record.upload_id).await, "discard");
}

async fn mine_claimed(store: &dyn UploadSessionStore, upload: &UploadId) -> bool {
    ok(store.claimed().await, "claimed")
        .iter()
        .any(|claimed| claimed.upload_id == *upload)
}

/// Discarding removes the record, its committed set and its listing entry together.
pub async fn discarding_removes_the_record_its_ranges_and_its_listing(h: &dyn Harness) {
    let store = h.uploads();
    let kept = upload("discard", "kept", "uploader", 0);
    let dropped = upload("discard", "dropped", "uploader", 10);
    ok(store.open(kept.clone()).await, "open");
    ok(store.open(dropped.clone()).await, "open");
    ok(
        store.record_range(&dropped.upload_id, range(0, 4096)).await,
        "record_range",
    );

    let removed = ok(store.discard(&dropped.upload_id).await, "discard");
    assert_eq!(
        present(removed, "the discarded session").upload_id,
        dropped.upload_id,
        "discarding returns the record it removed"
    );
    assert_eq!(
        ok(store.read(&dropped.upload_id).await, "read"),
        None,
        "the record is gone"
    );
    assert_eq!(
        ok(
            store.sessions_for_uploader(&kept.upload_user_id).await,
            "sessions_for_uploader"
        ),
        vec![kept],
        "and so does its place in the uploader's listing"
    );
    assert_eq!(
        ok(store.discard(&dropped.upload_id).await, "discard"),
        None,
        "discarding twice removes nothing the second time"
    );
}

/// Eviction candidates come back least-recently-progressed first, bounded, and filtered by the
/// caller's floor.
pub async fn eviction_candidates_are_ordered_by_progress_and_bounded(h: &dyn Harness) {
    let store = h.uploads();
    let stalest = upload("eviction", "stalest", "uploader", -3_000);
    let middle = upload("eviction", "middle", "uploader", -2_000);
    let freshest = upload("eviction", "freshest", "uploader", -1_000);

    for record in [&freshest, &stalest, &middle] {
        ok(store.open(record.clone()).await, "open");
    }

    // Below every other case's progress band, so what comes back is this case's own doing.
    let horizon = deadline(base(), SignedDuration::from_secs(-1_500));
    assert_eq!(
        ok(
            store.least_recently_progressed(horizon, 10).await,
            "least_recently_progressed"
        ),
        vec![stalest.upload_id.clone(), middle.upload_id.clone()],
        "candidates are least-recently-progressed first, and the floor excludes the rest"
    );
    assert_eq!(
        ok(
            store.least_recently_progressed(horizon, 1).await,
            "least_recently_progressed"
        ),
        vec![stalest.upload_id.clone()],
        "the limit is respected and takes the stalest"
    );

    for record in [&stalest, &middle, &freshest] {
        ok(store.discard(&record.upload_id).await, "discard");
    }
}

/// The claimed listing is exactly the sessions awaiting their finalizer, oldest first.
///
/// Boot recovery re-drives every session this lists, so a session listed that is not claimed
/// would be finalized behind its uploader's back, and a claimed one missing would stay stranded.
/// The listing is store-wide, so the case reads only its own ids out of it: a shared harness
/// may hold another case's claim.
pub async fn the_claimed_listing_is_exactly_the_sessions_awaiting_their_finalizer(h: &dyn Harness) {
    const CASE: &str = "claimed-listing";
    let store = h.uploads();
    let mine = |listed: Vec<UploadSessionRecord>| -> Vec<UploadId> {
        listed
            .into_iter()
            .inspect(|record| {
                assert_eq!(
                    record.status,
                    UploadSessionStatus::WaitingForProcessing,
                    "only a claimed session is listed"
                );
            })
            .map(|record| record.upload_id)
            .filter(|id| id.as_str().starts_with(CASE))
            .collect()
    };

    // Two of them filed into an album, so the album view is read beside the claimed one: the
    // scripts that maintain the claimed view also maintain the album view, and a key the one
    // writes must not be the key the other reads.
    let album = super::AlbumId::new(format!("{CASE}-album"));
    let in_album = |tag: &str, offset: i64| {
        let mut record = upload(CASE, tag, "uploader", offset);
        record.album_id = Some(album.clone());
        record
    };
    let in_flight = || async { ok(store.in_flight_for_album(&album).await, "in_flight") };
    let newer = in_album("newer", 400);
    let older = upload(CASE, "older", "uploader", 300);
    let idle = in_album("idle", 350);
    let done = upload(CASE, "done", "uploader", 360);
    let dropped = upload(CASE, "dropped", "uploader", 370);
    for record in [&newer, &older, &idle, &done, &dropped] {
        ok(store.open(record.clone()).await, "open");
    }
    assert!(
        mine(ok(store.claimed().await, "claimed")).is_empty(),
        "an unclaimed session is not listed"
    );
    assert_eq!(in_flight().await, 2, "both album sessions are in flight");

    for record in [&newer, &older, &done, &dropped] {
        match ok(
            store.claim_finalize(&record.upload_id).await,
            "claim_finalize",
        ) {
            FinalizeClaim::Won(_) => {}
            other => panic!("the first claim must win, got {other:?}"),
        }
    }
    ok(
        store
            .set_status(&done.upload_id, UploadSessionStatus::Completed)
            .await,
        "set_status",
    );
    ok(store.discard(&dropped.upload_id).await, "discard");
    assert_eq!(
        mine(ok(store.claimed().await, "claimed")),
        vec![older.upload_id.clone(), newer.upload_id.clone()],
        "the claimed sessions, oldest first; a completed or discarded one has left"
    );
    assert_eq!(
        in_flight().await,
        2,
        "a claimed session is still in flight against its album"
    );

    ok(
        store
            .set_status(&newer.upload_id, UploadSessionStatus::FailedProcessing)
            .await,
        "set_status",
    );
    assert_eq!(
        mine(ok(store.claimed().await, "claimed")),
        vec![older.upload_id.clone()],
        "a failed session has left the listing"
    );
    assert_eq!(in_flight().await, 1, "and its album's in-flight count");

    // A session opened as claimed is listed, and re-opened as pending is not: the listing
    // follows the status written, whichever operation wrote it.
    let mut reclaimed = idle.clone();
    reclaimed.status = UploadSessionStatus::WaitingForProcessing;
    ok(store.open(reclaimed).await, "open");
    let mut released = older.clone();
    released.status = UploadSessionStatus::Uploading;
    ok(store.open(released).await, "open");
    assert_eq!(
        mine(ok(store.claimed().await, "claimed")),
        vec![idle.upload_id.clone()],
        "the listing follows the status a re-open wrote"
    );
    assert_eq!(
        in_flight().await,
        1,
        "and a re-open as claimed keeps its album entry"
    );

    // And a claim is still there to recover past its session's lifetime.
    ok(h.advance(store.ttl()).await, "advance to the lifetime cap");
    assert_eq!(
        mine(ok(store.claimed().await, "claimed")),
        vec![idle.upload_id.clone()],
        "a claim does not expire"
    );
}

/// An expired upload session leaves nothing behind in either view.
pub async fn an_expired_upload_session_leaves_no_listing_entry_behind(h: &dyn Harness) {
    let store = h.uploads();
    let record = upload("up-expiry", "a", "uploader", 0);
    let ttl = store.ttl();
    ok(store.open(record.clone()).await, "open");
    ok(
        store.record_range(&record.upload_id, range(0, 4096)).await,
        "record_range",
    );

    ok(h.advance(ttl).await, "advance to the lifetime cap");

    assert_eq!(
        ok(store.read(&record.upload_id).await, "read"),
        None,
        "the record is gone at the cap"
    );
    assert!(
        ok(
            store.sessions_for_uploader(&record.upload_user_id).await,
            "sessions_for_uploader"
        )
        .is_empty(),
        "and so is its listing entry"
    );
}

// ===========================================================================================
// Ceremony stores
// ===========================================================================================

/// A revoke-all challenge is burned by the first attempt, successful or not.
pub async fn a_challenge_is_single_use(h: &dyn Harness) {
    let store = h.challenges();
    let token = ChallengeToken::new("challenge-single-use");
    let record = RevokeAllChallenge {
        user_id: UserId::new("challenge-user"),
        issued_at: base(),
    };

    ok(store.issue(&token, record.clone()).await, "issue");
    assert_eq!(
        ok(store.consume(&token).await, "consume"),
        Some(record),
        "the first attempt gets the challenge"
    );
    assert_eq!(
        ok(store.consume(&token).await, "consume"),
        None,
        "a consumed challenge cannot be replayed"
    );
    assert_eq!(
        ok(
            store
                .consume(&ChallengeToken::new("challenge-never-issued"))
                .await,
            "consume"
        ),
        None,
        "an unknown challenge is indistinguishable from a spent one"
    );
}

/// A challenge dies at its store's TTL, with no caller involved.
pub async fn a_challenge_expires_with_its_store(h: &dyn Harness) {
    let store = h.challenges();
    let token = ChallengeToken::new("challenge-expiry");
    ok(
        store
            .issue(
                &token,
                RevokeAllChallenge {
                    user_id: UserId::new("challenge-expiry-user"),
                    issued_at: base(),
                },
            )
            .await,
        "issue",
    );

    ok(h.advance(store.ttl()).await, "advance to the challenge TTL");

    assert_eq!(
        ok(store.consume(&token).await, "consume"),
        None,
        "expiry is the store's property — an adapter that ignores TTL fails here"
    );
}

/// A begun authorization is redeemed by the first callback, successful or not.
///
/// The property that makes a replayed `state` — and therefore a replayed authorization code
/// on a stolen redirect — unrepeatable, and the reason the nonce can never be checked twice.
pub async fn an_oidc_authorization_is_single_use(h: &dyn Harness) {
    let store = h.oidc_authorizations();
    let state = OidcState::new("oidc-single-use");
    let record = pending("oidc-single-use", 0);
    ok(
        store.begin(&state, record.clone()).await,
        "begin an authorization",
    );

    assert_eq!(
        ok(store.consume(&state).await, "consume"),
        Some(record),
        "the first callback gets the record, every field intact"
    );
    assert_eq!(
        ok(store.consume(&state).await, "consume again"),
        None,
        "a consumed state cannot be replayed"
    );
    assert_eq!(
        ok(
            store.consume(&OidcState::new("oidc-never-begun")).await,
            "consume unknown"
        ),
        None,
        "an unknown state is indistinguishable from a spent one"
    );
}

/// A pending authorization dies at its store's TTL, with no caller involved.
pub async fn an_oidc_authorization_expires_with_its_store(h: &dyn Harness) {
    let store = h.oidc_authorizations();
    let state = OidcState::new("oidc-expiry");
    ok(
        store.begin(&state, pending("oidc-expiry", 0)).await,
        "begin an authorization",
    );

    ok(
        h.advance(store.ttl()).await,
        "advance to the authorization TTL",
    );
    assert_eq!(
        ok(store.consume(&state).await, "consume at the deadline"),
        None,
        "an authorization is gone at its TTL, and the expired record is burned with it"
    );
}

/// A pending authorization is still redeemable a microsecond before its deadline.
///
/// The other side of [`an_oidc_authorization_expires_with_its_store`]'s boundary: an adapter
/// that expired a record early would fail a person who signed in at the provider inside the
/// window. A microsecond rather than a `tick()` because that is the Postgres adapter's resolution
/// (a `BIGINT` of microseconds): a deadline is kept as the microsecond it falls in, so a nanosecond short of
/// a deadline that is not microsecond-aligned is already that microsecond, and the answer would
/// depend on where earlier cases left the shared clock.
pub async fn an_oidc_authorization_is_live_until_its_deadline(h: &dyn Harness) {
    let store = h.oidc_authorizations();
    let state = OidcState::new("oidc-live-until");
    let record = pending("oidc-live-until", 0);
    ok(
        store.begin(&state, record.clone()).await,
        "begin an authorization",
    );

    ok(
        h.advance(store.ttl() - SignedDuration::from_micros(1))
            .await,
        "advance to a microsecond short of the authorization TTL",
    );
    assert_eq!(
        ok(store.consume(&state).await, "consume before the deadline"),
        Some(record),
        "an authorization is live until its TTL has passed"
    );
}

/// The first poll is due one interval after the begin, and each later one an interval after the
/// last; a due claim hands back the record intact.
pub async fn a_device_poll_is_due_only_after_its_interval(h: &dyn Harness) {
    let store = h.oidc_devices();
    let handle = begin_device(h, "device-due").await;

    ok(h.advance(DEVICE_INTERVAL).await, "advance one interval");
    assert_eq!(
        ok(store.claim(&handle).await, "claim a due poll"),
        DevicePollSlot::Due(device("device-due")),
        "a poll one interval after the begin is due, every field intact"
    );
    ok(h.advance(DEVICE_INTERVAL).await, "advance one interval");
    assert_eq!(
        ok(store.claim(&handle).await, "claim the next poll"),
        DevicePollSlot::Due(device("device-due")),
        "and so is one an interval after the last poll"
    );
    assert_eq!(
        ok(
            store
                .claim(&OidcDeviceHandle::new("device-never-begun"))
                .await,
            "claim unknown"
        ),
        DevicePollSlot::Unknown,
        "an unknown handle has no slot"
    );
}

/// A poll sooner than one interval after the last is refused, raises the interval for this and
/// every later poll, and counts as the last poll itself.
pub async fn a_device_poll_too_soon_raises_the_interval(h: &dyn Harness) {
    let store = h.oidc_devices();
    let handle = begin_device(h, "device-too-soon").await;

    ok(
        h.advance(DEVICE_INTERVAL - SignedDuration::from_millis(1))
            .await,
        "advance to a millisecond short of one interval",
    );
    let raised = DEVICE_INTERVAL + DEVICE_SLOW_DOWN_STEP;
    assert_eq!(
        ok(store.claim(&handle).await, "claim too soon"),
        DevicePollSlot::TooSoon { interval: raised },
        "a millisecond early is too soon, and the interval grows by the slow-down step"
    );
    ok(h.advance(DEVICE_INTERVAL).await, "advance the old interval");
    assert_eq!(
        ok(store.claim(&handle).await, "claim at the old interval"),
        DevicePollSlot::TooSoon {
            interval: raised + DEVICE_SLOW_DOWN_STEP
        },
        "the old interval is no longer enough, and the early claim was the last poll"
    );
    ok(
        h.advance(raised + DEVICE_SLOW_DOWN_STEP).await,
        "advance the raised interval",
    );
    let mut record = device("device-too-soon");
    record.interval = raised + DEVICE_SLOW_DOWN_STEP;
    assert_eq!(
        ok(store.claim(&handle).await, "claim at the raised interval"),
        DevicePollSlot::Due(record),
        "the raised interval is kept, and honouring it is due"
    );
}

/// Two polls racing one due handle claim one slot between them.
pub async fn two_polls_racing_one_handle_claim_one_slot(h: &dyn Harness) {
    let store = h.oidc_devices();
    let handle = begin_device(h, "device-race").await;
    ok(h.advance(DEVICE_INTERVAL).await, "advance one interval");

    let (first, second) = tokio::join!(store.claim(&handle), store.claim(&handle));
    let slots = [ok(first, "claim one"), ok(second, "claim two")];
    let due = slots
        .iter()
        .filter(|slot| matches!(slot, DevicePollSlot::Due(_)))
        .count();
    let too_soon = slots
        .iter()
        .filter(|slot| matches!(slot, DevicePollSlot::TooSoon { .. }))
        .count();
    assert_eq!(
        (due, too_soon),
        (1, 1),
        "exactly one racing poll reaches the provider: {slots:?}"
    );
}

/// The provider's `slow_down` raises the interval without claiming a slot.
pub async fn a_provider_slow_down_raises_the_interval(h: &dyn Harness) {
    let store = h.oidc_devices();
    let handle = begin_device(h, "device-slow-down").await;

    let raised = DEVICE_INTERVAL + DEVICE_SLOW_DOWN_STEP;
    assert_eq!(
        ok(store.slow_down(&handle).await, "slow down"),
        Some(raised),
        "the interval grows by the slow-down step"
    );
    assert_eq!(
        ok(
            store
                .slow_down(&OidcDeviceHandle::new("device-never-begun"))
                .await,
            "slow down unknown"
        ),
        None,
        "an unknown handle has no interval to raise"
    );
    ok(h.advance(DEVICE_INTERVAL).await, "advance the old interval");
    assert_eq!(
        ok(store.claim(&handle).await, "claim at the old interval"),
        DevicePollSlot::TooSoon {
            interval: raised + DEVICE_SLOW_DOWN_STEP
        },
        "the raised interval is what the next claim is judged against"
    );
}

/// A finished device authorization is gone, and finishing it again finds nothing.
pub async fn a_finished_device_authorization_is_gone(h: &dyn Harness) {
    let store = h.oidc_devices();
    let handle = begin_device(h, "device-finish").await;

    assert_eq!(
        ok(store.finish(&handle).await, "finish"),
        Some(device("device-finish")),
        "the first finish gets the record, every field intact"
    );
    assert_eq!(
        ok(store.finish(&handle).await, "finish again"),
        None,
        "a finished ceremony cannot be finished twice"
    );
    ok(h.advance(DEVICE_INTERVAL).await, "advance one interval");
    assert_eq!(
        ok(store.claim(&handle).await, "claim a finished handle"),
        DevicePollSlot::Unknown,
        "and cannot be polled"
    );
}

/// A pending device authorization dies at its store's TTL.
pub async fn a_device_authorization_expires_with_its_store(h: &dyn Harness) {
    let store = h.oidc_devices();
    let handle = begin_device(h, "device-expiry").await;

    ok(
        h.advance(store.ttl() - SignedDuration::from_micros(1))
            .await,
        "advance to a microsecond short of the device TTL",
    );
    assert!(
        matches!(
            ok(store.claim(&handle).await, "claim before the deadline"),
            DevicePollSlot::Due(_)
        ),
        "a device authorization is live until its TTL has passed"
    );
    ok(
        h.advance(SignedDuration::from_micros(1)).await,
        "advance to the device TTL",
    );
    assert_eq!(
        ok(store.claim(&handle).await, "claim at the deadline"),
        DevicePollSlot::Unknown,
        "a device authorization is gone at its TTL"
    );
    assert_eq!(
        ok(store.slow_down(&handle).await, "slow down at the deadline"),
        None
    );
    assert_eq!(
        ok(store.finish(&handle).await, "finish at the deadline"),
        None
    );
}

/// An enrollment redeems under either spelling, and redeeming burns both.
pub async fn an_enrollment_redeems_by_either_spelling_and_burns_both(h: &dyn Harness) {
    let store = h.enrollments();
    let code = EnrollmentCode::new("enroll-full-entropy-code");
    let fallback = EnrollmentCode::new("0123456789");
    let record = PendingEnrollment {
        user_id: UserId::new("enroll-user"),
        channel_id: ChannelId::new("enroll-channel"),
        code: code.clone(),
        text_fallback: fallback.clone(),
        issued_at: base(),
    };

    ok(store.issue(record.clone()).await, "issue");
    assert!(
        ok(store.is_taken(&code).await, "is_taken"),
        "the full code is live"
    );
    assert!(
        ok(store.is_taken(&fallback).await, "is_taken"),
        "and so is the fallback"
    );

    // Redeem by the *fallback*; the full-entropy spelling must die with it.
    assert_eq!(
        ok(store.redeem(&fallback).await, "redeem"),
        Some(record),
        "either spelling redeems the same enrollment"
    );
    assert_eq!(
        ok(store.redeem(&code).await, "redeem"),
        None,
        "redeeming one spelling burns the other — they are one fact"
    );
    assert!(
        !ok(store.is_taken(&code).await, "is_taken"),
        "and neither remains taken"
    );
    assert!(!ok(store.is_taken(&fallback).await, "is_taken"));
}

/// A code that was never issued is not taken and does not redeem.
pub async fn an_unissued_enrollment_code_is_not_taken(h: &dyn Harness) {
    let store = h.enrollments();
    let code = EnrollmentCode::new("enroll-never-issued");
    assert!(
        !ok(store.is_taken(&code).await, "is_taken"),
        "an unissued code is free for the generator to use"
    );
    assert_eq!(
        ok(store.redeem(&code).await, "redeem"),
        None,
        "and redeems nothing"
    );
}

/// An enrollment dies at its store's TTL.
pub async fn an_enrollment_expires_with_its_store(h: &dyn Harness) {
    let store = h.enrollments();
    let code = EnrollmentCode::new("enroll-expiry-code");
    let fallback = EnrollmentCode::new("9876543210");
    ok(
        store
            .issue(PendingEnrollment {
                user_id: UserId::new("enroll-expiry-user"),
                channel_id: ChannelId::new("enroll-expiry-channel"),
                code: code.clone(),
                text_fallback: fallback.clone(),
                issued_at: base(),
            })
            .await,
        "issue",
    );

    ok(h.advance(store.ttl()).await, "advance to the code TTL");

    assert_eq!(ok(store.redeem(&code).await, "redeem"), None);
    assert_eq!(ok(store.redeem(&fallback).await, "redeem"), None);
    assert!(
        !ok(store.is_taken(&code).await, "is_taken"),
        "an expired code frees its spelling"
    );
}

/// Relaying is refused unless the channel is live — before it opens, and after it dies.
pub async fn relaying_requires_a_live_channel(h: &dyn Harness) {
    let store = h.channels();
    let channel = ChannelId::new("relay-liveness");

    assert_eq!(
        ok(
            store
                .enqueue(&channel, Direction::ToEnrollee, RelayPayload::new("early"))
                .await,
            "enqueue"
        ),
        RelayOutcome::NoChannel,
        "nothing may be relayed before the channel opens"
    );
    assert_eq!(
        ok(store.drain(&channel, Direction::ToEnrollee).await, "drain"),
        DrainOutcome::NoChannel,
        "and nothing may be drained"
    );

    let record = RelayChannel {
        initiator_user_id: UserId::new("relay-initiator"),
        opened_at: base(),
    };
    ok(store.open(&channel, record.clone()).await, "open");
    assert_eq!(
        ok(store.lookup(&channel).await, "lookup"),
        Some(record),
        "an open channel is visible to the routes that authorize against it"
    );
    assert_eq!(
        ok(
            store
                .enqueue(&channel, Direction::ToEnrollee, RelayPayload::new("live"))
                .await,
            "enqueue"
        ),
        RelayOutcome::Enqueued { depth: 1 },
        "and accepts payloads"
    );

    ok(h.advance(store.ttl()).await, "advance to the channel TTL");
    assert_eq!(
        ok(store.lookup(&channel).await, "lookup"),
        None,
        "the ceremony window closes on the store's own TTL"
    );
    assert_eq!(
        ok(
            store
                .enqueue(&channel, Direction::ToEnrollee, RelayPayload::new("late"))
                .await,
            "enqueue"
        ),
        RelayOutcome::NoChannel,
        "and nothing may be relayed after it"
    );
}

/// Payloads drain in arrival order, verbatim, and one direction does not disturb the other.
pub async fn relayed_payloads_drain_in_order_and_by_direction(h: &dyn Harness) {
    let store = h.channels();
    let channel = ChannelId::new("relay-ordering");
    ok(
        store
            .open(
                &channel,
                RelayChannel {
                    initiator_user_id: UserId::new("relay-ordering-initiator"),
                    opened_at: base(),
                },
            )
            .await,
        "open",
    );

    for (index, payload) in ["first", "second", "third"].iter().enumerate() {
        assert_eq!(
            ok(
                store
                    .enqueue(&channel, Direction::ToEnrollee, RelayPayload::new(*payload))
                    .await,
                "enqueue"
            ),
            RelayOutcome::Enqueued { depth: index + 1 },
            "each append reports the resulting depth — no payload is lost to a read-modify-write"
        );
    }
    ok(
        store
            .enqueue(
                &channel,
                Direction::ToInitiator,
                RelayPayload::new("toward-a"),
            )
            .await,
        "enqueue",
    );

    assert_eq!(
        ok(store.drain(&channel, Direction::ToEnrollee).await, "drain"),
        DrainOutcome::Drained(vec![
            RelayPayload::new("first"),
            RelayPayload::new("second"),
            RelayPayload::new("third"),
        ]),
        "payloads come back in arrival order and byte-identical"
    );
    assert_eq!(
        ok(store.drain(&channel, Direction::ToEnrollee).await, "drain"),
        DrainOutcome::Drained(Vec::new()),
        "a drain is destructive — a payload is delivered once"
    );
    assert_eq!(
        ok(store.drain(&channel, Direction::ToInitiator).await, "drain"),
        DrainOutcome::Drained(vec![RelayPayload::new("toward-a")]),
        "and draining one direction leaves the other intact"
    );

    // The bound holds against posts at once, and a drain makes room again.
    let post = || store.enqueue(&channel, Direction::ToEnrollee, RelayPayload::new("flood"));
    for _ in 1..MAILBOX_CAPACITY {
        ok(post().await, "enqueue");
    }
    let (first, second, third) = tokio::join!(post(), post(), post());
    let refused = [first, second, third]
        .into_iter()
        .filter(|outcome| matches!(outcome, Ok(RelayOutcome::Full)))
        .count();
    assert_eq!(refused, 2, "one of three racing posts takes the last place");
    let DrainOutcome::Drained(held) =
        ok(store.drain(&channel, Direction::ToEnrollee).await, "drain")
    else {
        panic!("the channel is live");
    };
    assert_eq!(held.len(), MAILBOX_CAPACITY);
    assert_eq!(
        ok(
            store
                .enqueue(&channel, Direction::ToEnrollee, RelayPayload::new("after"))
                .await,
            "enqueue"
        ),
        RelayOutcome::Enqueued { depth: 1 }
    );
}

/// Closing a channel takes both mailboxes with it.
pub async fn closing_a_channel_drops_both_mailboxes(h: &dyn Harness) {
    let store = h.channels();
    let channel = ChannelId::new("relay-close");
    ok(
        store
            .open(
                &channel,
                RelayChannel {
                    initiator_user_id: UserId::new("relay-close-initiator"),
                    opened_at: base(),
                },
            )
            .await,
        "open",
    );
    for direction in [Direction::ToInitiator, Direction::ToEnrollee] {
        ok(
            store
                .enqueue(&channel, direction, RelayPayload::new("pending"))
                .await,
            "enqueue",
        );
    }

    assert!(
        ok(store.close(&channel).await, "close"),
        "the channel was live"
    );
    assert_eq!(
        ok(store.lookup(&channel).await, "lookup"),
        None,
        "a closed channel is gone"
    );
    assert!(
        !ok(store.close(&channel).await, "close"),
        "closing twice reports nothing the second time"
    );

    // Re-opening the same id must not resurrect the old ceremony's undelivered payloads.
    ok(
        store
            .open(
                &channel,
                RelayChannel {
                    initiator_user_id: UserId::new("relay-close-initiator"),
                    opened_at: base(),
                },
            )
            .await,
        "open",
    );
    for direction in [Direction::ToInitiator, Direction::ToEnrollee] {
        assert_eq!(
            ok(store.drain(&channel, direction).await, "drain"),
            DrainOutcome::Drained(Vec::new()),
            "the mailboxes died with the channel — they have no lifetime of their own"
        );
    }
}

// -------------------------------------------------------------------------------------------
// Device cohorts
// -------------------------------------------------------------------------------------------

/// A cohort is a fact about a device, not an event: seeing it twice is one row.
pub async fn observing_a_cohort_twice_is_one_row_that_moves_last_seen(h: &dyn CohortHarness) {
    let user = UserId::new("cohort-user-1");
    let at = Timestamp::UNIX_EPOCH;

    let first = ok(
        h.cohorts().observe(&user, "cohort-a", at).await,
        "observe a cohort",
    );
    assert_eq!(first.first_seen, at);
    assert_eq!(first.last_seen, at);

    let later = crate::store::deadline(at, SignedDuration::from_hours(72));
    let second = ok(
        h.cohorts().observe(&user, "cohort-a", later).await,
        "observe the same cohort again",
    );
    assert_eq!(
        second.first_seen, at,
        "first_seen never moves: it is what lets a client say `a device you've used before`"
    );
    assert_eq!(second.last_seen, later);

    let held = ok(
        h.cohorts().cohorts_for_user(&user).await,
        "list an account's cohorts",
    );
    assert_eq!(held.len(), 1, "one physical device is one row");
}

/// Cohorts are listed oldest first sighting first, and the order is total.
pub async fn cohorts_are_listed_oldest_first(h: &dyn CohortHarness) {
    let user = UserId::new("cohort-user-2");
    let base = Timestamp::UNIX_EPOCH;
    for (hash, hours) in [
        ("cohort-third", 48),
        ("cohort-first", 0),
        ("cohort-second", 24),
    ] {
        ok(
            h.cohorts()
                .observe(
                    &user,
                    hash,
                    crate::store::deadline(base, SignedDuration::from_hours(hours)),
                )
                .await,
            "observe a cohort",
        );
    }

    let held = ok(h.cohorts().cohorts_for_user(&user).await, "list cohorts");
    let order: Vec<&str> = held.iter().map(|c| c.cohort_hash.as_str()).collect();
    assert_eq!(order, ["cohort-first", "cohort-second", "cohort-third"]);
}

/// A cohort is scoped to its account, and the hash folds the account in besides.
pub async fn a_cohort_is_scoped_to_its_account(h: &dyn CohortHarness) {
    let mine = UserId::new("cohort-user-3");
    let theirs = UserId::new("cohort-user-4");
    ok(
        h.cohorts()
            .observe(&mine, "shared-spelling", Timestamp::UNIX_EPOCH)
            .await,
        "observe a cohort",
    );

    assert!(
        ok(h.cohorts().cohorts_for_user(&theirs).await, "list cohorts").is_empty(),
        "one account's cohorts are not another's — and the hash folds `user_id` in besides, so \
         the same physical device under two accounts does not even produce this spelling twice"
    );
}

/// The cohort map does not expire with the sessions that carried it.
pub async fn the_cohort_map_does_not_expire(h: &dyn CohortHarness) {
    // The one store in this module with no TTL, and deliberately: a cohort is worth recording
    // precisely because it outlives the sessions that named it. A map that expired with them
    // would forget exactly when "have I seen this device before?" starts being worth asking.
    let user = UserId::new("cohort-user-5");
    ok(
        h.cohorts()
            .observe(&user, "cohort-durable", Timestamp::UNIX_EPOCH)
            .await,
        "observe a cohort",
    );

    ok(
        h.advance(SignedDuration::from_hours(24 * 365)).await,
        "advance a year",
    );

    let held = ok(h.cohorts().cohorts_for_user(&user).await, "list cohorts");
    assert_eq!(held.len(), 1, "a cohort a year old is still a cohort");
}

// ===========================================================================================
// The whole suite
// ===========================================================================================

/// Run every case above against one harness, in order.
///
/// For a backend where standing up a harness is expensive — a Postgres container —
/// this is the entry point. A unit-tier adapter should prefer calling the cases individually,
/// one `#[tokio::test]` each, so a failure names the property that broke rather than the suite.
pub async fn run_all(h: &dyn Harness) {
    session_round_trips_every_field(h).await;
    reading_an_unknown_session_is_none(h).await;
    user_listing_is_ordered_and_scoped(h).await;
    closing_one_session_removes_it_from_the_user_listing(h).await;
    revoke_all_reports_only_sessions_actually_removed(h).await;
    closing_an_unknown_session_removes_nothing(h).await;
    reopening_a_session_id_does_not_duplicate_the_listing(h).await;
    touching_a_session_records_activity_without_extending_its_life(h).await;
    an_expired_session_leaves_no_listing_entry_behind(h).await;
    a_past_cap_lineage_does_not_hide_a_live_one(h).await;
    restoring_a_session_keeps_its_original_deadline(h).await;
    a_lineage_is_read_through_its_live_session(h).await;
    a_session_rotates_once(h).await;
    a_rotation_keeps_a_re_authentication_it_did_not_read(h).await;
    closing_a_lineage_ends_its_sessions_and_no_others(h).await;

    upload_session_round_trips_every_field(h).await;
    uploader_listing_is_ordered_and_scoped(h).await;
    a_pending_address_is_uploader_scoped_and_ends_with_the_session(h).await;
    discarding_a_session_withdraws_its_pending_address(h).await;
    a_live_address_spans_every_uploader_and_ends_with_the_session(h).await;
    recording_a_range_moves_set_clock_and_status_together(h).await;
    ranges_recorded_concurrently_all_land(h).await;
    a_range_recorded_against_a_discarded_session_is_lost(h).await;
    finalization_is_claimed_exactly_once(h).await;
    an_unclaimed_discard_never_takes_a_claimed_session(h).await;
    a_claimed_session_leaves_the_eviction_view(h).await;
    a_claimed_session_outlives_the_lifetime_cap(h).await;
    a_terminal_session_takes_no_range(h).await;
    a_terminal_session_is_not_an_eviction_candidate(h).await;
    a_failed_session_carries_its_failure_code(h).await;
    discarding_removes_the_record_its_ranges_and_its_listing(h).await;
    eviction_candidates_are_ordered_by_progress_and_bounded(h).await;
    the_claimed_listing_is_exactly_the_sessions_awaiting_their_finalizer(h).await;
    an_expired_upload_session_leaves_no_listing_entry_behind(h).await;

    a_challenge_is_single_use(h).await;
    a_challenge_expires_with_its_store(h).await;
    an_enrollment_redeems_by_either_spelling_and_burns_both(h).await;
    an_unissued_enrollment_code_is_not_taken(h).await;
    an_enrollment_expires_with_its_store(h).await;
    relaying_requires_a_live_channel(h).await;
    relayed_payloads_drain_in_order_and_by_direction(h).await;
    closing_a_channel_drops_both_mailboxes(h).await;

    an_oidc_authorization_is_single_use(h).await;
    an_oidc_authorization_expires_with_its_store(h).await;
    an_oidc_authorization_is_live_until_its_deadline(h).await;

    a_device_poll_is_due_only_after_its_interval(h).await;
    a_device_poll_too_soon_raises_the_interval(h).await;
    two_polls_racing_one_handle_claim_one_slot(h).await;
    a_provider_slow_down_raises_the_interval(h).await;
    a_finished_device_authorization_is_gone(h).await;
    a_device_authorization_expires_with_its_store(h).await;

    run_all_cohorts(h).await;
}

/// Run every [`CohortHarness`] case above, in order.
///
/// A second entry point rather than a subset of [`run_all`], because the cohort map's adapter is
/// a different backend from the other five stores' — so the two suites are run against different
/// harnesses, and only the deterministic double is both.
pub async fn run_all_cohorts(h: &dyn CohortHarness) {
    observing_a_cohort_twice_is_one_row_that_moves_last_seen(h).await;
    cohorts_are_listed_oldest_first(h).await;
    a_cohort_is_scoped_to_its_account(h).await;
    the_cohort_map_does_not_expire(h).await;
}
