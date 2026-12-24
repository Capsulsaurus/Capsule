use tempfile::TempDir;

use super::super::{FAST_PARAMS, fast_workspace};
use super::*;

/// A workspace of `times.len()` assets, dated so by the user.
fn dated(lib: &TempDir, times: &[&str]) -> (Workspace, Vec<Uuid>) {
    let mut ws = fast_workspace(lib.path());
    let album = ws.create_album("Trip").unwrap();
    let ids: Vec<Uuid> = (0..times.len())
        .map(|n| {
            ws.import_bytes(album, "p.jpg", format!("photo {n}").as_bytes())
                .unwrap()
        })
        .collect();
    let changes = ids
        .iter()
        .zip(times)
        .map(|(id, time)| TimeChange {
            asset_id: *id,
            before: ws.effective_time(id).unwrap(),
            after: (*time).to_owned(),
        })
        .collect();
    ws.apply_time_changes(changes).unwrap();
    (ws, ids)
}

fn times(ws: &Workspace, ids: &[Uuid]) -> Vec<String> {
    ids.iter()
        .map(|id| ws.effective_time(id).unwrap())
        .collect()
}

const TOKYO: &str = "2021-07-04T18:30:00+09:00";

/// **One operation fixes a trip** (B1, B2): the wall clock stays and the offset changes, what the
/// original said is untouched, and it all survives a reopen and an index rebuild.
#[test]
fn a_zone_is_set_over_a_selection_and_the_import_is_kept() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = dated(&lib, &[TOKYO, "2021-07-05T09:00:00"]);
    let imported: Vec<String> = ids
        .iter()
        .map(|id| ws.asset(id).unwrap().sidecar.capture_timestamp.clone())
        .collect();
    let berlin = TimeCorrection::Zone(TimeZone::get("Europe/Berlin").unwrap());
    let plan = ws.plan_time_correction(&ids, &berlin).unwrap();
    assert_eq!(times(&ws, &ids)[0], TOKYO, "a plan writes nothing");
    ws.apply_time_changes(plan).unwrap().unwrap();
    drop(ws);

    let ws = Workspace::open(lib.path(), b"passphrase", FAST_PARAMS).unwrap();
    assert_eq!(
        times(&ws, &ids),
        ["2021-07-04T18:30:00+02:00", "2021-07-05T09:00:00+02:00"]
    );
    for (id, imported) in ids.iter().zip(imported) {
        assert_eq!(ws.asset(id).unwrap().sidecar.capture_timestamp, imported);
    }
}

/// B3: one asset that cannot be written leaves every other as it was.
#[test]
fn a_batch_is_all_or_nothing() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = dated(&lib, &[TOKYO, TOKYO]);
    let shift = TimeCorrection::Shift(SignedDuration::from_hours(-2));
    let plan = ws.plan_time_correction(&ids, &shift).unwrap();

    // The second was dated anew between the preview and the run.
    ws.set_capture_timestamp(&ids[1], "2020-01-01T00:00:00Z".parse().unwrap())
        .unwrap();
    assert!(matches!(
        ws.apply_time_changes(plan),
        Err(LifecycleError::StaleTimeBatch(id)) if id == ids[1]
    ));
    assert_eq!(times(&ws, &ids), [TOKYO, "2020-01-01T00:00:00Z"]);

    // The disk refuses the second asset's files.
    let plan = ws.plan_time_correction(&ids, &shift).unwrap();
    let batches = ws.time_batches().unwrap().len();
    let sidecar = ws.sidecar_path(ws.asset(&ids[1]).unwrap());
    std::fs::remove_file(&sidecar).unwrap();
    std::fs::create_dir(&sidecar).unwrap();
    assert!(ws.apply_time_changes(plan).is_err());
    assert_eq!(times(&ws, &ids), [TOKYO, "2020-01-01T00:00:00Z"]);
    assert_eq!(
        ws.time_batches().unwrap().len(),
        batches,
        "a batch that did not happen is not there to undo"
    );
}

/// Undo writes the earlier times back as one more batch, leaves what was dated anew since, and
/// steps back one batch at a time.
#[test]
fn a_batch_is_undone_as_one() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = dated(&lib, &[TOKYO, TOKYO]);
    let shift = |hours| TimeCorrection::Shift(SignedDuration::from_hours(hours));
    for hours in [1, 10] {
        let plan = ws.plan_time_correction(&ids, &shift(hours)).unwrap();
        ws.apply_time_changes(plan).unwrap();
    }
    ws.set_capture_timestamp(&ids[1], "2020-01-01T00:00:00Z".parse().unwrap())
        .unwrap();

    let undo = ws.plan_time_undo(None).unwrap().unwrap();
    assert_eq!(undo.skipped, [ids[1]]);
    ws.apply_time_undo(undo).unwrap().unwrap();
    assert_eq!(times(&ws, &ids)[0], "2021-07-04T19:30:00+09:00");

    let undo = ws.plan_time_undo(None).unwrap().unwrap();
    ws.apply_time_undo(undo).unwrap().unwrap();
    assert_eq!(times(&ws, &ids), [TOKYO, "2020-01-01T00:00:00Z"]);
    assert_eq!(ws.plan_time_undo(Some(Uuid::now_v7())).unwrap(), None);
}

/// A batch a crash kept from being written, and one whose assets were all dated anew, do not stand
/// in the way of the batches before them.
#[test]
fn a_batch_with_nothing_left_to_undo_is_passed_over() {
    let lib = TempDir::new().unwrap();
    let (mut ws, ids) = dated(&lib, &[TOKYO, TOKYO]);
    let shift = |hours| TimeCorrection::Shift(SignedDuration::from_hours(hours));
    let first = ws.plan_time_correction(&ids[..1], &shift(1)).unwrap();
    let first = ws.apply_time_changes(first).unwrap().unwrap();
    // All of the second batch was dated anew.
    let second = ws.plan_time_correction(&ids[1..], &shift(2)).unwrap();
    ws.apply_time_changes(second).unwrap();
    ws.set_capture_timestamp(&ids[1], "2020-01-01T00:00:00Z".parse().unwrap())
        .unwrap();
    // A crash after the record of a third, and after that of an undo of the first.
    let third = ws.plan_time_correction(&ids, &shift(3)).unwrap();
    let kept = |undoes, changes| TimeBatch {
        batch_id: Uuid::now_v7(),
        undoes,
        changes,
    };
    ws.keep_time_batch(&kept(None, third)).unwrap();
    let undo = ws.plan_time_undo(Some(first.batch_id)).unwrap().unwrap();
    ws.keep_time_batch(&kept(Some(first.batch_id), undo.changes))
        .unwrap();

    let undo = ws.plan_time_undo(None).unwrap().unwrap();
    assert_eq!(undo.batch_id, first.batch_id);
    ws.apply_time_undo(undo).unwrap().unwrap();
    assert_eq!(times(&ws, &ids), [TOKYO, "2020-01-01T00:00:00Z"]);
}

#[test]
fn a_time_past_the_calendar_is_refused() {
    let lib = TempDir::new().unwrap();
    let (ws, ids) = dated(&lib, &["9999-12-30T00:00:00Z"]);
    assert!(matches!(
        ws.plan_time_correction(&ids, &TimeCorrection::Shift(SignedDuration::from_hours(72))),
        Err(LifecycleError::CaptureTimeOutOfRange { .. })
    ));
}
