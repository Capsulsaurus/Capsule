//! Why a verb failed: a reason a machine reads, a sentence a person reads, and an exit code per
//! reason (rule C1).

use std::fmt;

/// Everything that can stop a verb. The order is the order `context` prints them in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// Flags that do not parse, or that contradict each other.
    Usage,
    /// Started by root.
    RunsAsRoot,
    /// `CAPSULE_SANDBOX_DIR` is unset or unusable.
    StateDir,
    /// No KVM, or a vsock that a guest could reach the host over.
    HostUnfit,
    /// Less than the floor is free under the state directory.
    NoSpace,
    /// The guests asked for need more than the ceiling.
    OverCeiling,
    /// No guests are up, or the wrong ones.
    NotUp,
    /// Guests are up and the verb needs them down.
    StillUp,
    /// No guest, snapshot, build or file of that name.
    Unknown,
    /// The guest does not answer.
    Unreachable,
    /// A deadline passed.
    Deadline,
    /// A file is over the size limit.
    TooLarge,
    /// A fault could not be put in place.
    FaultFailed,
    /// The oracle found a violation.
    Violation,
    /// The oracle could not check something, which is a failure and never a pass.
    Unchecked,
    /// A scenario needs something the build under test does not have.
    NotRun,
    /// The disks are ready to be judged, which mise then has done. Never a verb's last word.
    Judging,
    /// Anything else: a bug in the tool, or a disk that failed.
    Internal,
}

impl Reason {
    /// Every reason, for `context` and for the test that no two share a code.
    pub const ALL: [Self; 18] = [
        Self::Usage,
        Self::RunsAsRoot,
        Self::StateDir,
        Self::HostUnfit,
        Self::NoSpace,
        Self::OverCeiling,
        Self::NotUp,
        Self::StillUp,
        Self::Unknown,
        Self::Unreachable,
        Self::Deadline,
        Self::TooLarge,
        Self::FaultFailed,
        Self::Violation,
        Self::Unchecked,
        Self::NotRun,
        Self::Judging,
        Self::Internal,
    ];

    /// The exit code. `mise-tasks/sandbox` uses 20 to 22 for its own failures.
    pub fn code(self) -> u8 {
        match self {
            Self::Usage => 2,
            Self::RunsAsRoot => 10,
            Self::StateDir => 11,
            Self::HostUnfit => 12,
            Self::NoSpace => 13,
            Self::OverCeiling => 14,
            Self::NotUp => 23,
            Self::StillUp => 24,
            Self::Unknown => 30,
            Self::Unreachable => 31,
            Self::Deadline => 32,
            Self::TooLarge => 33,
            Self::FaultFailed => 40,
            Self::Violation => 50,
            Self::Unchecked => 51,
            Self::NotRun => 52,
            Self::Judging => 53,
            Self::Internal => 70,
        }
    }

    /// The name in the JSON document.
    pub fn name(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::RunsAsRoot => "runs_as_root",
            Self::StateDir => "state_dir",
            Self::HostUnfit => "host_unfit",
            Self::NoSpace => "no_space",
            Self::OverCeiling => "over_ceiling",
            Self::NotUp => "not_up",
            Self::StillUp => "still_up",
            Self::Unknown => "unknown",
            Self::Unreachable => "unreachable",
            Self::Deadline => "deadline",
            Self::TooLarge => "too_large",
            Self::FaultFailed => "fault_failed",
            Self::Violation => "violation",
            Self::Unchecked => "unchecked",
            Self::NotRun => "not_run",
            Self::Judging => "judging",
            Self::Internal => "internal",
        }
    }
}

/// A failed verb.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{}: {message}", reason.name())]
pub struct Failure {
    /// Which failure it is.
    pub reason: Reason,
    /// What happened, for a person. Never holds a guest's words outside `detail`.
    pub message: String,
    /// What was found, for a verb whose failure is a result: an oracle's findings.
    pub detail: Option<serde_json::Value>,
}

/// What every verb returns.
pub type Result<T> = std::result::Result<T, Failure>;

impl Failure {
    /// A failure with no detail.
    pub fn new(reason: Reason, message: impl fmt::Display) -> Self {
        Self {
            reason,
            message: message.to_string(),
            detail: None,
        }
    }

    /// The same failure with the document's `detail`.
    #[must_use]
    pub fn with(mut self, detail: serde_json::Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// Turns any error into an internal failure that says what was being done.
pub trait Context<T> {
    /// Names what was being done.
    fn doing(self, what: impl fmt::Display) -> Result<T>;
}

impl<T, E: fmt::Display> Context<T> for std::result::Result<T, E> {
    fn doing(self, what: impl fmt::Display) -> Result<T> {
        self.map_err(|error| Failure::new(Reason::Internal, format!("{what}: {error}")))
    }
}

#[cfg(test)]
mod tests;
