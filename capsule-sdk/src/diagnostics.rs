//! What this process is doing, for a developer page (SSoT: [Clients — Developer Live Metrics]).
//!
//! [`snapshot`] reads what the SDK already holds: the path a platform reported, the plan made for
//! it, the window each server advertised, and the tallies of the transfers. It asks nobody
//! anything and sends nothing. [`DiagnosticsSnapshot::rows`] is the one rendering of it, so a
//! page, a text report and the FFI show the same lines, in English on every platform: the page is
//! for a developer.
//!
//! [Clients — Developer Live Metrics]: https://docs/design/clients/#developer-live-metrics

use std::fmt::Write as _;

use capsule_library::import::UploadTier;
use serde::Serialize;

use crate::events::{RetryReason, TransferEvent};
use crate::net::ConnectionClass;
use crate::net::admission::Admission;
use crate::net::negotiation::{self, UpgradeReason};
use crate::net::path::{
    Execution, Hold, PathCost, PathInterface, PowerState, Reachability, ThermalState, TierAdmission,
};

/// What the transfers of one [`TransferEvents`](crate::events::TransferEvents) handle came to
/// since it was made. Counts and bytes only: nothing names an asset.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct TransferTally {
    /// Chunks sent, repeats included.
    pub chunks_sent: u64,
    /// Bytes of ciphertext sent, repeats included.
    pub bytes_sent: u64,
    /// Chunks sent again, by reason.
    pub chunk_retries: ChunkRetries,
    /// Blobs the server has every byte of.
    pub uploads_completed: u64,
    /// Blobs the server already held, for which nothing was sent.
    pub uploads_merged: u64,
    /// Bytes of ciphertext received.
    pub bytes_received: u64,
    /// Ranged requests that brought nothing.
    pub fetch_retries: u64,
    /// Blobs fetched whole that hashed to their address.
    pub fetches_verified: u64,
    /// Blobs discarded because they did not.
    pub integrity_rejections: u64,
}

/// Why chunks were sent again.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ChunkRetries {
    /// The connection was reset or the request was lost.
    pub transport: u64,
    /// The server named another offset.
    pub offset: u64,
    /// The session was gone.
    pub session: u64,
    /// The server asked for a wait.
    pub server_wait: u64,
    /// The chunk arrived damaged.
    pub checksum: u64,
}

impl TransferTally {
    /// Count `event`.
    pub fn add(&mut self, event: &TransferEvent) {
        match event {
            TransferEvent::ChunkSent { len, .. } => {
                self.chunks_sent += 1;
                self.bytes_sent += len;
            }
            TransferEvent::ChunkRetried { reason, .. } => {
                let retries = &mut self.chunk_retries;
                *match reason {
                    RetryReason::TransportReset { .. } => &mut retries.transport,
                    RetryReason::OffsetRealign { .. } => &mut retries.offset,
                    RetryReason::SessionLost => &mut retries.session,
                    RetryReason::ServerWait { .. } => &mut retries.server_wait,
                } += 1;
            }
            TransferEvent::ChecksumRejected { .. } => self.chunk_retries.checksum += 1,
            TransferEvent::Finalize { .. } => self.uploads_completed += 1,
            TransferEvent::Merged { .. } => self.uploads_merged += 1,
            TransferEvent::RangeReceived { len, .. } => self.bytes_received += len,
            TransferEvent::FetchRetried { .. } => self.fetch_retries += 1,
            TransferEvent::FetchVerified { .. } => self.fetches_verified += 1,
            TransferEvent::IntegrityRejected { .. } => self.integrity_rejections += 1,
            // A chunk's wait is counted by its retry.
            TransferEvent::ServerWaiting { .. }
            | TransferEvent::SessionCreated { .. }
            | TransferEvent::SessionResumed { .. }
            | TransferEvent::ChunkAcked { .. }
            | TransferEvent::Verify { .. }
            | TransferEvent::Receipt { .. }
            | TransferEvent::RangeRequested { .. } => {}
        }
    }
}

/// The path as the platform last reported it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PathReport {
    /// How many paths this process has seen, this one included.
    pub generation: u64,
    /// Whether there is a usable path.
    pub reachable: bool,
    /// `unmetered`, `metered` or `constrained`.
    pub cost: &'static str,
    /// `wired`, `wifi`, `cellular` or `other`.
    pub interface: &'static str,
    /// `external`, `battery` or `low_power`.
    pub power: &'static str,
    /// `nominal`, `fair`, `serious` or `critical`.
    pub thermal: &'static str,
    /// Milliseconds before the system ends the background task; `None` in the foreground.
    pub background_deadline_ms: Option<u64>,
}

/// What admission lets run on that path, and what it holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AdmissionReport {
    /// The effective connection class: `unmetered`, `metered`, `constrained`, `adverse` or
    /// `offline`.
    pub class: &'static str,
    /// Why some work waits: `offline`, `thermal_critical`, `cost`, `adverse`, `low_power`,
    /// `thermal_serious` or `deadline`; `None` when nothing does.
    pub hold: Option<&'static str>,
    /// The upload tiers that wait: `index`, `preview`, `original`.
    pub waiting: Vec<&'static str>,
    /// Batches and requests that did not leave this device, or were stopped, and wait.
    pub held: usize,
    /// Upload sessions open at once.
    pub sessions: u32,
    /// Ranges in flight in each.
    pub ranges: u32,
    /// How long one chunk request should take, in milliseconds.
    pub chunk_target_ms: u64,
    /// The bounded window of a fetch, in bytes; `None` for the open remainder.
    pub range_window: Option<u64>,
}

/// What one server advertised to this process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerReport {
    /// Its origin.
    pub origin: String,
    /// The oldest protocol date it takes.
    pub protocol_min: Option<String>,
    /// The newest one.
    pub protocol_max: Option<String>,
    /// The oldest client build it asks for.
    pub min_client_build: Option<String>,
    /// Why it takes no writes from this build: `protocol_below_window`, `protocol_above_window` or
    /// `build_below_floor`; `None` when it does.
    pub outside: Option<&'static str>,
}

/// What this process is doing now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiagnosticsSnapshot {
    /// This build of the SDK.
    pub client_build: &'static str,
    /// The protocol date it speaks.
    pub protocol_version: &'static str,
    /// The path.
    pub path: PathReport,
    /// What runs on it.
    pub admission: AdmissionReport,
    /// Every server that answered this process, by origin.
    pub servers: Vec<ServerReport>,
    /// What was transferred.
    pub transfers: TransferTally,
}

/// One line of the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticsRow {
    /// The group it stands under.
    pub section: String,
    /// What is measured.
    pub name: String,
    /// The value, with its unit.
    pub value: String,
}

/// Read the state of this process: the path `admission` stands on, the plan it makes for it under
/// the user's rules and what it holds, the `transfers` tallied, and the window each server
/// advertised.
#[must_use]
pub fn snapshot(admission: &Admission, transfers: TransferTally) -> DiagnosticsSnapshot {
    let path = admission.path().snapshot();
    let plan = admission.plan();
    let sample = &path.sample;
    let tiers = [
        (UploadTier::Index, "index"),
        (UploadTier::Preview, "preview"),
        (UploadTier::Original, "original"),
    ];
    DiagnosticsSnapshot {
        client_build: negotiation::CLIENT_BUILD,
        protocol_version: negotiation::PROTOCOL_VERSION,
        path: PathReport {
            generation: path.generation.0,
            reachable: sample.reachability == Reachability::Reachable,
            cost: match sample.cost {
                PathCost::Unmetered => "unmetered",
                PathCost::Metered => "metered",
                PathCost::Constrained => "constrained",
            },
            interface: match sample.interface {
                PathInterface::Wired => "wired",
                PathInterface::Wifi => "wifi",
                PathInterface::Cellular => "cellular",
                PathInterface::Other => "other",
            },
            power: match sample.power {
                PowerState::External => "external",
                PowerState::Battery => "battery",
                PowerState::LowPower => "low_power",
            },
            thermal: match sample.thermal {
                ThermalState::Nominal => "nominal",
                ThermalState::Fair => "fair",
                ThermalState::Serious => "serious",
                ThermalState::Critical => "critical",
            },
            background_deadline_ms: match sample.execution {
                Execution::Foreground => None,
                Execution::Background { deadline } => Some(crate::events::millis(deadline)),
            },
        },
        admission: AdmissionReport {
            class: match plan.class {
                ConnectionClass::Unmetered => "unmetered",
                ConnectionClass::Metered => "metered",
                ConnectionClass::Constrained => "constrained",
                ConnectionClass::Adverse => "adverse",
                ConnectionClass::Offline => "offline",
            },
            hold: plan.hold.map(|hold| match hold {
                Hold::Offline => "offline",
                Hold::ThermalCritical => "thermal_critical",
                Hold::Cost => "cost",
                Hold::Adverse => "adverse",
                Hold::LowPower => "low_power",
                Hold::ThermalSerious => "thermal_serious",
                Hold::Deadline => "deadline",
            }),
            waiting: tiers
                .into_iter()
                .filter(|(tier, _)| {
                    plan.admission != TierAdmission::All && !plan.permits_tier(*tier, false)
                })
                .map(|(_, name)| name)
                .collect(),
            held: admission.waiting().len(),
            sessions: plan.windows.sessions,
            ranges: plan.windows.ranges,
            chunk_target_ms: crate::events::millis(plan.chunk_target),
            range_window: plan.range_window,
        },
        servers: negotiation::observed()
            .into_iter()
            .map(|(origin, window)| ServerReport {
                outside: window
                    .verdict(negotiation::PROTOCOL_VERSION, negotiation::CLIENT_BUILD)
                    .map(|reason| match reason {
                        UpgradeReason::Refused => "refused",
                        UpgradeReason::ProtocolBelowWindow => "protocol_below_window",
                        UpgradeReason::ProtocolAboveWindow => "protocol_above_window",
                        UpgradeReason::BuildBelowFloor => "build_below_floor",
                    }),
                origin,
                protocol_min: window.protocol_min,
                protocol_max: window.protocol_max,
                min_client_build: window.min_client_build,
            })
            .collect(),
        transfers,
    }
}

impl DiagnosticsSnapshot {
    /// The snapshot as the lines a page shows, grouped by section in order.
    #[must_use]
    pub fn rows(&self) -> Vec<DiagnosticsRow> {
        let mut rows = Vec::new();
        let mut row = |section: &str, name: &str, value: String| {
            rows.push(DiagnosticsRow {
                section: section.to_owned(),
                name: name.to_owned(),
                value,
            });
        };
        row("Build", "Version", self.client_build.to_owned());
        row("Build", "Protocol", self.protocol_version.to_owned());

        let path = &self.path;
        let reachable = if path.reachable { "yes" } else { "no" };
        row("Path", "Usable", reachable.to_owned());
        row("Path", "Cost", path.cost.to_owned());
        row("Path", "Interface", path.interface.to_owned());
        row("Path", "Power", path.power.to_owned());
        row("Path", "Thermal state", path.thermal.to_owned());
        row("Path", "Paths seen", path.generation.to_string());
        if let Some(left) = path.background_deadline_ms {
            row("Path", "Background time left", format!("{left} ms"));
        }

        let admission = &self.admission;
        row("Admission", "Connection class", admission.class.to_owned());
        let waiting = match (admission.hold, admission.waiting.as_slice()) {
            (_, []) => "nothing".to_owned(),
            (hold, tiers) => format!("{} ({})", tiers.join(", "), hold.unwrap_or("held")),
        };
        row("Admission", "Waiting", waiting);
        row("Admission", "Work held back", admission.held.to_string());
        let windows = format!("{} x {}", admission.sessions, admission.ranges);
        row("Admission", "Sessions x ranges", windows);
        let target = format!("{} ms", admission.chunk_target_ms);
        row("Admission", "Chunk target", target);
        let window = admission
            .range_window
            .map_or_else(|| "open".to_owned(), |bytes| format!("{bytes} bytes"));
        row("Admission", "Fetch window", window);

        if self.servers.is_empty() {
            row("Servers", "None has answered yet", String::new());
        }
        for server in &self.servers {
            let bound = |bound: &Option<String>| bound.clone().unwrap_or_else(|| "?".to_owned());
            let mut value = format!(
                "protocol {} to {}, build {} or newer",
                bound(&server.protocol_min),
                bound(&server.protocol_max),
                bound(&server.min_client_build)
            );
            if let Some(reason) = server.outside {
                let _ = write!(value, "; takes no writes from this build ({reason})");
            }
            row("Servers", &server.origin, value);
        }

        let sent = &self.transfers;
        let retries = sent.chunk_retries;
        for (name, count) in [
            ("Chunks sent", sent.chunks_sent),
            ("Bytes sent", sent.bytes_sent),
            ("Uploads completed", sent.uploads_completed),
            ("Uploads already there", sent.uploads_merged),
            ("Retries: connection", retries.transport),
            ("Retries: offset", retries.offset),
            ("Retries: session", retries.session),
            ("Retries: server asked", retries.server_wait),
            ("Retries: damaged", retries.checksum),
            ("Bytes received", sent.bytes_received),
            ("Fetch retries", sent.fetch_retries),
            ("Fetches verified", sent.fetches_verified),
            ("Integrity rejections", sent.integrity_rejections),
        ] {
            row("Transfers", name, count.to_string());
        }
        rows
    }

    /// The rows as a plain-text report a person may choose to share.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut text = String::new();
        let mut section = String::new();
        for row in self.rows() {
            if row.section != section {
                let gap = if section.is_empty() { "" } else { "\n" };
                let _ = writeln!(text, "{gap}{}", row.section);
                section.clone_from(&row.section);
            }
            let line = format!("  {}: {}", row.name, row.value);
            let _ = writeln!(text, "{}", line.trim_end_matches([' ', ':']));
        }
        text
    }
}

#[cfg(test)]
mod tests;
