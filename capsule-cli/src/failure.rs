//! How a command fails: one kind and one exit status per class of failure, the stable `error.*`
//! code when the server or the SDK gave one, and a sentence.
//!
//! A command returns an [`eyre::Report`]. One made by [`failed`], [`usage`] or
//! [`not_authenticated`] carries a [`Failure`]; any other is classified by the first error in its
//! chain that this module knows, and is [`Kind::Failed`] when it knows none. [`report`] prints it:
//! a sentence for a person, or under `--json` one line of JSON, the last line of stderr.

use std::fmt;
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use capsule_core::backup::BackupError;
use capsule_library::export::edit::EditError as EditFolderError;
use capsule_library::export::{PlanError, RunError};
use capsule_library::import::CameraError;
use capsule_library::lifecycle::LifecycleError;
use capsule_sdk::albums::{AlbumError, LifecycleOpError};
use capsule_sdk::auth::AuthError;
use capsule_sdk::directory::DirectoryError;
use capsule_sdk::drop_guest::GuestError;
use capsule_sdk::drop_links::DropLinkError;
use capsule_sdk::enrollment::EnrollmentError;
use capsule_sdk::fetch::FetchError;
use capsule_sdk::moderation::ModerationError;
use capsule_sdk::peering::PeeringError;
use capsule_sdk::peering::delegation::DelegationError;
use capsule_sdk::peering::registration::RegistrationError;
use capsule_sdk::places::DatasetError;
use capsule_sdk::push::PushError;
use capsule_sdk::recovery::RecoveryError;
use capsule_sdk::share::ShareError;
use capsule_sdk::share::open::OpenShareError;
use capsule_sdk::sync::SyncError;
use capsule_sdk::upload::UploadError;
use capsule_sdk::verify::VerifyError;
use serde_json::{Value, json};

use crate::album::late::LateError;
use crate::cull::CullError;
use crate::drop_links::DropLinkCommandError;
use crate::edit::EditError;
use crate::federation::FederationCommandError;
use crate::metadata_time::TimeBatchError;
use crate::oidc::OidcLoginError;
use crate::output::tell;
use crate::peer::PeerError;
use crate::remote::RemoteError;
use crate::repair::RepairError;
use crate::run_log;
use crate::server_keys::ServerKeysError;
use crate::share::ShareCommandError;
use crate::show::ShowError;
use crate::syncstore::SyncStoreError;

/// The class of a failure. A script branches on it, or on the exit status it stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    /// Any failure without a class of its own.
    Failed,
    /// A check ran and found something to act on.
    Findings,
    /// The command was given wrongly. Nothing was done.
    Usage,
    /// Nothing was found, but a check could not run, so the result is not a clean one.
    Unchecked,
    /// The server answered, and refused.
    Refused,
    /// There is no session, or the server no longer takes it.
    NotAuthenticated,
    /// Bytes, a signature or a history did not verify.
    Integrity,
    /// The server or the camera was not reached, or was unable to answer. The same command may
    /// work later.
    Unreachable,
    /// The command ran to its end, and part of it failed. The document names the parts.
    Partial,
    /// The command did its work, and something needs the user's attention.
    Attention,
}

impl Kind {
    /// Every kind, in the order of the documentation's table.
    #[cfg(test)]
    pub(crate) const ALL: [Self; 10] = [
        Self::Failed,
        Self::Findings,
        Self::Usage,
        Self::Unchecked,
        Self::Refused,
        Self::NotAuthenticated,
        Self::Integrity,
        Self::Unreachable,
        Self::Partial,
        Self::Attention,
    ];

    /// The process's exit status.
    #[must_use]
    pub(crate) const fn exit_status(self) -> u8 {
        match self {
            Self::Failed | Self::Findings => 1,
            Self::Usage => 2,
            Self::Unchecked => 3,
            Self::Refused => 4,
            Self::NotAuthenticated => 5,
            Self::Integrity => 6,
            Self::Unreachable => 7,
            Self::Partial => 8,
            Self::Attention => 9,
        }
    }

    /// The name in the JSON line.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Failed => "failed",
            Self::Findings => "findings",
            Self::Usage => "usage",
            Self::Unchecked => "unchecked",
            Self::Refused => "refused",
            Self::NotAuthenticated => "not_authenticated",
            Self::Integrity => "integrity",
            Self::Unreachable => "unreachable",
            Self::Partial => "partial",
            Self::Attention => "attention",
        }
    }

    /// What an HTTP `status` says about a request the server answered.
    const fn of_status(status: u16) -> Self {
        match status {
            401 => Self::NotAuthenticated,
            500.. => Self::Unreachable,
            _ => Self::Refused,
        }
    }
}

/// A classified failure and the sentence that says it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    /// Its class.
    pub kind: Kind,
    /// The stable `error.*` catalog code, when one applies.
    pub code: Option<String>,
    /// The sentence.
    pub message: String,
    /// What the sentence says as fields, for a failure that has some.
    pub details: Option<Value>,
}

impl Failure {
    pub(crate) fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            code: None,
            message: message.into(),
            details: None,
        }
    }

    /// The same failure with `details` as fields.
    #[must_use]
    pub(crate) fn with_details(mut self, details: &impl serde::Serialize) -> Self {
        self.details = serde_json::to_value(details).ok();
        self
    }

    /// A run that reached its end with some parts failed.
    pub(crate) fn partial(message: impl Into<String>) -> Self {
        Self::new(Kind::Partial, message)
    }

    /// What `report` carries, with the whole report as the sentence.
    #[must_use]
    pub(crate) fn of(report: &eyre::Report) -> Self {
        let message = format!("{report:#}");
        for cause in report.chain() {
            if let Some(failure) = cause.downcast_ref::<Self>() {
                return Self {
                    message,
                    ..failure.clone()
                };
            }
            if let Some((kind, code)) = classify(cause) {
                return Self {
                    code,
                    ..Self::new(kind, message)
                };
            }
        }
        Self::new(Kind::Failed, message)
    }

    /// The JSON line, which names the `log` of the run.
    fn line(&self, log: Option<&Path>) -> Value {
        let mut error = json!({
            "kind": self.kind.as_str(),
            "code": self.code,
            "exit_status": self.kind.exit_status(),
            "message": self.message,
        });
        if let Some(details) = &self.details {
            error["details"] = details.clone();
        }
        if let Some(log) = log {
            error["log"] = json!(log);
        }
        json!({ "schema": crate::output::SCHEMA, "error": error })
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// Print `report` on stderr, log it, and return the exit status it stands for.
pub(crate) fn report(json: bool, report: &eyre::Report) -> u8 {
    let failure = Failure::of(report);
    tracing::error!(
        kind = failure.kind.as_str(),
        code = failure.code,
        error = failure.message,
        "the command failed"
    );
    tracing::debug!(?report, "where it failed");
    end(json, &failure)
}

/// End the log and then print `failure`, which stays the last thing on stderr when the log is shown
/// there too.
fn end(json: bool, failure: &Failure) -> u8 {
    crate::output::live_over();
    let status = failure.kind.exit_status();
    run_log::end(status);
    print(json, failure);
    status
}

/// End the process at once with `failure`, for work that cannot return one. It is told if stderr takes
/// it, which a reader that does not read keeps it from.
pub(crate) fn exit(json: bool, failure: &Failure) -> ! {
    const TOLD_WITHIN: Duration = Duration::from_secs(1);
    tracing::error!(error = failure.message, "the command was cut off");
    let (told, is_told) = mpsc::channel();
    let telling = failure.clone();
    let thread = std::thread::Builder::new().name("ending".to_owned());
    let thread = thread.spawn(move || {
        end(json, &telling);
        // Nobody waits for it after the time is over.
        let _ = told.send(());
    });
    if thread.is_ok() {
        let _ = is_told.recv_timeout(TOLD_WITHIN);
    }
    std::process::exit(failure.kind.exit_status().into())
}

/// Print `failure` and where the log of the run is: one line of JSON, or a sentence each.
fn print(json: bool, failure: &Failure) {
    let log = run_log::path();
    use colored::Colorize as _;
    if json {
        tell(failure.line(log));
    } else {
        tell(format_args!(
            "{} {}",
            "Error:".red().bold(),
            failure.message
        ));
        if let Some(log) = log {
            tell(format_args!("The log of this run is {}", log.display()));
        }
    }
}

/// `message`, classified as `error` is.
pub(crate) fn failed(error: &impl Classify, message: impl Into<String>) -> eyre::Report {
    let (kind, code) = error.classify();
    eyre::Report::new(Failure {
        code,
        ..Failure::new(kind, message)
    })
}

/// A command given wrongly in a way the parser cannot see.
pub(crate) fn usage(message: impl Into<String>) -> eyre::Report {
    of_kind(Kind::Usage, message)
}

/// The refusal of a command that needs a session when there is none.
pub(crate) fn not_authenticated() -> eyre::Report {
    of_kind(Kind::NotAuthenticated, crate::NOT_AUTHENTICATED)
}

/// `message` as a failure of `kind`.
pub(crate) fn of_kind(kind: Kind, message: impl Into<String>) -> eyre::Report {
    eyre::Report::new(Failure::new(kind, message))
}

/// `report` again, with `lead` before its sentence.
pub(crate) fn after(lead: &str, report: &eyre::Report) -> eyre::Report {
    let failure = Failure::of(report);
    eyre::Report::new(Failure {
        message: format!("{lead}{}", failure.message),
        ..failure
    })
}

/// A kind and the stable code beside it.
type Class = (Kind, Option<String>);

/// An error that knows its class. A new variant of a matched enum does not compile until it has
/// one, so none falls into [`Kind::Failed`] unseen.
pub(crate) trait Classify {
    /// The class of this error.
    fn classify(&self) -> Class;
}

/// The class of `error` when it is a type this module knows.
fn classify(error: &(dyn std::error::Error + 'static)) -> Option<Class> {
    macro_rules! known {
        ($($known:ty),* $(,)?) => {
            $(if let Some(error) = error.downcast_ref::<$known>() {
                return Some(error.classify());
            })*
        };
    }
    known!(
        RemoteError,
        AuthError,
        SyncError,
        PushError,
        UploadError,
        VerifyError,
        FetchError,
        RecoveryError,
        DirectoryError,
        EnrollmentError,
        AlbumError,
        LifecycleOpError,
        ShareError,
        DropLinkError,
        GuestError,
        DatasetError,
        LifecycleError,
        ShareCommandError,
        OpenShareError,
        DropLinkCommandError,
        FederationCommandError,
        OidcLoginError,
        TimeBatchError,
        PlanError,
        RunError,
        EditFolderError,
        RegistrationError,
        ServerKeysError,
        PeerError,
        DelegationError,
        PeeringError,
        CameraError,
        ptpip::Error,
    );
    None
}

fn owned(code: Option<&str>) -> Option<String> {
    code.map(str::to_owned)
}

impl Classify for RemoteError {
    fn classify(&self) -> Class {
        let plain = |kind| (kind, None);
        match self {
            Self::Auth(error) => error.classify(),
            Self::Sync(error) => error.classify(),
            Self::Lifecycle(error) => error.classify(),
            Self::Push(error) => error.classify(),
            Self::AttestationKeys(error) => error.classify(),
            Self::Recovery(error) => error.classify(),
            Self::Directory(error) => error.classify(),
            Self::Enrollment(error) => error.classify(),
            Self::Album(error) => error.classify(),
            Self::Moderation(error) => error.classify(),
            Self::NotAuthenticated => plain(Kind::NotAuthenticated),
            Self::AttestationKeyPin(_) => plain(Kind::Integrity),
            Self::Profile(_) | Self::Activity(_) => plain(Kind::Unreachable),
            Self::ServerOrigin { .. } => plain(Kind::Usage),
            Self::Session(_)
            | Self::ModerationEvidence(_)
            | Self::SyncStore(_)
            | Self::PeeringState(_)
            | Self::EmptySession
            | Self::WrongRecoverySecret
            | Self::Kit(_)
            | Self::NoRecoveryCopy
            | Self::EscrowAlreadyStored
            | Self::RecoveryBackupLost
            | Self::NoRecoveryChange
            | Self::NoRecoveryKey
            | Self::BrokenCeremony(_)
            | Self::CodeNotConfirmed
            | Self::OtherAccount
            | Self::RecoverySecretNotConfirmed
            | Self::RestoreOutput(_) => plain(Kind::Failed),
        }
    }
}

impl Classify for AuthError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::InvalidCredentials
            | Self::SessionExpired
            | Self::NotAuthenticated
            | Self::SecondFactorRequired => Kind::NotAuthenticated,
            Self::UpgradeRequired(_)
            | Self::RateLimited { .. }
            | Self::OidcNotConfigured
            | Self::OidcRedirectInvalid
            | Self::OidcRejected { .. }
            | Self::OidcAddressTaken
            | Self::OidcNotReauthenticated
            | Self::OidcDeviceUnsupported
            | Self::OidcDeviceDenied
            | Self::OidcDeviceExpired => Kind::Refused,
            Self::Network { .. } | Self::MalformedResponse { .. } => Kind::Unreachable,
            Self::Unexpected { status, .. } => Kind::of_status(*status),
            Self::InvalidBaseUrl { .. } => Kind::Usage,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for SyncError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Rewind { .. } | Self::MalformedManifest(_) | Self::EpochNotAdvanced { .. } => {
                Kind::Integrity
            }
            Self::StaleCursor { .. } | Self::Rejected { .. } => Kind::Refused,
            Self::Transport(_) => Kind::Unreachable,
            Self::Auth(error) => return error.classify(),
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for PushError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Album(error) => return error.classify(),
            Self::Upload(error) => return error.classify(),
            Self::CreateRefused { source, .. } => return source.classify(),
            Self::Verify(error) => return error.classify(),
            Self::UnknownBlob { .. } => Kind::Failed,
            Self::QuotaPaused { .. } | Self::NotDurable { .. } | Self::ReceiptMissing { .. } => {
                Kind::Refused
            }
            Self::ReceiptRejected { .. } => Kind::Integrity,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for UploadError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Io(_) | Self::SourceChanged(_) => Kind::Failed,
            Self::Transport(_)
            | Self::RetriesExhausted(_)
            | Self::WaitsExhausted { .. }
            | Self::MalformedResponse(_) => Kind::Unreachable,
            Self::Rejected { status, .. } => Kind::of_status(*status),
            Self::UpgradeRequired { .. } => Kind::Refused,
            Self::Auth(error) => return error.classify(),
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for VerifyError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Transport(_) | Self::Malformed(_) => Kind::Unreachable,
            Self::Status { status, .. } => Kind::of_status(*status),
            Self::Attestation(_) => Kind::Integrity,
            Self::UpgradeRequired(_) => Kind::Refused,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for LateError {
    fn classify(&self) -> Class {
        match self {
            Self::NothingWaits(_) => (Kind::Usage, None),
            Self::Refused { .. } => (Kind::Integrity, None),
            Self::Fetch { source, .. } => source.classify(),
            Self::Remote(error) => error.classify(),
        }
    }
}

impl Classify for FetchError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Gone | Self::AuthorizationChanged { .. } | Self::PendingUpload => Kind::Refused,
            Self::Transient(_) | Self::Exhausted(_) => Kind::Unreachable,
            Self::Rejected { status, .. } | Self::ServerFailed { status, .. } => {
                Kind::of_status(*status)
            }
            Self::Unauthenticated { .. } => Kind::NotAuthenticated,
            Self::IntegrityFailed { .. }
            | Self::Unreadable { .. }
            | Self::ChunkHashesRefused { .. }
            | Self::TooLarge { .. } => Kind::Integrity,
            Self::Sink(_) | Self::LocalStorage(_) => Kind::Failed,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for RecoveryError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Transport(_) | Self::Unavailable { .. } | Self::InvalidResponse(_) => {
                Kind::Unreachable
            }
            Self::Unauthorized { .. } => Kind::NotAuthenticated,
            Self::NotEnrolled
            | Self::IdentityNotStored
            | Self::Malformed { .. }
            | Self::Unproven { .. }
            | Self::GenerationConflict { .. }
            | Self::AlbumKeysFull { .. }
            | Self::UpgradeRequired(_) => Kind::Refused,
            Self::Unexpected { status, .. } => Kind::of_status(*status),
            Self::InvalidBaseUrl { .. } => Kind::Usage,
            Self::Codec(_) | Self::SecretNotTypedBack | Self::Wrap(_) => Kind::Failed,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for DirectoryError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Auth(error) => return error.classify(),
            Self::Malformed
            | Self::IdentityMismatch
            | Self::VersionConflict
            | Self::AccountEnded
            | Self::NotPublished => Kind::Refused,
            Self::UntrustedSignature | Self::Codec(_) | Self::NoIdentityKey => Kind::Integrity,
            Self::Unexpected { status } => Kind::of_status(*status),
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for EnrollmentError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Refused { status, .. } => Kind::of_status(*status),
            Self::Unauthorized => Kind::NotAuthenticated,
            Self::UpgradeRequired(_) => Kind::Refused,
            Self::Transport(_) => Kind::Unreachable,
            Self::InvalidBaseUrl { .. } => Kind::Usage,
            Self::Payload(_) => Kind::Integrity,
            Self::TimedOut | Self::Closed => Kind::Failed,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for AlbumError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Transport(_) | Self::Malformed(_) => Kind::Unreachable,
            Self::Status { status, .. } => Kind::of_status(*status),
            Self::UpgradeRequired(_) => Kind::Refused,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for ModerationError {
    fn classify(&self) -> Class {
        match self {
            Self::Auth(error) => error.classify(),
            Self::Codec(_) => (Kind::Integrity, None),
            Self::Status { status, code } => (Kind::of_status(*status), code.clone()),
        }
    }
}

impl Classify for LifecycleOpError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Transport(_) | Self::Malformed(_) => Kind::Unreachable,
            Self::Refused { status, .. } => Kind::of_status(*status),
            Self::UpgradeRequired(_) => Kind::Refused,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for ShareError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::InvalidBaseUrl { .. } | Self::BadExpiry(_) => Kind::Usage,
            Self::Malformed { .. } | Self::UpgradeRequired(_) => Kind::Refused,
            Self::Unauthorized { .. } => Kind::NotAuthenticated,
            Self::Unavailable { .. } | Self::Transport(_) => Kind::Unreachable,
            Self::Unexpected { status, .. } => Kind::of_status(*status),
            Self::WrongEcho { .. } => Kind::Integrity,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for DropLinkError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::InvalidBaseUrl { .. } | Self::BadExpiry(_) => Kind::Usage,
            Self::Refused { status, .. } => Kind::of_status(*status),
            Self::Unauthorized => Kind::NotAuthenticated,
            Self::UpgradeRequired(_) => Kind::Refused,
            Self::BadAnswer(_) | Self::Transport(_) => Kind::Unreachable,
            Self::Content(error) => return error.classify(),
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for CameraError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Disconnected(_) => Kind::Unreachable,
            Self::Refused { .. } => Kind::Refused,
            Self::SizeMismatch { .. } | Self::IntegrityMismatch { .. } => Kind::Integrity,
            Self::ResumeUnsupported { .. } | Self::Staging { .. } | Self::Sink(_) => Kind::Failed,
        };
        (kind, None)
    }
}

impl Classify for ptpip::Error {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::InitFailed { .. } | Self::Response { .. } => Kind::Refused,
            Self::Sink(_) => Kind::Failed,
            Self::Io(_)
            | Self::Decode(_)
            | Self::UnexpectedPacket { .. }
            | Self::PacketTooLarge { .. }
            | Self::TransactionMismatch { .. }
            | Self::DataLength { .. } => Kind::Unreachable,
        };
        (kind, None)
    }
}

impl Classify for GuestError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::NotALink => Kind::Usage,
            Self::NotFound | Self::Refused { status: 0, .. } => Kind::Refused,
            Self::Refused { status, .. } => Kind::of_status(*status),
            Self::Transport(_) | Self::Unconfirmed => Kind::Unreachable,
            Self::Read(_) => Kind::Failed,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for ShareCommandError {
    fn classify(&self) -> Class {
        match self {
            Self::InvalidExpiry(_) | Self::ExpiryNotInFuture(_) | Self::InvalidOpaqueId(_) => {
                (Kind::Usage, None)
            }
            Self::Share(error) => error.classify(),
            Self::Remote(error) => error.classify(),
            Self::Open(error) => error.classify(),
            Self::EmptyScope
            | Self::OnlyHidden
            | Self::NotHeld { .. }
            | Self::Sharing(_)
            | Self::Passphrase(_)
            | Self::Save { .. } => (Kind::Failed, None),
        }
    }
}

impl Classify for OpenShareError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::NotALink => Kind::Usage,
            Self::NotFound => Kind::Refused,
            Self::Refused { status, .. } => Kind::of_status(*status),
            Self::Transport(_) => Kind::Unreachable,
            Self::Sharing(_) => Kind::Integrity,
            Self::Write(_) => Kind::Failed,
        };
        (kind, owned(self.error_code()))
    }
}

impl Classify for DropLinkCommandError {
    fn classify(&self) -> Class {
        match self {
            Self::Expiry(_) | Self::InvalidOpaqueId(_) => (Kind::Usage, None),
            Self::Mint(_) => (Kind::Failed, None),
            Self::Link(error) => error.classify(),
            Self::Remote(error) => error.classify(),
        }
    }
}

impl Classify for FederationCommandError {
    fn classify(&self) -> Class {
        match self {
            Self::Invalid(_) => (Kind::Usage, None),
            Self::Remote(error) => error.classify(),
            Self::Refused { status, code } => (Kind::of_status(*status), code.clone()),
            Self::UpgradeRequired(_) => (Kind::Refused, None),
            Self::Transport(_) => (Kind::Unreachable, None),
        }
    }
}

impl Classify for OidcLoginError {
    fn classify(&self) -> Class {
        match self {
            Self::Remote(error) => error.classify(),
            Self::Denied { .. } => (Kind::NotAuthenticated, None),
            Self::Listener(_) | Self::TimedOut { .. } | Self::DeviceTimedOut { .. } => {
                (Kind::Failed, None)
            }
        }
    }
}

impl Classify for ServerKeysError {
    fn classify(&self) -> Class {
        match self {
            Self::Endpoint(_) | Self::NotAKeyId(_) => (Kind::Usage, None),
            Self::NotPublished(_) => (Kind::Refused, None),
            Self::Fetch(error) => error.classify(),
            Self::Pin(_) => (Kind::Integrity, None),
        }
    }
}

impl Classify for PeerError {
    fn classify(&self) -> Class {
        match self {
            Self::Remote(error) => error.classify(),
            Self::Delegation(error) => error.classify(),
            Self::NoDelegate => (Kind::Usage, None),
            Self::State(_)
            | Self::NotQuarantined(_)
            | Self::NothingOwed(_)
            | Self::StillDeliverable(_)
            | Self::Tombstones(_)
            | Self::Listen { .. } => (Kind::Failed, None),
        }
    }
}

impl Classify for DelegationError {
    fn classify(&self) -> Class {
        match self {
            Self::Peering(error) => error.classify(),
            Self::Upload(error) => error.classify(),
            Self::Registration(error) => error.classify(),
            Self::Malformed(_) | Self::Tampered(_) | Self::AckMismatch => (Kind::Integrity, None),
            Self::SelfDelegation => (Kind::Usage, None),
            Self::UnsupportedFormat { .. }
            | Self::WrongDelegate { .. }
            | Self::ProtocolUnsupported { .. }
            | Self::Inbox(_)
            | Self::UnknownDelegation(_)
            | Self::WrongOrigin { .. } => (Kind::Failed, None),
        }
    }
}

impl Classify for PeeringError {
    /// The other device stands where the server does: not reached, or it refused.
    fn classify(&self) -> Class {
        let kind = match self {
            Self::Io(_) | Self::Discovery(_) | Self::Timeout(_) | Self::Transfer(_) => {
                Kind::Unreachable
            }
            Self::RateLimited(_)
            | Self::OutOfScope(_)
            | Self::VersionDisjoint { .. }
            | Self::PeerRefused { .. } => Kind::Refused,
            Self::Tls(_)
            | Self::ForeignIdentity
            | Self::DirectoryRollback { .. }
            | Self::UnknownDevice(_)
            | Self::RevokedDevice(_)
            | Self::HybridCheckFailed
            | Self::Codec(_)
            | Self::Crypto(_)
            | Self::Backup(_)
            | Self::Directory(_) => Kind::Integrity,
            Self::SelfPeer(_) | Self::NotLan(_) => Kind::Usage,
            Self::PeerDirectoryStale { .. } => Kind::Failed,
        };
        (kind, None)
    }
}

impl Classify for PlanError {
    fn classify(&self) -> Class {
        match self {
            Self::UnavailableKind(_) | Self::ZeroSize | Self::SizeOfOriginal => (Kind::Usage, None),
            Self::Library(error) => error.classify(),
        }
    }
}

impl Classify for RunError {
    fn classify(&self) -> Class {
        match self {
            Self::Nothing | Self::Occupied(_) => (Kind::Usage, None),
            Self::Destination(_) | Self::Job(_) => (Kind::Failed, None),
            Self::Unreachable(_) => (Kind::Unreachable, None),
            Self::Library(error) => error.classify(),
        }
    }
}

impl Classify for EditFolderError {
    fn classify(&self) -> Class {
        match self {
            Self::Occupied(_) | Self::NoRecord(_) | Self::InLibrary(_) => (Kind::Usage, None),
            Self::BadRecord(_) | Self::Folder(_) => (Kind::Failed, None),
            Self::Plan(error) => error.classify(),
            Self::Run(error) => error.classify(),
            Self::Library(error) => error.classify(),
        }
    }
}

impl Classify for RegistrationError {
    fn classify(&self) -> Class {
        match self {
            Self::Closed | Self::NotFound => (Kind::Refused, None),
            Self::Refused { status, code, .. } => (Kind::of_status(*status), code.clone()),
            Self::Unanswered(_) => (Kind::Unreachable, None),
            Self::Signing(_) => (Kind::Failed, None),
        }
    }
}

impl Classify for TimeBatchError {
    fn classify(&self) -> Class {
        match self {
            Self::Selector(error) => error.classify(),
            Self::Lifecycle(error) => error.classify(),
            Self::UnknownAlbum(_) | Self::NoBatch => (Kind::Usage, None),
        }
    }
}

impl Classify for ShowError {
    fn classify(&self) -> Class {
        match self {
            Self::InvalidSelector(_) => (Kind::Usage, None),
            Self::UnknownAsset(_) | Self::Ambiguous { .. } | Self::NewerVersion(_) => {
                (Kind::Failed, None)
            }
        }
    }
}

impl Classify for EditError {
    fn classify(&self) -> Class {
        match self {
            Self::Selector(error) => error.classify(),
            Self::Lifecycle(error) => error.classify(),
        }
    }
}

impl Classify for CullError {
    fn classify(&self) -> Class {
        let kind = match self {
            Self::NoSuchRun(_)
            | Self::UnknownAlbum(_)
            | Self::EmptySearch
            | Self::Misread(_)
            | Self::ClearsNothing
            | Self::OverCap { .. } => Kind::Usage,
            Self::UnknownAsset(_)
            | Self::ImportRun { .. }
            | Self::Lifecycle(_)
            | Self::Cut { .. } => Kind::Failed,
        };
        (kind, None)
    }
}

impl Classify for RepairError {
    fn classify(&self) -> Class {
        (Kind::Failed, None)
    }
}

impl Classify for SyncStoreError {
    fn classify(&self) -> Class {
        (Kind::Failed, None)
    }
}

impl Classify for DatasetError {
    fn classify(&self) -> Class {
        match self {
            Self::Offline => (Kind::Unreachable, None),
            Self::Unavailable { last, .. } => last.classify(),
            Self::Metered { .. } | Self::Busy | Self::Storage(_) | Self::Place(_) => {
                (Kind::Failed, None)
            }
        }
    }
}

impl Classify for LifecycleError {
    /// The library's error is matched with a fallback, unlike the SDK's: most of its variants are
    /// refusals of one local command, and only a broken proof has a class of its own.
    fn classify(&self) -> Class {
        let kind = match self {
            Self::SelfVerify(_)
            | Self::MetadataUnbound(_)
            | Self::RestoredChain { .. }
            | Self::RestoredMetadata(_)
            | Self::CiphertextMismatch(_)
            | Self::OriginalMismatch(_)
            | Self::DirectoryRolledBack { .. }
            | Self::UntrustedDirectory(_)
            | Self::UntrustedEscrow(_)
            | Self::SafetyNumberDiffers
            | Self::Backup(
                BackupError::Auth(_)
                | BackupError::Corrupt(_)
                | BackupError::Changed(_)
                | BackupError::UnknownExporter(_)
                | BackupError::AmkIncomplete(_),
            ) => Kind::Integrity,
            _ => Kind::Failed,
        };
        (kind, None)
    }
}

#[cfg(test)]
mod tests;
