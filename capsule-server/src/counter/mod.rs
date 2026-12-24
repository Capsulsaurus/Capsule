//! Rate-limit and attempt counters — the fourth thing the Salvo grab-bag carried.
//!
//! # Why this is a port of its own and not a field on another
//!
//! The state ports give homes to three of the old `SessionStorage`'s four responsibilities —
//! session records, the per-user index, and the ceremony records — and deliberately leave this
//! one out. Counters
//! are not records, and the difference is not stylistic: **a lost record is a ceremony the user
//! retries; a lost increment is one more password guess than the policy allows.** Folding them
//! into [`AuthStateStore`](crate::store::AuthStateStore) would have rebuilt the grab-bag one
//! field at a time, which is the thing the split state ports exist to avoid.
//!
//! # Increment and decide are one operation, always
//!
//! [`CounterStore::hit`] returns the verdict, not the count. A caller that read a counter,
//! compared it to a limit, and then incremented would let every request in a burst read the
//! same under-limit value — which is precisely the burst a limiter exists to stop, and the
//! reason "rate limiting" implemented as read-then-write is a limiter in name only.
//!
//! Nothing here exposes a bare read against which a caller could make that mistake.
//! [`CounterStore::peek`] exists and returns a [`Verdict`] rather than a number, so the worst a
//! caller can do with it is decide the same way twice.
//!
//! # The window belongs to the limit, never to the caller
//!
//! A [`Budget`] carries its own window and its own ceiling, and a [`CounterKey`] names what is
//! being limited. There is no `hit(key, limit, window)` overload, for the same reason the
//! ceremony stores take no TTL argument: a window a caller supplies is a window two call sites
//! eventually disagree about, and the disagreement is invisible until somebody is limited at the
//! wrong rate.
//!
//! # Fixed windows, stated plainly
//!
//! This is a **fixed-window** counter: the window starts at the first hit and resets when it
//! passes. That admits up to twice the budget across a window boundary — the classic fixed-window
//! burst — and it is chosen anyway because the alternatives (sliding logs, token buckets) either
//! store per-request state or need a background refill, and both are a larger promise than a
//! v1 abuse gate needs. Where the doubled burst would matter the budget is halved rather than
//! the algorithm changed, and this paragraph is the record of that trade rather than a comment
//! somebody later mistakes for a bug.
//!
//! One limit has the other shape: a failed sign-in makes the next one wait, longer each time
//! ([`Backoff`], [`CounterStore::back_off`]). It is one row per key like the rest, counted and
//! decided in one step.
//!
//! # The map of windows is bounded, twice — and partitioned, so the bounds are not shared
//!
//! A counter's *key* is frequently derived from something a caller sent — a share-link id, a
//! drop-link id, a redirect host. A key space every caller can extend is a map that only
//! grows, and this one is process-wide and shared by every limiter on the surface, so growth
//! here is not one feature's problem. Two bounds, the same pair
//! [`InMemoryOidcAuthorizations`](crate::store::memory::InMemoryOidcAuthorizations) carries:
//!
//! - **Purged on every write.** A window whose budget has lapsed decides nothing — `verdict`
//!   already treats it as absent — so it is dropped rather than kept as a row nobody reads. The
//!   map holds live windows plus whatever lapsed since the last hit, never everything ever
//!   counted.
//! - **A ceiling.** Past its ceiling a key that has no window yet is refused with
//!   [`StoreError::Rejected`](crate::store::StoreError::Rejected), while every key that already has one keeps counting. Callers
//!   treat a counter error as a refusal, so a full partition fails *closed*: a limiter under
//!   memory pressure denies rather than waves through, and an attacker cannot switch a limiter
//!   off by loading the store.
//!
//! # The ceiling is per [`CounterKey`] variant, never one number for everything
//!
//! One shared ceiling makes every limiter share a fate. Two surfaces charge a caller-controlled
//! key *before* resolving what it names — the share path and the drop path (the enrollment
//! redemption did too, until issue #528 keyed it on the code's spelling instead) — and the drop
//! path's window is an hour long, so it is the cheapest of them to hold saturated. Under a single ceiling, a flood against that one surface would refuse a
//! **first** key to every other: a first-time share view, a first enrollment redemption after a
//! reboot, the first OIDC sign-in of the day. Each of those maps a counter error to a fail-closed
//! `503`, so the weakest surface would decide the availability of all four.
//!
//! So the store holds one partition per variant, each with [`CounterKey::ceiling`] sized from
//! that variant's own window and its own plausible rate of *distinct* keys — see the constants
//! below for the arithmetic. Filling one partition refuses new keys in that partition only. The
//! totals are deliberately close to the single ceiling they replace, because the point is not to
//! hold more windows; it is that the windows one surface holds are not the windows another
//! surface is denied.
//!
//! # What a legitimate caller experiences when a ceiling bites
//!
//! The paragraphs above describe the mechanism. This is the consequence, which is the part worth
//! knowing at three in the morning.
//!
//! Partitioning bounds the blast radius; it does not make the flooded surface well. `DropLink`
//! is the cheapest partition to hold saturated — twenty thousand fabricated but well-formed ids
//! across an hour-long window, under six a second — and while it is saturated, every visitor
//! arriving at a drop link the store holds no window for is refused. That is a **first-time**
//! visitor: a link already being counted keeps being counted, so the flood cannot evict anyone
//! it has not already locked out.
//!
//! Those callers are told `429` with an `error.*_at_capacity` code and a `retry_after`, **not**
//! the `503 error.*_unavailable` a broken store renders. The refusal is fail-closed either way;
//! what changes is that a client can back off instead of reporting an outage, and an operator
//! paged on `5xx` can tell "saturated by design" from "the store is down" without reading a
//! server-side `WARN` and inferring it. The distinction is the whole reason the ceiling refusal
//! has a code of its own.
//!
//! What partitioning is *not* is a fix for the flood. A per-source key is what bounds it: the
//! share and drop paths charge [`CounterKey::ShareSource`] and [`CounterKey::DropSource`] first
//! (the upload writes charge [`CounterKey::UploadSessionsSource`] and
//! [`CounterKey::UploadChunksSource`] beside their per-account keys),
//! keyed on the client address [`crate::client_addr`] resolves through the deployment's trusted
//! proxies (#704), so one address cannot fill a partition faster than its own budget allows.
//!
//! # One lock per partition, and what that does and does not cover
//!
//! Each partition lives behind a [`Mutex`] of its own, in a fixed array built once and read
//! without a lock. Admission is independent — one partition's occupancy is invisible to
//! another's ceiling — and so, nearly, is *latency*: a sustained flood against one key
//! serialises `hit`, `peek` and `reset` for that variant only. A caller charging another variant
//! never waits on the flood's charges, and the flood's own hits never wait on any other lock.
//! The atomicity [`CounterStore::hit`] promises survives the split because a key never spans two
//! partitions, so its charge and its decision are still one critical section.
//!
//! The one way another variant's traffic holds a partition's lock is a purge of it. The lapsed
//! windows of a partition nobody writes to are collected by whoever writes next anywhere, but
//! only once a lock-free hint says one of them has lapsed, and only through a `try_lock` that
//! skips a partition someone holds rather than waiting on it. So a caller of one variant can
//! wait behind another variant's caller only for a sweep of its own partition's lapsed windows,
//! at most once per lapse there: how often that happens is set by its own partition's traffic,
//! never by the rate of the flood next door. Within one partition the flood still contends with
//! itself — the critical section holds no `.await` and its purge is linear in at most that
//! partition's ceiling — which is contention the flood's own surface pays, bounded by the
//! ceiling it is filling.
//!
//! This is defence in depth, not a licence. Every derived key should still be bounded where it
//! is built — the OIDC authorize validates the redirect before it charges
//! ([`CounterKey::OidcAuthorizeRefused`]), and the enrollment redemption keys on the shape of
//! the code rather than its value ([`CounterKey::EnrollmentRedemption`],
//! [`CounterKey::EnrollmentRedemptionMalformed`]).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use jiff::{SignedDuration, Timestamp};

use crate::store::{StoreFuture, UserId};

/// What is being limited, and for whom.
///
/// A closed enum rather than a string key. The Salvo grab-bag namespaced its counters by
/// hand-formatted strings, so two call sites that formatted a key differently silently kept two
/// counters — and the one that mattered was whichever the *attacker* did not hit.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum CounterKey {
    /// Enrollment-code redemptions presenting one [`EnrollmentSpelling`], deployment-wide
    /// (issue #528).
    ///
    /// Keyed on the **spelling** of the presented code and never on its value. A key built from
    /// the value is not guess-invariant: every wrong guess is a different string, so every wrong
    /// guess got a fresh budget and the limiter bounded nothing an attacker would do — the
    /// fault #528 reports. Nor can a wrong guess be charged to the pending enrollment it was
    /// aimed at, because a miss names no pending enrollment. What *is* invariant across guesses
    /// is the space being searched, so that is the key: one window per spelling, which bounds the
    /// guesses that can land on any one pending enrollment inside its lifetime (see
    /// [`budgets::ENROLLMENT_REDEMPTION`] for the arithmetic).
    ///
    /// The spelling comes from the route's shape check, for the reason [`Self::OidcAuthorize`]
    /// is built only from an admitted redirect host; anything malformed goes to
    /// [`Self::EnrollmentRedemptionMalformed`]. The key space is two values by construction.
    EnrollmentRedemption(EnrollmentSpelling),
    /// Every enrollment redemption presenting a code that is not even shaped like one.
    ///
    /// One bucket, as [`Self::OidcAuthorizeRefused`] is one bucket, and for the same reasons:
    /// a malformed attempt must still be throttled, and it must not be throttled *per code*,
    /// because the code is whatever the caller typed.
    EnrollmentRedemptionMalformed,
    /// Requests against one share link's opaque id.
    ShareLink(String),
    /// Requests from one source address, on the public share path (#704).
    ///
    /// Keyed on [`ClientAddr::source_key`](crate::client_addr::ClientAddr::source_key): the
    /// client the router resolved through the trusted proxies, never a forwarding header taken on
    /// its word.
    ShareSource(String),
    /// Drop-session creations against one upload link (invariant 31).
    DropLink(String),
    /// Drop-session creations from one source address (invariant 31, #704).
    ///
    /// Keyed as [`Self::ShareSource`] is.
    DropSource(String),
    /// Kibibytes re-read by one account's deep storage verifications, and its signed verdicts.
    DeepVerify(UserId),
    /// Upload sessions opened by one account (transfer/upload.md, Hostile Clients).
    ///
    /// Keyed on the authenticated uploader, never on the session or the hash: both are values
    /// the caller mints per request, so a budget keyed on either is a budget each request
    /// renews.
    UploadSessions(UserId),
    /// Chunks appended by one account, across every session it holds (transfer/upload.md,
    /// Hostile Clients).
    ///
    /// Per account and not per session, for the reason [`Self::UploadSessions`] is: a session
    /// is cheap to open, so a per-session budget is one a flood multiplies by opening more.
    UploadChunks(UserId),
    /// Upload sessions opened from one source address, across every account behind it
    /// (transfer/upload.md, Hostile Clients; #718).
    ///
    /// Keyed as [`Self::ShareSource`] is. Charged **after** [`Self::UploadSessions`], so a
    /// request the account's own budget refuses never reaches this one: one account flooding
    /// from a shared address spends at most its own allowance of the address's, and the other
    /// accounts behind that address keep the rest.
    UploadSessionsSource(String),
    /// Chunks appended from one source address, across every account and session behind it
    /// (transfer/upload.md, Hostile Clients; #718).
    ///
    /// Keyed and ordered as [`Self::UploadSessionsSource`] is, after [`Self::UploadChunks`].
    UploadChunksSource(String),
    /// Code attempts against one second-factor challenge.
    ///
    /// Keyed on the **challenge** and not the account, deliberately. A per-account key would let
    /// anyone who knows an address exhaust its budget with first-factor sign-ins they cannot
    /// complete, locking the owner out of an account whose password the attacker does not have.
    /// The challenge id is minted per ceremony and lives five minutes, so the budget it carries
    /// bounds exactly the thing being guessed: six digits, against one half-finished sign-in.
    SecondFactor(String),
    /// Account registrations from one source address.
    ///
    /// Charged by `POST /v1/auth/register` with
    /// [`ClientAddr::source_key`](crate::client_addr::ClientAddr::source_key) against
    /// [`budgets::REGISTRATION_SOURCE`] (#1001): registration is the one **unauthenticated
    /// write** on the surface, and this is what bounds its account oracle. Keyed on the source
    /// rather than the email, because an email-keyed limiter would bound repeated probes against
    /// one address while doing nothing about a sweep across many.
    RegistrationSource(String),
    /// Begun OIDC ceremonies naming one **admitted** redirect host.
    ///
    /// Keyed on the redirect URI's host, and constructed only after
    /// [`IdentityProvider::admits_redirect`](crate::auth::oidc::IdentityProvider::admits_redirect)
    /// has said so. That ordering is load-bearing rather than tidy: the policy admits the
    /// configured redirect and the two loopback literals, so **downstream of validation** the key
    /// space is three buckets and the budget is, in effect, a deployment-wide ceiling on how fast
    /// pending ceremonies can be begun — which is what bounds the ceremony store's growth.
    /// Upstream of validation the host is an arbitrary caller-supplied string, and a counter
    /// keyed on one is a map an unauthenticated caller grows a row at a time. Every refusal goes
    /// to [`Self::OidcAuthorizeRefused`] instead.
    ///
    /// [`Self::OidcBeginSource`] is charged first, so no one address can spend this bucket.
    OidcAuthorize(String),
    /// Every OIDC authorize whose redirect the policy refused, in one bucket.
    ///
    /// A refusal must still be throttled — otherwise the cheapest request on the surface is the
    /// one nothing counts — but it must not be throttled *per host*, because the host of a
    /// refused redirect is whatever the caller typed. So refusals share one deployment-wide
    /// window. That is deliberately blunt: it means a flood of invalid redirects can spend the
    /// refusal budget for everybody. It costs nothing real, because a client whose redirect the
    /// deployment admits never charges this bucket at all — only misconfigured and abusive
    /// callers do, and a misconfigured client's remedy is to be configured.
    ///
    /// A unit variant rather than `OidcAuthorize("<refused>")`: this enum exists because the
    /// retired surface namespaced counters with hand-formatted strings, and a sentinel string is
    /// that mistake with a nicer name.
    OidcAuthorizeRefused,
    /// Every OIDC device authorization begun, deployment-wide (issue #635).
    ///
    /// One bucket, because the begin carries nothing a caller does not choose: there is no
    /// redirect host to key on, and the binding challenge is a fresh random hash per ceremony,
    /// so keying on it would hand every request a fresh allowance. It is the same unauthenticated
    /// write into a store the authorize is, so it is bounded the way the authorize's admitted
    /// path is in effect — a ceiling on how fast pending ceremonies can be begun.
    OidcDevice,
    /// Requests from one federated peer server, across the sync and blob reads (
    /// invariant 21).
    ///
    /// Keyed on the peer's origin, never on the capability: a peer holding ten capabilities is
    /// one blast-radius boundary, and a budget per token would be a budget a peer widens by
    /// asking for more tokens. Events per hour; bytes per hour is [`Self::PeerBytes`].
    PeerRequests(String),
    /// Federated moderation reports from one peer against one account (invariant
    /// 24), keyed on `"{reporting_server}:{reported_user}"` as the contract bounds them.
    FederatedReports(String),
    /// Federated moderation reports from one peer against **every** account.
    ///
    /// The ceiling the per-account budget cannot provide: `reported_user` is a string a peer
    /// chooses, so a peer cycling accounts gets a fresh per-account allowance each time, and
    /// only a key that ignores the account bounds the peer's total volume.
    PeerReports(String),
    /// Reports at `POST /v1/federation/reports` from one **verified** reporting peer.
    ///
    /// Charged only once the report's signature has verified under the peer's pinned key
    /// (#529). Keyed on a claimed origin before verification, it was a budget anybody could
    /// spend on a real peer's behalf by sending garbage under its name, silencing it. What an
    /// anonymous caller can ask for before this is one peer-store read and one signature
    /// verification — the same work every bearer check costs on any authenticated route.
    FederatedIntake(String),
    /// One report nonce from one verified peer, keyed on `"{reporting_server}:{nonce}"` (#529).
    ///
    /// A one-hit budget whose window starts at the first hit is exactly "seen inside this
    /// window", so the counter port is the replay cache and no second store exists for it. Charged
    /// after the signature verifies, so a third party cannot burn a peer's nonces.
    FederatedReportNonce(String),
    /// One request-signature nonce from one peer, keyed on `"{peer}:{nonce}"` (#949).
    ///
    /// The replay memory of the signature every capability presentation carries
    /// ([`ReadBearer`](crate::federation::ReadBearer)), for the reason
    /// [`Self::FederatedReportNonce`] is the report's: a one-hit budget whose window starts at
    /// the first hit is "seen inside this window". Charged only once the signature has verified
    /// under the peer's pinned key, and not for a peer that is blocked or over its events budget,
    /// so the key space is what pinned peers' admitted requests make it.
    FederatedRequestNonce(String),
    /// Pull hints at `POST /v1/federation/hints` from one **verified** home server (#1158).
    ///
    /// Charged only once the hint's signature has verified under the peer's pinned key, for the
    /// reason [`Self::FederatedIntake`] is: keyed on an origin a body merely claims, it would be a
    /// budget a stranger spends to silence a real peer's hints.
    FederatedHints(String),
    /// One hint nonce from one verified home server, keyed on `"{home_server}:{nonce}"` (#1158).
    ///
    /// The hint's replay memory, for the reason [`Self::FederatedReportNonce`] is the report's.
    /// A partition of its own rather than the report's, so a peer hinting at its whole budget
    /// cannot fill the memory reports are refused closed by.
    FederatedHintNonce(String),
    /// One passphrase proof's nonce on one upload link, keyed on `"{opaque_id}:{nonce}"` (#1473).
    ///
    /// Spent only once the proof has verified, and a session creation is inside the link's own
    /// budget by then, so the key space is what guests who know a passphrase make it.
    DropProofNonce(String),
    /// Ciphertext served to one federated peer at `GET /v1/blob/{hash}`, in kibibytes (#476).
    ///
    /// The bytes-per-hour half of invariant 21's transfer budget, keyed on the peer's origin for
    /// the reason [`Self::PeerRequests`] is. Charged with [`CounterStore::charge`], one weighted
    /// call per delivery, and never as a loop of hits: kibibytes rather than bytes so a `u32`
    /// budget reaches terabytes an hour.
    PeerBytes(String),
    /// Validation failures of input pulled from one source peer by the egress pull worker (#964).
    ///
    /// The **error budget** design/federation/pull.md's circuit breaker spends: one unit per pull
    /// whose input failed validation, keyed on the source peer's origin. A transport failure
    /// never charges it — an unreachable peer is backed off, not distrusted. A spent budget
    /// opens the peer's circuit ([`crate::federation::pull`]).
    PeerPullErrors(String),
    /// Validation time the egress pull worker spent on one source peer's input, in
    /// milliseconds (#964).
    ///
    /// The receiving half's CPU-per-hour budget: the one per-peer CPU this server spends that a
    /// counter can measure. Charged with [`CounterStore::charge`], one weighted call per pull,
    /// for the reason [`Self::PeerBytes`] is.
    PeerPullCpu(String),
    /// Capability mints by one account (#529).
    ///
    /// Keyed on the authenticated owner: every mint writes a capability row, and nothing else
    /// bounds how many an account can write.
    CapabilityMints(UserId),
    /// Codes checked for one account, over every route that checks one (T5).
    ///
    /// Beside [`Self::SecondFactor`], which bounds one ceremony: a caller who holds the password
    /// mints a fresh challenge at will, and only a key that ignores the challenge bounds that.
    /// Reached only behind the password or a session, so a stranger cannot spend it.
    SecondFactorAccount(UserId),
    /// The one session a second-factor challenge may open, keyed on the challenge (T3).
    ///
    /// A one-hit budget as long as the challenge lives is exactly "already used", for the reason
    /// [`Self::FederatedReportNonce`] is: charging it is the decision, so two codes racing on one
    /// challenge open one session.
    SecondFactorSpent(String),
    /// Authenticator enrolments begun by one account.
    SecondFactorEnrolment(UserId),
    /// Passwords presented from one source address: sign-in, re-authentication and password
    /// change (L2).
    SignInSource(String),
    /// The run of failed sign-ins against one presented address (L3), keyed on its keyed hash and
    /// never on an account.
    ///
    /// So the store holds no addresses, and an address nobody registered is slowed exactly like
    /// one somebody did (L4). Charged through [`CounterStore::back_off`], not
    /// [`CounterStore::hit`].
    SignInAddress(String),
    /// Failed sign-ins presenting one sign-in device token (L5), keyed on the token's id.
    SignInDevice(String),
    /// Wrong passwords presented on one session, by re-authentication and password change (L6).
    SessionReauth(String),
    /// Ciphertext served to one source address through share links, in kibibytes.
    ///
    /// Keyed as [`Self::ShareSource`] is, in a partition of its own because the two count
    /// different things.
    ShareSourceBytes(String),
    /// Ciphertext served through one share link, in kibibytes. Keyed on the opaque id.
    ShareLinkBytes(String),
    /// Token refreshes of one sign-in's lineage (design/sessions.md, L4).
    ///
    /// Keyed on the lineage a verified refresh token carries, so the key is one this server
    /// signed. A stolen token and the honest client share the budget, and every other sign-in
    /// keeps its own.
    RefreshLineage(String),
    /// Challenges issued to one account for signing out everywhere.
    SignOutChallenge(UserId),
    /// Provider sign-ins begun from one source address, by redirect or by device code.
    ///
    /// Keyed as [`Self::ShareSource`] is, and charged before [`Self::OidcAuthorize`],
    /// [`Self::OidcAuthorizeRefused`] and [`Self::OidcDevice`], so one address cannot spend the
    /// buckets everybody shares.
    OidcBeginSource(String),
    /// Provider callbacks presented from one source address, whether their `state` is known or
    /// not.
    OidcCallbackSource(String),
    /// Enrollment codes issued to one account.
    EnrollmentIssue(UserId),
    /// Enrollment codes presented from one source address.
    ///
    /// Keyed as [`Self::ShareSource`] is, and charged before [`Self::EnrollmentRedemption`],
    /// which is one bucket for the deployment.
    EnrollmentRedeemSource(String),
    /// Payloads relayed through one enrollment channel, posted or drained.
    ///
    /// Keyed on the channel once it is known to be live, so a made-up handle mints no key.
    EnrollmentRelay(String),
    /// Fetches of one account's master-key escrow and sealed identity, counted together.
    RecoveryFetch(UserId),
}

/// Which of the two spellings an enrollment code was presented in.
///
/// The redemption limiter's key ([`CounterKey::EnrollmentRedemption`]). Two spellings, two
/// buckets, so a flood of guesses at the short form cannot spend the QR payload's budget: a
/// person whose typed fallback is throttled can still scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EnrollmentSpelling {
    /// The full-entropy form the QR payload carries.
    Full,
    /// The shorter transcribable numeric fallback.
    Fallback,
}

impl EnrollmentSpelling {
    /// The scope segment the counter key carries.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Fallback => "fallback",
        }
    }
}

/// The scope segment a key with nothing to be scoped *to* carries.
///
/// Only the unit variants use it: a counter that partitions by account or by address puts that
/// value here, and one that is a single global bucket has no such value to put. Named rather
/// than written inline at each arm so the two spellings cannot drift.
const GLOBAL_SCOPE: &str = "global";

impl CounterKey {
    /// The name this key travels under, for a log field.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::EnrollmentRedemption(_) => "enrollment_redemption",
            Self::EnrollmentRedemptionMalformed => "enrollment_redemption_malformed",
            Self::ShareLink(_) => "share_link",
            Self::ShareSource(_) => "share_source",
            Self::DropLink(_) => "drop_link",
            Self::DropSource(_) => "drop_source",
            Self::DeepVerify(_) => "deep_verify",
            Self::UploadSessions(_) => "upload_sessions",
            Self::UploadChunks(_) => "upload_chunks",
            Self::UploadSessionsSource(_) => "upload_sessions_source",
            Self::UploadChunksSource(_) => "upload_chunks_source",
            Self::SecondFactor(_) => "second_factor",
            Self::RegistrationSource(_) => "registration_source",
            Self::OidcAuthorize(_) => "oidc_authorize",
            Self::OidcAuthorizeRefused => "oidc_authorize_refused",
            Self::OidcDevice => "oidc_device",
            Self::PeerRequests(_) => "peer_requests",
            Self::FederatedReports(_) => "federated_reports",
            Self::PeerReports(_) => "peer_reports",
            Self::FederatedIntake(_) => "federated_intake",
            Self::FederatedReportNonce(_) => "federated_report_nonce",
            Self::FederatedRequestNonce(_) => "federated_request_nonce",
            Self::FederatedHints(_) => "federated_hints",
            Self::FederatedHintNonce(_) => "federated_hint_nonce",
            Self::DropProofNonce(_) => "drop_proof_nonce",
            Self::PeerBytes(_) => "peer_bytes",
            Self::PeerPullErrors(_) => "peer_pull_errors",
            Self::PeerPullCpu(_) => "peer_pull_cpu",
            Self::CapabilityMints(_) => "capability_mints",
            Self::RecoveryFetch(_) => "recovery_fetch",
            Self::EnrollmentRelay(_) => "enrollment_relay",
            Self::EnrollmentRedeemSource(_) => "enrollment_redeem_source",
            Self::EnrollmentIssue(_) => "enrollment_issue",
            Self::OidcCallbackSource(_) => "oidc_callback_source",
            Self::OidcBeginSource(_) => "oidc_begin_source",
            Self::SignOutChallenge(_) => "sign_out_challenge",
            Self::RefreshLineage(_) => "refresh_lineage",
            Self::ShareLinkBytes(_) => "share_link_bytes",
            Self::ShareSourceBytes(_) => "share_source_bytes",
            Self::SessionReauth(_) => "session_reauth",
            Self::SignInDevice(_) => "sign_in_device",
            Self::SignInAddress(_) => "sign_in_address",
            Self::SignInSource(_) => "sign_in_source",
            Self::SecondFactorEnrolment(_) => "second_factor_enrolment",
            Self::SecondFactorSpent(_) => "second_factor_spent",
            Self::SecondFactorAccount(_) => "second_factor_account",
        }
    }

    /// Which of [`InMemoryCounters`]' [`PARTITION_COUNT`] partitions this key lives in.
    ///
    /// One slot per variant, exactly as [`Self::as_str`] is one name per variant, so a key
    /// never spans two partitions and its charge-and-decide stays under one lock. An exhaustive
    /// match rather than a lookup by name, so a new variant cannot compile without a partition,
    /// and a [`Slot`] rather than a number, so it cannot name a partition the store lacks.
    fn partition_slot(&self) -> Slot {
        match self {
            Self::EnrollmentRedemption(_) => Slot::EnrollmentRedemption,
            Self::EnrollmentRedemptionMalformed => Slot::EnrollmentRedemptionMalformed,
            Self::ShareLink(_) => Slot::ShareLink,
            Self::ShareSource(_) => Slot::ShareSource,
            Self::DropLink(_) => Slot::DropLink,
            Self::DropSource(_) => Slot::DropSource,
            Self::DeepVerify(_) => Slot::DeepVerify,
            Self::UploadSessions(_) => Slot::UploadSessions,
            Self::UploadChunks(_) => Slot::UploadChunks,
            Self::UploadSessionsSource(_) => Slot::UploadSessionsSource,
            Self::UploadChunksSource(_) => Slot::UploadChunksSource,
            Self::SecondFactor(_) => Slot::SecondFactor,
            Self::RegistrationSource(_) => Slot::RegistrationSource,
            Self::OidcAuthorize(_) => Slot::OidcAuthorize,
            Self::OidcAuthorizeRefused => Slot::OidcAuthorizeRefused,
            Self::OidcDevice => Slot::OidcDevice,
            Self::PeerRequests(_) => Slot::PeerRequests,
            Self::FederatedReports(_) => Slot::FederatedReports,
            Self::PeerReports(_) => Slot::PeerReports,
            Self::FederatedIntake(_) => Slot::FederatedIntake,
            Self::FederatedReportNonce(_) => Slot::FederatedReportNonce,
            Self::FederatedRequestNonce(_) => Slot::FederatedRequestNonce,
            Self::FederatedHints(_) => Slot::FederatedHints,
            Self::FederatedHintNonce(_) => Slot::FederatedHintNonce,
            Self::DropProofNonce(_) => Slot::DropProofNonce,
            Self::PeerBytes(_) => Slot::PeerBytes,
            Self::PeerPullErrors(_) => Slot::PeerPullErrors,
            Self::PeerPullCpu(_) => Slot::PeerPullCpu,
            Self::CapabilityMints(_) => Slot::CapabilityMints,
            Self::RecoveryFetch(_) => Slot::RecoveryFetch,
            Self::EnrollmentRelay(_) => Slot::EnrollmentRelay,
            Self::EnrollmentRedeemSource(_) => Slot::EnrollmentRedeemSource,
            Self::EnrollmentIssue(_) => Slot::EnrollmentIssue,
            Self::OidcCallbackSource(_) => Slot::OidcCallbackSource,
            Self::OidcBeginSource(_) => Slot::OidcBeginSource,
            Self::SignOutChallenge(_) => Slot::SignOutChallenge,
            Self::RefreshLineage(_) => Slot::RefreshLineage,
            Self::ShareLinkBytes(_) => Slot::ShareLinkBytes,
            Self::ShareSourceBytes(_) => Slot::ShareSourceBytes,
            Self::SessionReauth(_) => Slot::SessionReauth,
            Self::SignInDevice(_) => Slot::SignInDevice,
            Self::SignInAddress(_) => Slot::SignInAddress,
            Self::SignInSource(_) => Slot::SignInSource,
            Self::SecondFactorEnrolment(_) => Slot::SecondFactorEnrolment,
            Self::SecondFactorSpent(_) => Slot::SecondFactorSpent,
            Self::SecondFactorAccount(_) => Slot::SecondFactorAccount,
        }
    }

    /// The array index of [`Self::partition_slot`], below [`PARTITION_COUNT`] by construction.
    fn partition_index(&self) -> usize {
        self.partition_slot() as usize
    }

    /// How many simultaneously live windows this variant's partition may hold.
    ///
    /// Per variant and never one number for all of them: see the module docs for why a shared
    /// ceiling is a shared fate, and [`ceilings`] for each number's arithmetic.
    pub fn ceiling(&self) -> usize {
        match self {
            Self::EnrollmentRedemption(_) => ceilings::ENROLLMENT_REDEMPTION,
            Self::EnrollmentRedemptionMalformed => ceilings::ENROLLMENT_REDEMPTION_MALFORMED,
            Self::ShareLink(_) | Self::ShareLinkBytes(_) => ceilings::SHARE_LINK,
            Self::DropLink(_) => ceilings::DROP_LINK,
            Self::ShareSource(_)
            | Self::EnrollmentRedeemSource(_)
            | Self::OidcCallbackSource(_)
            | Self::OidcBeginSource(_)
            | Self::ShareSourceBytes(_)
            | Self::SignInSource(_)
            | Self::DropSource(_)
            | Self::RegistrationSource(_) => ceilings::SOURCE_ADDRESS,
            Self::UploadSessionsSource(_) => ceilings::UPLOAD_SESSIONS_SOURCE,
            Self::UploadChunksSource(_) => ceilings::UPLOAD_CHUNKS_SOURCE,
            Self::DeepVerify(_)
            | Self::RecoveryFetch(_)
            | Self::EnrollmentIssue(_)
            | Self::SignOutChallenge(_) => ceilings::DEEP_VERIFY,
            Self::UploadSessions(_) | Self::UploadChunks(_) => ceilings::UPLOADING_ACCOUNT,
            Self::SecondFactor(_) | Self::SecondFactorSpent(_) => ceilings::SECOND_FACTOR,
            Self::OidcAuthorize(_) => ceilings::OIDC_AUTHORIZE,
            Self::OidcAuthorizeRefused => ceilings::OIDC_AUTHORIZE_REFUSED,
            Self::OidcDevice => ceilings::OIDC_DEVICE,
            Self::PeerRequests(_)
            | Self::PeerReports(_)
            | Self::PeerBytes(_)
            | Self::PeerPullErrors(_)
            | Self::PeerPullCpu(_) => ceilings::PEER_ORIGIN,
            Self::FederatedReports(_) => ceilings::FEDERATED_REPORTS,
            Self::FederatedIntake(_) => ceilings::FEDERATED_INTAKE,
            Self::FederatedReportNonce(_) => ceilings::FEDERATED_REPORT_NONCE,
            Self::FederatedRequestNonce(_) => ceilings::FEDERATED_REQUEST_NONCE,
            Self::FederatedHints(_) => ceilings::FEDERATED_HINTS,
            Self::FederatedHintNonce(_) => ceilings::FEDERATED_HINT_NONCE,
            Self::DropProofNonce(_) => ceilings::DROP_PROOF_NONCE,
            Self::CapabilityMints(_) => ceilings::CAPABILITY_MINTS,
            Self::EnrollmentRelay(_) => ceilings::ENROLLMENT_RELAY,
            Self::SessionReauth(_) | Self::RefreshLineage(_) => ceilings::SESSION_REAUTH,
            Self::SignInDevice(_) => ceilings::SIGN_IN_DEVICE,
            Self::SignInAddress(_) => ceilings::SIGN_IN_ADDRESS,
            Self::SecondFactorAccount(_) | Self::SecondFactorEnrolment(_) => {
                ceilings::SECOND_FACTOR_ACCOUNT
            }
        }
    }

    /// What the key is scoped to — the account, the link, the address — for the backend key
    /// that carries it. Paired with [`Self::as_str`], which names the kind.
    pub fn scope(&self) -> &str {
        match self {
            Self::SecondFactorEnrolment(user)
            | Self::SecondFactorAccount(user)
            | Self::DeepVerify(user)
            | Self::RecoveryFetch(user)
            | Self::EnrollmentIssue(user)
            | Self::SignOutChallenge(user)
            | Self::UploadSessions(user)
            | Self::UploadChunks(user)
            | Self::CapabilityMints(user) => user.as_str(),
            Self::EnrollmentRedemption(spelling) => spelling.as_str(),
            Self::ShareLink(scope)
            | Self::ShareSource(scope)
            | Self::DropLink(scope)
            | Self::DropSource(scope)
            | Self::UploadSessionsSource(scope)
            | Self::UploadChunksSource(scope)
            | Self::SecondFactor(scope)
            | Self::OidcAuthorize(scope)
            | Self::PeerRequests(scope)
            | Self::PeerBytes(scope)
            | Self::PeerPullErrors(scope)
            | Self::PeerPullCpu(scope)
            | Self::FederatedReports(scope)
            | Self::PeerReports(scope)
            | Self::FederatedIntake(scope)
            | Self::FederatedReportNonce(scope)
            | Self::FederatedRequestNonce(scope)
            | Self::FederatedHints(scope)
            | Self::FederatedHintNonce(scope)
            | Self::DropProofNonce(scope)
            | Self::SecondFactorSpent(scope)
            | Self::SignInSource(scope)
            | Self::SignInAddress(scope)
            | Self::SignInDevice(scope)
            | Self::SessionReauth(scope)
            | Self::ShareSourceBytes(scope)
            | Self::ShareLinkBytes(scope)
            | Self::RefreshLineage(scope)
            | Self::OidcBeginSource(scope)
            | Self::OidcCallbackSource(scope)
            | Self::EnrollmentRedeemSource(scope)
            | Self::EnrollmentRelay(scope)
            | Self::RegistrationSource(scope) => scope,
            // The two unit variants are each **one** global bucket by construction — that is why
            // they are unit variants rather than a scoped one carrying a sentinel string (see
            // their own docs). They still need a scope segment, because the backend key is
            // `capsule:counter:{kind}:{scope}` and a key ending in `:` invites a second, subtly
            // different spelling later. `GLOBAL` is that segment, shared deliberately: `as_str`
            // already distinguishes the two kinds, so one constant cannot collide them.
            Self::EnrollmentRedemptionMalformed | Self::OidcAuthorizeRefused | Self::OidcDevice => {
                GLOBAL_SCOPE
            }
        }
    }
}

/// How many, and over how long.
///
/// Carried by the *limit*, never passed per call. Two call sites that could each supply a window
/// are two call sites that will eventually disagree, and the disagreement is invisible until
/// somebody is throttled at the wrong rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// How many hits the window admits.
    pub limit: u32,
    /// How long the window lasts, measured from its first hit.
    pub window: SignedDuration,
}

impl Budget {
    /// A budget of `limit` hits per `window`.
    pub const fn new(limit: u32, window: SignedDuration) -> Self {
        Self { limit, window }
    }
}

/// How a run of failures makes the next attempt wait.
///
/// The first `free` failures cost nothing. The one after them makes the next attempt wait
/// `first`, and each one after that doubles the wait, up to `cap`. A run nothing adds to for
/// `quiet` is forgotten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// How many failures cost no wait.
    pub free: u32,
    /// The first wait.
    pub first: SignedDuration,
    /// The longest one.
    pub cap: SignedDuration,
    /// How long after its last failure a run is forgotten. At least `cap`.
    pub quiet: SignedDuration,
}

impl Backoff {
    /// How long after the `failures`-th failure the next attempt may be made.
    #[must_use]
    pub fn delay(self, failures: u32) -> SignedDuration {
        let Some(doublings) = failures.checked_sub(self.free + 1) else {
            return SignedDuration::ZERO;
        };
        // Past thirty doublings the cap has long decided it, whatever the first wait is.
        self.first
            .checked_mul(1_i32 << doublings.min(30))
            .map_or(self.cap, |delay| delay.min(self.cap))
    }

    /// When an attempt after `failures`, the last at `last`, may be made, if `at` is before it.
    fn not_before(self, failures: u32, last: Timestamp, at: Timestamp) -> Option<Timestamp> {
        let earliest = crate::store::deadline(last, self.delay(failures));
        (at < earliest).then_some(earliest)
    }
}

/// Whether the caller may proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Under budget. `remaining` is how many hits are left in this window.
    Admitted {
        /// Hits left before the budget is spent.
        remaining: u32,
    },
    /// Over budget until `retry_after`.
    Limited {
        /// When the window resets and the caller may try again.
        retry_after: Timestamp,
    },
}

impl Verdict {
    /// Whether the caller may proceed.
    pub fn admits(self) -> bool {
        matches!(self, Self::Admitted { .. })
    }
}

/// One admitted charge, as [`CounterStore::refund`] needs it to be taken back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Charged {
    /// What was charged.
    pub key: CounterKey,
    /// When, exactly as the charge was told.
    pub at: Timestamp,
    /// The pacing it was charged under through [`CounterStore::back_off`], or `None` for one hit
    /// against a [`Budget`].
    pub backoff: Option<Backoff>,
}

impl Charged {
    /// What a window opened at `opened_at` and holding `hits` becomes without this charge: the
    /// hits that are left and the start they count from, or `None` when the charge is not known
    /// to be in it and nothing may change.
    ///
    /// The one copy of the rule both adapters apply, under the lock that guards the window.
    fn undone(&self, hits: u32, opened_at: Timestamp) -> Option<(u32, Timestamp)> {
        let left = hits.checked_sub(1)?;
        match self.backoff {
            // A window that opened after the charge is a later one and never held it.
            None => (opened_at <= self.at).then_some((left, opened_at)),
            // A run starts again at each attempt, so any other start means somebody has tried
            // since, or a success ended the run this was in. The attempt was admitted, so the
            // wait before it was over: it is over again, and no shorter than it was.
            Some(backoff) => (opened_at == self.at).then(|| {
                let start = self.at.checked_sub(backoff.delay(left)).unwrap_or(self.at);
                (left, start)
            }),
        }
    }
}

/// The counter port.
pub trait CounterStore: std::fmt::Debug + Send + Sync {
    /// Charge one hit against `key`'s budget and decide, as one operation.
    ///
    /// **The two together, never separately.** Read-then-increment lets every request in a burst
    /// read the same under-limit value, which is the burst the limiter exists to stop. Every
    /// adapter owes this atomically; the in-memory one gets it from a mutex and Postgres from a
    /// per-key advisory lock held across the read and the write ([`postgres::PostgresCounters`]).
    ///
    /// An adapter may answer [`StoreError::Rejected`](crate::store::StoreError::Rejected) when
    /// it cannot hold another key's window. That is an error and not a [`Verdict`], deliberately:
    /// the caller's rule for *any* counter failure is already "refuse", so a full store denies
    /// through the path that is documented to fail closed rather than through a new one somebody
    /// could handle as an admission.
    fn hit<'a>(
        &'a self,
        key: &'a CounterKey,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        self.charge(key, 1, budget, at)
    }

    /// Charge `units` against `key`'s budget and decide, as one operation (#476).
    ///
    /// The weighted form of [`Self::hit`], which is `charge(key, 1, …)`. It exists because a
    /// budget measured in something other than requests — bytes served to a peer — cannot be
    /// charged as `units` calls to [`Self::hit`]: that is a loop of separate decisions, and a
    /// burst interleaving with it reads a half-charged window, which is the read-then-write this
    /// port exists to forbid. One call, one critical section, whatever `units` is.
    ///
    /// **All or nothing.** A charge that would take an open window past its limit is refused
    /// whole and charges nothing, exactly as a refused hit charges nothing; it does not spend the
    /// remainder and fail on the rest.
    ///
    /// **A fresh window admits any charge.** The first charge of a window is admitted whatever
    /// its size, and one larger than the whole limit leaves the window spent until it ends. That
    /// is the rule [`Self::hit`] already follows for a zero limit, and it is what keeps a single
    /// unit of work larger than the budget — one blob bigger than a peer's hourly allowance —
    /// servable once a window rather than never.
    ///
    /// A charge of zero units writes nothing and answers what [`Self::peek`] answers.
    ///
    /// The errors are [`Self::hit`]'s: [`StoreError::Rejected`](crate::store::StoreError::Rejected)
    /// when the key's partition is full, and any other store error when the adapter could not
    /// answer.
    fn charge<'a>(
        &'a self,
        key: &'a CounterKey,
        units: u32,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict>;

    /// Take the next attempt of `key`'s run of failures, or say when it may be made.
    ///
    /// The other shape a limit has here: not so many per window, but a wait that grows with the
    /// run ([`Backoff`]). An attempt is counted **as a failure when it is made**, and
    /// [`Self::reset`] ends the run when it turns out to have succeeded, so a parallel burst
    /// cannot get past the wait and a dropped request is not a free guess. An attempt before its
    /// time is refused and **not** counted, or anybody could hold the wait at its longest by
    /// hammering.
    ///
    /// Checking and counting are one operation, as they are in [`Self::hit`], and the errors are
    /// the same. A key is charged through this or through [`Self::charge`], never both.
    fn back_off<'a>(
        &'a self,
        key: &'a CounterKey,
        backoff: Backoff,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict>;

    /// The verdict a hit *would* get, without charging one.
    ///
    /// Returns a [`Verdict`] and not a count, deliberately: handing back a number is handing
    /// back the read half of a read-then-write, and somebody would eventually build a limiter
    /// out of it.
    fn peek<'a>(
        &'a self,
        key: &'a CounterKey,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict>;

    /// Clear `key`'s window.
    ///
    /// What a *successful* sign-in does to a failed-attempt counter: the policy counts
    /// consecutive failures, so a success is not merely one more event, it ends the run. It ends a
    /// [`Self::back_off`] run too.
    fn reset<'a>(&'a self, key: &'a CounterKey) -> StoreFuture<'a, ()>;

    /// Take back one admitted charge of one unit, answering whether it did.
    ///
    /// For work that ended without the decision the charge pays for. **Only that charge goes**,
    /// and every other one stays, which is why this is not [`Self::reset`]: whoever can make the
    /// work fail could otherwise clear a run of real failures. `false` means the charge could not
    /// be told apart from a later one, because its window ended, the run was reset, or somebody
    /// has attempted since in a [`Self::back_off`] run. It then stays, so a refund errs towards
    /// counting and never forgives another caller's attempt.
    ///
    /// Call it at most once per charge.
    fn refund<'a>(&'a self, charged: &'a Charged) -> StoreFuture<'a, bool>;
}

/// How many simultaneously live windows each [`CounterKey`] variant may hold.
///
/// Each is that variant's window length multiplied by a stated rate of *distinct* keys, rounded
/// up for headroom. The budget bounds hits **per key**; it says nothing about how many keys
/// exist, so the key rate is the assumption each number is built on and each is written down.
pub mod ceilings {
    /// [`CounterKey::EnrollmentRedemption`](super::CounterKey::EnrollmentRedemption) — keyed on
    /// one of the two [`EnrollmentSpelling`](super::EnrollmentSpelling)s, so two windows.
    ///
    /// It used to be five thousand, sized for a key built from the presented code; issue #528
    /// took the value out of the key, and with it the only way this partition could grow.
    pub const ENROLLMENT_REDEMPTION: usize = 2;

    /// [`CounterKey::EnrollmentRedemptionMalformed`](super::CounterKey::EnrollmentRedemptionMalformed)
    /// — one key exists, so one window.
    pub const ENROLLMENT_REDEMPTION_MALFORMED: usize = 1;

    /// [`CounterKey::ShareLink`](super::CounterKey::ShareLink) — 1-minute window, keyed on a
    /// caller-supplied opaque id.
    ///
    /// 60 s × ~100 distinct links opened per second = 6 000. Rounded to twenty thousand for
    /// three-fold headroom, because this is the surface a public link is *meant* to be hit on.
    pub const SHARE_LINK: usize = 20_000;

    /// [`CounterKey::DropLink`](super::CounterKey::DropLink) — 1-hour window, keyed on a
    /// caller-supplied opaque id.
    ///
    /// 3 600 s × ~1 distinct link receiving a session per second = 3 600. Rounded to twenty
    /// thousand. The hour-long window makes this the cheapest partition to hold saturated — at
    /// twenty thousand ids an hour, under six a second — which is exactly why it is a partition:
    /// saturating it costs the drop path its first-time keys and costs no other surface
    /// anything.
    pub const DROP_LINK: usize = 20_000;

    /// [`CounterKey::SecondFactor`](super::CounterKey::SecondFactor) — 5-minute window, keyed on
    /// a server-minted challenge id.
    ///
    /// 300 s × ~10 sign-ins reaching a second factor per second = 3 000. Rounded to ten
    /// thousand. Not caller-controlled: a challenge id comes off a token this server signed.
    pub const SECOND_FACTOR: usize = 10_000;

    /// [`CounterKey::DeepVerify`](super::CounterKey::DeepVerify) — 1-hour window, keyed on an
    /// authenticated account.
    ///
    /// Bounded by the directory, as [`DEEP_VERIFY`] is, and reached only by accounts that asked
    /// for a deep scan in the last hour.
    pub const DEEP_VERIFY: usize = 10_000;

    /// [`CounterKey::UploadSessions`](super::CounterKey::UploadSessions) and
    /// [`CounterKey::UploadChunks`](super::CounterKey::UploadChunks) — 1-minute windows, keyed on
    /// an authenticated account.
    ///
    /// Bounded by the directory, as [`DEEP_VERIFY`] is: only an account that uploaded in the
    /// last minute holds a window, and no caller can mint a key without an account. Each variant
    /// is its own partition at this size.
    pub const UPLOADING_ACCOUNT: usize = 10_000;

    /// The share, drop and registration source-address keys — 1-minute and 1-hour windows, keyed
    /// on a client address. The two upload source keys are sized below.
    ///
    /// Charged by the share and drop paths (#704); registration's is not yet charged. Sized for
    /// distinct addresses in the window, which for a self-hosted deployment is thousands, not
    /// millions — an IPv6 client counts once per `/64`, so walking a prefix within one `/64` does
    /// not grow it. Each variant is its own partition at this size.
    pub const SOURCE_ADDRESS: usize = 10_000;

    /// How many accounts the two upload source partitions absorb at once, each walking a fresh
    /// source address on every request at its full per-account budget, while still holding
    /// [`SOURCE_ADDRESS`] first-time addresses for everybody else.
    ///
    /// The upload source keys are the one source partition an authenticated caller can grow
    /// faster than addresses arrive: the account budget is charged first, so an account mints at
    /// most its own budget's worth of source keys a minute, but with a routed IPv6 prefix every
    /// one of them can be a distinct `/64`. No ceiling sized against the directory survives every
    /// account doing that, so this number is the stated assumption instead: sixteen accounts
    /// turned hostile at once. Accounts on a self-hosted server are operator-issued, and every
    /// one of those requests is logged under its account before it reaches the source key, so
    /// past this the exposure is accepted: legitimate uploaders whose address holds no live
    /// window are answered `429` with a `Retry-After` of at most one window (one minute) until
    /// the flood stops or the operator disables the accounts. The refusal fails closed and loses
    /// nothing; a client waits out the `Retry-After` and resumes.
    pub const HOSTILE_UPLOADERS: usize = 16;

    /// [`CounterKey::UploadSessionsSource`](super::CounterKey::UploadSessionsSource) — 1-minute
    /// window, keyed on a client address.
    ///
    /// [`budgets::UPLOAD_SESSIONS`](super::budgets::UPLOAD_SESSIONS) × [`HOSTILE_UPLOADERS`] +
    /// [`SOURCE_ADDRESS`] = 300 × 16 + 10 000 = 14 800: the hostile accounts' worth of fresh
    /// addresses on top of the legitimate address population every other source key is sized
    /// for. Derived rather than written, so raising the per-account budget raises this with it.
    // A `u32` widened into `usize`, which is at least 32 bits on every target this server builds.
    pub const UPLOAD_SESSIONS_SOURCE: usize =
        super::budgets::UPLOAD_SESSIONS.limit as usize * HOSTILE_UPLOADERS + SOURCE_ADDRESS;

    /// [`CounterKey::UploadChunksSource`](super::CounterKey::UploadChunksSource) — 1-minute
    /// window, keyed on a client address.
    ///
    /// [`budgets::UPLOAD_CHUNKS`](super::budgets::UPLOAD_CHUNKS) × [`HOSTILE_UPLOADERS`] +
    /// [`SOURCE_ADDRESS`] = 3 000 × 16 + 10 000 = 58 000, as [`UPLOAD_SESSIONS_SOURCE`] is
    /// derived. Under [`SOURCE_ADDRESS`] alone this partition filled at four such accounts.
    pub const UPLOAD_CHUNKS_SOURCE: usize =
        super::budgets::UPLOAD_CHUNKS.limit as usize * HOSTILE_UPLOADERS + SOURCE_ADDRESS;

    /// [`CounterKey::OidcAuthorize`](super::CounterKey::OidcAuthorize) — 1-minute window, keyed
    /// on an **admitted** redirect host.
    ///
    /// Three keys can exist: the configured redirect's host and the two loopback literals. Set
    /// to sixteen rather than three so that changing `OIDC_REDIRECT_URL` while a window is open,
    /// or a provider spelling `[::1]` differently, meets headroom instead of a cliff — and small
    /// enough that it is visibly a *bounded* key rather than a hopeful one.
    pub const OIDC_AUTHORIZE: usize = 16;

    /// [`CounterKey::OidcAuthorizeRefused`](super::CounterKey::OidcAuthorizeRefused) — one key
    /// exists, so one window.
    pub const OIDC_AUTHORIZE_REFUSED: usize = 1;

    /// [`CounterKey::OidcDevice`](super::CounterKey::OidcDevice) — one key exists, so one
    /// window.
    pub const OIDC_DEVICE: usize = 1;

    /// [`CounterKey::PeerRequests`](super::CounterKey::PeerRequests),
    /// [`CounterKey::PeerBytes`](super::CounterKey::PeerBytes) and
    /// [`CounterKey::PeerReports`](super::CounterKey::PeerReports), and the pull worker's
    /// [`CounterKey::PeerPullErrors`](super::CounterKey::PeerPullErrors) and
    /// [`CounterKey::PeerPullCpu`](super::CounterKey::PeerPullCpu) — all keyed on a peer's
    /// origin, so all are bounded by the same thing and share one number.
    ///
    /// Not caller-controlled: a peer origin reaches either key only off a capability this
    /// server minted, so the true bound is the size of the peer list an operator pinned. Ten
    /// thousand is the same rounding as [`DEEP_VERIFY`], and for the same reason — a
    /// deployment federating with more peers than that has other numbers to raise first.
    pub const PEER_ORIGIN: usize = 10_000;

    /// [`CounterKey::FederatedReports`](super::CounterKey::FederatedReports) — 1-hour window,
    /// keyed on `"{reporting_server}:{reported_user}"`.
    ///
    /// The account half is a string a peer chooses, so this partition *is* growable by a
    /// misbehaving peer — which is exactly why
    /// [`CounterKey::PeerReports`](super::CounterKey::PeerReports) exists. That is also what
    /// bounds this: a report charges both keys, so a peer cannot create more distinct pairs per
    /// hour than [`budgets::PEER_REPORTS`](super::budgets::PEER_REPORTS) admits — 200. Across a
    /// pinned peer list of the order [`PEER_ORIGIN`] anticipates, twenty thousand is roughly a
    /// hundred peers each spending their whole hourly allowance on distinct accounts.
    pub const FEDERATED_REPORTS: usize = 20_000;

    /// [`CounterKey::FederatedIntake`](super::CounterKey::FederatedIntake) — 1-hour window,
    /// keyed on a **verified** reporting peer.
    ///
    /// Only a peer an operator pinned can hold a window here, so the key space is the pinned
    /// list, which is what [`PEER_ORIGIN`] is sized for.
    pub const FEDERATED_INTAKE: usize = PEER_ORIGIN;

    /// [`CounterKey::FederatedReportNonce`](super::CounterKey::FederatedReportNonce) — 10-minute
    /// window, keyed on a verified peer and a nonce it chose.
    ///
    /// Each verified report charges one, and a verified peer is held to
    /// [`budgets::FEDERATED_INTAKE`](super::budgets::FEDERATED_INTAKE) reports an hour, so one
    /// peer holds at most fifty live windows here. Twenty thousand is four hundred peers doing
    /// that at once.
    pub const FEDERATED_REPORT_NONCE: usize = 20_000;

    /// [`CounterKey::FederatedRequestNonce`](super::CounterKey::FederatedRequestNonce) —
    /// 10-minute window, keyed on a verified peer and a nonce it chose.
    ///
    /// A nonce is spent only for a request a pinned peer signed while inside
    /// [`budgets::PEER_REQUESTS`](super::budgets::PEER_REQUESTS), which is ten thousand an hour
    /// in a fixed window — so one peer holds at most twenty thousand live windows here, its whole
    /// budget at the end of one hour and again at the start of the next. Two hundred thousand is
    /// ten peers doing that at once. Full, the partition refuses every capability presentation
    /// closed until windows lapse, which is the cost of a replay memory that never fails open.
    pub const FEDERATED_REQUEST_NONCE: usize = 200_000;

    /// [`CounterKey::FederatedHints`](super::CounterKey::FederatedHints) — 1-hour window, keyed
    /// on a **verified** home server.
    ///
    /// Only a peer an operator pinned can hold a window here, so the key space is the pinned
    /// list, which is what [`PEER_ORIGIN`] is sized for.
    pub const FEDERATED_HINTS: usize = PEER_ORIGIN;

    /// [`CounterKey::FederatedHintNonce`](super::CounterKey::FederatedHintNonce) — 10-minute
    /// window, keyed on a verified home server and a nonce it chose.
    ///
    /// A nonce is spent only for a hint inside
    /// [`budgets::FEDERATED_HINTS`](super::budgets::FEDERATED_HINTS), six hundred an hour in a
    /// fixed window — so one peer holds at most twelve hundred live windows here, its whole
    /// budget at the end of one hour and again at the start of the next. A hundred thousand is
    /// eighty peers doing that at once. Full, the partition refuses every hint closed until
    /// windows lapse, and a refused hint costs nothing but the wait for the next interval.
    pub const FEDERATED_HINT_NONCE: usize = 100_000;

    /// [`CounterKey::DropProofNonce`](super::CounterKey::DropProofNonce) — 10-minute window, keyed
    /// on an upload link and a nonce its guest chose.
    ///
    /// Spent only for a proof that verified and inside
    /// [`budgets::DROP_LINK`](super::budgets::DROP_LINK), so what one link holds here is its own
    /// budget. Full, the partition refuses protected links closed until windows lapse, and no
    /// other surface.
    pub const DROP_PROOF_NONCE: usize = 100_000;

    /// [`CounterKey::CapabilityMints`](super::CounterKey::CapabilityMints) — 1-hour window, keyed
    /// on an authenticated account. Bounded by the directory, as [`DEEP_VERIFY`] is.
    pub const CAPABILITY_MINTS: usize = 10_000;

    /// [`CounterKey::SecondFactorAccount`](super::CounterKey::SecondFactorAccount) and
    /// [`CounterKey::SecondFactorEnrolment`](super::CounterKey::SecondFactorEnrolment) — 1-hour
    /// windows, keyed on an authenticated account and so bounded by the directory, as
    /// [`DEEP_VERIFY`] is.
    pub const SECOND_FACTOR_ACCOUNT: usize = 10_000;

    /// [`CounterKey::SignInAddress`](super::CounterKey::SignInAddress) — 24-hour quiet period,
    /// keyed on whatever string a caller presents.
    ///
    /// Caller-controlled, so the source budget is what bounds it: one address starts at most
    /// 5,760 runs a day ([`budgets::SIGN_IN_SOURCE`](super::budgets::SIGN_IN_SOURCE)), and
    /// 200,000 is 34 sources doing nothing else all day. Full, it refuses an address it holds no
    /// run for, and a device that has signed in before never asks it.
    pub const SIGN_IN_ADDRESS: usize = 200_000;

    /// [`CounterKey::SignInDevice`](super::CounterKey::SignInDevice) — 24-hour window, keyed on a
    /// token this server signed after a sign-in, so bounded by the devices that have signed in.
    pub const SIGN_IN_DEVICE: usize = 10_000;

    /// [`CounterKey::SessionReauth`](super::CounterKey::SessionReauth) — 15-minute window, keyed
    /// on a live session, so bounded by the directory.
    pub const SESSION_REAUTH: usize = 10_000;

    /// [`CounterKey::EnrollmentRelay`](super::CounterKey::EnrollmentRelay) — one-minute window,
    /// keyed on a live channel, so bounded by the codes redeemed in ten minutes
    /// ([`ENROLLMENT_REDEMPTION`](super::budgets::ENROLLMENT_REDEMPTION)).
    pub const ENROLLMENT_RELAY: usize = 10_000;
}

/// A deterministic in-memory adapter.
///
/// Windows are purged as they lapse, and each [`CounterKey`] variant is bounded in a partition of
/// its own; see the module docs.
#[derive(Debug)]
pub struct InMemoryCounters {
    /// Set by [`InMemoryCounters::with_ceiling`], and then the ceiling of **every** partition.
    /// `None` in production, where each variant carries its own.
    ceiling_override: Option<usize>,
    /// One lock per [`CounterKey`] variant, so one variant's occupancy is invisible to
    /// another's ceiling, and one variant's charges never wait on another's (only, at most once
    /// per lapse, on a purge of their own lapsed windows; see the module docs). The array
    /// itself is fixed at construction and read without a lock.
    windows: Partitions,
}

/// One key's open window.
#[derive(Debug, Clone, Copy)]
struct Window {
    hits: u32,
    opened_at: Timestamp,
    /// When this window may be dropped, from the budget in force when it opened.
    ///
    /// A **purge hint only.** Admission is always recomputed by [`verdict`] from `opened_at`
    /// against the budget the caller supplies, so re-tuning a budget takes effect on the next
    /// hit exactly as it did before this field existed; all this decides is when a row nobody
    /// will read again is collected.
    purge_after: Timestamp,
}

/// Declares [`Slot`] and derives [`PARTITION_COUNT`] from the same list, so the two cannot
/// disagree: adding a slot grows the array, and no slot can index past it.
macro_rules! partition_slots {
    ($($slot:ident),+ $(,)?) => {
        /// One partition of [`InMemoryCounters`], named for the [`CounterKey`] variant it holds.
        ///
        /// Fieldless with implicit discriminants, so `slot as usize` runs `0..PARTITION_COUNT`
        /// and indexing the partition array with it cannot go out of bounds.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(usize)]
        enum Slot {
            $($slot),+
        }

        /// How many partitions the store holds: one per [`Slot`], counted from its declaration.
        const PARTITION_COUNT: usize = [$(Slot::$slot),+].len();
    };
}

partition_slots!(
    EnrollmentRedemption,
    EnrollmentRedemptionMalformed,
    ShareLink,
    ShareSource,
    DropLink,
    DropSource,
    DeepVerify,
    UploadSessions,
    UploadChunks,
    UploadSessionsSource,
    UploadChunksSource,
    SecondFactor,
    RegistrationSource,
    OidcAuthorize,
    OidcAuthorizeRefused,
    OidcDevice,
    PeerRequests,
    FederatedReports,
    PeerReports,
    FederatedIntake,
    FederatedReportNonce,
    FederatedRequestNonce,
    FederatedHints,
    FederatedHintNonce,
    DropProofNonce,
    PeerBytes,
    PeerPullErrors,
    PeerPullCpu,
    CapabilityMints,
    RecoveryFetch,
    EnrollmentRelay,
    EnrollmentRedeemSource,
    EnrollmentIssue,
    OidcCallbackSource,
    OidcBeginSource,
    SignOutChallenge,
    RefreshLineage,
    ShareLinkBytes,
    ShareSourceBytes,
    SessionReauth,
    SignInDevice,
    SignInAddress,
    SignInSource,
    SecondFactorEnrolment,
    SecondFactorSpent,
    SecondFactorAccount,
);

/// One variant's windows, behind that variant's own lock, with a lock-free hint of when the
/// earliest of them lapses.
#[derive(Debug)]
struct Partition {
    windows: Mutex<BTreeMap<CounterKey, Window>>,
    /// The earliest `purge_after` among `windows`, in whole milliseconds rounded down, or
    /// [`i64::MAX`] when nothing is held.
    ///
    /// Written only under `windows`' lock and read without it, so another variant's caller can
    /// tell that nothing here has lapsed without touching the lock. A purge hint like
    /// [`Window::purge_after`] itself: a stale read at worst delays a sweep to a later write or
    /// spends one that drops nothing, and admission never reads it.
    next_lapse_ms: AtomicI64,
}

impl Default for Partition {
    fn default() -> Self {
        Self {
            windows: Mutex::default(),
            next_lapse_ms: AtomicI64::new(i64::MAX),
        }
    }
}

impl Partition {
    /// Whether some window here may have lapsed by `now`, read without the lock.
    ///
    /// Strictly after the rounded-down millisecond, so an open gate means a window whose
    /// `purge_after` is before `now` is held, or was until a [`CounterStore::reset`] removed it;
    /// the second costs one sweep that drops nothing and re-derives the hint.
    fn may_have_lapsed(&self, now: Timestamp) -> bool {
        now.as_millisecond() > self.next_lapse_ms.load(Ordering::Relaxed)
    }

    /// Lower the lapse hint to cover a window that lapses at `purge_after`; call under the lock.
    fn note_lapse(&self, purge_after: Timestamp) {
        self.next_lapse_ms
            .fetch_min(purge_after.as_millisecond(), Ordering::Relaxed);
    }
}

/// The partitioned window map: one independently locked map per [`CounterKey`] variant,
/// indexed by [`CounterKey::partition_index`].
type Partitions = [Partition; PARTITION_COUNT];

impl Default for InMemoryCounters {
    fn default() -> Self {
        Self {
            ceiling_override: None,
            windows: std::array::from_fn(|_| Partition::default()),
        }
    }
}

impl InMemoryCounters {
    /// An empty set of counters, each variant bounded by its own [`CounterKey::ceiling`].
    pub fn new() -> Self {
        Self::default()
    }

    /// The same counters with **every** partition bounded at `ceiling` instead.
    ///
    /// A tuning and testing affordance: it makes the partition boundary observable without
    /// writing twenty thousand keys. Production leaves it unset, so each variant carries the
    /// number its own window and key rate justify.
    #[must_use]
    pub fn with_ceiling(mut self, ceiling: usize) -> Self {
        self.ceiling_override = Some(ceiling);
        self
    }

    /// How many distinct keys hold a window right now, across every partition.
    ///
    /// For tests that assert the *cardinality* of the key space rather than any one verdict —
    /// the property a caller-controlled key silently destroys.
    ///
    /// Each partition is counted under its own lock in turn, so under concurrent writes the sum
    /// is not one snapshot of the whole store.
    pub fn len(&self) -> usize {
        self.windows
            .iter()
            .map(|partition| lock(&partition.windows).len())
            .sum()
    }

    /// How many distinct keys hold a window in `key`'s partition.
    ///
    /// The number the ceiling is actually compared against, so a test can assert that filling
    /// one surface left another's occupancy alone.
    pub fn len_of(&self, key: &CounterKey) -> usize {
        lock(&self.partition(key).windows).len()
    }

    /// Whether no key holds a window.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// This key's partition ceiling, or the override every partition shares when one is set.
    fn ceiling_for(&self, key: &CounterKey) -> usize {
        self.ceiling_override.unwrap_or_else(|| key.ceiling())
    }

    /// Refuse `key` when its partition holds `occupancy` windows and none of them is its own.
    ///
    /// Only a key with no window yet can be refused, and only by its own partition's occupancy. A
    /// key already being counted keeps being counted, and another variant's flood is not visible
    /// here at all.
    fn room_for(
        &self,
        key: &CounterKey,
        held: bool,
        occupancy: usize,
    ) -> Result<(), crate::store::StoreError> {
        let ceiling = self.ceiling_for(key);
        if held || occupancy < ceiling {
            return Ok(());
        }
        tracing::warn!(
            counter = key.as_str(),
            windows = occupancy,
            ceiling,
            "a counter partition is full; a hit was refused rather than counted"
        );
        Err(crate::store::StoreError::Rejected {
            store: COUNTER_STORE,
            detail: format!(
                "{ceiling} open windows is the ceiling for `{}`",
                key.as_str()
            ),
        })
    }

    /// `key`'s partition. Infallible: [`CounterKey::partition_index`] is a [`Slot`]'s
    /// discriminant, and [`PARTITION_COUNT`] is counted from the same declaration.
    fn partition(&self, key: &CounterKey) -> &Partition {
        &self.windows[key.partition_index()]
    }

    /// Drop every window in `windows` whose budget has lapsed, and re-derive `partition`'s
    /// lapse hint from what is left. `windows` is `partition`'s own map, held by the caller.
    fn purge(partition: &Partition, windows: &mut BTreeMap<CounterKey, Window>, now: Timestamp) {
        let mut next_lapse_ms = i64::MAX;
        windows.retain(|_, window| {
            let live = now < window.purge_after;
            if live {
                next_lapse_ms = next_lapse_ms.min(window.purge_after.as_millisecond());
            }
            live
        });
        partition
            .next_lapse_ms
            .store(next_lapse_ms, Ordering::Relaxed);
    }

    /// [`Self::purge_others`], traced under the key whose write did it.
    fn sweep_others(&self, key: &CounterKey, own: usize, now: Timestamp) {
        let swept = self.purge_others(own, now);
        if swept > 0 {
            tracing::trace!(
                counter = key.as_str(),
                swept,
                "a hit collected lapsed windows from other partitions"
            );
        }
    }

    /// Purge every partition except `own` that holds a lapsed window and that nobody else
    /// holds right now, and return how many were swept.
    ///
    /// Opportunistic, so a write still collects what lapsed in a partition nobody writes to.
    /// A partition whose earliest window has not lapsed is passed over on its lock-free hint
    /// without its lock being touched, so how often another variant's traffic takes this
    /// partition's lock is set by how often windows *here* lapse — at most once per lapse —
    /// and never by that traffic's own rate. A partition another caller holds is skipped
    /// rather than waited on, and that caller purges it on its own write. One lock at a time,
    /// and never while `own`'s is held, so no ordering between partition locks exists to
    /// deadlock on.
    fn purge_others(&self, own: usize, now: Timestamp) -> usize {
        let mut swept = 0;
        for (index, partition) in self.windows.iter().enumerate() {
            if index == own || !partition.may_have_lapsed(now) {
                continue;
            }
            let mut guard = match partition.windows.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => continue,
            };
            Self::purge(partition, &mut guard, now);
            swept += 1;
        }
        swept
    }
}

/// Take the lock, recovering from a poisoned mutex.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Decide a charge of `units` against `window` and `budget` at `at`, treating an elapsed window
/// as absent.
///
/// An open window refuses a charge that would take it past its limit; a fresh one admits any
/// charge (see [`CounterStore::charge`]). With `units` of one this is exactly the hit rule:
/// `hits + 1 > limit` is `hits >= limit`.
fn verdict(
    window: Option<Window>,
    units: u32,
    budget: Budget,
    at: Timestamp,
) -> (Verdict, Option<Window>) {
    let live = window.filter(|open| at < crate::store::deadline(open.opened_at, budget.window));

    match live {
        Some(open) if u64::from(open.hits) + u64::from(units) > u64::from(budget.limit) => (
            Verdict::Limited {
                retry_after: crate::store::deadline(open.opened_at, budget.window),
            },
            Some(open),
        ),
        Some(open) => (
            Verdict::Admitted {
                remaining: budget.limit.saturating_sub(open.hits),
            },
            Some(open),
        ),
        // No window, or one that has passed. A fresh window starts at this hit.
        None => (
            Verdict::Admitted {
                remaining: budget.limit,
            },
            None,
        ),
    }
}

impl CounterStore for InMemoryCounters {
    fn charge<'a>(
        &'a self,
        key: &'a CounterKey,
        units: u32,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        if units == 0 {
            return self.peek(key, budget, at);
        }
        Box::pin(async move {
            let own = key.partition_index();
            let partition = self.partition(key);
            self.sweep_others(key, own, at);

            // Everything from here is under this key's partition lock alone: the charge and the
            // decision stay one critical section, and no other variant's caller waits on it.
            let mut windows = lock(&partition.windows);
            Self::purge(partition, &mut windows, at);

            let held = windows.get(key).copied();
            let occupancy = windows.len();
            self.room_for(key, held.is_some(), occupancy)?;
            let (decision, live) = verdict(held, units, budget, at);

            match decision {
                Verdict::Limited { retry_after } => {
                    tracing::info!(
                        counter = key.as_str(),
                        units,
                        %retry_after,
                        "a rate limit engaged"
                    );
                    Ok(Verdict::Limited { retry_after })
                }
                Verdict::Admitted { .. } => {
                    // The charge and the decision are one critical section. A caller cannot
                    // observe the state in between, which is the whole property.
                    let updated = match live {
                        Some(open) => Window {
                            hits: open.hits.saturating_add(units),
                            opened_at: open.opened_at,
                            purge_after: crate::store::deadline(open.opened_at, budget.window),
                        },
                        None => Window {
                            hits: units,
                            opened_at: at,
                            purge_after: crate::store::deadline(at, budget.window),
                        },
                    };
                    windows.insert(key.clone(), updated);
                    partition.note_lapse(updated.purge_after);
                    Ok(Verdict::Admitted {
                        remaining: budget.limit.saturating_sub(updated.hits),
                    })
                }
            }
        })
    }

    fn back_off<'a>(
        &'a self,
        key: &'a CounterKey,
        backoff: Backoff,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        Box::pin(async move {
            self.sweep_others(key, key.partition_index(), at);
            let partition = self.partition(key);
            let mut windows = lock(&partition.windows);
            Self::purge(partition, &mut windows, at);

            let run = windows.get(key).copied();
            if let Some(retry_after) =
                run.and_then(|run| backoff.not_before(run.hits, run.opened_at, at))
            {
                tracing::info!(counter = key.as_str(), %retry_after, "a delay engaged");
                return Ok(Verdict::Limited { retry_after });
            }
            self.room_for(key, run.is_some(), windows.len())?;
            // The window opens again at every failure, so its start is when the last one was.
            let failures = run.map_or(0, |run| run.hits).saturating_add(1);
            let updated = Window {
                hits: failures,
                opened_at: at,
                purge_after: crate::store::deadline(at, backoff.quiet),
            };
            windows.insert(key.clone(), updated);
            partition.note_lapse(updated.purge_after);
            Ok(Verdict::Admitted {
                remaining: backoff.free.saturating_sub(failures),
            })
        })
    }

    fn peek<'a>(
        &'a self,
        key: &'a CounterKey,
        budget: Budget,
        at: Timestamp,
    ) -> StoreFuture<'a, Verdict> {
        Box::pin(async move {
            let partition = self.partition(key);
            let held = lock(&partition.windows).get(key).copied();
            Ok(verdict(held, 1, budget, at).0)
        })
    }

    fn reset<'a>(&'a self, key: &'a CounterKey) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            let partition = self.partition(key);
            if lock(&partition.windows).remove(key).is_some() {
                tracing::debug!(counter = key.as_str(), "a counter window was cleared");
            }
            Ok(())
        })
    }

    fn refund<'a>(&'a self, charged: &'a Charged) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            let key = &charged.key;
            let partition = self.partition(key);
            let mut windows = lock(&partition.windows);
            let Some((held, (hits, opened_at))) = windows.get(key).copied().and_then(|held| {
                let undone = charged.undone(held.hits, held.opened_at)?;
                Some((held, undone))
            }) else {
                tracing::debug!(counter = key.as_str(), "a charge was not refunded");
                return Ok(false);
            };
            if hits == 0 {
                windows.remove(key);
            } else {
                let updated = Window {
                    hits,
                    opened_at,
                    purge_after: charged.backoff.map_or(held.purge_after, |backoff| {
                        crate::store::deadline(opened_at, backoff.quiet)
                    }),
                };
                windows.insert(key.clone(), updated);
                partition.note_lapse(updated.purge_after);
            }
            tracing::debug!(counter = key.as_str(), hits, "a charge was refunded");
            Ok(true)
        })
    }
}

/// How many kibibytes `bytes` is charged as: rounded up, so nothing is free.
#[must_use]
pub fn kibibytes(bytes: u64) -> u32 {
    u32::try_from(bytes.div_ceil(1024)).unwrap_or(u32::MAX)
}

/// The counter module's collaborators.
#[derive(Debug, Clone)]
pub struct CounterContext {
    counters: Arc<dyn CounterStore>,
    clock: Arc<dyn crate::store::Clock>,
}

impl CounterContext {
    /// Assembles the module.
    pub fn new(counters: Arc<dyn CounterStore>, clock: Arc<dyn crate::store::Clock>) -> Self {
        Self { counters, clock }
    }

    /// Charge one hit and decide.
    ///
    /// # Errors
    ///
    /// Returns a [`StoreError`](crate::store::StoreError) if the counter could not be reached.
    /// A caller **must** treat that as a refusal rather than as an admission: a limiter that
    /// fails open is a limiter an attacker turns off by loading the counter store.
    pub async fn hit(
        &self,
        key: &CounterKey,
        budget: Budget,
    ) -> Result<Verdict, crate::store::StoreError> {
        self.counters.hit(key, budget, self.clock.now()).await
    }

    /// Charge one hit and answer only what a route has to refuse with, already logged.
    ///
    /// The three refusals every limited route owes: over budget, a full partition (F3), and a
    /// store that could not answer, which refuses too (F1).
    ///
    /// # Errors
    ///
    /// The [`Refusal`] to render.
    pub async fn admit(&self, key: &CounterKey, budget: Budget) -> Result<(), Refusal> {
        self.settle(key, budget, self.hit(key, budget).await)
    }

    /// [`Self::admit`] for a request that costs `bytes` of the kibibytes `budget` counts.
    ///
    /// All or nothing, and a window nothing has been charged to admits any cost
    /// ([`CounterStore::charge`]).
    ///
    /// # Errors
    ///
    /// The [`Refusal`] to render.
    pub async fn admit_bytes(
        &self,
        key: &CounterKey,
        bytes: u64,
        budget: Budget,
    ) -> Result<(), Refusal> {
        let answer = self.charge(key, kibibytes(bytes), budget).await;
        self.settle(key, budget, answer)
    }

    /// [`Self::admit`], returning the charge so [`Self::refund`] can take it back.
    ///
    /// # Errors
    ///
    /// The [`Refusal`] to render.
    pub async fn admit_refundable(
        &self,
        key: CounterKey,
        budget: Budget,
    ) -> Result<Charged, Refusal> {
        let at = self.clock.now();
        let answer = self.counters.hit(&key, budget, at).await;
        self.settle(&key, budget, answer)?;
        Ok(Charged {
            key,
            at,
            backoff: None,
        })
    }

    /// [`CounterStore::back_off`], answering as [`Self::admit_refundable`] does.
    ///
    /// # Errors
    ///
    /// The [`Refusal`] to render.
    pub async fn back_off(&self, key: CounterKey, backoff: Backoff) -> Result<Charged, Refusal> {
        let at = self.clock.now();
        let answer = self.counters.back_off(&key, backoff, at).await;
        self.settle(&key, Budget::new(backoff.free, backoff.cap), answer)?;
        Ok(Charged {
            key,
            at,
            backoff: Some(backoff),
        })
    }

    /// Take back a charge whose work reached no decision ([`CounterStore::refund`]).
    ///
    /// # Errors
    ///
    /// As [`Self::hit`]. The charge then stays.
    pub async fn refund(&self, charged: &Charged) -> Result<bool, crate::store::StoreError> {
        self.counters.refund(charged).await
    }

    /// The [`Refusal`] a charge or a peek against `key` amounts to.
    fn settle(
        &self,
        key: &CounterKey,
        budget: Budget,
        answer: Result<Verdict, crate::store::StoreError>,
    ) -> Result<(), Refusal> {
        match answer {
            Ok(Verdict::Admitted { .. }) => Ok(()),
            // The store logged it, with the key's name.
            Ok(Verdict::Limited { retry_after }) => Err(Refusal::Limited {
                retry_after,
                now: self.clock.now(),
            }),
            Err(error) => Err(
                if let Some(retry_after) = self.capacity_refusal(&error, budget) {
                    tracing::warn!(%error, limiter = key.as_str(), "a limiter is at capacity");
                    Refusal::AtCapacity {
                        retry_after,
                        now: self.clock.now(),
                    }
                } else {
                    tracing::error!(%error, limiter = key.as_str(), "a limiter could not be reached");
                    Refusal::Unreachable
                },
            ),
        }
    }

    /// Charge `units` and decide: the weighted [`Self::hit`] (see [`CounterStore::charge`]).
    ///
    /// # Errors
    ///
    /// As [`Self::hit`], under the same rule: an error is a refusal, never an admission.
    pub async fn charge(
        &self,
        key: &CounterKey,
        units: u32,
        budget: Budget,
    ) -> Result<Verdict, crate::store::StoreError> {
        self.counters
            .charge(key, units, budget, self.clock.now())
            .await
    }

    /// The verdict a hit would get.
    ///
    /// # Errors
    ///
    /// As [`Self::hit`].
    pub async fn peek(
        &self,
        key: &CounterKey,
        budget: Budget,
    ) -> Result<Verdict, crate::store::StoreError> {
        self.counters.peek(key, budget, self.clock.now()).await
    }

    /// Clear a key's window.
    ///
    /// # Errors
    ///
    /// As [`Self::hit`].
    pub async fn reset(&self, key: &CounterKey) -> Result<(), crate::store::StoreError> {
        self.counters.reset(key).await
    }

    /// What a caller should be told about a failed [`Self::hit`].
    ///
    /// `Some(retry_after)` when the partition was full — the limiter working as designed, which
    /// a route renders `429 error.*_at_capacity` — and `None` when the store could not answer at
    /// all, which stays a `503`. One method rather than a predicate plus a clock read at three
    /// call sites, because the half that is easy to forget is the deadline.
    ///
    /// The refusal is fail-closed either way; this decides only the answer.
    pub fn capacity_refusal(
        &self,
        error: &crate::store::StoreError,
        budget: Budget,
    ) -> Option<Timestamp> {
        is_at_capacity(error).then(|| capacity_retry_after(self.clock.now(), budget))
    }
}

/// Why [`CounterContext::admit`] did not let a request through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The key's budget is spent until `retry_after`.
    Limited {
        /// When the window ends.
        retry_after: Timestamp,
        /// When it was refused, by the clock the window runs on.
        now: Timestamp,
    },
    /// The key's partition is full until, at the latest, `retry_after`.
    AtCapacity {
        /// When every window open now has ended.
        retry_after: Timestamp,
        /// When it was refused, by the clock the windows run on.
        now: Timestamp,
    },
    /// The counter store could not answer.
    Unreachable,
}

/// Whether a [`CounterStore`] failure was the partition ceiling rather than a broken store.
///
/// The two failures arrive as one `Result::Err` and mean opposite things to a caller: a full
/// partition is the limiter working as designed and clears on its own within the window, while
/// anything else is a store that could not answer. A route that renders both as `503` tells a
/// client to report an outage and tells an operator to go looking for one, so every route that
/// charges a caller-influenced key asks this and answers `429 error.*_at_capacity` when it is
/// true.
///
/// The refusal itself is fail-closed either way. This decides only what the caller is told.
pub fn is_at_capacity(error: &crate::store::StoreError) -> bool {
    matches!(
        error,
        crate::store::StoreError::Rejected { store, .. } if *store == COUNTER_STORE
    )
}

/// The `store` name [`InMemoryCounters`] refuses under, and [`is_at_capacity`] matches on.
pub const COUNTER_STORE: &str = "counters";

/// When a caller refused by a full partition may expect room, as an **upper** bound.
///
/// One window from now. A full partition is full of *live* windows, and the earliest of them
/// lapses no later than one window after it opened, so a caller that waits this long finds room
/// unless the flood is still running — in which case it finds the same honest `429` again.
pub fn capacity_retry_after(now: Timestamp, budget: Budget) -> Timestamp {
    crate::store::deadline(now, budget.window)
}

pub mod budgets;
pub mod conformance;
pub mod postgres;
pub mod split;

#[cfg(test)]
mod tests;
