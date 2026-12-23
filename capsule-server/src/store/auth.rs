//! [`AuthStateStore`] — session records and the per-user session index, as one fact.
//!
//! # The bug this shape makes unrepresentable
//!
//! The Salvo `SessionStorage` exposed the record and the index as six independent operations:
//! `save_session`, `get_session`, `delete_session`, `add_user_session`, `get_user_sessions`,
//! `delete_user_sessions_key`. Opening a session called two of them; closing one called
//! exactly one. So `revoke_session` deleted the record and left the session id in
//! `capsule:user_sessions:<user>`, and `revoke_all_for_user` — which counted *index entries* —
//! told the user it had "signed out N devices" with one phantom device per prior refresh.
//!
//! It is not fixed here by remembering to delete both. It is fixed by removing the ability to
//! address them separately:
//!
//! - **No operation names the index.** There is no `add_user_session`, no `get_user_sessions`,
//!   no `delete_user_sessions_key`. The index is an adapter's internal derivative of the
//!   record set and has no lifetime, no key and no entry point of its own.
//! - **The write takes a whole [`SessionRecord`]**, which carries its own `user_id`. A caller
//!   cannot express "record without index entry", because it never supplies the index entry —
//!   the store derives it.
//! - **The removals take only a [`SessionId`]** and return the *records they removed*. The
//!   store looks the record up to learn its user, so it always has both halves. A caller
//!   cannot express "index entry without record" either.
//! - **Every read returns [`SessionRecord`] values, never ids.** An index entry whose record
//!   is gone is therefore not observable through this port, so nothing downstream can count
//!   one. [`AuthStateStore::close_all_for_user`] returns the removed records, so the number a
//!   revoke-all reports is `Vec::len()` of things that actually went away — there is no other
//!   number to report.

use std::fmt;

use jiff::{SignedDuration, Timestamp};
use uuid::Uuid;

use super::{LineageId, SessionId, StoreFuture, UserId};

/// One open authentication session.
///
/// Deliberately derives no `serde`: how a session is encoded is the adapter's business (the
/// Postgres row's columns), not the record's. A record that
/// carried its own wire format is how the generic blob store started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    /// The session's own identifier — the value a refresh token names.
    pub session_id: SessionId,
    /// The account the session authenticates.
    pub user_id: UserId,
    /// The lineage this session belongs to: every session one sign-in led to shares it.
    ///
    /// Set when the sign-in opens its first record and carried forward by a refresh. A ceremony
    /// that spans a rotation names this rather than [`Self::session_id`], which the rotation
    /// replaces. An identifier, not a secret.
    pub lineage: LineageId,
    /// The session whose refresh opened this one, or `None` for the session a sign-in opened.
    ///
    /// What tells a retried refresh from a replayed one: only the token of *this* session, and
    /// only shortly after [`Self::created_at`], is answered with the successor it already bought.
    pub rotated_from: Option<SessionId>,
    /// When this session *record* was minted.
    ///
    /// A refresh rotates the session, so this moves every time — it is the age of the record,
    /// not of the sign-in. [`Self::authenticated_at`] is the one that answers "when did this
    /// user last prove a credential", and the two are deliberately separate because conflating
    /// them makes any freshness check vacuous: a rotation every fifteen minutes would keep
    /// resetting it.
    pub created_at: Timestamp,
    /// When the user last presented a credential on this session's lineage.
    ///
    /// Set at sign-in and **carried forward unchanged by a refresh**. This is what a
    /// re-authentication gate reads: starting a cross-device add requires a fresh local
    /// device authorization, and while the server cannot verify a biometric, it can refuse to
    /// act on a session whose owner has not proved anything in hours.
    pub authenticated_at: Timestamp,
    /// When this session's lineage began: the sign-in (or registration) that opened its first
    /// record.
    ///
    /// Set once and **never moved** — not by a refresh, which carries it across the rotation,
    /// and not by a re-authentication, which moves [`Self::authenticated_at`] instead. It is
    /// what the hard cap ([`AuthStateStore::hard_cap`]) measures from, so a session that
    /// rotates every day still ends on schedule.
    pub signed_in_at: Timestamp,
    /// When the session was last seen. Refreshed by [`AuthStateStore::touch_session`].
    pub last_active_at: Timestamp,
    /// The `User-Agent` the opening ceremony carried, for the devices listing.
    pub user_agent: Option<String>,
    /// The address the opening ceremony came from, for the devices listing.
    pub ip_address: Option<String>,
    /// The advisory device-cohort hash asserted at session creation.
    ///
    /// **Legibility metadata only.** No authorization path reads it — the JWT claims carry no
    /// cohort field — so it groups a physical device's re-enrollments in the devices view and
    /// nothing more.
    pub cohort_hash: Option<String>,
    /// The directory device the client claimed to be.
    ///
    /// A *different* identifier space from [`Self::cohort_hash`]: the cohort groups
    /// re-enrollments of one physical device, this names one directory device. Typed as a
    /// [`Uuid`] rather than a string so the normalization the Salvo tree did by hand at every
    /// call site — parse, reject the nil uuid, re-render lowercase-hyphenated — happens once,
    /// above this port. It is client-asserted and unverified, so it must never gate anything.
    pub device_id: Option<Uuid>,
}

/// The default sliding inactivity window: 180 days without an access-token issuance.
///
/// A deployment may configure a different one when it constructs its adapter; what it may not
/// do is vary it per call, which is why no operation here takes a TTL.
pub const DEFAULT_SESSION_TTL: SignedDuration = SignedDuration::from_hours(180 * 24);

/// The default hard cap: 365 days from sign-in, never reset.
///
/// Configured with the adapter, like [`DEFAULT_SESSION_TTL`].
pub const DEFAULT_SESSION_HARD_CAP: SignedDuration = SignedDuration::from_hours(365 * 24);

/// The instant a session (re)opened at `now` stops being honoured.
///
/// The earlier of the sliding window measured from `now` and the hard cap measured from
/// `signed_in_at`. Pure, so the rule both adapters and the refresh route apply is one function
/// with one set of tests.
#[must_use]
pub fn session_deadline(
    signed_in_at: Timestamp,
    now: Timestamp,
    ttl: SignedDuration,
    hard_cap: SignedDuration,
) -> Timestamp {
    super::deadline(now, ttl).min(super::deadline(signed_in_at, hard_cap))
}

/// Session state: the records, and the per-user view of them.
///
/// See the module docs for why this port has six operations and not the Salvo trait's twelve,
/// and for why none of them mentions an index.
pub trait AuthStateStore: std::fmt::Debug + Send + Sync {
    /// The sliding inactivity window a session is opened under.
    ///
    /// Every [`Self::open_session`] — a sign-in, and the rotation every refresh performs — stores
    /// the record for this long from the moment it is opened, so each access-token issuance
    /// resets the clock. [`Self::touch_session`] records activity and deliberately does **not**
    /// extend the window: only an issuance slides it, never a request's traffic.
    fn ttl(&self) -> SignedDuration;

    /// The hard cap on a session lineage, measured from [`SessionRecord::signed_in_at`].
    ///
    /// Never reset: a rotation carries `signed_in_at` forward, so no amount of refreshing keeps
    /// a session alive past it. It bounds the window a silently exfiltrated token stays good
    /// on an active device.
    fn hard_cap(&self) -> SignedDuration;

    /// When `record`, opened at `now`, stops being honoured — [`session_deadline`] under this
    /// store's configured lifetimes.
    fn expires_at(&self, record: &SessionRecord, now: Timestamp) -> Timestamp {
        session_deadline(record.signed_in_at, now, self.ttl(), self.hard_cap())
    }

    /// Open `record`'s session, making it visible to
    /// [`Self::read_session`] **and** to [`Self::sessions_for_user`] in one step.
    ///
    /// It stays visible until [`Self::expires_at`] — the sliding window from now, clipped to the
    /// hard cap. A record whose lineage is already past its cap is therefore stored already
    /// expired, which is the same as not being opened.
    ///
    /// Re-opening an id that is already live replaces the record and does not duplicate the
    /// user's listing — an id is one session, however many times it is written.
    fn open_session(&self, record: SessionRecord) -> StoreFuture<'_, ()>;

    /// Put back a session the caller just closed, under the deadline it already had.
    ///
    /// Unlike [`Self::open_session`] this is not an issuance, so it does not slide the window:
    /// the record lives until [`Self::expires_at`] measured from [`SessionRecord::created_at`],
    /// the issuance that last opened it, which is also when its refresh token dies. A password
    /// change closes every session of the account and restores the caller's this way. A record
    /// whose deadline has passed is stored already expired. The listing behaves exactly as for
    /// [`Self::open_session`].
    fn restore_session(&self, record: SessionRecord) -> StoreFuture<'_, ()>;

    /// The live session `session`, or `None` if it never existed, was closed, or expired.
    fn read_session<'a>(&'a self, session: &'a SessionId)
    -> StoreFuture<'a, Option<SessionRecord>>;

    /// Refresh a live session's `last_active_at`, returning the updated record.
    ///
    /// `None` means there was no live session to refresh — which is the whole answer, since a
    /// refreshed session's TTL is a property of the store and not something the caller extends.
    fn touch_session<'a>(
        &'a self,
        session: &'a SessionId,
        last_active_at: Timestamp,
    ) -> StoreFuture<'a, Option<SessionRecord>>;

    /// Record that the user proved a credential on `session` at `at`.
    ///
    /// Moves [`SessionRecord::authenticated_at`] and nothing else, returning the updated record
    /// or `None` if there was no live session. Distinct from [`Self::touch_session`], which
    /// records *activity*: activity is a request arriving, and this is a password crossing the
    /// wire again. A gate that could not tell them apart would be satisfied by traffic.
    fn mark_authenticated<'a>(
        &'a self,
        session: &'a SessionId,
        at: Timestamp,
    ) -> StoreFuture<'a, Option<SessionRecord>>;

    /// The live session of `lineage`, or `None` if the lineage has ended.
    ///
    /// At most one exists: [`Self::rotate_session`] closes a lineage's session as it opens the
    /// successor.
    fn session_of_lineage<'a>(
        &'a self,
        lineage: &'a LineageId,
    ) -> StoreFuture<'a, Option<SessionRecord>>;

    /// Close `presented` and open `successor` in its place, as one step.
    ///
    /// `successor` is stored with the [`SessionRecord::authenticated_at`] that `presented` holds
    /// at that moment and not the one the caller read: a re-authentication may have landed in
    /// between, and rotating it away would ask the person for the credential again.
    ///
    /// Returns whether it did. `false` means `presented` was not live, and then nothing was
    /// opened. No other operation sees a moment with neither session or with both, so of two
    /// refreshes racing on one token exactly one rotates and the other finds the successor, and
    /// a revocation of the lineage or the account either ends `presented` first or ends
    /// `successor` too.
    fn rotate_session<'a>(
        &'a self,
        presented: &'a SessionId,
        successor: SessionRecord,
    ) -> StoreFuture<'a, bool>;

    /// Close every live session of `lineage`, returning the records removed, oldest first.
    fn close_lineage<'a>(&'a self, lineage: &'a LineageId) -> StoreFuture<'a, Vec<SessionRecord>>;

    /// Close one session, returning the record that was removed.
    ///
    /// `None` means nothing was removed. There is no variant of this that removes the record
    /// but not the user's view of it: the store reads the record to learn its user, so both
    /// halves go together or neither does.
    fn close_session<'a>(
        &'a self,
        session: &'a SessionId,
    ) -> StoreFuture<'a, Option<SessionRecord>>;

    /// Every live session for `user`, oldest first, ties broken by session id.
    ///
    /// The order is part of the contract, not an accident of the backend: the devices listing
    /// is a user-visible surface, and a set-backed adapter must sort to
    /// conform rather than serve whatever order it happens to hold.
    fn sessions_for_user<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Vec<SessionRecord>>;

    /// Every account with a live session, in id order: who an operator's sign-out of everybody
    /// reaches.
    fn users_with_sessions(&self) -> StoreFuture<'_, Vec<UserId>>;

    /// Close every session for `user`, returning the records actually removed, oldest first.
    ///
    /// This is the revoke-all ceremony, and the returned length is the number a client is told.
    /// Global by construction: the caller's own session is among `user`'s sessions, so a
    /// revoke-all signs the caller out too — the point of the ceremony, not an
    /// oversight. Running it twice returns an empty second time; there is no residue to count.
    fn close_all_for_user<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Vec<SessionRecord>>;
}

// -------------------------------------------------------------------------------------------
// Device cohorts
// -------------------------------------------------------------------------------------------

/// One physical device's history with an account.
///
/// The durable half of the cohort story. A session store forgets a cohort exactly when the
/// "have I seen this device before?" question becomes worth asking — a user reinstalls, gets a
/// new `device_id` by design, and the sessions that carried the old one have long expired. So
/// the map outlives sessions, and `first_seen` is what lets a client say *"a device you've used
/// before (last seen March)"* rather than presenting a stranger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CohortRecord {
    /// The account. Folded into the hash itself, so the same physical device under two accounts
    /// yields unlinkable values and this field is a scoping key rather than a correlation one.
    pub user_id: UserId,
    /// The advisory hash the client asserted.
    pub cohort_hash: String,
    /// The first time this account saw it.
    pub first_seen: Timestamp,
    /// The most recent time.
    pub last_seen: Timestamp,
}

/// The durable `device_cohorts(user_id, cohort_hash, first_seen, last_seen)` map.
///
/// **Advisory storage, structurally.** Nothing here is read by an authorization path, and the
/// port offers no lookup that could tempt one: there is no "is this cohort trusted", no
/// per-cohort flag, and no way to ask about a cohort across accounts. A client asserts the value
/// and the server records it; that is the whole contract.
pub trait CohortStore: fmt::Debug + Send + Sync {
    /// Record that `user` was seen under `cohort_hash` at `at`.
    ///
    /// Sets `first_seen` on the first sighting and moves `last_seen` on every one. Idempotent in
    /// the sense that matters: seeing the same cohort twice is one row, not two.
    fn observe<'a>(
        &'a self,
        user: &'a UserId,
        cohort_hash: &'a str,
        at: Timestamp,
    ) -> StoreFuture<'a, CohortRecord>;

    /// Every cohort `user` has ever been seen under, oldest first seen first.
    ///
    /// The order is part of the contract for the same reason the session listing's is: this is a
    /// user-visible surface, and a set-backed adapter must sort to conform rather than the suite
    /// being loosened to accept whatever order it holds.
    fn cohorts_for_user<'a>(&'a self, user: &'a UserId) -> StoreFuture<'a, Vec<CohortRecord>>;
}

#[cfg(test)]
mod tests;
