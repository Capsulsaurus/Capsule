//! Cuts of an import that makes previews. The photos of the other tests are too small to have one.

use capsule_core::crypto::provenance::DerivativeRole;

use super::*;
use crate::import::ImportProgressEvent;

/// A pair and two photos, wider than a preview and a few pixels high, so that they decode fast.
fn wide_photos() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("trip/pair.arw", b"the raw file".to_vec()),
        ("trip/pair.jpg", jpeg(3200, 40, None)),
        ("alone.jpg", jpeg(3200, 41, None)),
        ("last.jpg", jpeg(3200, 42, None)),
    ]
}

/// The photos of [`wide_photos`] that have a picture.
const SHOWN: usize = 3;

/// The names of the photos whose thumbnail and preview are both there and are what was signed.
fn with_pictures(ws: &Workspace) -> BTreeSet<String> {
    let ids = ws.asset_ids().into_iter();
    ids.filter(|id| {
        [DerivativeRole::Thumbnail, DerivativeRole::Preview]
            .iter()
            .all(|role| ws.stored_derivative(id, *role).unwrap().is_some())
    })
    .map(|id| {
        let sidecar = &ws.asset(&id).unwrap().sidecar;
        sidecar.original_filename.clone().unwrap()
    })
    .collect()
}

/// At most `lacking` photos have no preview after a cut, and `library previews` makes them.
fn assert_pictures_are_made_good(fixture: &Fixture, lacking: usize, when: &str) {
    let ws = reopen(&fixture.library());
    let had = with_pictures(&ws).len();
    assert!(had + lacking >= SHOWN, "{when}: {had} have their pictures");
    let made = ws.make_missing_derivatives(&CancellationToken::new(), |_| ());
    made.unwrap();
    assert_eq!(with_pictures(&ws).len(), SHOWN, "{when}");
    assert_sound(&ws, when);
}

/// `library check --content` finds nothing, but for the signed files of one photo that a copy wrote
/// before its chain and that were never part of the library. They are reported and not touched.
fn assert_sound(ws: &Workspace, when: &str) {
    let report = ws.check(true);
    let mut cut_off: BTreeSet<_> = report.findings.iter().map(|at| at.asset_id).collect();
    let unanchored = ws.unanchored_sidecars().iter().map(|at| at.asset_id);
    assert_eq!(cut_off, unanchored.collect(), "{when}: {report:?}");
    cut_off.retain(|id| ws.asset_ids().contains(id));
    assert!(cut_off.is_empty(), "{when}: {report:?}");
    assert!(ws.unanchored_sidecars().len() <= 1, "{when}");
}

/// Run a copy again after a cut, and assert that no source changed and that the library ends as one
/// that was never cut.
fn assert_copy_goes_on(
    fixture: &Fixture,
    files: &[(&str, Vec<u8>)],
    expected: &(Said, (usize, Vec<usize>)),
    when: &str,
    refused_rows: bool,
) {
    let sources_are_whole = || {
        for (name, bytes) in files {
            let there = fs::read(fixture.source().join(name)).unwrap();
            assert_eq!(&there, bytes, "{when}: {name}");
        }
    };
    sources_are_whole();
    let mut ws = reopen(&fixture.library());
    let held = ws.asset_ids().len();
    let summary = import(&mut ws, &fixture.source(), ImportMode::Copy).unwrap();
    let counts = (summary.imported_count(), summary.duplicate_count());
    assert_eq!(counts, (files.len() - held, held), "{when}: {summary:?}");
    drop(ws);
    let ws = reopen(&fixture.library());
    assert_eq!(said(&ws), expected.0, "{when}");
    let (photos, members) = shown(&ws);
    assert_eq!(photos, expected.1.0, "{when}");
    if !refused_rows {
        // A stack row that the index refused is not written again (#2098).
        assert_eq!(members, expected.1.1, "{when}");
    }
    assert_sound(&ws, when);
    sources_are_whole();
}

fn assert_mode_goes_on(
    mode: ImportMode,
    fixture: &Fixture,
    files: &[(&str, Vec<u8>)],
    expected: &(Said, (usize, Vec<usize>)),
    when: &str,
    refused_rows: bool,
) {
    if mode == ImportMode::Relocate {
        assert_goes_on(fixture, files, expected, when);
    } else {
        assert_copy_goes_on(fixture, files, expected, when, refused_rows);
    }
}

/// Every photo has its preview after an uncut run, and each picture is written after the chain that
/// makes its photo part of the library.
#[test]
fn a_preview_is_written_after_the_chain_of_its_photo() {
    let files = wide_photos();
    for mode in [ImportMode::Copy, ImportMode::Relocate] {
        let fixture = Fixture::with(&files);
        let mut ws = library(&fixture.library());
        let run = || import(&mut ws, &fixture.source(), mode).unwrap();
        let (summary, reached) = cut_at(usize::MAX, Cut::Fail, run);
        assert_eq!(summary.imported_count(), files.len(), "{summary:?}");
        assert_eq!(with_pictures(&ws).len(), SHOWN);
        let count = |step| reached.iter().filter(|at| **at == step).count();
        // The two pictures and their record.
        assert_eq!(count(Step::Picture), 3 * SHOWN, "{mode:?}: {reached:?}");
        // Between the first line on a file and its index rows, nothing signed follows a picture.
        for of_one_file in reached.split(|at| *at == Step::Index) {
            let mut after = of_one_file.iter().skip_while(|at| **at != Step::Picture);
            let of_pictures = [Step::Picture, Step::ShowPicture];
            assert!(
                after.all(|at| of_pictures.contains(at)),
                "{mode:?}: {of_one_file:?}"
            );
        }
    }
}

/// The process is killed at every step, those of the pictures included.
#[test]
fn a_kill_at_any_step_of_an_import_with_previews_loses_nothing() {
    let files = wide_photos();
    for (mode, phase) in [(ImportMode::Relocate, "import"), (ImportMode::Copy, "copy")] {
        let expected = uncut(&files, mode);
        let at_pictures = std::sync::atomic::AtomicUsize::new(0);
        for_every_step(|step| {
            let fixture = Fixture::with(&files);
            drop(library(&fixture.library()));
            let Some(at) = killed(&fixture, step, phase, "with") else {
                return false;
            };
            if at.ends_with("Picture") {
                at_pictures.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            let when = format!("{mode:?} killed at step {step}, {at}");
            assert_all_whole(&fixture, &files, &when);
            assert_mode_goes_on(mode, &fixture, &files, &expected, &when, false);
            // Only the photo in hand can lack its pictures.
            assert_pictures_are_made_good(&fixture, 1, &when);
            true
        });
        assert_eq!(at_pictures.into_inner(), 6 * SHOWN, "{mode:?}");
    }
}

/// Every step fails once, from there on, or for a disk that is full from there on. A picture that
/// fails costs its photo nothing.
#[test]
fn a_failure_at_any_step_of_an_import_with_previews_loses_nothing() {
    let files = wide_photos();
    for mode in [ImportMode::Relocate, ImportMode::Copy] {
        let expected = uncut(&files, mode);
        for cut in [Cut::Fail, Cut::FailFromHere, Cut::FullFromHere] {
            let steps = for_every_step(|step| {
                let fixture = Fixture::with(&files);
                let mut ws = library(&fixture.library());
                let run = || import(&mut ws, &fixture.source(), mode);
                let (ended, reached) = cut_at(step, cut, run);
                let Some(at) = reached.get(step) else {
                    return false;
                };
                let when = format!("{mode:?}, {cut:?} at step {step}, {at:?}");
                assert_all_whole(&fixture, &files, &when);
                let of_picture = matches!(at, Step::Picture | Step::ShowPicture);
                if let Ok(summary) = &ended
                    && mode == ImportMode::Relocate
                {
                    assert_told_truly(&fixture, &files, summary, &when);
                }
                if of_picture && cut == Cut::Fail {
                    let summary = ended.unwrap();
                    let counts = (summary.imported_count(), summary.error_count());
                    assert_eq!(counts, (files.len(), 0), "{when}: {summary:?}");
                    assert_eq!(summary.pictures_not_written(), 1, "{when}");
                }
                drop(ws);
                let refused_rows = *at == Step::Index || cut != Cut::Fail;
                assert_mode_goes_on(mode, &fixture, &files, &expected, &when, refused_rows);
                assert_pictures_are_made_good(&fixture, SHOWN, &when);
                true
            });
            assert!(steps > 6 * SHOWN, "only {steps} steps");
        }
    }
}

/// Ctrl-C while a photo is taken in: that one is finished with its preview, and the others stay where
/// they are for the next run.
#[test]
fn a_cancelled_import_leaves_no_photo_without_its_preview() {
    let files = &wide_photos()[2..];
    for mode in [ImportMode::Relocate, ImportMode::Copy] {
        let expected = uncut(files, mode);
        let fixture = Fixture::with(files);
        let mut ws = library(&fixture.library());
        let config = ImportConfig {
            import_mode: mode,
            ..ImportConfig::default()
        };
        let planned = plan(&scan_paths(&[fixture.source()]).unwrap(), ws.db(), &config).unwrap();
        let token = CancellationToken::new();
        let cancel = |event: ImportProgressEvent| {
            if matches!(event, ImportProgressEvent::CandidateStarted { .. }) {
                token.cancel();
            }
        };
        let summary = execute(&planned, &mut ws, &config, cancel, &token).unwrap();
        assert_eq!(summary.stopped, Some(ImportStop::Cancelled));
        assert_eq!((summary.imported_count(), summary.not_reached), (1, 1));
        assert_eq!(with_pictures(&ws).len(), 1, "{mode:?}");
        drop(ws);
        assert_mode_goes_on(mode, &fixture, files, &expected, "cancelled", false);
        assert_eq!(with_pictures(&reopen(&fixture.library())).len(), 2);
    }
}
