//! What moderation gives a user: the record of what was done to their own account, and the block
//! they place on somebody else's.
//!
//! Every operation is the *user's*, never an admin's. design/moderation.md's structural
//! rule is that there are **no silent operations**: a user whose asset stops serving or whose
//! account stops uploading is never left to guess why. This is where they find out.
//!
//! # Why there is no admin surface here
//!
//! The contract names an admin queue and an admin who acts on it, and specifies **no way for an
//! admin to authenticate**. Inventing one would be inventing the most sensitive authentication
//! surface on the server from nothing, so moderation *actions* stay behind
//! [`crate::moderation::ModerationStore`] — the shape [`crate::gc`] and [`crate::scrub`] already
//! use for operator work — and the gap is recorded rather than filled by guesswork.
//!
//! # Scoped to the caller, with no path parameter
//!
//! For the same reason the escrow is: the only account entitled to a moderation record is its
//! own, and an admin reading somebody else's is not this surface. Making it structural beats
//! enforcing it.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use capsule_i18n::error_codes;
use kynos::prelude::*;
use kynos::response::status::NoContent;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::AccessToken;
use crate::federation::{self, FederationContext};
use crate::membership::{BlockOutcome, MembershipContext};
use crate::moderation::{ModerationContext, RecordedAction, Standing};
use crate::problem::RetryAfterHeader;
use crate::store::UserId;

/// The moderation surface: what was done to this account, and whether it may write.
#[derive(Tag)]
#[tag(
    name = "moderation",
    description = "An account's own moderation record, and the accounts it blocks. No silent operations."
)]
pub struct ModerationTag;

/// One thing that was done to the account.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ModerationEventResponse {
    /// What was done: `suspended`, `reinstated`, `taken_down`, `legal_hold`, `hold_lifted`.
    pub action: String,
    /// The asset, when the action was about one rather than about the account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    /// When it happened, RFC 3339.
    pub at: String,
    /// Why, where policy permits.
    ///
    /// Absent is a real answer — a legal hold may come with an obligation not to disclose it —
    /// and reads as "we are not able to say", which is honest where a fabricated reason would
    /// not be.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The signed entry of this action as canonical CBOR, base64: numbered from 1, chained to the
    /// entry before it and signed under the server's attestation key. Keep it, since it is what
    /// shows a record that was rewritten or cut short later.
    ///
    /// Absent for an action from before entries were signed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_cbor: Option<String>,
}

/// The caller's moderation record.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ModerationRecordResponse {
    /// `active` or `suspended`.
    pub standing: String,
    /// When a suspension began, RFC 3339. Absent while the account is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suspended_since: Option<String>,
    /// Everything done to this account, oldest first.
    ///
    /// A reinstatement does not erase the suspension it lifted: the record is what a user reads
    /// to understand their own account, and one that deleted its own history would leave them
    /// unable to see that anything ever happened.
    pub events: Vec<ModerationEventResponse>,
}

/// Why the record could not be read.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum ModerationRecordRejection {
    /// The store could not answer.
    #[error("the moderation record could not be read")]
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

/// Serve the caller's own moderation record.
#[kynos::get(
    "/v1/moderation/record",
    operation_id = "moderation_record",
    tag = ModerationTag
)]
pub async fn moderation_record(
    Auth(credential): Auth<AccessToken>,
    Inject(moderation): Inject<ModerationContext>,
) -> Result<Json<ModerationRecordResponse>, ModerationRecordRejection> {
    let user = UserId::new(credential.user.as_str());

    let standing = moderation.store().standing(&user).await.map_err(|error| {
        tracing::error!(%error, %user, "the moderation store could not answer a standing");
        ModerationRecordRejection::unavailable()
    })?;

    let events = moderation
        .store()
        .events_for_user(&user)
        .await
        .map_err(|error| {
            tracing::error!(%error, %user, "the moderation store could not answer a record");
            ModerationRecordRejection::unavailable()
        })?;

    let (name, since) = match &standing {
        Standing::Active => ("active", None),
        Standing::Suspended { since } => ("suspended", Some(since.to_string())),
    };

    tracing::debug!(%user, events = events.len(), "served a moderation record");
    Ok(Json(ModerationRecordResponse {
        standing: name.to_owned(),
        suspended_since: since,
        events: events
            .into_iter()
            .map(|RecordedAction { event, entry }| ModerationEventResponse {
                action: event.action.as_str().to_owned(),
                asset_id: event.asset_id.map(|id| id.to_string()),
                at: event.at.to_string(),
                reason: event.reason,
                entry_cbor: entry.map(|entry| BASE64.encode(entry)),
            })
            .collect(),
    }))
}

impl ModerationRecordRejection {
    /// The store could not answer.
    fn unavailable() -> Self {
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::MODERATION_UNAVAILABLE.into(),
        }
    }
}

/// The account a block is about.
#[derive(PathParams, Schema)]
pub struct BlockPath {
    /// The account's id.
    pub user_id: String,
}

/// One account the caller blocks.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct BlockResponse {
    /// The blocked account.
    pub user_id: String,
    /// When it was first blocked, RFC 3339.
    pub since: String,
}

/// Everyone the caller blocks.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct BlocksResponse {
    /// The blocked accounts, by id.
    pub blocks: Vec<BlockResponse>,
}

/// Why the caller's blocks could not be read, or one lifted.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum BlockRejection {
    /// The path does not name an account id.
    #[error("the path does not name an account id")]
    #[problem(status = 400, title = "Bad request")]
    Malformed {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// A store could not answer.
    #[error("the block could not be recorded or read")]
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

/// Why an account could not be blocked.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum PlaceBlockRejection {
    /// The path does not name an account id.
    #[error("the path does not name an account id")]
    #[problem(status = 400, title = "Bad request")]
    Malformed {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// The caller blocks as many accounts as one may.
    #[error("this account already blocks as many accounts as it may")]
    #[problem(status = 409, title = "Block list full")]
    Full {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// A store could not answer.
    #[error("the block could not be recorded or read")]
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

impl From<BlockRejection> for PlaceBlockRejection {
    fn from(rejection: BlockRejection) -> Self {
        match rejection {
            BlockRejection::Malformed { code } => Self::Malformed { code },
            BlockRejection::Unavailable { code, retry } => Self::Unavailable { code, retry },
        }
    }
}

impl BlockRejection {
    fn unavailable(error: &crate::store::StoreError) -> Self {
        tracing::error!(%error, "a store could not answer about a block");
        Self::Unavailable {
            retry: RetryAfterHeader::outage(),
            code: error_codes::MODERATION_UNAVAILABLE.into(),
        }
    }

    /// The account `path` names, as every other route spells it.
    fn account(path: &BlockPath) -> Result<UserId, Self> {
        Uuid::parse_str(&path.user_id)
            .map(|user| UserId::new(user.to_string()))
            .map_err(|_| Self::Malformed {
                code: error_codes::REQUEST_MALFORMED.into(),
            })
    }
}

/// List the accounts the caller blocks.
#[kynos::get(
    "/v1/moderation/blocks",
    operation_id = "list_blocks",
    tag = ModerationTag
)]
pub async fn list_blocks(
    Auth(credential): Auth<AccessToken>,
    Inject(membership): Inject<MembershipContext>,
) -> Result<Json<BlocksResponse>, BlockRejection> {
    let user = UserId::new(credential.user.as_str());
    let blocks = membership.members().blocks_of(&user).await;
    Ok(Json(BlocksResponse {
        blocks: blocks
            .map_err(|error| BlockRejection::unavailable(&error))?
            .into_iter()
            .map(|block| BlockResponse {
                user_id: block.user.to_string(),
                since: block.since.to_string(),
            })
            .collect(),
    }))
}

/// Block an account.
///
/// From now on it reads and writes none of the caller's albums, as if it had been removed from
/// them, and neither of the two can add the other to an album. Lifting the block restores what the
/// albums' rosters say. Blocking an account twice changes nothing.
///
/// The answer is the same whether or not such an account exists.
#[kynos::put(
    "/v1/moderation/blocks/{user_id}",
    operation_id = "block_account",
    tag = ModerationTag
)]
pub async fn block_account(
    Auth(credential): Auth<AccessToken>,
    Inject(membership): Inject<MembershipContext>,
    Inject(federation): Inject<FederationContext>,
    Path(path): Path<BlockPath>,
) -> Result<Json<BlockResponse>, PlaceBlockRejection> {
    let user = UserId::new(credential.user.as_str());
    let blocked = BlockRejection::account(&path)?;
    let now = membership.clock().now();
    let outcome = membership.members().set_block(&user, &blocked, now).await;
    let (since, albums) = match outcome.map_err(|error| BlockRejection::unavailable(&error))? {
        BlockOutcome::Blocked { since, albums } => (since, albums),
        BlockOutcome::Full => {
            return Err(PlaceBlockRejection::Full {
                code: error_codes::MODERATION_BLOCK_LIST_FULL.into(),
            });
        }
    };
    tracing::info!(%user, %blocked, albums = albums.len(), "an account was blocked");
    // The block already refuses these grants, since membership is checked at each presentation.
    // Publishing them as revoked is how a peer learns without asking, so a failure is logged and
    // the block stands.
    for album in &albums {
        if let Err(error) = federation::on_member_blocked(&federation, album, &blocked).await {
            tracing::error!(%error, %album, "a blocked member's federated grants could not be revoked");
        }
    }
    Ok(Json(BlockResponse {
        user_id: blocked.to_string(),
        since: since.to_string(),
    }))
}

/// Lift the caller's block on an account.
///
/// Succeeds whether or not there was one.
#[kynos::delete(
    "/v1/moderation/blocks/{user_id}",
    operation_id = "unblock_account",
    tag = ModerationTag
)]
pub async fn unblock_account(
    Auth(credential): Auth<AccessToken>,
    Inject(membership): Inject<MembershipContext>,
    Path(path): Path<BlockPath>,
) -> Result<NoContent, BlockRejection> {
    let user = UserId::new(credential.user.as_str());
    let blocked = BlockRejection::account(&path)?;
    let lifted = membership.members().lift_block(&user, &blocked).await;
    let lifted = lifted.map_err(|error| BlockRejection::unavailable(&error))?;
    tracing::info!(%user, %blocked, lifted, "an account was unblocked");
    Ok(NoContent)
}
