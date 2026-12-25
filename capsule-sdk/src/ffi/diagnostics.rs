//! The developer page's data across the FFI boundary: the lines to show and the report to share.

use crate::diagnostics::{DiagnosticsRow, DiagnosticsSnapshot};

/// One line of the developer page. English on every platform: the page is for a developer.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiDiagnosticsRow {
    /// The group it stands under. Rows of one section follow each other.
    pub section: String,
    /// What is measured.
    pub name: String,
    /// The value, with its unit.
    pub value: String,
}

/// What a session is doing now, from
/// [`FfiSession::diagnostics_snapshot`](crate::ffi::FfiSession::diagnostics_snapshot).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiDiagnosticsSnapshot {
    /// The lines, in order.
    pub rows: Vec<FfiDiagnosticsRow>,
    /// The same as plain text, for the share sheet when the user asks for it. It names the
    /// servers this session talks to, and no asset.
    pub text: String,
}

impl From<DiagnosticsRow> for FfiDiagnosticsRow {
    fn from(row: DiagnosticsRow) -> Self {
        Self {
            section: row.section,
            name: row.name,
            value: row.value,
        }
    }
}

impl From<DiagnosticsSnapshot> for FfiDiagnosticsSnapshot {
    fn from(snapshot: DiagnosticsSnapshot) -> Self {
        Self {
            text: snapshot.to_text(),
            rows: snapshot.rows().into_iter().map(Into::into).collect(),
        }
    }
}
