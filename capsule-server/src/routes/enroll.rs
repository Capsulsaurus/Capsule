//! Cross-device add over the wire.
//!
//! Four operations: device A issues a code, device B redeems it for a channel, either device
//! relays opaque payloads through that channel, and A closes it. [`crate::enrollment`] owns the
//! freshness gate and the reason the relay is untrusted; this module is the wire shape.
//!
//! # The status audit
//!
//! | Status | Verdict |
//! | --- | --- |
//! | issue `200` | the code, its transcribable fallback, and its expiry |
//! | issue `403 error.enrollment.local_auth_required` | the session has not proved a credential inside the freshness window |
//! | redeem `200` | a channel handle and its expiry |
//! | redeem `404 error.enrollment.code_refused` | unknown, spent, or expired — **indistinguishable**, so redemption is not an oracle |
//! | relay `204` / drain `200` | delivered, and delivered once |
//! | relay/drain/close `404 error.enrollment.channel_not_found` | the handle names no live channel |
//! | relay `400 error.enrollment.relay_malformed` | an unknown direction or an implausible payload |
//! | `401` / `403` | the framework's, on the two operations that take a session |
//! | redeem `429 error.enrollment.rate_limited` | the redemption budget for the presented spelling is spent |
//! | redeem `429 error.enrollment.at_capacity` | the limiter's partition is full |
//! | `503 error.auth.unavailable` | a store could not answer |

use capsule_i18n::error_codes;
use jiff::SignedDuration;
use kynos::prelude::*;
use kynos::response::status::NoContent;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::activity::{ActivityContext, ActivityKind};
use crate::auth::AccessToken;
use crate::client_addr::ClientAddr;
use crate::counter::{CounterContext, CounterKey, EnrollmentSpelling, budgets};
use crate::enrollment::{EnrollmentContext, MAX_RELAY_BYTES};
use crate::problem::RetryAfterHeader;
use crate::store::{
    ChannelId, Direction, DrainOutcome, EnrollmentCode, PendingEnrollment, RelayChannel,
    RelayOutcome, RelayPayload, UserId,
};

/// The enrollment surface: getting a second device into the directory.
#[derive(Tag)]
#[tag(
    name = "enrollment",
    description = "Cross-device add: the one-time code, and the relay channel it opens."
)]
pub struct EnrollmentTag;

/// A freshly issued enrollment code.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct EnrollmentCodeResponse {
    /// The full-entropy code the QR payload carries.
    pub code: String,
    /// The shorter transcribable numeric fallback.
    ///
    /// Deliberately weaker than the QR payload and safe because it never stands alone:
    /// redemption is single-use and expires, and channel integrity rests on the safety-code
    /// check rather than on this value.
    pub text_fallback: String,
    /// The channel that redeeming the code opens. It answers `404` until then.
    pub channel_id: String,
    /// When both spellings stop being redeemable, RFC 3339.
    pub expires_at: String,
}

/// The code a device presents.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct RedeemRequest {
    /// Either spelling of the issued code.
    pub code: String,
}

/// The channel a redeemed code opens.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ChannelResponse {
    /// The handle both devices relay through. Possession of it *is* the capability.
    pub channel_id: String,
    /// When the channel closes on its own, RFC 3339.
    pub expires_at: String,
}

/// One relayed payload.
#[derive(Schema, Serialize, Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct RelayRequest {
    /// Which mailbox to append to: `to_initiator` or `to_enrollee`.
    pub direction: String,
    /// The opaque payload. The server never inspects it.
    pub payload: String,
}

/// Which mailbox to drain.
#[derive(QueryParams, Schema)]
pub struct DrainQuery {
    /// `to_initiator` or `to_enrollee`.
    pub direction: String,
}

/// The channel handle.
#[derive(PathParams, Schema)]
pub struct ChannelPath {
    /// The handle a redeemed code returned.
    pub channel_id: String,
}

/// Everything pending in one mailbox.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DrainResponse {
    /// The payloads in arrival order, removed by this call. Possibly empty.
    pub payloads: Vec<String>,
}

/// Why a code was not issued.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum IssueRejection {
    /// Too many codes for this account. Wait until `retry_after`.
    #[error("too many device adds were started; wait and try again")]
    #[problem(status = 429, title = "Too many attempts")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. An upper bound: one limiter window.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// The session has not proved a credential recently enough.
    #[error("starting a device add needs a fresh local authorization")]
    #[problem(status = 403, title = "Local authorization required")]
    LocalAuthRequired {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A store could not answer.
    #[error("the enrollment code could not be issued")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// Why a code was not redeemed.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RedeemRejection {
    /// Unknown, already redeemed, or expired.
    ///
    /// One answer for all three, deliberately: this operation takes no credential, so an answer
    /// that distinguished "expired" from "never existed" would tell an unauthenticated caller
    /// that a guessed code was once real.
    #[error("that code cannot be redeemed")]
    #[problem(status = 404, title = "Code refused")]
    Refused {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// Too many redemption attempts presenting this spelling of a code.
    ///
    /// The limiter design/device-enrollment.md names as the reason the **shorter transcribable
    /// fallback** is safe to offer: it trades entropy for transcribability, and what keeps that
    /// trade honest is that the code cannot be ground through inside its ten-minute life.
    ///
    /// Two causes, one status, told apart by `code`: `error.enrollment.rate_limited` is the
    /// spelling's deployment-wide budget spent, `error.enrollment.at_capacity` is the limiter's
    /// partition full.
    /// The second used to render `500 error.auth.unavailable`, which told a client to report an
    /// outage and an operator to go looking for one, when the limiter was working exactly as
    /// designed and would clear itself inside the window.
    #[error("too many attempts against this code")]
    #[problem(status = 429, title = "Too many attempts")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. An **upper** bound: one limiter window,
        /// by which time a live window has lapsed and freed room.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// A store could not answer.
    #[error("the enrollment code could not be redeemed")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// Why a relay operation failed.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RelayRejection {
    /// Too many operations on this channel, or its mailbox is full. Wait until `retry_after`.
    #[error("this device add is sending too much; wait and try again")]
    #[problem(status = 429, title = "Too many attempts")]
    RateLimited {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// How long to wait before retrying, in seconds. An upper bound: one limiter window.
        #[problem(extension)]
        retry_after: u64,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },

    /// The direction is not one of the two, or the payload is not carryable.
    #[error("{detail}")]
    #[problem(status = 400, title = "Malformed relay request")]
    Malformed {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// The handle names no live channel.
    #[error("that device-add session has ended")]
    #[problem(status = 404, title = "Channel not found")]
    NoChannel {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A store could not answer.
    #[error("the relay could not be reached")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

/// Why a channel was not closed.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum CloseChannelRejection {
    /// The handle names no live channel of this account's.
    #[error("that device-add session has ended")]
    #[problem(status = 404, title = "Channel not found")]
    NoChannel {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },

    /// A store could not answer.
    #[error("the relay could not be reached")]
    #[problem(status = 503, title = "Service unavailable")]
    Unavailable {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
}

super::limited_on_accounts!(
    IssueRejection,
    ENROLLMENT_RATE_LIMITED,
    ENROLLMENT_AT_CAPACITY
);
super::limited_on_accounts!(
    RedeemRejection,
    ENROLLMENT_RATE_LIMITED,
    ENROLLMENT_AT_CAPACITY
);
super::limited_on_accounts!(
    RelayRejection,
    ENROLLMENT_RATE_LIMITED,
    ENROLLMENT_AT_CAPACITY
);

/// Issue a one-time enrollment code for the caller's account.
///
/// Gated on a recent credential presentation, not merely on a valid session — a stolen token
/// must not be able to enroll a rogue device. See [`crate::enrollment`] for exactly how much
/// that gate can mean.
#[kynos::post(
    "/v1/auth/devices/enroll",
    operation_id = "issue_enrollment_code",
    tag = EnrollmentTag
)]
pub async fn issue_enrollment_code(
    Auth(credential): Auth<AccessToken>,
    Inject(enrollment): Inject<EnrollmentContext>,
    Inject(counters): Inject<CounterContext>,
) -> Result<Json<EnrollmentCodeResponse>, IssueRejection> {
    let user = UserId::new(credential.user.as_str());
    let now = enrollment.clock().now();

    // Read from the credential, not from the store. The ledger sits on the bearer scheme's
    // path, so by the time a handler runs the session has already been confirmed live and its
    // `authenticated_at` handed over. A second `read_session` here would carry its own `503`
    // that is unreachable, since the scheme refuses an unreadable ledger itself, and a status
    // nothing can produce is an over-declaration.
    //
    // The "session the store no longer holds" case the old comment covered is not lost — it is
    // now a `401` from the scheme, which is a better answer than the `403` this gate gave it.
    if !credential.is_fresh(now) {
        tracing::info!(%user, "an enrollment was refused: no recent local authorization");
        return Err(IssueRejection::LocalAuthRequired {
            code: error_codes::ENROLLMENT_LOCAL_AUTH_REQUIRED.into(),
        });
    }

    counters
        .admit(
            &CounterKey::EnrollmentIssue(user.clone()),
            budgets::ENROLLMENT_ISSUE,
        )
        .await?;

    // Collision-checked at generation, per the contract. A UUIDv4 collision is not a real event;
    // asking is cheap and the alternative is a silently overwritten pending enrollment.
    let (code, text_fallback) = mint(&enrollment).await?;

    let channel_id = ChannelId::new(Uuid::new_v4().to_string());
    enrollment
        .enrollments()
        .issue(PendingEnrollment {
            user_id: user.clone(),
            channel_id: channel_id.clone(),
            code: code.clone(),
            text_fallback: text_fallback.clone(),
            issued_at: now,
        })
        .await
        .map_err(|error| {
            tracing::error!(%error, %user, "the enrollment store could not issue");
            IssueRejection::unavailable()
        })?;

    tracing::info!(%user, "issued an enrollment code");
    Ok(Json(EnrollmentCodeResponse {
        code: code.as_str().to_owned(),
        text_fallback: text_fallback.as_str().to_owned(),
        channel_id: channel_id.as_str().to_owned(),
        expires_at: crate::store::deadline(now, enrollment.enrollments().ttl()).to_string(),
    }))
}

/// Redeem a code for a relay channel.
///
/// **Unauthenticated, necessarily.** Device B has no account, no session and no key material —
/// it is a phone that has just scanned a QR code. The code is the only thing it holds, so the
/// code is the credential.
#[kynos::post(
    "/v1/auth/devices/enroll/redeem",
    operation_id = "redeem_enrollment_code",
    tag = EnrollmentTag
)]
pub async fn redeem_enrollment_code(
    client: ClientAddr,
    Inject(enrollment): Inject<EnrollmentContext>,
    Inject(counters): Inject<CounterContext>,
    Inject(activity): Inject<ActivityContext>,
    Json(request): Json<RedeemRequest>,
) -> Result<Json<ChannelResponse>, RedeemRejection> {
    let offered = request.code.trim();
    let presented = EnrollmentCode::new(offered);

    // The source first, so one address cannot spend the bucket below, which everybody shares.
    counters
        .admit(
            &CounterKey::EnrollmentRedeemSource(client.source_key()),
            budgets::ENROLLMENT_REDEEM_SOURCE,
        )
        .await?;

    // Charged **before** the redemption is attempted, and charged on every attempt whatever the
    // outcome. A limiter that only counted failures would let a caller who guesses
    // right on the last try escape it, and one charged after the fact would let a burst through
    // while the first attempt was still resolving.
    //
    // Keyed on the presented code's **spelling**, never on its value and not only on a source
    // address (issue #528). A key built from the value gives every wrong guess a fresh budget,
    // because every wrong guess is a different string; a per-address key misses the caller
    // behind many addresses. A miss names no pending enrollment, so it cannot be charged to the
    // one it was aimed at — what every guess shares is the space it searches, and that is the
    // key. `budgets::ENROLLMENT_REDEMPTION` carries the arithmetic that turns one bucket per
    // spelling into a bound per pending enrollment.
    //
    // Anything not shaped like either spelling goes to one fixed bucket of its own, as the OIDC
    // authorize charges a refused redirect to one. This is a *shape* check and never an
    // existence check: it cannot say whether a code is pending, so it tells a prober nothing and
    // leaves untouched the charge-before-resolve ordering above, which is what stops this route
    // being a free existence oracle. A malformed code still walks the same path to the same
    // `error.enrollment.code_refused` it always did.
    let (key, budget) = match spelling_of(offered) {
        Some(spelling) => (
            CounterKey::EnrollmentRedemption(spelling),
            budgets::ENROLLMENT_REDEMPTION,
        ),
        None => (
            CounterKey::EnrollmentRedemptionMalformed,
            budgets::ENROLLMENT_REDEMPTION_MALFORMED,
        ),
    };
    tracing::debug!(
        key = key.as_str(),
        scope = key.scope(),
        "charging a redemption"
    );
    counters.admit(&key, budget).await?;

    let redeemed = enrollment
        .enrollments()
        .redeem(&presented)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the enrollment store could not redeem");
            RedeemRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::AUTH_UNAVAILABLE.into(),
            }
        })?;

    let Some(pending) = redeemed else {
        tracing::info!("an enrollment code was refused");
        return Err(RedeemRejection::Refused {
            code: error_codes::ENROLLMENT_CODE_REFUSED.into(),
        });
    };

    let now = enrollment.clock().now();
    let channel_id = pending.channel_id.clone();
    enrollment
        .channels()
        .open(
            &channel_id,
            RelayChannel {
                initiator_user_id: pending.user_id.clone(),
                opened_at: now,
            },
        )
        .await
        .map_err(|error| {
            tracing::error!(%error, "the channel store could not open");
            RedeemRejection::Unavailable {
                retry: RetryAfterHeader::outage(),
                code: error_codes::AUTH_UNAVAILABLE.into(),
            }
        })?;

    tracing::info!(user = %pending.user_id, "an enrollment code opened a relay channel");
    // No subject: the channel id is the handle the relay is gated by, and the log does not need
    // it to say that a device joined.
    activity
        .record(&pending.user_id, ActivityKind::DeviceEnrolled, None, None)
        .await;
    Ok(Json(ChannelResponse {
        channel_id: channel_id.as_str().to_owned(),
        expires_at: crate::store::deadline(now, enrollment.channels().ttl()).to_string(),
    }))
}

/// How long a sender whose mailbox is full is told to wait. The other device empties it by
/// draining it, which it does every few seconds while the ceremony runs.
const MAILBOX_RETRY: SignedDuration = SignedDuration::from_secs(5);

/// Charge one relay operation to `channel`, which must be live.
///
/// The handle is caller input, so it is looked up before a counter is keyed on it: a made-up one
/// is refused having minted no key, and there is nothing to find by trying more of them.
async fn charge_relay(
    enrollment: &EnrollmentContext,
    counters: &CounterContext,
    channel: &ChannelId,
) -> Result<(), RelayRejection> {
    let live = enrollment
        .channels()
        .lookup(channel)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the channel store could not be read");
            RelayRejection::unavailable()
        })?;
    if live.is_none() {
        return Err(RelayRejection::no_channel());
    }
    counters
        .admit(
            &CounterKey::EnrollmentRelay(channel.as_str().to_owned()),
            budgets::ENROLLMENT_RELAY,
        )
        .await?;
    Ok(())
}

/// Append a payload to one of a channel's two mailboxes.
///
/// Unauthenticated and gated by the handle alone. The relay is a dumb pipe by design — see
/// [`crate::enrollment`] — and the safety-code check is what defends the ceremony.
#[kynos::post(
    "/v1/auth/devices/enroll/channel/{channel_id}",
    operation_id = "relay_enrollment_payload",
    tag = EnrollmentTag
)]
pub async fn relay_enrollment_payload(
    Inject(enrollment): Inject<EnrollmentContext>,
    Inject(counters): Inject<CounterContext>,
    Path(path): Path<ChannelPath>,
    Json(request): Json<RelayRequest>,
) -> Result<NoContent, RelayRejection> {
    let direction = direction(&request.direction)?;
    if request.payload.is_empty() || request.payload.len() > MAX_RELAY_BYTES {
        return Err(RelayRejection::Malformed {
            detail: format!("a relay payload must be 1..={MAX_RELAY_BYTES} bytes"),
            code: error_codes::ENROLLMENT_RELAY_MALFORMED.into(),
        });
    }

    let channel = ChannelId::new(&path.channel_id);
    charge_relay(&enrollment, &counters, &channel).await?;
    let outcome = enrollment
        .channels()
        .enqueue(&channel, direction, RelayPayload::new(request.payload))
        .await
        .map_err(|error| {
            tracing::error!(%error, "the channel store could not enqueue");
            RelayRejection::unavailable()
        })?;

    match outcome {
        RelayOutcome::Enqueued { depth } => {
            tracing::debug!(depth, "relayed an enrollment payload");
            Ok(NoContent)
        }
        RelayOutcome::NoChannel => Err(RelayRejection::no_channel()),
        RelayOutcome::Full => {
            tracing::warn!("a relay mailbox is full");
            Err(RelayRejection::RateLimited {
                code: error_codes::ENROLLMENT_AT_CAPACITY.into(),
                retry_after: RetryAfterHeader::wait(MAILBOX_RETRY).retry_after,
                retry: RetryAfterHeader::wait(MAILBOX_RETRY),
            })
        }
    }
}

/// Take everything pending in one of a channel's mailboxes.
///
/// Destructive: a relayed payload is delivered once. Draining one direction leaves the other
/// untouched, so the two devices do not consume each other's mail.
#[kynos::get(
    "/v1/auth/devices/enroll/channel/{channel_id}",
    operation_id = "drain_enrollment_channel",
    tag = EnrollmentTag
)]
pub async fn drain_enrollment_channel(
    Inject(enrollment): Inject<EnrollmentContext>,
    Inject(counters): Inject<CounterContext>,
    Path(path): Path<ChannelPath>,
    Query(query): Query<DrainQuery>,
) -> Result<Json<DrainResponse>, RelayRejection> {
    let direction = direction(&query.direction)?;
    let channel = ChannelId::new(&path.channel_id);
    charge_relay(&enrollment, &counters, &channel).await?;

    let outcome = enrollment
        .channels()
        .drain(&channel, direction)
        .await
        .map_err(|error| {
            tracing::error!(%error, "the channel store could not drain");
            RelayRejection::unavailable()
        })?;

    match outcome {
        DrainOutcome::Drained(payloads) => Ok(Json(DrainResponse {
            payloads: payloads
                .into_iter()
                .map(|payload| payload.as_str().to_owned())
                .collect(),
        })),
        DrainOutcome::NoChannel => Err(RelayRejection::no_channel()),
    }
}

/// Close a channel and drop both mailboxes with it.
///
/// **The initiator's, and authenticated.** A close is the one relay operation that is not
/// idempotent from the other device's point of view — it ends the ceremony — so leaving it on
/// the handle alone would make an abandoned QR code a denial of service. The account is checked
/// against the channel's recorded initiator, and a channel belonging to another account answers
/// exactly as an unknown one does.
#[kynos::delete(
    "/v1/auth/devices/enroll/channel/{channel_id}",
    operation_id = "close_enrollment_channel",
    tag = EnrollmentTag
)]
pub async fn close_enrollment_channel(
    Auth(credential): Auth<AccessToken>,
    Inject(enrollment): Inject<EnrollmentContext>,
    Path(path): Path<ChannelPath>,
) -> Result<NoContent, CloseChannelRejection> {
    let user = UserId::new(credential.user.as_str());
    let channel = ChannelId::new(&path.channel_id);

    let held = enrollment
        .channels()
        .lookup(&channel)
        .await
        .map_err(|error| {
            tracing::error!(%error, %user, "the channel store could not be read");
            CloseChannelRejection::unavailable()
        })?;

    // Read before closing, so another account's channel is refused without being ended.
    let Some(_) = held.filter(|record| record.initiator_user_id == user) else {
        tracing::info!(%user, "a channel close found nothing of this account's");
        return Err(CloseChannelRejection::no_channel());
    };

    enrollment
        .channels()
        .close(&channel)
        .await
        .map_err(|error| {
            tracing::error!(%error, %user, "the channel store could not close");
            CloseChannelRejection::unavailable()
        })?;

    tracing::info!(%user, "an enrollment channel was closed by its initiator");
    Ok(NoContent)
}

/// How many digits the transcribable fallback carries. See [`mint`], which is what produces it.
const TEXT_FALLBACK_DIGITS: usize = 8;

/// Which of the two spellings [`mint`] issues `raw` is shaped like, if either.
///
/// The full-entropy form is a canonical hyphenated UUID; the transcribable fallback is exactly
/// [`TEXT_FALLBACK_DIGITS`] ASCII digits. Nothing else can name a pending enrollment — that is
/// the whole of what this decides, and the answer picks the limiter's bucket.
///
/// **Not an existence check, and it must not become one.** It reads only the presented string's
/// shape, never the store, so it distinguishes "cannot possibly be a code" from "is a code",
/// never "is a code that exists" from "is a code that does not". Case is accepted either way for
/// the UUID form: a client that upper-cases what it scanned is presenting a real code, and
/// pushing it into the malformed bucket would throttle an honest caller on a technicality. The
/// store remains the only thing that decides whether a code redeems.
fn spelling_of(raw: &str) -> Option<EnrollmentSpelling> {
    if raw.len() == TEXT_FALLBACK_DIGITS && raw.bytes().all(|b| b.is_ascii_digit()) {
        return Some(EnrollmentSpelling::Fallback);
    }
    // `try_parse` also accepts the simple, braced and URN spellings; the length pins the
    // hyphenated one `mint` actually issues.
    (raw.len() == 36 && Uuid::try_parse(raw).is_ok()).then_some(EnrollmentSpelling::Full)
}

/// Mint a code pair, refusing one that is already taken.
async fn mint(
    enrollment: &EnrollmentContext,
) -> Result<(EnrollmentCode, EnrollmentCode), IssueRejection> {
    // UUIDv4 rather than v7: an enrollment code's creation time must not leak, and a v7 code
    // read off a screen would carry a timestamp. That is the Identifiers rule's exact carve-out.
    let code = EnrollmentCode::new(Uuid::new_v4().to_string());
    let text_fallback = EnrollmentCode::new(format!(
        "{:0width$}",
        Uuid::new_v4().as_u128() % 100_000_000,
        width = TEXT_FALLBACK_DIGITS
    ));

    for candidate in [&code, &text_fallback] {
        let taken = enrollment
            .enrollments()
            .is_taken(candidate)
            .await
            .map_err(|error| {
                tracing::error!(%error, "the enrollment store could not be checked");
                IssueRejection::unavailable()
            })?;
        if taken {
            tracing::warn!("a minted enrollment code was already taken");
            return Err(IssueRejection::unavailable());
        }
    }

    Ok((code, text_fallback))
}

/// Read a direction, refusing anything that is not one of the two.
fn direction(raw: &str) -> Result<Direction, RelayRejection> {
    match raw {
        "to_initiator" => Ok(Direction::ToInitiator),
        "to_enrollee" => Ok(Direction::ToEnrollee),
        other => {
            tracing::info!(direction = %other, "a relay named an unknown direction");
            Err(RelayRejection::Malformed {
                detail: "direction must be `to_initiator` or `to_enrollee`".to_owned(),
                code: error_codes::ENROLLMENT_RELAY_MALFORMED.into(),
            })
        }
    }
}

impl IssueRejection {
    /// A store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::AUTH_UNAVAILABLE.into(),
        }
    }
}

impl RelayRejection {
    /// The handle names no live channel.
    fn no_channel() -> Self {
        Self::NoChannel {
            code: error_codes::ENROLLMENT_CHANNEL_NOT_FOUND.into(),
        }
    }

    /// A store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::AUTH_UNAVAILABLE.into(),
        }
    }
}

impl CloseChannelRejection {
    /// The handle names no live channel.
    fn no_channel() -> Self {
        Self::NoChannel {
            code: error_codes::ENROLLMENT_CHANNEL_NOT_FOUND.into(),
        }
    }

    /// A store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::AUTH_UNAVAILABLE.into(),
        }
    }
}

#[cfg(test)]
mod tests;
