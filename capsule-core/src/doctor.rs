//! The one table of what can be wrong, and the report `capsule doctor` and
//! `capsule-server doctor` make from it (SSoT: [Failure Matrix]).
//!
//! A [`Code`] has one [`Class`] and one command wherever it is found. Each crate that finds faults
//! maps its own enum to a [`Code`] with a `match` that has no fallback, so a new fault does not
//! compile until it has a row here, and a test holds this table equal to the page's.
//!
//! The report names assets, owners and content addresses. It never carries a key, a token, a
//! caption, a file name or a plaintext hash, so what goes into [`Found`] is composed by its
//! caller and is never an error's own text.
//!
//! [Failure Matrix]: https://docs/design/server/storage/failure-matrix/

use std::collections::BTreeMap;
use std::fmt;

use serde::{Serialize, Serializer};

/// How many findings of one code a report lists. All of them are counted.
pub const LISTED_PER_CODE: usize = 1_000;

/// Who has to act on a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Class {
    /// It is repaired unattended.
    SelfHeals,
    /// The account holder, on a device.
    UserAction,
    /// The operator, on the server.
    AdminAction,
    /// It heals when a holder of the bytes gives them back, and is lost when there is none.
    AtRisk,
    /// No copy is known.
    Unrecoverable,
}

impl Class {
    /// The code the page's tables use.
    #[must_use]
    pub const fn letter(self) -> &'static str {
        match self {
            Self::SelfHeals => "S",
            Self::UserAction => "U",
            Self::AdminAction => "A",
            Self::AtRisk => "S→X",
            Self::Unrecoverable => "X",
        }
    }

    /// Whether somebody has to do something about it.
    #[must_use]
    pub const fn needs_somebody(self) -> bool {
        !matches!(self, Self::SelfHeals)
    }
}

/// Declares [`Code`] and its table, one row for each.
macro_rules! table {
    ($($(#[$doc:meta])* $variant:ident = $name:literal, $class:ident, $command:expr;)*) => {
        /// Everything that a check, a scrub or a transfer can find wrong.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum Code {
            $($(#[$doc])* $variant,)*
        }

        impl Code {
            /// Every code, in the order of the page.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            /// The stable name.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name,)* }
            }

            /// Who has to act on it.
            #[must_use]
            pub const fn class(self) -> Class {
                match self { $(Self::$variant => Class::$class,)* }
            }

            /// What resolves it: a command, or what to do where no command does. `None` where
            /// nobody has to do anything.
            #[must_use]
            pub const fn command(self) -> Option<&'static str> {
                match self { $(Self::$variant => $command,)* }
            }
        }
    };
}

const PUSH_OR_RESTORE: &str = "capsule push, else restore the blob";
const REBUILD: &str = "capsule-server rebuild --apply";
const REPAIR: &str = "capsule library check --repair";
const UPDATE: &str = "Update Capsule";

table! {
    // The server's scrub.
    /// A row names a blob the store does not hold.
    DanglingReference = "dangling_reference", AdminAction, Some(PUSH_OR_RESTORE);
    /// A blob nothing names.
    Orphan = "orphan", SelfHeals, Some("capsule-server gc --apply");
    /// A blob's bytes are not its address's.
    ByteMismatch = "byte_mismatch", AdminAction, Some(PUSH_OR_RESTORE);
    /// The device does not read a blob.
    BlobUnreadable = "blob_unreadable", AdminAction, Some("Check the disk; capsule push, else restore the blob");
    /// A blob was lost, and no client has uploaded it again.
    BlobLost = "blob_lost", AtRisk, Some(PUSH_OR_RESTORE);
    /// A chain head names no held provenance blob.
    ChainHeadUnresolvable = "chain_head_unresolvable", AdminAction, Some("Restore the blob; capsule sync reannounce");
    /// A provenance blob does not decode.
    ManifestUnreadable = "manifest_unreadable", AdminAction, Some("Upgrade the server, else restore the blob");
    /// A chain does not walk back to a `create`.
    ChainBroken = "chain_broken", AdminAction, Some("Investigate, then restore the blob");
    /// The index and the signed manifest disagree.
    MirroredFactMismatch = "mirrored_fact_mismatch", AdminAction, Some("Investigate; restore the database");
    /// An owner ledger does not verify.
    LedgerBroken = "ledger_broken", AdminAction, Some("capsule-server rebuild, then restore the ledger from backup");
    /// A ledger entry has no row.
    LedgerEntryUnindexed = "ledger_entry_unindexed", AdminAction, Some(REBUILD);
    /// A receipt only the database holds.
    ReceiptUnledgered = "receipt_unledgered", SelfHeals, None;
    /// A receipt that is in neither place.
    ReceiptLost = "receipt_lost", AdminAction, Some("Restore the ledger from backup");
    /// An owner's receipts do not chain.
    ReceiptChainBroken = "receipt_chain_broken", AdminAction, Some("Investigate; restore the ledger from backup");
    /// A stored quota total is not what its rows derive.
    PulledQuotaDrift = "pulled_quota_drift", AdminAction, Some(REBUILD);
    /// A staged upload without a session.
    StaleStage = "stale_stage", SelfHeals, None;
    /// Something in the store that is not a blob.
    Debris = "debris", AdminAction, Some("capsule-server scrub names it; inspect it by hand");
    /// A blob held for an operator.
    Quarantined = "quarantined", AdminAction, Some("capsule-server quarantine");

    // The rest of the server.
    /// The disk did not make a write durable.
    FsyncFailed = "fsync_failed", AdminAction, Some("Replace the disk; restart, then capsule-server rebuild");
    /// Less space is free than the reserve.
    StorageFull = "storage_full", AdminAction, Some("Add space; capsule-server gc --apply");
    /// A ledger ends before the entry its anchor names.
    LedgerBehindAnchor = "ledger_behind_anchor", AdminAction, Some(REBUILD);
    /// A ledger holds another entry than the one its anchor names.
    LedgerAnchorMismatch = "ledger_anchor_mismatch", AdminAction, Some("capsule-server rebuild --apply --accept-rewrites");
    /// An append was interrupted.
    LedgerTornTail = "ledger_torn_tail", SelfHeals, None;
    /// A ledger that cannot be verified here keeps blobs from being collected.
    GcWithheld = "gc_withheld", AdminAction, Some("Set ATTESTATION_KEY_SEED on this host");
    /// The collector could not read what keeps a blob.
    GcClaimsUnreadable = "gc_claims_unreadable", AdminAction, Some("Fix the database; capsule-server gc --apply");
    /// The database lacks a migration.
    SchemaBehind = "schema_behind", AdminAction, Some("capsule-server-migration up");
    /// An applied migration is not the one this binary knows.
    SchemaDrift = "schema_drift", AdminAction, Some("Restore the migration's source; ship the change as a new one");
    /// The clock is behind what the server recorded.
    ClockRegressed = "clock_regressed", AdminAction, Some("Fix the clock");
    /// The database does not answer.
    DatabaseUnreachable = "database_unreachable", AdminAction, Some("Restore PostgreSQL");
    /// A scheduled job has not succeeded in time.
    JobOverdue = "job_overdue", AdminAction, Some("Run the job; check its timer");
    /// No backup has finished in time.
    BackupStale = "backup_stale", AdminAction, Some("Run the backup");
    /// No restore of the backup has been tried in time.
    BackupUnverified = "backup_unverified", AdminAction, Some("Run the restore drill");

    // The library on a device.
    /// Files without a row in the index.
    BundleUnindexed = "bundle_unindexed", SelfHeals, None;
    /// The index and the files disagree.
    IndexInconsistent = "index_inconsistent", UserAction, Some("capsule library rebuild");
    /// An original without a record.
    OriginalWithoutRecord = "original_without_record", UserAction, Some(REPAIR);
    /// A sidecar is missing or does not decode.
    SidecarUnreadable = "sidecar_unreadable", UserAction, Some(REPAIR);
    /// A sidecar is not the one its chain seals.
    SidecarRefused = "sidecar_refused", UserAction, Some(REPAIR);
    /// A sidecar without a chain.
    ChainMissing = "chain_missing", UserAction, Some("Restore the library's files from a backup");
    /// A chain does not decode.
    ChainUnreadable = "chain_unreadable", UserAction, Some("Restore the library's files from a backup");
    /// A chain does not verify.
    ChainRefused = "chain_refused", UserAction, Some("Restore the library's files from a backup");
    /// The sealed metadata is missing, or is not what the chain commits to.
    MetadataLost = "metadata_lost", UserAction, Some("Restore the library's files from a backup");
    /// An original that belongs here is not here.
    OriginalMissing = "original_missing", AtRisk, Some(REPAIR);
    /// An original's bytes are not the signed ones.
    OriginalCorrupt = "original_corrupt", AtRisk, Some("capsule library check --content --repair");
    /// An original cannot be read, so nothing says whether it is sound.
    OriginalUnreadable = "original_unreadable", UserAction, Some("Check the disk and the file's permissions");
    /// A record of an asset cannot be read, so nothing says whether it is sound.
    RecordUnreadable = "record_unreadable", UserAction, Some("Check the disk and the file's permissions");
    /// Files of an asset are in another folder than the library looks in.
    FilesMisplaced = "files_misplaced", UserAction, Some("capsule library check says where; move them back");
    /// The same files of an asset are in several folders.
    FilesTwice = "files_twice", UserAction, Some("capsule library check says which history is longer");
    /// The index knows an asset, and none of its files is there.
    FilesMissing = "files_missing", UserAction, Some("Look for renamed files, else restore from a backup");
    /// A capture time disagrees with the original's.
    CaptureTimeFault = "capture_time_fault", UserAction, Some("capsule repair capture-time");
    /// A newer version wrote the index.
    CatalogNewer = "catalog_newer", UserAction, Some(UPDATE);

    // Transfer, keys, sync and backup.
    /// A transfer stopped making progress.
    TransferStalled = "transfer_stalled", SelfHeals, None;
    /// The server forgot an upload session.
    SessionLost = "session_lost", SelfHeals, None;
    /// The file changed while it was sent.
    SourceChanged = "source_changed", UserAction, Some("Import it again; capsule push");
    /// The bytes received are not the ones asked for.
    HashMismatch = "hash_mismatch", SelfHeals, None;
    /// The blob is gone from the server.
    BlobGone = "blob_gone", Unrecoverable, None;
    /// This account may no longer read the blob.
    AccessRevoked = "access_revoked", UserAction, Some("capsule sync; ask the album's owner");
    /// The original has not been uploaded yet.
    OriginalPending = "original_pending", SelfHeals, None;
    /// The server failed on the request.
    ServerFailed = "server_failed", AdminAction, Some("capsule-server doctor");
    /// The server refused a request this version makes.
    RequestRefused = "request_refused", UserAction, Some(UPDATE);
    /// The session is over.
    SignedOut = "signed_out", UserAction, Some("capsule auth login");
    /// The server sent more than a blob of its kind may hold.
    BlobTooLarge = "blob_too_large", AdminAction, Some("Contact the operator");
    /// A newer version made the blob.
    BlobUnsupported = "blob_unsupported", UserAction, Some(UPDATE);
    /// The key held is not the blob's.
    KeyWrong = "key_wrong", UserAction, Some("capsule sync");
    /// The blob is not what its manifest describes.
    SealedBadAtSource = "sealed_bad_at_source", UserAction, Some("Import it again on the device that made it");
    /// The key of the album has not arrived.
    KeyPending = "key_pending", SelfHeals, None;
    /// The key of the album has not arrived for a long time.
    KeyOverdue = "key_overdue", UserAction, Some("capsule push on a device that holds the album");
    /// The server no longer holds what it gave a receipt for.
    CustodyLost = "custody_lost", AtRisk, Some("capsule verify, then capsule push");
    /// The server does not hold every part of an asset.
    NotDurable = "not_durable", UserAction, Some("capsule push");
    /// The server refused the place the sync had come to.
    CursorStale = "cursor_stale", SelfHeals, Some("capsule sync reannounce");
    /// The server served a feed older than one it served before.
    CursorRewind = "cursor_rewind", AdminAction, Some("Contact the operator");
    /// An old record came back.
    StaleRevival = "stale_revival", UserAction, Some("Review it; capsule sync forget");
    /// A record of the feed was refused.
    SyncRefused = "sync_refused", UserAction, Some("Review it; capsule sync forget");
    /// A record of the feed is not verified yet.
    SyncUnverified = "sync_unverified", UserAction, Some("capsule sync --library");
    /// The server's record is behind the one this device has.
    SyncServerBehind = "sync_server_behind", UserAction, Some("capsule sync reannounce");
    /// Changes have waited too long for a sync.
    SyncStale = "sync_stale", UserAction, Some("capsule push, then capsule sync");
    /// A newer version made the record.
    AlbumVersionNewer = "album_version_newer", UserAction, Some(UPDATE);
    /// Little of the account's storage is left.
    QuotaLow = "quota_low", UserAction, Some("Free space or raise the limit");
    /// None of the account's storage is left.
    QuotaExceeded = "quota_exceeded", UserAction, Some("Free space or raise the limit");
    /// This device has no space left.
    DiskFull = "disk_full", UserAction, Some("Free space");
    /// This device's storage did not keep what was written.
    DeviceStorageFailed = "device_storage_failed", UserAction, Some("Replace the disk");
    /// Something is set aside for the user to look at.
    QuarantinePending = "quarantine_pending", UserAction, Some("capsule library quarantine");
    /// The recovery secret is to be checked.
    RecoveryCheckDue = "recovery_check_due", UserAction, Some("capsule auth recovery --check");
    /// A backup lacks the key of an album.
    BackupAmkMissing = "backup_amk_missing", UserAction, Some("Export again");
    /// A backup does not verify.
    BackupSignatureBroken = "backup_signature_broken", Unrecoverable, Some("Use another artifact");
    /// A restore met something that is already there.
    RestoreConflict = "restore_conflict", UserAction, Some("Review it");
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Code {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// One thing found wrong.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// What it is.
    pub code: Code,
    /// What it is about: an asset, an owner, a content address, a job.
    pub subject: String,
    /// What was seen.
    pub evidence: String,
}

impl Found {
    /// `code`, found on `subject` by `evidence`.
    pub fn new(code: Code, subject: impl ToString, evidence: impl Into<String>) -> Self {
        Self {
            code,
            subject: subject.to_string(),
            evidence: evidence.into(),
        }
    }
}

/// How far one check came.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// To its end.
    Completed,
    /// It stopped at its budget. What it found stands.
    CutShort,
    /// It could not run.
    CouldNotRun,
    /// There is nothing for it to look at here.
    NotApplicable,
}

/// One check of a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Its stable name.
    pub name: &'static str,
    /// How far it came.
    pub status: Status,
    /// Why it did not come to its end, in English.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// How many findings somebody has to act on.
    pub to_act_on: usize,
    /// How many heal by themselves.
    pub self_healing: usize,
}

/// One finding as a report lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Listed {
    code: Code,
    class: Class,
    check: &'static str,
    subject: String,
    evidence: String,
    command: Option<&'static str>,
}

/// What a report says as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Every check ran to its end, and nothing needs anybody.
    Clean,
    /// Somebody has to act on something.
    Findings,
    /// Nothing was found, but a check did not come to its end, so nothing says that it is clean.
    Unchecked,
}

impl Verdict {
    /// The exit status of either doctor. `2` is a refused invocation, which makes no report.
    #[must_use]
    pub const fn exit_status(self) -> u8 {
        match self {
            Self::Clean => 0,
            Self::Findings => 1,
            Self::Unchecked => 3,
        }
    }
}

/// What a doctor's checks found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    checks: Vec<Check>,
    counts: BTreeMap<Code, usize>,
    findings: Vec<Listed>,
}

impl Report {
    /// A check that ran to its end.
    pub fn completed(&mut self, name: &'static str, found: impl IntoIterator<Item = Found>) {
        self.add(name, Status::Completed, None, found);
    }

    /// A check that stopped before its end, for `reason`.
    pub fn cut_short(
        &mut self,
        name: &'static str,
        reason: impl Into<String>,
        found: impl IntoIterator<Item = Found>,
    ) {
        self.add(name, Status::CutShort, Some(reason.into()), found);
    }

    /// A check that could not run, for `reason`. `found` is what stopped it, where that is a
    /// finding.
    pub fn could_not_run(
        &mut self,
        name: &'static str,
        reason: impl Into<String>,
        found: impl IntoIterator<Item = Found>,
    ) {
        self.add(name, Status::CouldNotRun, Some(reason.into()), found);
    }

    /// A check with nothing to look at, for `reason`.
    pub fn not_applicable(&mut self, name: &'static str, reason: impl Into<String>) {
        self.add(name, Status::NotApplicable, Some(reason.into()), []);
    }

    fn add(
        &mut self,
        name: &'static str,
        status: Status,
        reason: Option<String>,
        found: impl IntoIterator<Item = Found>,
    ) {
        let mut check = Check {
            name,
            status,
            reason,
            to_act_on: 0,
            self_healing: 0,
        };
        for Found {
            code,
            subject,
            evidence,
        } in found
        {
            let class = code.class();
            if class.needs_somebody() {
                check.to_act_on += 1;
            } else {
                check.self_healing += 1;
            }
            let count = self.counts.entry(code).or_default();
            *count += 1;
            if *count <= LISTED_PER_CODE {
                self.findings.push(Listed {
                    code,
                    class,
                    check: name,
                    subject,
                    evidence,
                    command: code.command(),
                });
            }
        }
        tracing::info!(
            check = name,
            ?status,
            reason = check.reason,
            to_act_on = check.to_act_on,
            self_healing = check.self_healing,
            "doctor: a check ended"
        );
        self.checks.push(check);
    }

    /// Whether every check that has something to look at came to its end.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.checks
            .iter()
            .all(|check| matches!(check.status, Status::Completed | Status::NotApplicable))
    }

    /// How many of `code` were found, listed or not.
    #[must_use]
    pub fn count(&self, code: Code) -> usize {
        self.counts.get(&code).copied().unwrap_or_default()
    }

    /// The report as a whole. A finding outranks a check that did not come to its end.
    #[must_use]
    pub fn verdict(&self) -> Verdict {
        if self.checks.iter().any(|check| check.to_act_on > 0) {
            Verdict::Findings
        } else if self.is_complete() {
            Verdict::Clean
        } else {
            Verdict::Unchecked
        }
    }

    /// The report in one sentence.
    #[must_use]
    pub fn summary(&self) -> String {
        match self.verdict() {
            Verdict::Clean => "Nothing needs your attention.".to_owned(),
            Verdict::Findings => {
                let count: usize = self.checks.iter().map(|check| check.to_act_on).sum();
                format!("{count} finding(s) need somebody to act.")
            }
            Verdict::Unchecked => {
                "Nothing was found, but not every check came to its end.".to_owned()
            }
        }
    }
}

impl Serialize for Report {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Count {
            code: Code,
            class: Class,
            count: usize,
        }
        #[derive(Serialize)]
        struct Document<'a> {
            complete: bool,
            checks: &'a [Check],
            counts: Vec<Count>,
            findings: &'a [Listed],
        }
        Document {
            complete: self.is_complete(),
            checks: &self.checks,
            counts: self
                .counts
                .iter()
                .map(|(&code, &count)| Count {
                    code,
                    class: code.class(),
                    count,
                })
                .collect(),
            findings: &self.findings,
        }
        .serialize(serializer)
    }
}

/// The report for a person: each check, then each code with its command and what it is about.
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for check in &self.checks {
            let status = match check.status {
                Status::Completed if check.to_act_on > 0 => "found something",
                Status::Completed => "ok",
                Status::CutShort => "cut short",
                Status::CouldNotRun => "could not run",
                Status::NotApplicable => "not applicable",
            };
            write!(f, "{:<14} {status}", check.name)?;
            match &check.reason {
                Some(reason) => writeln!(f, ": {reason}")?,
                None => writeln!(f)?,
            }
        }
        for (&code, &count) in &self.counts {
            writeln!(f, "\n{code} ({count}, {})", code.class().letter())?;
            if let Some(command) = code.command() {
                writeln!(f, "  To do: {command}")?;
            }
            for found in self.findings.iter().filter(|found| found.code == code) {
                writeln!(f, "  {}: {}", found.subject, found.evidence)?;
            }
            if count > LISTED_PER_CODE {
                writeln!(f, "  and {} more", count - LISTED_PER_CODE)?;
            }
        }
        writeln!(f, "\n{}", self.summary())
    }
}

#[cfg(test)]
mod tests;
