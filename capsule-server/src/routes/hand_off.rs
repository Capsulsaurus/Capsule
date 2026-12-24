//! Upload hand-offs on the wire (design/peering-delegation.md, Hand-off Registration): the origin
//! registers and withdraws, the courier starts, and either reads.
//!
//! Which device of an account sent a request is something no session proves, so the three writes
//! carry a statement the device signed ([`capsule_core::crypto::hand_off`]) and nothing else.
//! Every answer is the hand-off as it stands on this server's clock, and every time in it is a
//! duration.
//!
//! | Status | When |
//! | --- | --- |
//! | `200` | The hand-off as it now stands. Repeating a write that was taken is `200` again |
//! | `400 error.upload.handoff_invalid` | Not such a statement, or it does not match the path or what is registered |
//! | `403 error.upload.device_not_authorized` | Not signed by the live device it has to be |
//! | `404 error.upload.handoff_not_found` | No such hand-off of this account |
//! | `409 error.upload.handoff_closed` | A start or a withdrawal of one that has ended |
//! | `429 error.upload.rate_limited` | The account has as many as are kept |

use capsule_core::crypto::hand_off::{
    Registration, Signed, Start, Statement, StatementError, Withdrawal, is_live,
};
use capsule_core::crypto::hash::hash_bytes;
use capsule_core::crypto::keys::DeviceDirectory;
use capsule_i18n::error_codes;
use jiff::SignedDuration;
use kynos::http::media::MediaType;
use kynos::prelude::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::auth::AccessToken;
use crate::blob::ContentAddress;
use crate::body::{CodedMedia, OpaqueBody};
use crate::problem::RetryAfterHeader;
use crate::routes::upload::UploadTag;
use crate::store::{AssetId, UserId};
use crate::upload::UploadContext;
use crate::upload::hand_off::{
    self, ATTEMPTS, HandOffRecord, HandOffState, JudgeError, Judged, MAX_RECORDS, Registered,
};

/// How long an account at [`MAX_RECORDS`] is told to wait. Records go a day at a time.
const FULL_RETRY: SignedDuration = SignedDuration::from_hours(1);

/// A signed statement, in canonical CBOR.
#[derive(Clone, Copy, Debug)]
pub struct StatementCbor;

impl MediaType for StatementCbor {
    const MEDIA_TYPE: &'static str = "application/cbor";
}

impl CodedMedia for StatementCbor {
    const UNSUPPORTED_MEDIA_TYPE: &'static str = error_codes::UPLOAD_HANDOFF_INVALID;
    const UNREADABLE: &'static str = error_codes::UPLOAD_HANDOFF_INVALID;
}

/// A signed statement, as it arrives.
pub type StatementBody = OpaqueBody<StatementCbor>;

/// Where a hand-off stands.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WireHandOffState {
    /// The courier has not started.
    Registered,
    /// The courier uploads.
    Started,
    /// Every member is held.
    Completed,
    /// The courier did not start or progress in time, or was revoked.
    Forfeited,
    /// The origin took it back.
    Withdrawn,
}

impl From<HandOffState> for WireHandOffState {
    fn from(state: HandOffState) -> Self {
        match state {
            HandOffState::Registered => Self::Registered,
            HandOffState::Started => Self::Started,
            HandOffState::Completed => Self::Completed,
            HandOffState::Forfeited => Self::Forfeited,
            HandOffState::Withdrawn => Self::Withdrawn,
        }
    }
}

/// A hand-off as it stands on the server's clock.
#[derive(Schema, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HandOffStatus {
    /// Where it stands.
    pub state: WireHandOffState,
    /// How many members the bundle has.
    pub members: u32,
    /// How many the asset is known to hold.
    pub members_held: u32,
    /// Seconds until it is forfeited if nothing happens. Absent once it has ended.
    pub lapses_in: Option<u64>,
}

/// The hand-off in the path.
#[derive(PathParams, Schema)]
pub struct HandOffPath {
    /// Its id, as the origin chose it.
    pub id: String,
}

/// Why a hand-off was not registered.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum RegisterRejection {
    /// The body is not a registration, or contradicts the path or what is registered under it.
    #[error("{detail}")]
    #[problem(status = 400, title = "Invalid hand-off")]
    Invalid {
        /// What was wrong, in English.
        detail: &'static str,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// A device it names is not a live device of the account, or the origin did not sign it.
    #[error("{detail}")]
    #[problem(status = 403, title = "Device not authorized")]
    DeviceNotAuthorized {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// The account has as many hand-offs as the server keeps.
    #[error("too many hand-offs")]
    #[problem(status = 429, title = "Too many requests")]
    Full {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
        /// The `Retry-After` header.
        #[problem(headers)]
        retry: RetryAfterHeader,
    },
    /// A store or the directory did not answer.
    #[error("the hand-off could not be registered")]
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

/// Why a hand-off was not started or withdrawn.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum MoveRejection {
    /// The body is not the statement this operation takes, or contradicts the registration.
    #[error("{detail}")]
    #[problem(status = 400, title = "Invalid hand-off")]
    Invalid {
        /// What was wrong, in English.
        detail: &'static str,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// The device it names is not a live device of the account, or did not sign it.
    #[error("{detail}")]
    #[problem(status = 403, title = "Device not authorized")]
    DeviceNotAuthorized {
        /// What was wrong, in English.
        detail: String,
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// This account has no such hand-off, or it ended more than 30 days ago.
    #[error("there is no such hand-off")]
    #[problem(status = 404, title = "Hand-off not found")]
    NotFound {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// It has ended.
    #[error("the hand-off has ended")]
    #[problem(status = 409, title = "Hand-off closed")]
    Closed {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// A store or the directory did not answer.
    #[error("the hand-off could not be changed")]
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

/// Why a hand-off was not read.
#[derive(Debug, thiserror::Error, ApiError)]
pub enum ReadRejection {
    /// This account has no such hand-off, or it ended more than 30 days ago.
    #[error("there is no such hand-off")]
    #[problem(status = 404, title = "Hand-off not found")]
    NotFound {
        /// The stable catalog code.
        #[problem(extension)]
        code: crate::problem::Code,
    },
    /// A store or the directory did not answer.
    #[error("the hand-off could not be read")]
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

/// What any of the operations can meet, before it has its own answer for it.
#[derive(Debug)]
enum Fault {
    Invalid(&'static str),
    NotAuthorized(String),
    Unavailable(JudgeError),
}

impl<E: Into<JudgeError>> From<E> for Fault {
    fn from(error: E) -> Self {
        Self::Unavailable(error.into())
    }
}

/// The code and wait of a `503`, logged.
fn outage(error: &JudgeError) -> (crate::problem::Code, RetryAfterHeader) {
    tracing::error!(%error, "a hand-off could not be answered for");
    (
        error_codes::UPLOAD_UNAVAILABLE.into(),
        RetryAfterHeader::outage(),
    )
}

macro_rules! answers_statements {
    ($rejection:ident) => {
        impl From<Fault> for $rejection {
            fn from(fault: Fault) -> Self {
                match fault {
                    Fault::Invalid(detail) => Self::Invalid {
                        detail,
                        code: error_codes::UPLOAD_HANDOFF_INVALID.into(),
                    },
                    Fault::NotAuthorized(detail) => Self::DeviceNotAuthorized {
                        detail,
                        code: error_codes::UPLOAD_DEVICE_NOT_AUTHORIZED.into(),
                    },
                    Fault::Unavailable(error) => {
                        let (code, retry) = outage(&error);
                        Self::Unavailable { code, retry }
                    }
                }
            }
        }
    };
}
answers_statements!(RegisterRejection);
answers_statements!(MoveRejection);

impl MoveRejection {
    fn not_found() -> Self {
        Self::NotFound {
            code: error_codes::UPLOAD_HANDOFF_NOT_FOUND.into(),
        }
    }
}

impl ReadRejection {
    fn not_found() -> Self {
        Self::NotFound {
            code: error_codes::UPLOAD_HANDOFF_NOT_FOUND.into(),
        }
    }
}

fn status(upload: &UploadContext, record: &HandOffRecord) -> Json<HandOffStatus> {
    let remaining = u32::try_from(record.remaining.len()).unwrap_or(u32::MAX);
    let lapses_in = record.lapses_at().map(|lapse| {
        let left = lapse.duration_since(upload.clock().now()).as_secs();
        u64::try_from(left).unwrap_or(0)
    });
    Json(HandOffStatus {
        state: record.state.into(),
        members: record.members,
        members_held: record.members.saturating_sub(remaining),
        lapses_in,
    })
}

impl HandOffPath {
    fn id(&self) -> Option<Uuid> {
        Uuid::try_parse(&self.id).ok()
    }
}

async fn directory(upload: &UploadContext, user: &UserId) -> Result<DeviceDirectory, Fault> {
    upload
        .authority()
        .device_directory(user)
        .await?
        .ok_or_else(|| {
            Fault::NotAuthorized("the account has published no device directory".to_owned())
        })
}

/// The statement in `body`, signed by the live device it names.
fn verified<T: Statement>(body: &StatementBody, directory: &DeviceDirectory) -> Result<T, Fault> {
    let signed = Signed::<T>::decode(body.bytes())
        .map_err(|_| Fault::Invalid("the body is not the statement this takes"))?;
    signed.verify(directory).map_err(|error| match error {
        StatementError::Malformed => Fault::Invalid("the statement is malformed"),
        StatementError::SignerNotLive | StatementError::BadSignature => {
            Fault::NotAuthorized(error.to_string())
        }
    })?;
    Ok(signed.statement)
}

/// Register a hand-off, before its bundle leaves the origin.
///
/// The body is a `Registration` signed by the origin device. The server starts both windows on its
/// own clock.
#[kynos::put("/v1/upload/hand-offs/{id}", operation_id = "register_hand_off", tag = UploadTag)]
pub async fn register_hand_off(
    Auth(credential): Auth<AccessToken>,
    Inject(upload): Inject<UploadContext>,
    Path(path): Path<HandOffPath>,
    body: StatementBody,
) -> Result<Json<HandOffStatus>, RegisterRejection> {
    let user = credential.user;
    let directory = directory(&upload, &user).await?;
    let statement: Registration = verified(&body, &directory)?;
    let id = statement.hand_off_id;
    if path.id() != Some(id) {
        return Err(Fault::Invalid("the statement is of another hand-off").into());
    }
    if !is_live(&directory, &statement.courier_device) {
        let detail = "the courier is not a live device of the account";
        return Err(Fault::NotAuthorized(detail.to_owned()).into());
    }
    let now = crate::postgres::time::stored(upload.clock().now());
    // At most `MAX_WINDOW_SECS`, which the statement was held to.
    let window = |secs: u64| SignedDuration::from_secs(secs.cast_signed());
    let record = HandOffRecord {
        user_id: user.clone(),
        hand_off_id: id,
        registration: hash_bytes(&statement.signed_bytes()),
        asset_id: AssetId::new(statement.asset_id.to_string()),
        origin: statement.origin_device,
        courier: statement.courier_device,
        address: ContentAddress::from_digest(&statement.address),
        members: u32::try_from(statement.members.len()).unwrap_or(u32::MAX),
        remaining: statement
            .members
            .iter()
            .map(ContentAddress::from_digest)
            .collect(),
        start_by: now + window(statement.start_within_secs),
        liveness: window(statement.liveness_secs),
        progress_at: now,
        state: HandOffState::Registered,
    };
    match upload
        .hand_offs()
        .register(record.clone(), MAX_RECORDS, now)
        .await
        .map_err(Fault::from)?
    {
        Registered::New => {
            tracing::info!(%user, hand_off = %id, asset = %record.asset_id, origin = %record.origin, courier = %record.courier, members = record.members, "a hand-off was registered");
            Ok(status(&upload, &record))
        }
        Registered::Same => {
            let current = hand_off::current(&upload, &user, id)
                .await
                .map_err(Fault::from)?;
            Ok(status(&upload, current.as_ref().unwrap_or(&record)))
        }
        Registered::Conflict => Err(Fault::Invalid("the id names another registration").into()),
        Registered::Full => {
            tracing::warn!(%user, limit = MAX_RECORDS, "a hand-off was refused: the account has too many");
            Err(RegisterRejection::Full {
                code: error_codes::UPLOAD_RATE_LIMITED.into(),
                retry: RetryAfterHeader::wait(FULL_RETRY),
            })
        }
    }
}

/// Read how a hand-off stands.
#[kynos::get("/v1/upload/hand-offs/{id}", operation_id = "read_hand_off", tag = UploadTag)]
pub async fn read_hand_off(
    Auth(credential): Auth<AccessToken>,
    Inject(upload): Inject<UploadContext>,
    Path(path): Path<HandOffPath>,
) -> Result<Json<HandOffStatus>, ReadRejection> {
    let id = path.id().ok_or_else(ReadRejection::not_found)?;
    let record = hand_off::current(&upload, &credential.user, id)
        .await
        .map_err(|error| {
            let (code, retry) = outage(&error);
            ReadRejection::Unavailable { code, retry }
        })?
        .ok_or_else(ReadRejection::not_found)?;
    Ok(status(&upload, &record))
}

/// Move the hand-off to `to` for the party that signed `T`, once `fits` finds the statement to be
/// about the hand-off as registered. One already there answers as it stands.
async fn advance<T: Statement>(
    upload: &UploadContext,
    user: &UserId,
    path: &HandOffPath,
    body: &StatementBody,
    to: HandOffState,
    fits: impl Fn(&T, &HandOffRecord) -> bool,
) -> Result<Json<HandOffStatus>, MoveRejection> {
    let id = path.id().ok_or_else(MoveRejection::not_found)?;
    let directory = directory(upload, user).await?;
    let statement: T = verified(body, &directory)?;
    for _ in 0..ATTEMPTS {
        // The stored record is what the store compares: the other one's progress may be a session's.
        let Judged { stored, record } = hand_off::judged(upload, user, id)
            .await
            .map_err(Fault::from)?
            .ok_or_else(MoveRejection::not_found)?;
        if !fits(&statement, &record) {
            let detail = "the statement is not about the hand-off as registered";
            return Err(Fault::Invalid(detail).into());
        }
        // A courier whose first answer was lost starts again, and so may one that is done.
        let already = record.state == to
            || (to == HandOffState::Started && record.state == HandOffState::Completed);
        if already {
            return Ok(status(upload, &record));
        }
        if !record.state.is_open() {
            return Err(MoveRejection::Closed {
                code: error_codes::UPLOAD_HANDOFF_CLOSED.into(),
            });
        }
        let now = crate::postgres::time::stored(upload.clock().now());
        let moved = record.moved(to, now);
        let replaced = upload.hand_offs().replace(&stored, &moved).await;
        if replaced.map_err(Fault::from)? {
            tracing::info!(%user, hand_off = %id, asset = %record.asset_id, state = to.as_str(), "a hand-off moved");
            return Ok(status(upload, &moved));
        }
        tracing::debug!(%user, hand_off = %id, state = to.as_str(), "a hand-off changed while it was moved");
    }
    Err(Fault::Unavailable(JudgeError::Contended).into())
}

/// Start a hand-off, before the courier's first create.
///
/// The body is a `Start` signed by the courier device, with the address it computed over the
/// bundle it holds.
#[kynos::post("/v1/upload/hand-offs/{id}/start", operation_id = "start_hand_off", tag = UploadTag)]
pub async fn start_hand_off(
    Auth(credential): Auth<AccessToken>,
    Inject(upload): Inject<UploadContext>,
    Path(path): Path<HandOffPath>,
    body: StatementBody,
) -> Result<Json<HandOffStatus>, MoveRejection> {
    advance(
        &upload,
        &credential.user,
        &path,
        &body,
        HandOffState::Started,
        |start: &Start, record| {
            start.hand_off_id == record.hand_off_id
                && start.courier_device == record.courier
                && start.address == record.address.digest()
        },
    )
    .await
}

/// Withdraw a hand-off, so that the origin may upload the asset or hand it to another device.
///
/// The body is a `Withdrawal` signed by the origin device.
#[kynos::post("/v1/upload/hand-offs/{id}/withdraw", operation_id = "withdraw_hand_off", tag = UploadTag)]
pub async fn withdraw_hand_off(
    Auth(credential): Auth<AccessToken>,
    Inject(upload): Inject<UploadContext>,
    Path(path): Path<HandOffPath>,
    body: StatementBody,
) -> Result<Json<HandOffStatus>, MoveRejection> {
    advance(
        &upload,
        &credential.user,
        &path,
        &body,
        HandOffState::Withdrawn,
        |withdrawal: &Withdrawal, record| {
            withdrawal.hand_off_id == record.hand_off_id
                && withdrawal.origin_device == record.origin
        },
    )
    .await
}
