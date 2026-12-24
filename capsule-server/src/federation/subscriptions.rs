//! Local album subscriptions: "this server pulls album A from peer P for local user U, under
//! capability C" (design/federation/index.md, Token Lifecycle step 1; #1035).
//!
//! # Where a subscription comes from
//!
//! An album's owner mints a capability on the album's home server for **this** server and the
//! member it carries (`POST /v1/albums/{album_id}/capabilities` there). The token travels in the
//! share invite to the member's client, which posts it here, to the member's own home server
//! (`POST /v1/federation/subscriptions`). This module is what that post becomes: a durable row
//! the egress pull worker reads its jobs from.
//!
//! The token is **verified before it is stored**, against the issuer's operator-pinned key
//! ([`verify_received`](super::capability::verify_received)): its `iss` must be the peer the
//! client named and its `sub` must be this server. A capability this server could not present
//! is never recorded, so nothing a client invents becomes a job.
//!
//! # One row per subscriber, peer and album
//!
//! Keyed `(subscriber, peer, album)`. Posting a grant for a key already held keeps whichever
//! token lives longer ([`SubscriptionStore::put`]), so a client replaying an old invite never
//! replaces the successor a refresh stored, and a fresh invite revives a subscription whose
//! token lapsed.
//!
//! # Jobs are albums, not subscribers
//!
//! The pull worker's unit is a [`JobKey`]: one album and its home server. Two local members
//! subscribed to one album are one job, because the album's assets are the same bytes whoever
//! asked for them; [`SubscriptionStore::live_jobs`] answers the distinct keys, and
//! [`SubscriptionStore::of_job`] the subscriptions a pull may present.
//!
//! # An account holds a bounded number
//!
//! A subscription is a job the worker pulls every fifteen minutes, so nothing but a capability
//! from a pinned peer would otherwise bound how much pulling one account can make this server do.
//! Intake records a new key through [`SubscriptionStore::put_within`], which refuses it once the
//! subscriber holds [`MAX_SUBSCRIPTIONS_PER_ACCOUNT`]; a post for a key already held is a renewal
//! and is never refused. The puller's refresh goes through [`SubscriptionStore::renew`], which
//! is not capped because it never records a key: a subscription its member removed while a pull
//! was in flight stays removed, and the successor that pull holds is not kept.
//!
//! # A lapsed token is kept, not pulled
//!
//! A token is honoured for at most 24 hours, and only a refresh by the puller, or a fresh invite,
//! extends it. A subscription whose token has lapsed is still listed to its subscriber, so a client
//! can tell that it needs a new invite, but it is no job: its issuer would refuse every request
//! presenting it.
//!
//! # What lives where
//!
//! - This file — the record, the port and [`SubscriptionJobs`], the production
//!   [`JobSource`].
//! - [`memory`] — [`InMemorySubscriptions`], the deterministic double.
//! - [`postgres`] — [`PostgresSubscriptions`](postgres::PostgresSubscriptions), the durable
//!   adapter over `federation_subscriptions`.
//! - [`conformance`] — the suite both adapters pass.

use std::fmt;
use std::sync::Arc;

use jiff::{SignedDuration, Timestamp};

use super::PeerId;
use super::capability::Scope;
use super::pull::{JobKey, JobSource};
use crate::store::{AlbumId, Clock, StoreFuture, UserId, deadline};

pub mod conformance;
pub mod memory;
pub mod postgres;

pub use self::memory::InMemorySubscriptions;

/// The longest capability token intake reads, in bytes.
///
/// A token is nine short claims under a hybrid signature, about five kibibytes. Eight is what a
/// reverse proxy commonly allows one header line, and the token travels in one.
pub const MAX_CAPABILITY_BYTES: usize = 8 * 1024 - "Authorization: Bearer \r\n".len();

/// The most subscriptions one account may hold, live or lapsed.
///
/// A thousand: far more albums than a member is shared into across peers, and few enough that
/// one account cannot make the pull worker's round, which visits every job, the size of a peer's
/// catalogue. A lapsed subscription counts, because it is still a row its subscriber can revive
/// with a fresh invite; unsubscribing frees its place.
pub const MAX_SUBSCRIPTIONS_PER_ACCOUNT: u32 = 1_000;

/// How long an album's pulls fail before its subscriptions are marked degraded: 30 days.
///
/// Long enough that a peer moving house or replacing a disk never shows as lost, and short
/// enough that a member learns while the album's owner still remembers the server.
pub const DEGRADED_AFTER: SignedDuration = SignedDuration::from_hours(24 * 30);

/// A capability token as a subscription holds it.
///
/// Its own type so nothing prints it: the token is a bearer credential on its issuer, and a
/// derived `Debug` would publish it to any `tracing` field that formatted a subscription. It is
/// useless without this server's request-signing key, which is why it may be kept at all.
#[derive(Clone, PartialEq, Eq)]
pub struct CapabilityToken(String);

impl CapabilityToken {
    /// Wraps a token.
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    /// The token, to present as `Authorization: Bearer`.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for CapabilityToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CapabilityToken(<redacted>)")
    }
}

/// One local album subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// The local account the album is pulled for.
    pub subscriber: UserId,
    /// The album's home server: the capability's issuer, and what every pull fetches from.
    pub peer: PeerId,
    /// The album, as its home server names it.
    pub album: AlbumId,
    /// What the capability permits.
    pub scope: Scope,
    /// The capability's `jti`.
    pub jti: String,
    /// The capability itself.
    pub token: CapabilityToken,
    /// When the capability was issued.
    pub issued_at: Timestamp,
    /// When the capability stops being honoured.
    pub expires_at: Timestamp,
    /// The album's pinned protocol date, which a pull must speak.
    pub min_protocol_version: String,
    /// When this subscription was first recorded.
    pub subscribed_at: Timestamp,
    /// When its capability was last replaced.
    pub updated_at: Timestamp,
    /// When its job's pulls began to fail, while none has succeeded since; `None` once one does.
    ///
    /// Kept here and not beside the job's schedule, which is forgotten a week after its last
    /// attempt: a peer gone for good also stops renewing the capability, so within a day the
    /// job stops running, and only a durable row still knows how long the album has been stale.
    pub failing_since: Option<Timestamp>,
}

impl Subscription {
    /// The job this subscription feeds.
    pub fn job(&self) -> JobKey {
        JobKey::new(self.peer.clone(), self.album.clone())
    }

    /// Whether its album is marked degraded at `now`: its pulls have failed for
    /// [`DEGRADED_AFTER`] or longer (design/federation/pull.md, F5).
    pub fn is_degraded(&self, now: Timestamp) -> bool {
        self.failing_since
            .is_some_and(|since| deadline(since, DEGRADED_AFTER) <= now)
    }

    /// Whether its capability is still honoured at `now`.
    pub fn is_live(&self, now: Timestamp) -> bool {
        now < self.expires_at
    }
}

/// What [`SubscriptionStore::put`] did, with the subscription as it now stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutOutcome {
    /// No subscription held the key; this one is recorded.
    Created(Subscription),
    /// One did, and the posted capability outlives its token, so the token was replaced. The
    /// stored `subscribed_at` is kept.
    Replaced(Subscription),
    /// One did, and its token lives at least as long as the posted one. Nothing changed.
    Kept(Subscription),
}

impl PutOutcome {
    /// The subscription as it now stands.
    pub fn subscription(&self) -> &Subscription {
        match self {
            Self::Created(subscription)
            | Self::Replaced(subscription)
            | Self::Kept(subscription) => subscription,
        }
    }

    /// The name this outcome travels under, for a log field.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Created(_) => "created",
            Self::Replaced(_) => "replaced",
            Self::Kept(_) => "kept",
        }
    }
}

/// Where local album subscriptions are kept.
pub trait SubscriptionStore: fmt::Debug + Send + Sync {
    /// Record `subscription` under its `(subscriber, peer, album)` key.
    ///
    /// Atomic: with a subscription already under the key, its token is replaced only when the
    /// posted one's `expires_at` is later, and its `subscribed_at` and `failing_since` are kept
    /// either way: a fresh capability is not a pull that succeeded.
    fn put(&self, subscription: Subscription) -> StoreFuture<'_, PutOutcome>;

    /// [`put`](Self::put), unless it would create a key while the subscriber already holds
    /// `limit` subscriptions: then nothing is written and the answer is `None`.
    ///
    /// Atomic with every other write: two concurrent posts of new keys by one subscriber at
    /// `limit - 1` record one of them, never both. A key already held is put whatever the count,
    /// so a renewal is never refused.
    fn put_within(
        &self,
        subscription: Subscription,
        limit: u32,
    ) -> StoreFuture<'_, Option<PutOutcome>>;

    /// [`put`](Self::put) for a key already held, and nothing for one that is not: the answer
    /// is then `None` and nothing is written.
    ///
    /// The puller's refresh: it renews the subscription it pulled under, and atomically never
    /// re-creates one its member removed while the pull was in flight. Never
    /// [`PutOutcome::Created`].
    fn renew(&self, subscription: Subscription) -> StoreFuture<'_, Option<PutOutcome>>;

    /// Every subscription of `subscriber`, live or lapsed, ordered by peer and then album.
    fn of_subscriber<'a>(&'a self, subscriber: &'a UserId) -> StoreFuture<'a, Vec<Subscription>>;

    /// Forget `subscriber`'s subscription to `album` on `peer`. Whether there was one.
    fn remove<'a>(
        &'a self,
        subscriber: &'a UserId,
        peer: &'a PeerId,
        album: &'a AlbumId,
    ) -> StoreFuture<'a, bool>;

    /// Every subscription feeding `job`, live or lapsed, ordered by subscriber.
    fn of_job<'a>(&'a self, job: &'a JobKey) -> StoreFuture<'a, Vec<Subscription>>;

    /// Record how `job`'s last pull ended, on every subscription feeding it: `Some(at)` for one
    /// that failed at `at`, which keeps an earlier `failing_since`, and `None` for one that
    /// succeeded, which clears it.
    fn settle<'a>(&'a self, job: &'a JobKey, failed_at: Option<Timestamp>) -> StoreFuture<'a, ()>;

    /// Every job with at least one subscription live at `now`, each once, in [`JobKey`] order.
    fn live_jobs(&self, now: Timestamp) -> StoreFuture<'_, Vec<JobKey>>;
}

/// The production [`JobSource`]: the jobs every live subscription feeds, at the clock's now.
#[derive(Debug, Clone)]
pub struct SubscriptionJobs {
    store: Arc<dyn SubscriptionStore>,
    clock: Arc<dyn Clock>,
}

impl SubscriptionJobs {
    /// The jobs `store` holds, read at `clock`'s now.
    pub fn new(store: Arc<dyn SubscriptionStore>, clock: Arc<dyn Clock>) -> Self {
        Self { store, clock }
    }
}

impl JobSource for SubscriptionJobs {
    fn jobs(&self) -> StoreFuture<'_, Vec<JobKey>> {
        Box::pin(async move {
            let jobs = self.store.live_jobs(self.clock.now()).await?;
            tracing::debug!(jobs = jobs.len(), "listed the live subscriptions' jobs");
            Ok(jobs)
        })
    }

    fn settle<'a>(&'a self, job: &'a JobKey, failed_at: Option<Timestamp>) -> StoreFuture<'a, ()> {
        self.store.settle(job, failed_at)
    }
}

#[cfg(test)]
mod tests;
