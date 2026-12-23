//! The budgets this deployment enforces, in one place.
//!
//! Every limit the server applies is declared here rather than at its call site. That is not
//! tidiness: a budget written inline is a budget nobody can review against the threat model, and
//! two surfaces that ought to share a limit — the share path's two limiters and the drop path's
//! two, which the contracts explicitly call *the same two limiters* — would drift apart the
//! first time one was tuned.
//!
//! The numbers are deliberately conservative and deliberately adjustable. What is **not**
//! adjustable is where they live.

use jiff::SignedDuration;

use super::{Backoff, Budget};

/// The wait a run of failed sign-ins against one presented address earns (L3).
///
/// Five free failures cover a person mistyping. After them the wait doubles from a second to
/// fifteen minutes, so a day of guessing from any number of sources is about a hundred guesses. A
/// day without one forgets the run.
pub const SIGN_IN_ADDRESS: Backoff = Backoff {
    free: 5,
    first: SignedDuration::from_secs(1),
    cap: SignedDuration::from_mins(15),
    quiet: SignedDuration::from_hours(24),
};

/// Redemption attempts presenting one spelling of a code, deployment-wide (issue #528).
///
/// Thirty a minute against each
/// [`CounterKey::EnrollmentRedemption`](crate::counter::CounterKey::EnrollmentRedemption)
/// bucket. This is the limiter design/device-enrollment.md names as the reason the transcribable
/// fallback is safe to offer at all, and the number is that argument:
///
/// - A wrong guess names no pending enrollment, so it can only be counted against the space it
///   searches. Every fallback guess, from every address, spends this one budget.
/// - A pending enrollment lives ten minutes, which is at most eleven of these fixed one-minute
///   windows, so at most 330 fallback guesses are admitted across its whole life.
/// - Each guess matches at most one of the 10^8 eight-digit fallbacks. So the chance that any
///   one pending enrollment is guessed inside its lifetime is at most 330 in 10^8 — about three
///   in a million, the same order as [`SECOND_FACTOR`]'s five in a million per sign-in.
///
/// Deliberately blunt in the other direction: a flood spends the fallback bucket for everyone,
/// for a minute at a time. That is the trade, and it is a bounded one — the QR spelling has its
/// own bucket, so a person whose typed code is throttled can still scan — where the per-code key
/// this replaced bounded nothing, because every wrong guess was a fresh string with a fresh
/// budget. Thirty a minute is far above a deployment's honest rate of device adds.
///
/// The full-entropy spelling is charged the same budget in its own bucket. Its 122 random bits
/// already defeat guessing; the budget there exists so that presenting one is not free.
pub const ENROLLMENT_REDEMPTION: Budget = Budget::new(30, SignedDuration::from_mins(1));

/// Redemption attempts presenting something that is not shaped like a code at all.
///
/// Sixty a minute against
/// [`CounterKey::EnrollmentRedemptionMalformed`](crate::counter::CounterKey::EnrollmentRedemptionMalformed)'s
/// one bucket, the same shape the refused-redirect bucket takes. Deliberately more generous
/// than [`ENROLLMENT_REDEMPTION`]: a malformed code is not a guess at any pending enrollment —
/// it cannot match one — so this number is not part of the entropy argument that budget
/// carries. It exists so that a malformed attempt is not free, and so the
/// partition holding it can never be more than one key wide.
pub const ENROLLMENT_REDEMPTION_MALFORMED: Budget = Budget::new(60, SignedDuration::from_mins(1));

/// Requests against one share link's opaque id.
///
/// Sixty a minute: generous for a person opening a shared album, and a hard ceiling on how fast
/// one link can be probed. Enumeration across *many* ids is bounded by
/// [`SHARE_SOURCE`] and, structurally, by the 128-bit id itself.
pub const SHARE_LINK: Budget = Budget::new(60, SignedDuration::from_mins(1));

/// Requests from one source address on the public share path.
///
/// A hundred and twenty a minute. Higher than the per-link budget because one household behind
/// one address legitimately opens several shares; low enough that walking the id space from one
/// address is hopeless long before the entropy is.
pub const SHARE_SOURCE: Budget = Budget::new(120, SignedDuration::from_mins(1));

/// Ciphertext served to one source address through share links, in kibibytes.
///
/// Four gibibytes an hour by default, the operator's to change (`SHARE_SOURCE_GIB_PER_HOUR`): a
/// household opening a shared album of photos and a few videos, and not a mirror of it. Charged
/// before [`SHARE_LINK_KIBIBYTES`], so one viewer cannot spend a link for everybody else faster
/// than its own budget lets it.
pub const SHARE_SOURCE_KIBIBYTES: Budget =
    Budget::new(4 * 1024 * 1024, SignedDuration::from_hours(1));

/// Ciphertext served through one share link, in kibibytes, whoever asks.
///
/// Sixteen gibibytes an hour by default (`SHARE_LINK_GIB_PER_HOUR`). It bounds what a link
/// posted in public costs the operator's connection.
pub const SHARE_LINK_KIBIBYTES: Budget =
    Budget::new(16 * 1024 * 1024, SignedDuration::from_hours(1));

/// Drop-session creations against one upload link (invariant 31).
///
/// Thirty an hour. A guest depositing a holiday's photos makes tens of requests; a script
/// filling somebody's quota makes thousands.
pub const DROP_LINK: Budget = Budget::new(30, SignedDuration::from_hours(1));

/// Drop-session creations from one source address (invariant 31, #704).
///
/// Sixty an hour, twice the per-link budget: one guest behind one address legitimately deposits
/// through a couple of links, while a script spraying fabricated ids from one address is held to
/// a minute's worth of honest use per hour. Keyed on
/// [`ClientAddr::source_key`](crate::client_addr::ClientAddr::source_key), so behind a proxy the
/// deployment must name it in `TRUSTED_PROXIES` or `TRUSTED_PROXY_HOPS`, or every guest shares
/// the proxy's budget.
pub const DROP_SOURCE: Budget = Budget::new(60, SignedDuration::from_hours(1));

/// Registration attempts from one source address (#1001).
///
/// Ten an hour against each
/// [`CounterKey::RegistrationSource`](crate::counter::CounterKey::RegistrationSource) bucket.
/// Registration is the one unauthenticated write on the surface, and its `409` is an account
/// oracle by decision, so this is the budget that bounds the oracle: a sweep of addresses from
/// one source learns ten answers an hour. A household behind one address creates a handful of
/// accounts once, so ten is far above its honest rate. Every attempt whose body parses is charged, a
/// refused one included, so probing costs the prober whatever the answer. Keyed on
/// [`ClientAddr::source_key`](crate::client_addr::ClientAddr::source_key), so behind a proxy the
/// deployment must name it in `TRUSTED_PROXIES` or `TRUSTED_PROXY_HOPS`, or every registrant
/// shares the proxy's budget.
pub const REGISTRATION_SOURCE: Budget = Budget::new(10, SignedDuration::from_hours(1));

/// Code attempts against one second-factor challenge.
///
/// Five in five minutes, which is the challenge's whole lifetime — so the budget is really
/// "five attempts per sign-in". Six digits is a million codes and five guesses is a one-in-two-
/// hundred-thousand chance per ceremony, while a person mistyping twice and getting it right on
/// the third go is unaffected. The retired surface allowed three; five is chosen over three
/// because a code that expires mid-typing costs an attempt through no fault of the user.
pub const SECOND_FACTOR: Budget = Budget::new(5, SignedDuration::from_mins(5));

/// Begun OIDC ceremonies per **admitted** redirect host.
///
/// Sixty a minute. A person signing in begins one; a browser that retries a few times begins a
/// handful; a script filling the pending-ceremony store begins thousands. The key space is
/// three hosts at most (the configured redirect and the two loopback literals) *because the
/// route validates the redirect before it charges this budget*, so this is close to a
/// deployment-wide ceiling: at the ten-minute ceremony TTL it caps the in-memory store at
/// well under two thousand live records against its ten-thousand ceiling.
pub const OIDC_AUTHORIZE: Budget = Budget::new(60, SignedDuration::from_mins(1));

/// OIDC authorizes whose redirect the policy refused, deployment-wide.
///
/// Sixty a minute, the same number as the admitted path, against
/// [`CounterKey::OidcAuthorizeRefused`](crate::counter::CounterKey::OidcAuthorizeRefused)'s one
/// bucket. A refused authorize does no work worth throttling for its own sake — the redirect
/// check is a string comparison and nothing is written — so this budget is not protecting the
/// server's CPU. It is here so that "refused" is not the one request on the surface that costs
/// an attacker nothing to repeat, and so the log line that reports the refusal is itself
/// bounded.
pub const OIDC_AUTHORIZE_REFUSED: Budget = Budget::new(60, SignedDuration::from_mins(1));

/// Begun OIDC device authorizations, deployment-wide (issue #635).
///
/// Sixty a minute, the authorize's number, against
/// [`CounterKey::OidcDevice`](crate::counter::CounterKey::OidcDevice)'s one bucket: a person
/// signing in from a terminal begins one, and a script filling the device store begins
/// thousands. At the fifteen-minute device lifetime it holds the in-memory store under a thousand
/// live records against its ten-thousand ceiling, and every begin it refuses is one the provider
/// is never asked for.
pub const OIDC_DEVICE: Budget = Budget::new(60, SignedDuration::from_mins(1));

/// Bytes one account may have re-read by deep storage verification, in kibibytes.
///
/// Sixteen gibibytes an hour. A deep verify reads and re-hashes every declared blob, so what it
/// costs is its bytes and not the request that asked. Releasing an original needs a deep verdict
/// each, so a count of requests would stop an honest client after a few and let another ask for
/// a hundred of the largest blobs it holds in one. Charged per blob just before it is read
/// ([`CounterStore::charge`](super::CounterStore::charge)); a blob bigger than the whole budget
/// is admitted by a window nothing has been charged to, so none is ever past verifying.
pub const DEEP_VERIFY_KIBIBYTES: Budget =
    Budget::new(16 * 1024 * 1024, SignedDuration::from_hours(1));

/// What a signed storage verdict costs of [`DEEP_VERIFY_KIBIBYTES`]: 64 MiB.
///
/// A signed verdict reads no blob, and costs a hybrid signature computed on demand. Two hundred
/// and fifty-six an hour is far past a client asking per release batch.
pub const SIGNED_VERDICT_KIBIBYTES: u32 = 64 * 1024;

/// Upload sessions one account may open (transfer/upload.md, Hostile Clients).
///
/// Three hundred a minute. A session is one blob, and an asset is a handful of blobs (original,
/// derivatives, metadata, manifest), so this is an import of sixty-odd photos a minute before the
/// limiter is felt — and a client that is felt waits out the `Retry-After` and carries on, rather
/// than failing the import. A script opening sessions to fill the session store meets it inside a
/// second. The fixed window's doubled burst at a boundary is six hundred, which the live-session
/// cap below the limiter bounds anyway.
pub const UPLOAD_SESSIONS: Budget = Budget::new(300, SignedDuration::from_mins(1));

/// Chunks one account may append, across all of its sessions (transfer/upload.md, Hostile
/// Clients).
///
/// Three thousand a minute, fifty a second. The SDK's smallest chunk is 256 KiB, so this is
/// above 100 Mbit/s at the floor and far above it at the sizes a fast link adapts to; a client
/// sending one-byte chunks at the head is the one this throttles.
pub const UPLOAD_CHUNKS: Budget = Budget::new(3_000, SignedDuration::from_mins(1));

/// Upload sessions opened from one source address, across every account behind it
/// (transfer/upload.md, Hostile Clients; #718).
///
/// Six hundred a minute, twice [`UPLOAD_SESSIONS`]: a household or office behind one address
/// legitimately has a couple of accounts importing at once, and one account alone never reaches
/// this, because the route charges the account's budget first and a request that budget refuses
/// spends nothing here. What it bounds is many credentials driven from one address. Keyed on
/// [`ClientAddr::source_key`](crate::client_addr::ClientAddr::source_key), so behind a proxy the
/// deployment must name it in `TRUSTED_PROXIES` or `TRUSTED_PROXY_HOPS`, or every uploader shares
/// the proxy's budget.
pub const UPLOAD_SESSIONS_SOURCE: Budget = Budget::new(600, SignedDuration::from_mins(1));

/// Chunks appended from one source address, across every account behind it (transfer/upload.md,
/// Hostile Clients; #718).
///
/// Six thousand a minute, twice [`UPLOAD_CHUNKS`], for the reasons [`UPLOAD_SESSIONS_SOURCE`] is
/// twice its per-account budget.
pub const UPLOAD_CHUNKS_SOURCE: Budget = Budget::new(6_000, SignedDuration::from_mins(1));

/// Live upload sessions one account may hold at once (transfer/upload.md, Hostile Clients).
///
/// A cap rather than a rate: the session store holds every live session for up to its 24-hour
/// lifetime, so the rate limit above bounds how fast an account fills it and this bounds how far.
/// A thousand is several hundred assets in flight — far past what a client's own transfer
/// concurrency opens — while a client that leaks sessions, by crashing between creating them and
/// sending a byte, is stopped well short of crowding out every other account. A session leaves
/// the count when it finalizes, is cancelled, or expires; resuming one already held never counts
/// again, because the create that finds it answers with it before this is consulted.
pub const UPLOAD_LIVE_SESSIONS: usize = 1_000;

/// Requests from one federated peer, across the sync and blob reads (invariant 21).
///
/// Ten thousand an hour — the retired server's established-tier default. A peer pulling a
/// shared album makes one sync page and a few blob fetches per asset; ten thousand is an
/// evening of photos from one household of peers, and a hostile peer enumerating addresses
/// gets fewer than three a second. A fixed window, so a peer that spends it waits for the
/// hour to turn rather than trickling back in.
pub const PEER_REQUESTS: Budget = Budget::new(10_000, SignedDuration::from_hours(1));

/// Ciphertext served to one federated peer, in kibibytes, at `GET /v1/blob/{hash}` (#476).
///
/// Twenty gibibytes an hour — the bytes half of invariant 21's transfer budget. A household's
/// evening of photos and a few videos is a few gibibytes; twenty leaves room for a peer
/// catching up on a large shared album, and bounds what a hostile peer can make this server
/// read off disk and send to a little under six megabytes a second. Charged in one weighted
/// call per delivery ([`CounterStore::charge`](super::CounterStore::charge)), so a blob bigger
/// than what is left is refused whole rather than half-served.
pub const PEER_KIBIBYTES: Budget = Budget::new(20 * 1024 * 1024, SignedDuration::from_hours(1));

/// How long a peer is on probation, from when this server first recorded it (#476).
///
/// Seven days. design/federation/index.md's probation tier gives a new peer "tighter quotas … until
/// it has behaved", and the serving side has one fact to measure that by: how long the operator
/// has known the peer ([`PeerRecord::first_seen_at`](crate::federation::PeerRecord)). A week is
/// long enough that a peer pinned in a hurry and misbehaving is noticed while its budget is still
/// the small one, and short enough that an honest peer is not waiting on anything but the
/// calendar. A peer with no record at all is on probation by definition.
pub const PEER_PROBATION: SignedDuration = SignedDuration::from_hours(24 * 7);

/// [`PEER_REQUESTS`] for a peer on probation: a tenth.
///
/// A thousand an hour is still a few hundred photos with their derivatives — a new peer can do
/// real work — while a peer that turns out hostile in its first week gets a tenth of the reach.
pub const PEER_REQUESTS_PROBATION: Budget = Budget::new(1_000, SignedDuration::from_hours(1));

/// [`PEER_KIBIBYTES`] for a peer on probation: one gibibyte an hour.
pub const PEER_KIBIBYTES_PROBATION: Budget =
    Budget::new(1024 * 1024, SignedDuration::from_hours(1));

/// Pulls from one source peer whose input failed validation, before its circuit opens (#964).
///
/// Ten an hour — the egress pull worker's **error budget** (design/federation/pull.md, Egress Pull
/// Worker). Every job of a peer pulls every fifteen minutes, so an honest peer with a dozen
/// subscribed albums and one bad manifest spends a unit an hour; a peer whose every page is
/// malformed spends the budget inside its first few rounds and has its circuit opened.
/// Transport failures are never charged here.
pub const PEER_PULL_ERRORS: Budget = Budget::new(10, SignedDuration::from_hours(1));

/// [`PEER_PULL_ERRORS`] for a peer on probation: three an hour.
pub const PEER_PULL_ERRORS_PROBATION: Budget = Budget::new(3, SignedDuration::from_hours(1));

/// Validation time this server spends on one source peer's pulled input, in milliseconds (#964).
///
/// One CPU-minute an hour — the receiving half of invariant 21's CPU-per-hour budget. Validating
/// a page of manifests is signature checks and a strict CBOR parse, microseconds to a few
/// milliseconds per asset, so a minute is tens of thousands of assets an hour; a peer that makes
/// this server spend more has its jobs queued until the window turns rather than failed.
pub const PEER_PULL_CPU_MILLIS: Budget = Budget::new(60_000, SignedDuration::from_hours(1));

/// [`PEER_PULL_CPU_MILLIS`] for a peer on probation: a tenth, six CPU-seconds an hour.
pub const PEER_PULL_CPU_MILLIS_PROBATION: Budget =
    Budget::new(6_000, SignedDuration::from_hours(1));

/// Federated moderation reports from one peer against one account (invariant 24).
///
/// Twenty an hour per `(reporting_server, reported_user)`. A real report is one message; a
/// flood against one user is the false-flag vector the contract names, and backpressure at
/// twenty bounds it without silencing a peer that has two things to say.
pub const FEDERATED_REPORTS: Budget = Budget::new(20, SignedDuration::from_hours(1));

/// Federated moderation reports from one peer against **every** account.
///
/// Two hundred an hour. Ten times the per-account allowance, so a peer with a genuinely bad hour
/// — a spam wave it is reporting honestly — is not silenced, while a peer cycling `reported_user`
/// to mint itself a fresh per-account budget each time runs into a ceiling that does not care
/// which account it named.
pub const PEER_REPORTS: Budget = Budget::new(200, SignedDuration::from_hours(1));

/// Signed reports at `POST /v1/federation/reports` from one **verified** peer.
///
/// Three hundred an hour, charged once the signature has verified under the peer's pinned key
/// and before the account directory is read (#529). Charged before verification, on the origin
/// a body merely claimed, it was a budget a stranger could spend in a real peer's name.
/// Deliberately above [`PEER_REPORTS`]: it bounds the work a pinned peer can ask for, replays and
/// unhosted accounts included, and a peer reporting honestly meets the budget that *is* the
/// policy first.
pub const FEDERATED_INTAKE: Budget = Budget::new(300, SignedDuration::from_hours(1));

/// One use of one report nonce, per verified peer (#529).
///
/// A limit of one over [`REPORT_NONCE_WINDOW`](crate::federation::REPORT_NONCE_WINDOW): the
/// second report carrying a nonce inside the span its first could still be fresh in is a replay.
pub const FEDERATED_REPORT_NONCE: Budget = Budget::new(1, crate::federation::REPORT_NONCE_WINDOW);

/// One use of one request-signature nonce, per verified peer (#949).
///
/// A limit of one over [`REQUEST_NONCE_WINDOW`](crate::federation::scheme::REQUEST_NONCE_WINDOW):
/// the second capability presentation carrying a nonce inside the span its first signature could
/// still be fresh in is a replay.
pub const FEDERATED_REQUEST_NONCE: Budget =
    Budget::new(1, crate::federation::scheme::REQUEST_NONCE_WINDOW);

/// Signed pull hints at `POST /v1/federation/hints` from one **verified** home server (#1158).
///
/// Six hundred an hour, ten a minute, charged once the signature has verified under the peer's
/// pinned key. A hint is one schedule write and moves a job no sooner than
/// [`HINT_FLOOR`](crate::federation::pull::HINT_FLOOR) after its last pull, so a peer hinting
/// at the whole budget still costs at most one pull a minute per album; the budget bounds the
/// writes, not the pulls. A spent budget costs a peer nothing but its albums' next interval.
pub const FEDERATED_HINTS: Budget = Budget::new(600, SignedDuration::from_hours(1));

/// One use of one hint nonce, per verified home server (#1158).
///
/// A limit of one over [`HINT_NONCE_WINDOW`](crate::federation::hints::HINT_NONCE_WINDOW): the
/// second hint carrying a nonce inside the span its first could still be fresh in is a replay.
pub const FEDERATED_HINT_NONCE: Budget =
    Budget::new(1, crate::federation::hints::HINT_NONCE_WINDOW);

/// One use of one passphrase proof's nonce, per upload link (#1473).
///
/// A limit of one over [`PROOF_NONCE_WINDOW`](crate::drop::PROOF_NONCE_WINDOW): the second proof
/// carrying a nonce inside the span its first could still be fresh in is a replay.
pub const DROP_PROOF_NONCE: Budget = Budget::new(1, crate::drop::PROOF_NONCE_WINDOW);

/// Capability mints per account (#529).
///
/// Sixty an hour. An owner sharing an album mints one grant per peer; sixty is an owner sharing
/// with a peer a minute for an hour, and a script writing capability rows meets it at once.
pub const CAPABILITY_MINTS: Budget = Budget::new(60, SignedDuration::from_hours(1));

/// Codes checked for one account, across the sign-in, the enrolment and the removal.
///
/// Ten an hour. Six digits with one step of drift is three in a million per guess, so ten an hour
/// is one success in about four years of guessing by somebody who already holds the password, and
/// a person needs two or three.
pub const SECOND_FACTOR_ACCOUNT: Budget = Budget::new(10, SignedDuration::from_hours(1));

/// The one session a second-factor challenge opens. As long as the challenge lives.
pub const SECOND_FACTOR_SPENT: Budget = Budget::new(1, SignedDuration::from_mins(5));

/// Authenticator enrolments begun by one account. Each mints a secret and replaces the pending
/// one, and a person who mis-scans needs two or three.
pub const SECOND_FACTOR_ENROLMENT: Budget = Budget::new(10, SignedDuration::from_hours(1));

/// Passwords presented from one source address, on every route that checks one.
///
/// Sixty in fifteen minutes. A household behind one address signs in a handful of times a day,
/// and a script guessing from one address gets four guesses a minute.
pub const SIGN_IN_SOURCE: Budget = Budget::new(60, SignedDuration::from_mins(15));

/// Failed sign-ins presenting one sign-in device token.
///
/// Ten a day, cleared by a success. The token exempts its device from the address delay, so this
/// is what bounds a thief who holds one.
pub const SIGN_IN_DEVICE: Budget = Budget::new(10, SignedDuration::from_hours(24));

/// Wrong passwords presented on one session.
///
/// Five in fifteen minutes, cleared by a success. It bounds what a stolen session can guess, and
/// a stranger cannot spend it.
pub const SESSION_REAUTH: Budget = Budget::new(5, SignedDuration::from_mins(15));

/// Token refreshes of one lineage.
///
/// An access token lives a quarter of an hour, so an honest client refreshes four times an hour.
/// Twenty leaves room for a client that restarts often, and keeps a stolen token from turning
/// over faster.
pub const REFRESH_LINEAGE: Budget = Budget::new(20, SignedDuration::from_hours(1));

/// Global sign-out challenges for one account.
///
/// Each is a row the server keeps until it expires. A person signs out everywhere once.
pub const SIGN_OUT_CHALLENGE: Budget = Budget::new(10, SignedDuration::from_hours(1));

/// Provider sign-ins begun from one source address, charged before the shared buckets.
///
/// A sixth of what those hold, so it takes six addresses at full speed to deny a provider sign-in
/// to anybody else.
pub const OIDC_BEGIN_SOURCE: Budget = Budget::new(10, SignedDuration::from_mins(1));

/// Provider callbacks from one source address.
///
/// Three for each sign-in one address may begin, so a retry is never refused for its own sake. A
/// `state` has too many values to search at any rate; this bounds the store reads and the
/// exchanges asked of the provider.
pub const OIDC_CALLBACK_SOURCE: Budget = Budget::new(30, SignedDuration::from_mins(1));

/// Enrollment codes issued to one account.
///
/// Every live code is one more an eight-digit guess can hit, so what an account can have pending
/// is part of the argument [`ENROLLMENT_REDEMPTION`] makes.
pub const ENROLLMENT_ISSUE: Budget = Budget::new(10, SignedDuration::from_hours(1));

/// Enrollment codes presented from one source address, charged before [`ENROLLMENT_REDEMPTION`].
///
/// A third of the shared bucket, so one address cannot stop everybody else from adding a device.
pub const ENROLLMENT_REDEEM_SOURCE: Budget = Budget::new(10, SignedDuration::from_mins(1));

/// Relay operations on one enrollment channel, posts and drains together.
///
/// Two devices each asking once a second.
pub const ENROLLMENT_RELAY: Budget = Budget::new(120, SignedDuration::from_mins(1));

/// Fetches of one account's escrow and sealed identity, together.
///
/// A recovery reads each once, so this is five recoveries an hour. What leaves is material to
/// guess at offline, and a client that reads it over and over is not recovering.
pub const RECOVERY_FETCH: Budget = Budget::new(10, SignedDuration::from_hours(1));
