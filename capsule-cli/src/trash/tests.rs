use capsule_core::crypto::primitives::Argon2Params;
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
    let listed = listing(&ws, Timestamp::UNIX_EPOCH).unwrap();
    let newer = |asset: Uuid| {
        let listed = listed.assets.iter().find(|entry| entry.asset_id == asset);
        listed.unwrap().newer_version
    };
    assert!(!newer(assets[0]) && newer(assets[1]));

    let plan = plan(&ws).unwrap();
    let done = purge(&mut ws, plan).unwrap();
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
    let alone = ws.purge_sizes(&assets[..1]).unwrap().total;
    let plan = plan(&ws).unwrap();
    // A directory in the place of the original cannot be removed as a file.
    let original = ws.original_path(&assets[1]).unwrap();
    std::fs::remove_file(&original).unwrap();
    std::fs::create_dir(&original).unwrap();

    let done = purge(&mut ws, plan).unwrap();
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
        let listing = listing(&ws, now).unwrap();
        assert_eq!(listing.assets[0].restorable, restorable);
        assert!(listing.assets[0].bytes > 0);
        assert!(listed_line(&listing.assets[0]).contains(words));
    }
}
