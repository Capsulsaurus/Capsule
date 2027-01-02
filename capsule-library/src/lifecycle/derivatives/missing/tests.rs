//! What a run makes, what it leaves alone, and that a stopped one goes on.

use std::collections::BTreeMap;

use capsule_core::cbor;
use capsule_core::crypto::verify_asset::VerifyOutcome;
use capsule_core::crypto::verify_derivative::verify_derivative;
use capsule_core::derivative_format::DerivativeFormat;

use super::super::super::drops::tests::{adopt_avif, avif, import_avif};
use super::super::super::reseal::tests::record_receipt;
use super::super::super::{Previews, SignedImportOptions, UploadBundle};
use super::super::ahead::tests::{Asked, Recorded};
use super::super::tests::{jpeg, pictures_of, record_of, workspace};
use super::super::without_codecs;
use super::*;
use crate::utils::paths::FLUSHED;

const LATER: SignedImportOptions = SignedImportOptions {
    move_source: false,
    defer_source_release: false,
    stack: None,
    attached_to: None,
    enrichment: None,
    staged_copy: false,
    cull: capsule_core::sidecar::sidecar_v1::CullFlag::Neutral,
    hidden: false,
    new_album: None,
    previews: Previews::Later,
};

/// Larger than a preview, and still quick to encode.
fn large() -> Vec<u8> {
    jpeg(3200, 40, None)
}

fn import(ws: &mut Workspace, album: Uuid, dir: &Path, name: &str, bytes: &[u8]) -> Uuid {
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    ws.import_asset_with(album, &path, &LATER).unwrap().asset_id
}

/// What a photo with nothing lacks.
fn everything() -> Lacks {
    Lacks {
        wanted: missing_from(&[]),
        anew: Vec::new(),
        withheld: false,
    }
}

fn run(ws: &Workspace) -> MissingDerivatives {
    ws.make_missing_derivatives(&CancellationToken::new(), |_| ())
        .unwrap()
}

/// What `asset_id` has, as `(role, format)` in the order it was made.
fn held(ws: &Workspace, asset_id: Uuid) -> Vec<(DerivativeRole, String)> {
    stored(ws, asset_id)
        .into_iter()
        .map(|m| (m.core.role, m.core.format))
        .collect()
}

/// What `bundle` sends of its photo, as `(role, format)`.
fn sent(bundle: &UploadBundle) -> Vec<(DerivativeRole, String)> {
    let blobs = bundle.derivatives.iter();
    blobs.map(|blob| (blob.role, blob.format.clone())).collect()
}

/// The pictures and the record of `asset_id`, by name.
fn files(ws: &Workspace, asset_id: Uuid) -> BTreeMap<String, Vec<u8>> {
    let pictures = fs::read_dir(pictures_of(ws, &asset_id));
    let pictures = pictures.into_iter().flatten().flatten().map(|e| e.path());
    pictures
        .chain([record_of(ws, &asset_id)])
        .filter(|path| path.is_file())
        .map(|path| {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name, fs::read(path).unwrap())
        })
        .collect()
}

/// Where the file `name` of [`files`] is.
fn place(ws: &Workspace, asset_id: &Uuid, name: &str) -> PathBuf {
    let record = record_of(ws, asset_id);
    if record.ends_with(name) {
        record
    } else {
        pictures_of(ws, asset_id).join(name)
    }
}

fn encoded_formats() -> Vec<String> {
    DerivativeFormat::STILL_DELIVERY_ORDER
        .into_iter()
        .filter(|format| format.is_encodable())
        .map(|format| format.mime().to_owned())
        .collect()
}

fn one_tier(role: DerivativeRole) -> Vec<(DerivativeRole, String)> {
    encoded_formats().into_iter().map(|f| (role, f)).collect()
}

fn both_tiers() -> Vec<(DerivativeRole, String)> {
    [DerivativeRole::Thumbnail, DerivativeRole::Preview]
        .into_iter()
        .flat_map(one_tier)
        .collect()
}

/// The issue's own acceptance: a photo that a build without its codec imported gets both tiers from
/// one with it, each verifiable, and a second run has nothing to do.
#[test]
fn a_photo_imported_without_a_codec_gains_both_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = without_codecs(|| import(&mut ws, album, dir.path(), "a.jpg", &large()));
    assert_eq!(held(&ws, id), [], "the build that imported it had no codec");
    // On this thread, because a run's workers are other threads, and there the codec is on.
    let job = ws.job(&ws.assets[&id], everything());
    let made = without_codecs(|| job.work(&()));
    assert!(matches!(made, Made::NoCodec), "still nothing without it");

    let report = run(&ws);
    let expected = MissingDerivatives {
        made: 1,
        thumbnails: 1,
        previews: 1,
        ..MissingDerivatives::default()
    };
    assert_eq!(report, expected);
    assert_eq!(held(&ws, id), both_tiers());
    for role in [DerivativeRole::Thumbnail, DerivativeRole::Preview] {
        let stored = ws.stored_derivative(&id, role).unwrap();
        assert!(stored.is_some(), "{role:?} is the picture that was signed");
    }

    let before = files(&ws, id);
    let again = run(&ws);
    assert_eq!((again.complete, again.made), (1, 0));
    assert_eq!(files(&ws, id), before, "a second run writes nothing");
}

/// The preview joins the thumbnail an import made: the thumbnail's files stay byte for byte, and
/// every chain still verifies.
#[test]
fn an_import_leaves_the_preview_and_a_run_adds_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    assert_eq!(held(&ws, id), one_tier(DerivativeRole::Thumbnail));
    let before = files(&ws, id);

    let report = run(&ws);
    assert_eq!((report.thumbnails, report.previews), (0, 1));
    assert_eq!(held(&ws, id), both_tiers());
    let after = files(&ws, id);
    for (name, bytes) in before.iter().filter(|(name, _)| name.contains("thumbnail")) {
        assert_eq!(&after[name], bytes, "{name} is not replaced");
    }

    let mut heads = std::collections::HashMap::new();
    for manifest in stored(&ws, id) {
        let prior = heads.insert(manifest.core.role, manifest.link_hash());
        assert_eq!(manifest.core.prior_provenance_hash, prior);
        let outcome = verify_derivative(
            &manifest,
            id,
            &ws.directory,
            ws.authority(&album).unwrap(),
            prior,
        );
        assert_eq!(outcome, VerifyOutcome::Accept);
    }
}

/// A thumbnail made of a photo that is its own preview needs no run: the import says so at once.
#[test]
fn a_photo_within_the_preview_has_all_it_needs_at_import() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let path = dir.path().join("a.jpg");
    fs::write(&path, jpeg(600, 40, None)).unwrap();
    let imported = ws.import_asset_with(album, &path, &LATER).unwrap();
    assert!(!imported.preview_to_make);
    assert_eq!(run(&ws).complete, 1);
}

/// A photo as small in a format that not every client shows is not its own preview, so the import
/// says that one is still to make.
#[test]
fn a_small_photo_not_every_client_shows_has_its_preview_to_make() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let path = dir.path().join("a.ppm");
    let mut ppm = b"P6\n600 40\n255\n".to_vec();
    ppm.extend((0..600_u32 * 40 * 3).map(|n| (n % 251) as u8));
    fs::write(&path, ppm).unwrap();
    let imported = ws.import_asset_with(album, &path, &LATER).unwrap();
    assert!(imported.preview_to_make);
    let id = imported.asset_id;
    assert_eq!(held(&ws, id), one_tier(DerivativeRole::Thumbnail));
    assert_eq!(run(&ws).previews, 1);
    assert_eq!(held(&ws, id), both_tiers());
}

/// A cancelled run keeps what it made, says what is left, and the next goes on from there. A bundle
/// cut in half, which a power cut can leave of an import, counts as none.
#[test]
fn a_stopped_run_goes_on_where_it_ended() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let ids: Vec<Uuid> = (0..4)
        .map(|n| {
            let photo = jpeg(3200, 40 + n, None);
            import(&mut ws, album, dir.path(), &format!("{n}.jpg"), &photo)
        })
        .collect();
    let bundle = record_of(&ws, &ids[3]);
    let whole = fs::read(&bundle).unwrap();
    fs::write(&bundle, &whole[..whole.len() / 2]).unwrap();

    let cancel = CancellationToken::new();
    let mut events = Vec::new();
    let stopped = ws
        .make_missing_derivatives(&cancel, |event| {
            events.push(event);
            if event == MissingEvent::Done(ids[1]) {
                cancel.cancel();
            }
        })
        .unwrap();
    assert_eq!((stopped.made, stopped.remaining), (2, 2));
    assert_eq!(
        events,
        [
            MissingEvent::Found(4),
            MissingEvent::Done(ids[0]),
            MissingEvent::Done(ids[1])
        ],
        "in the order of the library"
    );

    let rest = run(&ws);
    assert_eq!((rest.complete, rest.made, rest.remaining), (2, 2, 0));
    assert_eq!((rest.thumbnails, rest.previews), (1, 2));
    for id in ids {
        assert_eq!(held(&ws, id), both_tiers());
    }
}

/// What somebody waits for comes first, and who is looked at is asked again every few photos.
#[test]
fn photos_that_are_waited_for_come_first() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let ids: Vec<Uuid> = (0..10)
        .map(|n| {
            let photo = jpeg(1600, 40 + n, None);
            import(&mut ws, album, dir.path(), &format!("{n}.jpg"), &photo)
        })
        .collect();
    let screens = std::cell::RefCell::new(vec![vec![], vec![ids[9]], vec![ids[7], ids[2]]]);
    let first = || screens.borrow_mut().pop().unwrap_or_default();
    let limits = Limits {
        threads: 1,
        ..Limits::default()
    };
    // Without the thumbnails that an import makes, every photo lacks something.
    for id in &ids {
        fs::remove_file(record_of(&ws, id)).unwrap();
    }
    let mut done = Vec::new();
    let cancel = CancellationToken::new();
    let report = make_missing(
        &ws,
        |_| (),
        Some(&first),
        limits,
        &cancel,
        |event| {
            if let MissingEvent::Done(id) = event {
                done.extend(ids.iter().position(|known| *known == id));
            }
        },
    );
    assert_eq!(report.unwrap().made, 10);
    assert_eq!(done, [7, 2, 0, 1, 9, 3, 4, 5, 6, 8]);
}

/// A photo can take seconds, and somebody wants to use the library meanwhile. A stop is heard then
/// too.
#[test]
fn the_library_is_lent_out_while_a_photo_is_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    import(&mut ws, album, dir.path(), "0.jpg", &large());
    let cancel = CancellationToken::new();
    let is_found = std::cell::Cell::new(false);
    let lent = std::cell::Cell::new(0);
    let between = |_: &mut &Workspace| {
        if is_found.get() {
            lent.set(lent.get() + 1);
            // The first is before the photo is waited for, the second while it is.
            if lent.get() == 2 {
                cancel.cancel();
            }
        }
    };
    let on_event = |event| is_found.set(event == MissingEvent::Found(1));
    let report = make_missing(&ws, between, None, Limits::default(), &cancel, on_event).unwrap();
    assert_eq!((lent.get(), report.made, report.remaining), (2, 0, 1));
}

/// An import flushes no picture, so a power cut can leave one empty, short or gone, or the bundle
/// without its bytes. Each counts as missing: a run makes it again, and the next has nothing to do.
#[test]
fn what_a_power_cut_left_of_a_derivative_is_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    run(&ws);
    let whole = files(&ws, id);
    for (name, bytes) in &whole {
        let path = &place(&ws, &id, name);
        let is_bundle = *path == record_of(&ws, &id);
        for left in [
            Some(Vec::new()),
            Some(bytes[..bytes.len() / 2].to_vec()),
            Some(vec![0; bytes.len()]),
            None,
        ] {
            match &left {
                Some(left) => fs::write(path, left).unwrap(),
                None => fs::remove_file(path).unwrap(),
            }
            let report = run(&ws);
            assert_eq!((report.made, report.failed.len()), (1, 0), "{name}");
            for role in [DerivativeRole::Thumbnail, DerivativeRole::Preview] {
                assert!(ws.stored_derivative(&id, role).unwrap().is_some(), "{name}");
            }
            assert!(is_bundle || files(&ws, id).len() == whole.len());
            assert_eq!(run(&ws).complete, 1, "{name}");
        }
    }
    assert!(!files(&ws, id).keys().any(|name| name.contains(".tmp")));
}

/// The app looks each time it opens the library, so it reads no stored picture.
#[test]
fn a_run_beside_others_tells_a_whole_picture_by_its_size() {
    struct Nobody;
    impl Interlude for Nobody {
        fn waiting(&mut self) -> bool {
            false
        }
        fn serve(&mut self, _: &mut Workspace) {}
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    run(&ws);
    let thumbnail = thumbnail_of(&ws, id, "jpg");
    let whole = fs::read(&thumbnail).unwrap();
    let beside = |ws: &mut Workspace| {
        let cancel = CancellationToken::new();
        ws.make_missing_beside(&mut Nobody, &Vec::new, &cancel, |_| ())
            .unwrap()
    };

    fs::write(&thumbnail, &whole[..whole.len() / 2]).unwrap();
    assert_eq!(beside(&mut ws).thumbnails, 1);
    let size = fs::metadata(&thumbnail).unwrap().len();

    // Zeros of the right size are left to the command.
    fs::write(&thumbnail, vec![0; usize::try_from(size).unwrap()]).unwrap();
    assert_eq!(beside(&mut ws).complete, 1);
    assert_eq!(run(&ws).thumbnails, 1);
}

/// A record that is there and cannot be read may be whole. Neither a run nor a first upload writes
/// over it, and the run says so. In one that a newer version added a tier to, that entry stays byte
/// for byte while the run makes what this version knows. The other photos get theirs.
#[test]
fn a_record_that_cannot_be_read_and_the_entry_of_a_newer_version_stay() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let mut add = |n: u32| {
        let photo = jpeg(3200, 40 + n, None);
        import(&mut ws, album, dir.path(), &format!("{n}.jpg"), &photo)
    };
    let (newer, no_file, good) = (add(0), add(1), add(2));
    let bundle = |id: Uuid| record_of(&ws, &id);
    // A role this build does not know, in a bundle that is whole otherwise.
    let mut bytes = fs::read(bundle(newer)).unwrap();
    let role = b"thumbnail";
    let at = bytes.windows(role.len()).position(|w| w == role).unwrap();
    bytes[at..at + role.len()].copy_from_slice(b"animation");
    fs::write(bundle(newer), &bytes).unwrap();
    // An error of the disk, as far as a test can make one: a folder does not read as a file.
    fs::remove_file(bundle(no_file)).unwrap();
    fs::create_dir(bundle(no_file)).unwrap();

    // The first of the entries, after the head of the array.
    let mut rest = &bytes[1..];
    ciborium::from_reader::<ciborium::Value, _>(&mut rest).unwrap();
    let entry = bytes[1..bytes.len() - rest.len()].to_vec();
    let keeps_entry = || {
        let now = fs::read(bundle(newer)).unwrap();
        now[1..].starts_with(&entry)
    };

    let report = run(&ws);
    let failed: Vec<Uuid> = report.failed.iter().map(|(id, _)| *id).collect();
    assert_eq!(failed, [no_file]);
    assert!(report.failed[0].1.contains("cannot be read"));
    assert_eq!((report.made, report.elsewhere), (2, 0));
    assert_eq!(held(&ws, good), both_tiers());
    let mut tiers = held(&ws, newer);
    let mut all = both_tiers();
    tiers.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    all.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
    assert_eq!(tiers, all, "what this version knows is made");
    assert!(keeps_entry());
    assert_eq!(run(&ws).complete, 2);

    let sent_now = sent(&ws.upload_bundle(&newer).unwrap());
    assert_eq!(sent_now.len(), all.len(), "and is sent");
    assert!(keeps_entry());
    assert!(bundle(no_file).is_dir());
}

/// One that stops being readable while its photo is decoded is found again before it is written.
#[test]
fn a_bundle_that_turns_unreadable_during_a_run_is_left_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    let bundle = record_of(&ws, &id);
    let report = ws
        .make_missing_derivatives(&CancellationToken::new(), |event| {
            if event == MissingEvent::Found(1) {
                fs::remove_file(&bundle).unwrap();
                fs::create_dir(&bundle).unwrap();
            }
        })
        .unwrap();
    assert_eq!((report.made, report.failed.len()), (0, 1));
    assert!(bundle.is_dir());
}

/// A job takes memory for the file and then for decoding it, and stops where it gets none. Its share
/// is given back when it is over.
#[test]
fn a_job_takes_memory_for_the_file_and_the_decode() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let photo = jpeg(640, 48, None);
    let id = import(&mut ws, album, dir.path(), "a.jpg", &photo);
    let job = ws.job(&ws.assets[&id], everything());
    let asked = [Asked::Take(photo.len() as u64), Asked::Take(640 * 48 * 16)];

    let plenty = Recorded::default();
    assert!(matches!(job.work(&plenty), Made::Encoded(_)));
    assert_eq!(plenty.asked(), asked);
    for granted in 0..asked.len() {
        let short = Recorded::granting(granted);
        assert!(matches!(job.work(&short), Made::GivenUp));
        assert_eq!(short.asked(), asked[..=granted]);
    }
}

/// The import and a later run say of a picture that it is too large, not that it is damaged.
#[test]
fn a_picture_over_the_limit_is_said_to_be_too_large() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let mut wall = jpeg(16, 16, None);
    let frame = wall.windows(2).position(|it| it == [0xFF, 0xC0]).unwrap();
    // 30,000 by 30,000.
    wall[frame + 5..frame + 9].copy_from_slice(&[0x75, 0x30, 0x75, 0x30]);
    let path = dir.path().join("wall.jpg");
    fs::write(&path, &wall).unwrap();
    let options = SignedImportOptions::default();
    let imported = ws.import_asset_with(album, &path, &options).unwrap();
    let why = imported.not_decoded.expect("the reason");
    assert!(why.starts_with("the picture has 900 megapixels"), "{why}");

    let report = run(&ws);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].1, why);
}

/// Neither the import nor a later run shows a decoder's own message.
#[test]
fn a_picture_that_does_not_decode_is_told_in_plain_words() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let path = dir.path().join("torn.jpg");
    fs::write(&path, &jpeg(16, 16, None)[..40]).unwrap();
    let options = SignedImportOptions::default();
    let imported = ws.import_asset_with(album, &path, &options).unwrap();
    let why = imported.not_decoded.expect("the reason");
    assert_eq!(
        why,
        "the picture could not be read: the file may be damaged, or of a kind that Capsule does \
         not read yet"
    );
    assert_eq!(run(&ws).failed, [(imported.asset_id, why)]);
}

/// What a run cannot make is counted by its reason, and costs nothing else.
#[test]
fn what_cannot_be_made_is_said_and_stops_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let mut add = |name: &str, bytes: &[u8]| import(&mut ws, album, dir.path(), name, bytes);
    let changed = add("changed.jpg", &large());
    let broken = add("broken.jpg", &large()[..200]);
    let gone = add("gone.jpg", &jpeg(3200, 41, None));
    let trashed = add("trashed.jpg", &jpeg(3200, 42, None));
    add("clip.mp4", b"\0\0\0\x18ftypisom\0\0\0\0isommp42");
    add("photo.heic", b"\0\0\0\x18ftypheic\0\0\0\0mif1heic");
    add("notes.txt", b"words");
    let good = add("good.jpg", &jpeg(3200, 43, None));
    let original = |id: Uuid| ws.original_path(&id).unwrap();
    fs::write(original(changed), jpeg(3200, 44, None)).unwrap();
    fs::remove_file(original(gone)).unwrap();
    ws.soft_delete(&trashed, 30).unwrap();

    let report = run(&ws);
    assert_eq!(
        (report.no_codec, report.not_pictures, report.elsewhere),
        (2, 1, 1)
    );
    let failed: Vec<Uuid> = report.failed.iter().map(|(id, _)| *id).collect();
    assert_eq!(failed, [changed, broken]);
    assert_eq!(report.made, 1);
    assert_eq!(held(&ws, good), both_tiers());
}

/// A photo whose encoder refuses one variant keeps the others and counts as made, and the run still
/// says what it lacks. A format no build encodes stands for the refusal: both are deferred alike.
#[test]
fn a_refused_variant_is_reported_and_the_others_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = without_codecs(|| import(&mut ws, album, dir.path(), "a.jpg", &large()));
    let (made, webp) = (DerivativeFormat::STILL_MADE, DerivativeFormat::WebP);
    assert!(made.is_encodable() && !webp.is_encodable());
    let settle = |wanted: Vec<StillVariant>| {
        let lacks = Lacks {
            withheld: false,
            wanted,
            anew: Vec::new(),
        };
        let job = ws.job(&ws.assets[&id], lacks);
        let mut report = MissingDerivatives::default();
        ws.settle(&job, job.work(&()), &mut report).unwrap();
        report
    };
    let reason = "not all it lacks could be made; the encoder refused: preview as image/webp";
    let failed = vec![(id, reason.to_owned())];

    // The preview is refused whole, so only the thumbnail is counted.
    let report = settle(vec![
        (DerivativeTier::Thumbnail, made),
        (DerivativeTier::Preview, webp),
    ]);
    let expected = MissingDerivatives {
        made: 1,
        thumbnails: 1,
        failed: failed.clone(),
        ..MissingDerivatives::default()
    };
    assert_eq!(report, expected);
    let thumbnail = (DerivativeRole::Thumbnail, made.mime().to_owned());
    assert_eq!(held(&ws, id), std::slice::from_ref(&thumbnail));

    // The preview is made in one format of two, so it is counted, and the other is still said.
    let report = settle(vec![
        (DerivativeTier::Preview, made),
        (DerivativeTier::Preview, webp),
    ]);
    let expected = MissingDerivatives {
        made: 1,
        previews: 1,
        failed,
        ..MissingDerivatives::default()
    };
    assert_eq!(report, expected);
    let preview = (DerivativeRole::Preview, made.mime().to_owned());
    assert_eq!(held(&ws, id), [thumbnail, preview]);
}

fn stored(ws: &Workspace, id: Uuid) -> Vec<DerivativeManifest> {
    ws.derivative_record(&ws.assets[&id]).unwrap().manifests()
}

fn thumbnail_of(ws: &Workspace, id: Uuid, ext: &str) -> PathBuf {
    pictures_of(ws, &id).join(format!("{}.thumbnail.{ext}", id.simple()))
}

fn tear_thumbnail(ws: &Workspace, id: Uuid, ext: &str) {
    let path = thumbnail_of(ws, id, ext);
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
}

/// Give the thumbnail of `id` a WebP beside its JPEG and nothing else, as whole as the JPEG is. Its
/// bytes are the JPEG's, which only a decoder would notice.
fn with_a_sound_webp(ws: &Workspace, id: Uuid) -> DerivativeManifest {
    let is_made = |m: &DerivativeManifest| m.core.format == DerivativeFormat::STILL_MADE.mime();
    let jpeg = stored(ws, id).into_iter().find(is_made).unwrap();
    let mut webp = jpeg.clone();
    webp.core.format = DerivativeFormat::WebP.mime().to_owned();
    fs::copy(thumbnail_of(ws, id, "jpg"), thumbnail_of(ws, id, "webp")).unwrap();
    let record = cbor::to_canonical_vec(&vec![jpeg, webp.clone()]).unwrap();
    fs::write(record_of(ws, &id), record).unwrap();
    webp
}

/// The formats of each tier of `asset_id`, in no order, each once.
fn is_both_tiers_once(mut found: Vec<(DerivativeRole, String)>) -> bool {
    let mut expected = both_tiers();
    let key = |(role, format): &(DerivativeRole, String)| (format!("{role:?}"), format.clone());
    found.sort_by_key(key);
    expected.sort_by_key(key);
    found == expected
}

/// Whether each tier's `manifests` are one chain from its start, as a receiver checks them.
fn is_linked(ws: &Workspace, album: Uuid, id: Uuid, manifests: &[DerivativeManifest]) -> bool {
    let mut heads = std::collections::HashMap::new();
    manifests.iter().all(|manifest| {
        let prior = heads.insert(manifest.core.role, manifest.link_hash());
        let authority = ws.authority(&album).unwrap();
        verify_derivative(manifest, id, &ws.directory, authority, prior) == VerifyOutcome::Accept
    })
}

/// Before an upload the tier of a picture that a power cut left short is made anew, so that a server
/// is given each picture once and a receiver can follow every link. Its old keys are not used again.
#[test]
fn a_tier_made_again_before_an_upload_starts_anew() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let pictures: Vec<String> = [DerivativeRole::Thumbnail, DerivativeRole::Preview]
        .into_iter()
        .flat_map(|role| {
            let formats = DerivativeFormat::STILL_DELIVERY_ORDER.into_iter();
            formats
                .filter(|format| format.is_encodable())
                .filter_map(DerivativeFormat::extension)
                .map(move |ext| format!("{}.{ext}", derivative_role_name(role)))
        })
        .collect();
    assert_eq!(pictures.len(), both_tiers().len());
    let mut last = None;
    // A photo for each, because an upload settles the chains.
    for (n, picture) in (0..).zip(pictures) {
        let photo = jpeg(3200, 41 + n, None);
        let id = import(&mut ws, album, dir.path(), &format!("{n}.jpg"), &photo);
        last = Some(id);
        run(&ws);
        let at = pictures_of(&ws, &id);
        let stored = || stored(&ws, id);
        let name = format!("{}.{picture}", id.simple());
        let before = stored();
        let bytes = fs::read(at.join(&name)).unwrap();
        fs::write(at.join(&name), &bytes[..bytes.len() / 2]).unwrap();
        assert_eq!(run(&ws).made, 1, "{name}");

        let after = stored();
        assert!(is_both_tiers_once(held(&ws, id)), "{name}");
        assert!(is_linked(&ws, album, id, &after), "{name}");
        let is_kept = |m: &&DerivativeManifest| before.contains(m);
        let fresh: Vec<_> = after.iter().filter(|m| !is_kept(m)).collect();
        assert_eq!(fresh.len(), encoded_formats().len(), "the other tier stays");
        for made in fresh {
            let was_used = |m: &DerivativeManifest| m.core.nonce_prefix == made.core.nonce_prefix;
            assert!(!before.iter().any(was_used), "{name}");
        }
        assert!(is_both_tiers_once(sent(&ws.upload_bundle(&id).unwrap())));
    }

    // A server has it now, and others may have its chain.
    let id = last.unwrap();
    let at = pictures_of(&ws, &id);
    let stored = || stored(&ws, id);
    record_receipt(&ws, id);
    let before = stored();
    fs::write(at.join(format!("{}.thumbnail.jpg", id.simple())), b"").unwrap();
    assert_eq!(run(&ws).made, 1);
    let after = stored();
    assert_eq!(after[..before.len()], before);
    assert!(after.len() > before.len() && is_linked(&ws, album, id, &after));
}

/// A tier with a format of a newer build is continued and not made anew, though a picture of it is
/// torn, because this build cannot make that format again.
#[test]
fn a_tier_with_an_unknown_format_is_not_made_anew() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    let at = pictures_of(&ws, &id);
    let mut manifests = stored(&ws, id);
    let mut newer = manifests[0].clone();
    newer.core.format = "image/future-codec".to_owned();
    manifests.push(newer);
    for (name, _) in files(&ws, id) {
        if name.contains(".thumbnail.") {
            fs::write(at.join(name), b"").unwrap();
        }
    }
    let lacks = ws.lacks(&ws.assets[&id], &DerivativeRecord::of(&manifests));
    assert_eq!(lacks.anew, []);
    let thumbnails = lacks
        .wanted
        .iter()
        .filter(|(tier, _)| tier.role() == DerivativeRole::Thumbnail);
    assert_eq!(thumbnails.count(), encoded_formats().len());
    manifests.pop();
    let lacks = ws.lacks(&ws.assets[&id], &DerivativeRecord::of(&manifests));
    assert_eq!(lacks.anew, [DerivativeRole::Thumbnail]);
}

/// A tier with a format this build knows and has no encoder for is not made anew either: a sound
/// picture would be dropped for a torn one. WebP stands for a format that a later version makes.
#[test]
fn a_tier_with_a_format_that_cannot_be_encoded_is_not_made_anew() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    let webp = with_a_sound_webp(&ws, id);
    tear_thumbnail(&ws, id, "jpg");

    let lacks = ws.lacks(&ws.assets[&id], &DerivativeRecord::of(&stored(&ws, id)));
    assert_eq!(lacks.anew, []);
    let bundle = ws.upload_bundle(&id).unwrap();
    assert!(sent(&bundle).contains(&(webp.core.role, webp.core.format.clone())));
    run(&ws);
    assert!(stored(&ws, id).contains(&webp));
}

/// The manifests of an upload reach the server before the original, and a receipt is stored after the
/// whole batch. A thumbnail lost in between is not made anew, by the next upload or a run, because a
/// receiver refuses two chains of one tier.
#[test]
fn an_upload_cut_before_its_receipt_begins_no_second_chain() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    // The server took the manifests of this one, and then the upload was cut.
    let cut = ws.upload_bundle(&id).unwrap();
    assert_eq!(cut.derivative_manifests.len(), both_tiers().len());
    assert!(!ws.create_is_receipted(&id));
    let before = stored(&ws, id);
    tear_thumbnail(&ws, id, "jpg");

    let again = ws.upload_bundle(&id).unwrap();
    let is_the_same = |m: &Vec<u8>| cut.derivative_manifests.contains(m);
    assert!(again.derivative_manifests.iter().all(is_the_same));
    assert_eq!(stored(&ws, id), before);

    run(&ws);
    let after = stored(&ws, id);
    assert_eq!(after[..before.len()], before, "the chain goes on");
    assert!(after.len() > before.len() && is_linked(&ws, album, id, &after));

    // The record of derivatives is lost too: the upload begins no chain either.
    fs::remove_file(record_of(&ws, &id)).unwrap();
    assert_eq!(sent(&ws.upload_bundle(&id).unwrap()), []);
}

/// A photo that may be sent and lost its record of derivatives gets no new chain, which could be a
/// second one. Once the feed is read and lists none of a tier, that tier is begun and sent.
#[test]
fn nothing_is_signed_after_a_lost_record_until_the_feed_lists_none() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    let withheld = MissingDerivatives {
        maybe_sent: 1,
        ..MissingDerivatives::default()
    };
    let lose = |ws: &Workspace| {
        fs::remove_file(record_of(ws, &id)).unwrap();
        assert_eq!(run(ws), withheld);
        assert_eq!(sent(&ws.upload_bundle(&id).unwrap()), []);
        assert_eq!(stored(ws, id), []);
    };
    ws.upload_bundle(&id).unwrap();
    lose(&ws);
    ws.note_sent([id]);
    assert_eq!(run(&ws), withheld);
    // A check does not name a command that would make nothing.
    let checked = ws.derivatives_to_make(true);
    assert_eq!((checked.photos, checked.maybe_sent), (0, 1));

    // The feed lists the thumbnail and no preview. The new record must not pass for the lost one.
    ws.note_listed(id, [DerivativeRole::Thumbnail]);
    let bundle = ws.upload_bundle(&id).unwrap();
    assert_eq!(sent(&bundle), one_tier(DerivativeRole::Preview));
    assert!(is_linked(&ws, album, id, &stored(&ws, id)));
    ws.note_sent([id]);
    assert_eq!(run(&ws), withheld);
    assert_eq!(sent(&ws.upload_bundle(&id).unwrap()), sent(&bundle));

    // That bundle may have arrived, so what the feed listed before it no longer counts.
    lose(&ws);

    // The feed lists neither.
    ws.note_listed(id, []);
    let bundle = ws.upload_bundle(&id).unwrap();
    assert_eq!(sent(&bundle), both_tiers());
    assert!(is_linked(&ws, album, id, &stored(&ws, id)));
    assert_eq!(run(&ws).complete, 1);
}

/// A thumbnail begun beside a preview that others have would make a record that passes for a whole
/// one, and a preview begun after it would be a second one.
#[test]
fn no_thumbnail_is_begun_beside_a_lost_preview() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    ws.upload_bundle(&id).unwrap();
    fs::remove_file(record_of(&ws, &id)).unwrap();
    ws.note_listed(id, [DerivativeRole::Preview]);
    assert_eq!(sent(&ws.upload_bundle(&id).unwrap()), []);
    assert_eq!(run(&ws).maybe_sent, 1);
}

/// Photos that never left the library get all their pictures back, whatever became of the folder.
#[test]
fn a_library_that_was_never_uploaded_gets_every_picture_back() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let ids = [40, 41, 42].map(|height| {
        let photo = jpeg(3200, height, None);
        import(&mut ws, album, dir.path(), &format!("{height}.jpg"), &photo)
    });
    assert_eq!(run(&ws).previews, 3);
    for id in ids {
        let folder = pictures_of(&ws, &id);
        if folder.exists() {
            fs::remove_dir_all(folder).unwrap();
        }
    }

    let report = run(&ws);
    assert_eq!((report.thumbnails, report.previews), (3, 3), "{report:?}");
    assert_eq!((report.maybe_sent, report.failed.len()), (0, 0));
    for id in ids {
        for role in [DerivativeRole::Thumbnail, DerivativeRole::Preview] {
            assert!(ws.stored_derivative(&id, role).unwrap().is_some());
        }
        assert!(is_linked(&ws, album, id, &stored(&ws, id)));
        assert_eq!(sent(&ws.upload_bundle(&id).unwrap()), both_tiers());
    }
}

/// The feed says that a photo has no thumbnail there, so a chain made for it is the first.
#[test]
fn a_tier_the_feed_does_not_list_is_begun_as_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = without_codecs(|| import(&mut ws, album, dir.path(), "a.jpg", &large()));
    ws.note_listed(id, []);
    run(&ws);
    assert!(is_linked(&ws, album, id, &stored(&ws, id)));
    assert_eq!(sent(&ws.upload_bundle(&id).unwrap()), both_tiers());
}

/// A photo the feed lists or that was handed to another device counts as sent without a receipt or a
/// bundle this library remembers.
#[test]
fn a_photo_known_to_be_sent_begins_no_second_chain() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    tear_thumbnail(&ws, id, "jpg");
    let anew = |ws: &Workspace| {
        ws.lacks(
            &ws.assets[&id],
            &ws.derivative_record(&ws.assets[&id]).unwrap(),
        )
        .anew
    };
    assert_eq!(anew(&ws), [DerivativeRole::Thumbnail]);

    ws.note_sent([id]);
    assert_eq!(anew(&ws), []);
    let before = stored(&ws, id);
    ws.upload_bundle(&id).unwrap();
    assert_eq!(stored(&ws, id), before);
}

/// An import flushes no derivative. A bundle does so with all it carries before it is given out.
#[test]
fn a_bundle_flushes_the_pictures_it_carries_and_their_record() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    FLUSHED.take();
    ws.upload_bundle(&id).unwrap();
    let mut flushed = FLUSHED.take();
    flushed.sort();
    let names = files(&ws, id).into_keys();
    let mut all: Vec<PathBuf> = names.map(|name| place(&ws, &id, &name)).collect();
    all.sort();
    assert_eq!(flushed, all);
}

/// A photo whose thumbnail, or the record of it, a power cut left short is uploaded with both tiers.
#[test]
fn a_first_upload_makes_a_torn_thumbnail_again() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let names = {
        let id = import(&mut ws, album, dir.path(), "first.jpg", &large());
        let stem = id.simple().to_string();
        let names = files(&ws, id).into_keys();
        names
            .map(|name| name.replace(&stem, ""))
            .collect::<Vec<_>>()
    };
    assert_eq!(names.len(), encoded_formats().len() + 1);
    let mut height = 41;
    for name in &names {
        for left in [Some(0), Some(2), None] {
            let photo = jpeg(3200, height, None);
            height += 1;
            let id = import(&mut ws, album, dir.path(), &format!("{height}.jpg"), &photo);
            let at = place(&ws, &id, &format!("{}{name}", id.simple()));
            let bytes = fs::read(&at).unwrap();
            match left {
                Some(part) => {
                    let end = bytes.len().checked_div(part).unwrap_or(0);
                    fs::write(&at, &bytes[..end]).unwrap();
                }
                None => fs::remove_file(&at).unwrap(),
            }
            let bundle = ws.upload_bundle(&id).unwrap();
            assert!(is_both_tiers_once(sent(&bundle)), "{name} {left:?}");
            assert_eq!(bundle.derivative_manifests.len(), both_tiers().len());
            let stored = stored(&ws, id);
            assert!(is_linked(&ws, album, id, &stored), "{name} {left:?}");
        }
    }
}

/// A photo that goes to a server takes the preview along that its import left for later.
#[test]
fn a_first_upload_carries_the_preview() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    let bundle = ws.upload_bundle(&id).unwrap();
    assert_eq!(sent(&bundle), both_tiers());
    assert_eq!(bundle.derivative_manifests.len(), both_tiers().len());
}

/// A server that has the photo took its derivatives with the create, so none is made after that.
#[test]
fn an_upload_makes_no_preview_of_a_photo_with_a_receipt() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    // Recording the receipt builds a bundle too, which would make the preview first.
    without_codecs(|| record_receipt(&ws, id));
    let before = files(&ws, id);
    assert_eq!(held(&ws, id), one_tier(DerivativeRole::Thumbnail));

    let bundle = ws.upload_bundle(&id).unwrap();
    assert_eq!(sent(&bundle), one_tier(DerivativeRole::Thumbnail));
    assert_eq!(files(&ws, id), before, "nothing is made");
}

/// An original that this build no longer decodes, though a thumbnail was made of it, is uploaded
/// with that thumbnail alone.
#[test]
fn an_upload_goes_on_without_a_preview_that_cannot_be_made() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let good = import(&mut ws, album, dir.path(), "good.jpg", &large());
    let broken = import(&mut ws, album, dir.path(), "broken.jpg", &large()[..200]);
    let of_tier = |role| {
        let mut lacks = everything();
        lacks.wanted.retain(|(tier, _)| tier.role() == role);
        lacks
    };
    let thumbnail = ws.job(&ws.assets[&good], of_tier(DerivativeRole::Thumbnail));
    let Made::Encoded(thumbnail) = thumbnail.work(&()) else {
        panic!("the good photo gives a thumbnail");
    };
    ws.keep_encoded(
        &ws.assets[&broken],
        DerivativeRecord::default(),
        &[],
        thumbnail,
    )
    .unwrap();
    let preview = ws.job(&ws.assets[&broken], of_tier(DerivativeRole::Preview));
    assert!(matches!(preview.work(&()), Made::Failed(_)));
    let before = files(&ws, broken);

    let bundle = ws.upload_bundle(&broken).unwrap();
    assert_eq!(sent(&bundle), one_tier(DerivativeRole::Thumbnail));
    assert_eq!(files(&ws, broken), before, "nothing is made");
}

/// A preview that cannot be written costs the preview and not the upload. Once it can be, the next
/// upload carries it.
#[test]
fn an_upload_goes_on_without_a_preview_that_cannot_be_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    // An error of the disk, as far as a test can make one: no file replaces a folder.
    let derivatives = pictures_of(&ws, &id);
    let in_the_way: Vec<PathBuf> = DerivativeFormat::STILL_DELIVERY_ORDER
        .into_iter()
        .filter_map(DerivativeFormat::extension)
        .map(|ext| derivatives.join(format!("{}.preview.{ext}", id.simple())))
        .collect();
    for path in &in_the_way {
        fs::create_dir(path).unwrap();
    }

    let bundle = ws.upload_bundle(&id).unwrap();
    assert_eq!(sent(&bundle), one_tier(DerivativeRole::Thumbnail));
    assert_eq!(held(&ws, id), one_tier(DerivativeRole::Thumbnail));

    for path in &in_the_way {
        fs::remove_dir(path).unwrap();
    }
    assert_eq!(sent(&ws.upload_bundle(&id).unwrap()), both_tiers());
}

/// Only this device's own photos: the derivatives of another's belong to the chain it began.
#[test]
fn a_photo_of_another_device_is_left_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    ws.account.device.device_id = Uuid::now_v7();
    let report = run(&ws);
    assert_eq!((report.elsewhere, report.made), (1, 0));
    assert_eq!(held(&ws, id).len(), encoded_formats().len());
}

/// A guest's AVIF is made nothing of in a build whose host would decode it. Another file of a guest,
/// and the user's own AVIF, are.
#[test]
fn a_guests_avif_reaches_no_platform_decoder() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &large());
    let avif = avif(64);
    let work = |bytes: &[u8], ext: &str, from_guest| {
        let original = dir.path().join(format!("original.{ext}"));
        fs::write(&original, bytes).unwrap();
        let job = Job {
            asset_id: id,
            original,
            ext: ext.to_owned(),
            signed: hash::hash_bytes(bytes),
            from_guest,
            lacks: everything(),
        };
        job.work(&())
    };
    let refused = matches!(work(&avif, "avif", true), Made::NoCodec);
    assert_eq!(refused, StillFormat::Avif.needs_platform_decoder());
    assert!(matches!(work(&avif, "avif", false), Made::Encoded(_)));
    assert!(matches!(work(&large(), "jpg", true), Made::Encoded(_)));
}

/// The user's own AVIF in a second album gets back what it lost, in every build, though its key is
/// wrapped there like a guest's. A guest's gets it, in any album, only where no platform decoder
/// would read it.
#[test]
fn an_avif_of_ones_own_in_a_second_album_is_told_from_a_guests() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let trip = ws.create_album("Trip").unwrap();
    let own = import_avif(&mut ws, album);
    let own_in_trip = ws.add_to_album(&own, trip).unwrap().asset_id;
    let guests = adopt_avif(&mut ws, album);
    let guests_in_trip = ws.add_to_album(&guests, trip).unwrap().asset_id;
    let all = held(&ws, own);

    for id in [own, own_in_trip, guests, guests_in_trip] {
        for name in files(&ws, id).into_keys() {
            fs::remove_file(place(&ws, &id, &name)).unwrap();
        }
        assert_eq!(held(&ws, id), []);
    }

    let report = run(&ws);
    let withheld = StillFormat::Avif.needs_platform_decoder();
    let made = if withheld { 2 } else { 4 };
    let expected = MissingDerivatives {
        made,
        thumbnails: made,
        previews: made,
        no_codec: 4 - made,
        ..MissingDerivatives::default()
    };
    assert_eq!(report, expected);
    for id in [own, own_in_trip] {
        assert_eq!(held(&ws, id), all);
        assert_eq!(ws.verify(&id).unwrap(), VerifyOutcome::Accept);
    }
    for id in [guests, guests_in_trip] {
        let theirs = if withheld { Vec::new() } else { all.clone() };
        assert_eq!(held(&ws, id), theirs);
    }
}

/// An AVIF of the user's own, 512 pixels wide, with the record that an earlier build left: the
/// `original` marker for the preview, and for the thumbnail too if `small`, as for a photo of 256.
fn with_void_markers(ws: &mut Workspace, album: Uuid, small: bool) -> Uuid {
    let id = import_avif(ws, album);
    assert!(is_both_tiers_once(held(ws, id)), "an import makes both now");
    let manifests = stored(ws, id).into_iter().map(|manifest| {
        if manifest.core.role == DerivativeRole::Thumbnail && !small {
            return manifest;
        }
        let mut core = manifest.core;
        core.format = DerivativeFormat::Original.mime().to_owned();
        let write_tier = ws.album(&album).unwrap().write_tier_signer().unwrap();
        core.sign(ws.device_signer.as_ref(), write_tier).unwrap()
    });
    let record = cbor::to_canonical_vec(&manifests.collect::<Vec<_>>()).unwrap();
    for name in files(ws, id).into_keys() {
        if name.contains(".preview.") || (small && name.contains(".thumbnail.")) {
            fs::remove_file(place(ws, &id, &name)).unwrap();
        }
    }
    fs::write(record_of(ws, &id), record).unwrap();
    id
}

/// An earlier build took a small original for its own tier whatever its format. That counts as missing
/// where not every client shows the format: a check says so, and a run or the first upload makes it.
#[test]
fn a_marker_on_a_photo_not_every_client_shows_counts_as_missing() {
    for small in [false, true] {
        for by_upload in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (mut ws, album) = workspace(&dir.path().join("library"));
            let id = with_void_markers(&mut ws, album, small);
            let found = ws.derivatives_to_make(false);
            let missing = (found.thumbnails_missing, found.previews_missing);
            assert_eq!(missing, (usize::from(small), 1));

            if !by_upload {
                let report = run(&ws);
                assert_eq!((report.made, report.maybe_sent), (1, 0));
                assert_eq!(report.thumbnails, usize::from(small));
            }
            assert!(is_both_tiers_once(sent(&ws.upload_bundle(&id).unwrap())));
            assert!(is_both_tiers_once(held(&ws, id)), "no marker is left");
            assert!(is_linked(&ws, album, id, &stored(&ws, id)));
            assert_eq!(run(&ws).complete, 1);
        }
    }
}

/// A server may have the marker of an early build at the start of the chain. So a photo that may have
/// been sent gets the tier only once the feed lists the photo without it, and its record only grows.
#[test]
fn a_marker_that_may_have_been_sent_waits_for_the_feed() {
    for small in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut ws, album) = workspace(&dir.path().join("library"));
        let id = with_void_markers(&mut ws, album, small);
        let before = stored(&ws, id);
        let listed = before.iter().map(|m| m.core.role);
        ws.note_sent([id]);
        assert_eq!(run(&ws).maybe_sent, 1);
        ws.note_listed(id, listed);
        assert_eq!(run(&ws).maybe_sent, 1);
        ws.upload_bundle(&id).unwrap();
        assert_eq!(stored(&ws, id), before);

        let has = if small {
            vec![]
        } else {
            vec![DerivativeRole::Thumbnail]
        };
        ws.note_listed(id, has);
        assert_eq!(run(&ws).previews, 1);
        let after = stored(&ws, id);
        assert_eq!(after[..before.len()], before);
        let (_, pictures): (Vec<_>, Vec<_>) = after.into_iter().partition(is_original_marker);
        assert!(is_linked(&ws, album, id, &pictures));
        assert!(is_both_tiers_once(sent(&ws.upload_bundle(&id).unwrap())));
        assert_eq!(run(&ws).complete, 1);
    }
}

/// The marker of a small photo that every client shows still stands.
#[test]
fn a_marker_on_a_small_jpeg_stands() {
    let dir = tempfile::tempdir().unwrap();
    let (mut ws, album) = workspace(&dir.path().join("library"));
    let id = import(&mut ws, album, dir.path(), "a.jpg", &jpeg(200, 40, None));
    let before = stored(&ws, id);
    assert!(before.len() == 2 && before.iter().all(is_original_marker));
    assert_eq!(run(&ws).complete, 1);
    assert_eq!(ws.derivatives_to_make(true).photos, 0);
    assert_eq!(stored(&ws, id), before);
}

/// A check counts what a run would make, tells a torn picture from one never made, and reads no
/// picture unless it is to read everything.
#[test]
fn a_check_counts_what_a_run_would_make() {
    let lib = tempfile::TempDir::new().unwrap();
    let src = tempfile::TempDir::new().unwrap();
    let (mut ws, album) = workspace(lib.path());
    let photo = import(&mut ws, album, src.path(), "photo.jpg", &large());
    import(&mut ws, album, src.path(), "clip.mp4", b"no picture");
    let counted = |ws: &Workspace, content| {
        let found = ws.derivatives_to_make(content);
        (
            found.photos,
            (found.thumbnails_missing, found.thumbnails_torn),
            (found.previews_missing, found.previews_torn),
        )
    };
    assert_eq!(counted(&ws, false), (1, (0, 0), (1, 0)), "it is for later");
    run(&ws);
    assert_eq!(counted(&ws, true), (0, (0, 0), (0, 0)));

    let dir = pictures_of(&ws, &photo);
    let named = |tier: &str| -> Vec<PathBuf> {
        let start = format!("{}.{tier}.", photo.simple());
        let pictures = files(&ws, photo).into_keys();
        let pictures = pictures.filter(|name| name.starts_with(&start));
        pictures.map(|name| dir.join(name)).collect()
    };
    let preview = &named("preview")[0];
    let size = fs::metadata(preview).unwrap().len();
    fs::write(preview, vec![0; usize::try_from(size).unwrap()]).unwrap();
    for thumbnail in named("thumbnail") {
        fs::write(thumbnail, b"").unwrap();
    }
    assert_eq!(counted(&ws, false), (1, (0, 1), (0, 0)));
    assert_eq!(counted(&ws, true), (1, (0, 1), (0, 1)));

    let bundle = record_of(&ws, &photo);
    fs::write(&bundle, b"").unwrap();
    assert_eq!(counted(&ws, false), (1, (1, 0), (1, 0)));
    run(&ws);
    assert_eq!(counted(&ws, true), (0, (0, 0), (0, 0)));

    fs::write(&bundle, b"?").unwrap();
    assert_eq!(counted(&ws, false), (1, (1, 0), (1, 0)), "damage is a loss");
    fs::remove_file(&bundle).unwrap();
    fs::create_dir(&bundle).unwrap();
    assert_eq!(ws.derivatives_to_make(false).unread, 1);
}
