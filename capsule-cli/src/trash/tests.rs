use capsule_core::crypto::primitives::Argon2Params;
use capsule_library::exif::ResolvedCapture;
use capsule_library::lifecycle::{SidecarEnrichment, SignedImportOptions};
use tempfile::TempDir;

use super::*;
use crate::output::outcome;

/// A library with `count` assets, all in the trash.
fn trashed(dir: &TempDir, count: usize) -> (Workspace, Vec<Uuid>) {
    let library = dir.path().join("library");
    std::fs::create_dir_all(&library).unwrap();
    let fast = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::create_with_params(&library, b"passphrase", fast).unwrap();
    let album = ws.create_album("Trip").unwrap();
    let assets = (0..count)
        .map(|n| {
            let source = dir.path().join(format!("photo-{n}.jpg"));
            std::fs::write(&source, format!("photo {n}")).unwrap();
            let asset = ws.import_asset(album, &source).unwrap();
            ws.soft_delete(&asset, 30).unwrap();
            asset
        })
        .collect();
    (ws, assets)
}

/// Another asset in the trash of `ws`, in a month folder of its own.
fn trashed_in_another_month(dir: &TempDir, ws: &mut Workspace) -> Uuid {
    let source = dir.path().join("old.jpg");
    std::fs::write(&source, "an old photo").unwrap();
    let options = SignedImportOptions {
        enrichment: Some(SidecarEnrichment {
            capture_time: Some(ResolvedCapture::outside(Timestamp::UNIX_EPOCH)),
            ..SidecarEnrichment::default()
        }),
        ..SignedImportOptions::default()
    };
    let album = ws.create_album("Old").unwrap();
    let old = ws.import_asset_with(album, &source, &options).unwrap();
    ws.soft_delete(&old.asset_id, 30).unwrap();
    old.asset_id
}

/// Put a file where the derivatives of `asset`'s month folder go, so that they cannot be listed,
/// whoever runs the test.
fn block_derivatives(ws: &Workspace, asset: &Uuid) {
    let original = ws.original_path(asset).unwrap();
    let month = original.parent().unwrap();
    let month = month.strip_prefix(ws.root().join("media")).unwrap();
    let derivatives = ws.root().join("derivatives").join(month);
    let _ = std::fs::remove_dir_all(&derivatives);
    std::fs::create_dir_all(derivatives.parent().unwrap()).unwrap();
    std::fs::write(&derivatives, "not a directory").unwrap();
}

fn outcomes(report: &Emptying) -> Vec<(Uuid, Outcome)> {
    let mut outcomes: Vec<_> = report
        .assets
        .iter()
        .map(|asset| (asset.asset_id, asset.outcome))
        .collect();
    outcomes.sort_unstable_by_key(|(asset_id, _)| *asset_id);
    outcomes
}

/// What a newer version wrote is listed as such and kept, which is no failure: this version is not
/// asked to judge it.
#[test]
fn an_asset_a_newer_version_wrote_is_kept() {
    let dir = TempDir::new().unwrap();
    let (mut ws, assets) = trashed(&dir, 2);
    ws.hold_newer([assets[1]]);
    let listed = listing(&ws, Timestamp::UNIX_EPOCH);
    let newer = |asset: Uuid| {
        let listed = listed.assets.iter().find(|entry| entry.asset_id == asset);
        listed.unwrap().newer_version
    };
    assert!(!newer(assets[0]) && newer(assets[1]));

    let plan = plan(&ws);
    let done = purge(&mut ws, plan);
    assert_eq!(done.count, 1);
    assert_eq!(
        outcomes(&done),
        [(assets[0], Outcome::Purged), (assets[1], Outcome::Kept)]
    );
    assert!(outcome(&done).is_ok());
    assert!(ws.trash_entry(&assets[1]).is_some());
}

/// An asset that cannot be purged is named with why, the others go, only what went is counted, and
/// the run is partial.
#[test]
fn an_asset_that_cannot_be_purged_leaves_the_run_partial() {
    let dir = TempDir::new().unwrap();
    let (mut ws, assets) = trashed(&dir, 2);
    let alone = ws.purge_sizes(&assets[..1]).total;
    let plan = plan(&ws);
    // A directory in the place of the original cannot be removed as a file.
    let original = ws.original_path(&assets[1]).unwrap();
    std::fs::remove_file(&original).unwrap();
    std::fs::create_dir(&original).unwrap();

    let done = purge(&mut ws, plan);
    assert_eq!((done.count, done.failed), (1, 1));
    assert_eq!(
        outcomes(&done),
        [(assets[0], Outcome::Purged), (assets[1], Outcome::Failed)]
    );
    assert!(done.bytes >= alone);
    let failure = outcome(&done).unwrap_err();
    assert_eq!(Failure::of(&failure).kind.exit_status(), 8);
    assert!(ws.trash_entry(&assets[1]).is_some(), "it can be run again");
}

/// An asset whose files cannot be sized is listed without a size, and emptying names it, leaves it
/// whole and purges the others.
#[test]
fn an_asset_that_cannot_be_sized_stops_neither_the_listing_nor_the_others() {
    let dir = TempDir::new().unwrap();
    let (mut ws, assets) = trashed(&dir, 1);
    let old = trashed_in_another_month(&dir, &mut ws);
    let alone = ws.purge_sizes(&assets).total;
    block_derivatives(&ws, &old);

    let listed = listing(&ws, Timestamp::UNIX_EPOCH);
    assert_eq!((listed.assets.len(), listed.bytes), (2, alone));
    for asset in &listed.assets {
        let unread = asset.asset_id == old;
        assert_eq!(asset.bytes, (!unread).then_some(alone));
        assert_eq!(asset.error.is_some(), unread);
        assert_eq!(listed_line(asset).contains("size unknown"), unread);
    }

    let plan = plan(&ws);
    assert_eq!((plan.count, plan.failed, plan.bytes), (1, 1, alone));
    assert!(question(&plan).contains("1 asset cannot be read"));
    let done = purge(&mut ws, plan);
    assert_eq!((done.count, done.failed, done.bytes), (1, 1, alone));
    let mut expected = [(assets[0], Outcome::Purged), (old, Outcome::Failed)];
    expected.sort_unstable_by_key(|(asset_id, _)| *asset_id);
    assert_eq!(outcomes(&done), expected);
    let failed = done.assets.iter().find(|asset| asset.asset_id == old);
    assert!(failed.unwrap().error.is_some());
    let failure = outcome(&done).unwrap_err();
    assert_eq!(Failure::of(&failure).kind.exit_status(), 8);
    assert!(ws.original_path(&old).unwrap().is_file(), "left whole");
}

/// An asset that fails to go and whose files cannot be read afterwards costs the report nothing:
/// what went is still told, and the failed one counts as holding what it was sized at.
#[test]
fn what_was_purged_is_reported_when_what_is_left_cannot_be_read() {
    let dir = TempDir::new().unwrap();
    let (mut ws, assets) = trashed(&dir, 1);
    let old = trashed_in_another_month(&dir, &mut ws);
    let alone = ws.purge_sizes(&assets).total;
    let plan = plan(&ws);
    assert_eq!((plan.count, plan.failed), (2, 0));
    block_derivatives(&ws, &old);

    let done = purge(&mut ws, plan);
    assert!(ws.purge_sizes(&[old]).each[0].is_err());
    assert_eq!((done.count, done.failed, done.bytes), (1, 1, alone));
    let failure = outcome(&done).unwrap_err();
    assert_eq!(Failure::of(&failure).kind.exit_status(), 8);
}

/// The question names the count, the bytes and what can keep them in use.
#[test]
fn the_question_names_the_count_and_the_bytes() {
    let plan = Emptying {
        applied: false,
        count: 2,
        bytes: 3 * 1024 * 1024,
        failed: 0,
        assets: Vec::new(),
    };
    assert_eq!(
        question(&plan),
        format!(
            "{MAY_STAY_IN_USE}\nDelete 2 assets (3 MiB) from this library for good? This cannot be \
             undone"
        )
    );
}

/// The listing says until when an asset can be restored, and when that has passed.
#[test]
fn a_listing_judges_the_window_at_the_time_it_is_given() {
    let dir = TempDir::new().unwrap();
    let (ws, assets) = trashed(&dir, 1);
    let until = ws.trash_entry(&assets[0]).unwrap().retention_until.unwrap();
    for (now, restorable, words) in [
        (
            until - jiff::SignedDuration::from_secs(1),
            true,
            "can be restored until",
        ),
        (until, false, "could be restored until"),
    ] {
        let listing = listing(&ws, now);
        assert_eq!(listing.assets[0].restorable, restorable);
        assert!(listing.assets[0].bytes.unwrap() > 0);
        assert!(listed_line(&listing.assets[0]).contains(words));
    }
}
