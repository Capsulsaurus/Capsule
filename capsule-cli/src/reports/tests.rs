use super::*;

/// The exit status a run that ends with `report` has.
fn status(report: &impl Report) -> u8 {
    crate::output::outcome(report)
        .err()
        .map_or(0, |error| Failure::of(&error).kind.exit_status())
}

fn failed_import() -> import_report::ImportReport {
    import_report::ImportReport {
        errors: 1,
        ..Default::default()
    }
}

/// Whatever an import or a transfer leaves out, it says so by the same status.
#[test]
fn a_run_that_left_something_out_is_partial() {
    assert_eq!(status(&import_report::ImportReport::default()), 0);
    assert_eq!(status(&failed_import()), 8);
    assert_eq!(status(&remote::PushSummary::default()), 0);
    let push = remote::PushSummary {
        failed_assets: 1,
        ..Default::default()
    };
    assert_eq!(status(&push), 8);
    let trash = remote::TrashSummary {
        action: remote::TrashAction::Delete,
        applied: 0,
        held: 0,
        local: 0,
        failed: 1,
        outcomes: Vec::new(),
        left_behind: Vec::new(),
    };
    assert_eq!(status(&trash), 8);
    let fetched = cache::FetchReport {
        failed: 1,
        ..Default::default()
    };
    assert_eq!(status(&fetched), 8);
}

/// An asset the server did not take back is one the re-announce left out, by itself and as the end
/// of a sync.
#[test]
fn a_reannounce_the_server_refused_in_part_is_partial() {
    let summary = |refused, missing_blobs| reannounce::ReannounceSummary {
        reannounced: 2,
        refused,
        missing_blobs,
        ..Default::default()
    };
    assert_eq!(status(&summary(0, 0)), 0);
    assert_eq!(status(&summary(1, 0)), 8);
    assert_eq!(status(&summary(0, 1)), 8);
    let mut sync = crate::SyncReport {
        sync: remote::SyncSummary::default(),
        reannounce: None,
    };
    assert_eq!(status(&sync), 0);
    sync.reannounce = Some(summary(1, 0));
    assert_eq!(status(&sync), 8);
}

/// An asset that waits for another device is no failure of the sync. One that failed is.
#[test]
fn a_sync_that_could_not_bring_an_asset_in_is_partial() {
    let left_out = || crate::syncapply::NotApplied {
        asset: "asset".to_owned(),
        reason: "fetch",
        code: None,
        detail: "503".to_owned(),
    };
    let sync = |library| crate::SyncReport {
        sync: remote::SyncSummary {
            library: Some(Box::new(library)),
            ..Default::default()
        },
        reannounce: None,
    };
    assert_eq!(
        status(&sync(crate::syncapply::LibrarySync {
            applied: 1,
            waiting: vec![left_out()],
            ..Default::default()
        })),
        0
    );
    assert_eq!(
        status(&sync(crate::syncapply::LibrarySync {
            failed: vec![left_out()],
            ..Default::default()
        })),
        8
    );
}

#[test]
fn a_repair_that_could_not_read_an_original_is_partial() {
    let mut summary = repair::RepairSummary::default();
    assert_eq!(status(&summary), 0);
    let unread = (uuid::Uuid::nil(), "permission denied".to_owned());
    summary.detection.unreadable.push(unread);
    assert_eq!(status(&summary), 8);
}

#[test]
fn a_time_repair_that_was_refused_a_photo_is_partial() {
    let mut summary = repair::RepairSummary::default();
    let refused = (uuid::Uuid::nil(), "its sealed metadata changed".to_owned());
    summary.refused.push(refused);
    assert_eq!(status(&summary), 8);
}

#[test]
fn a_video_repair_that_left_one_undone_is_partial() {
    let left = || (uuid::Uuid::nil(), "a reason".to_owned());
    let mut unread = repair::video::VideoSummary::default();
    assert_eq!(status(&unread), 0);
    unread.detection.unreadable.push(left());
    assert_eq!(status(&unread), 8);
    let mut refused = repair::video::VideoSummary::default();
    refused.refused.push(left());
    assert_eq!(status(&refused), 8);
}

/// A delete the server refused for good, or could not take yet, is one the run did not deliver. One
/// that waits for the asset itself is where it should be.
#[test]
fn a_delete_the_server_did_not_apply_makes_the_peer_status_partial() {
    for (outcome, expected) in [("held", 0), ("sent", 0), ("failed", 8), ("refused", 8)] {
        let mut summary = peer::StatusSummary {
            delegations: Vec::new(),
            refused_acks: Vec::new(),
            quarantined: Vec::new(),
            deletes: Vec::new(),
        };
        summary.deletes.push(peer::DeleteView {
            asset_id: uuid::Uuid::nil(),
            action: None,
            outcome,
            code: None,
            message: None,
        });
        assert_eq!(status(&summary), expected, "{outcome}");
    }
}

#[test]
fn a_pull_with_an_asset_that_did_not_arrive_whole_is_partial() {
    let mut summary = peer::sync::PullSummary::default();
    assert_eq!(status(&summary), 0);
    summary.quarantined.push(uuid::Uuid::nil());
    assert_eq!(status(&summary), 0, "refused on purpose");
    summary.incomplete.push(uuid::Uuid::nil());
    assert_eq!(status(&summary), 8);
}
