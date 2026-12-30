//! The plaintext export (SSoT: design/export): the user's photos in ordinary files and archives any
//! tool reads.
//!
//! [`Workspace::plan_export`](crate::lifecycle::Workspace::plan_export) decides everything from the
//! library and the options, and writes nothing. [`Workspace::export`] executes a plan as a job kept
//! in the library, so a run that is cut off goes on where it stopped. What leaves is stripped by
//! `capsule_core::sidecar::export` first.
//!
//! [`Workspace::export`]: crate::lifecycle::Workspace::export

mod archive;
pub(crate) mod document;
pub mod edit;
mod job;
pub(crate) mod names;
mod options;
pub(crate) mod place;
mod plan;
mod run;

pub use self::job::JobSummary;
pub use self::options::{
    Container, ExportOptions, Fields, Folders, Kind, LocationDetail, NameScheme, Quality,
    Selection, Sidecars, Size, Stacks, Version,
};
pub use self::plan::{
    Entry, Part, Plan, PlanError, Refusal, RefusalReason, RenameReason, Renamed, Role,
};
pub use self::run::{
    Event, ExportReport, Failure, NoOriginal, Original, Originals, OriginalsHere, RunError,
};

#[cfg(test)]
mod tests;
