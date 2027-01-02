//! What each command's report leaves undone: the table [`crate::output`] decides exit statuses by.
//!
//! A report that a module keeps to itself says so beside its own definition instead.

use crate::failure::{Failure, Kind};
use crate::import_report::LeftUndone as _;
use crate::output::{Report, complete};
use crate::{
    cache, camera_import, export, import_report, import_stream, integrity, left_behind, peer,
    reannounce, remote, repair, restore, status, verify,
};

complete!(
    capsule_library::file_metadata::FileMetadata,
    capsule_sdk::diagnostics::DiagnosticsSnapshot,
    cache::PlanReport,
    cache::SweepReport,
    crate::ActivityReport,
    crate::ListReport<'_>,
    crate::LoginReport,
    crate::LogoutReport,
    crate::OidcLoginReport,
    crate::PulledMetadataReport,
    crate::ReauthReport,
    crate::RecoverReport<'_>,
    crate::RegisterReport,
    crate::RevokeReport,
    crate::ServerInfoReport,
    crate::SubscriptionsReport,
    crate::UnsubscribeReport,
    crate::camera_discovery::DiscoveryReport,
    crate::docs::DocsReport,
    crate::drop_links::IssuedDropLink,
    crate::edit::EditReport,
    crate::federation::PulledAssets,
    crate::federation::Subscribed,
    crate::metadata_time::TimeBatchReport,
    crate::network::PolicyReport,
    crate::places::FetchReport,
    crate::places::NamesReport,
    crate::server_keys::ServerKeysReport,
    crate::share::IssuedShare,
    crate::share::OpenedShare,
    crate::show::ShowReport,
    crate::status::AuthStatus,
    crate::syncstore::Forgotten,
    crate::tui::library::catalogue::Listing,
    peer::Discarded,
    peer::ForgottenDelete,
    peer::discover::DiscoverReport,
    remote::contacts::Contact,
    remote::devices::DeviceRemoved,
    remote::new_keys::KeysReplaced,
    remote::recovery_kit::CheckReport,
    remote::recovery_kit::KitWritten,
    remote::recovery_kit::Restored,
    remote::RecoveryReport,
);

/// `count` parts failed, said by `sentence`.
fn failed_parts(count: usize, sentence: impl FnOnce(usize) -> String) -> Option<Failure> {
    (count > 0).then(|| Failure::partial(sentence(count)))
}

impl Report for import_report::ImportReport {
    fn shortfall(&self) -> Option<Failure> {
        self.left_undone().map(Failure::partial)
    }
}

impl Report for import_report::dry_run::DryRunReport {
    fn shortfall(&self) -> Option<Failure> {
        failed_parts(self.errors, |errors| {
            format!("{errors} file(s) could not be read, and would not be imported.")
        })
    }
}

impl Report for remote::MoveReleaseSummary {
    fn shortfall(&self) -> Option<Failure> {
        failed_parts(self.kept, remote::kept_sources_line)
    }
}

impl Report for import_stream::StreamImportReport {
    fn shortfall(&self) -> Option<Failure> {
        self.failed_run_reason().map(Failure::partial)
    }
}

impl Report for camera_import::CameraImportReport {
    fn shortfall(&self) -> Option<Failure> {
        let objects = self.receive.failures.len();
        let storages = self.receive.storage_failures.len();
        if objects + storages == 0 {
            return self.import.shortfall();
        }
        let mut sentence = format!(
            "{objects} object(s) and {storages} storage(s) stayed on the camera; run the import \
             again to retry them."
        );
        if let Some(import) = self.import.shortfall() {
            sentence = format!("{sentence} {}", import.message);
        }
        Some(Failure::partial(sentence))
    }
}

impl Report for export::Ran<'_> {
    fn shortfall(&self) -> Option<Failure> {
        export::failed_run_reason(self.report, self.library)
            .map(|reason| Failure::partial(format!("Export: {reason}")))
    }
}

impl Report for export::DryRun<'_> {
    fn shortfall(&self) -> Option<Failure> {
        let refused = self.refused.len();
        (refused > 0).then(|| {
            Failure::new(
                Kind::Findings,
                format!("{refused} photos would not be in the export."),
            )
        })
    }
}

impl Report for repair::RepairSummary {
    fn shortfall(&self) -> Option<Failure> {
        let unread = self.detection.unreadable.len();
        let refused = self.refused.len();
        failed_parts(unread + refused, |_| {
            format!(
                "{unread} original(s) could not be read, so their times were not checked, and \
                 {refused} photo(s) could not be changed, so they are as they were."
            )
        })
    }
}

impl Report for repair::video::VideoSummary {
    fn shortfall(&self) -> Option<Failure> {
        let unread = self.detection.unreadable.len();
        let refused = self.refused.len();
        failed_parts(unread + refused, |_| {
            format!(
                "{unread} video(s) could not be read, and {refused} could not be changed, so they \
                 are as they were."
            )
        })
    }
}

impl Report for status::StatusInfo {
    fn shortfall(&self) -> Option<Failure> {
        let raised = &self.alerts.raised;
        let names: Vec<_> = raised.iter().map(|alert| alert.class.as_str()).collect();
        (!names.is_empty()).then(|| {
            Failure::new(
                Kind::Attention,
                format!("Something needs your attention: {}.", names.join(", ")),
            )
        })
    }
}

impl Report for remote::PushSummary {
    fn shortfall(&self) -> Option<Failure> {
        remote::failed_run_reason(self)
            .map(|reason| Failure::partial(format!("Push failed: {reason}")))
    }
}

impl Report for restore::RestoreSummary {
    fn shortfall(&self) -> Option<Failure> {
        restore::failed_run_reason(self)
            .map(|reason| Failure::partial(format!("restore failed: {reason}")))
    }
}

impl Report for cache::FetchReport {
    fn shortfall(&self) -> Option<Failure> {
        self.failed_run_reason()
            .map(|reason| Failure::partial(format!("cache fetch failed: {reason}")))
    }
}

impl Report for integrity::CheckReport {
    fn shortfall(&self) -> Option<Failure> {
        integrity::failed_run_reason(self)
            .map(|reason| Failure::new(Kind::Integrity, format!("library check: {reason}")))
    }
}

impl Report for verify::VerifySummary {
    fn shortfall(&self) -> Option<Failure> {
        // Without a loss among them, all that is wrong is that some got no answer.
        let kind = if self.not_durable_assets == 0 {
            Kind::Partial
        } else {
            Kind::Integrity
        };
        verify::failed_run_reason(self)
            .map(|reason| Failure::new(kind, format!("verify failed: {reason}")))
    }
}

impl Report for remote::TrashSummary {
    fn shortfall(&self) -> Option<Failure> {
        failed_parts(self.failed, |failed| {
            format!(
                "trash failed: {failed} of {} assets were not applied",
                self.outcomes.len()
            )
        })
        .or_else(|| left_behind::sentence(&self.left_behind).map(Failure::partial))
    }
}

impl Report for reannounce::ReannounceSummary {
    fn shortfall(&self) -> Option<Failure> {
        failed_parts(self.refused + self.missing_blobs, |left| {
            format!(
                "Re-announce: the server did not take back {left} of {} asset(s). `capsule push` \
                 uploads the {} whose files it lacks.",
                self.reannounced, self.missing_blobs
            )
        })
    }
}

/// What was held back for another run is told by `held`, `unverified` and what waits in `library`,
/// and `capsule status` raises what needs a person.
impl Report for crate::SyncReport {
    fn shortfall(&self) -> Option<Failure> {
        let library = self.sync.library.as_deref();
        library
            .and_then(crate::syncapply::LibrarySync::failed_run_reason)
            .map(Failure::partial)
            .or_else(|| self.reannounce.as_ref().and_then(Report::shortfall))
    }
}

impl Report for peer::DelegateSummary {
    fn shortfall(&self) -> Option<Failure> {
        failed_parts(self.failed.len(), |failed| {
            format!("Hand-off failed for {failed} asset(s)")
        })
    }
}

impl Report for peer::AcceptSummary {
    fn shortfall(&self) -> Option<Failure> {
        self.has_failures()
            .then(|| Failure::partial("Accept finished with refused or failed hand-offs"))
    }
}

impl Report for peer::StatusSummary {
    fn shortfall(&self) -> Option<Failure> {
        if !self.refused_acks.is_empty() {
            return Some(Failure::partial("Some acknowledgements were refused"));
        }
        let undelivered = self
            .deletes
            .iter()
            .filter(|delete| matches!(delete.outcome, "failed" | "refused"))
            .count();
        failed_parts(undelivered, |count| {
            format!("{count} delete(s) of handed-off assets were not applied by the server")
        })
    }
}

impl Report for peer::sync::OfferSummary {
    fn shortfall(&self) -> Option<Failure> {
        failed_parts(self.failed.len(), |failed| {
            format!("Offer finished with {failed} failure(s)")
        })
    }
}

impl Report for peer::sync::PullSummary {
    fn shortfall(&self) -> Option<Failure> {
        self.has_failures().then(|| {
            Failure::partial(format!(
                "Pull finished with {} failure(s)",
                self.failed.len() + self.incomplete.len()
            ))
        })
    }
}

#[cfg(test)]
mod tests;
