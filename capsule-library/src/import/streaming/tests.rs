use std::cell::Cell;
use std::fs;
use std::path::Path;

use capsule_core::crypto::hash::Hash32;
use capsule_core::crypto::primitives::Argon2Params;
use capsule_core::domain::ImportMode;
use capsule_core::media::whole::Damage;
use capsule_core::metadata::AssetType;
use capsule_core::sidecar::CullFlag;
use jiff::Timestamp;
use tempfile::TempDir;
use uuid::Uuid;

use super::*;
use crate::import::folders::FolderAlbums;
use crate::import::importers::{
    ExtractedImport, ExtractedMetadata, FoldSource, GeoPoint, SourceEntry,
};
use crate::import::planner::{ImportConfig, plan};
use crate::import::progress::JoinKind;
use crate::import::scanner::scan;
use crate::library::{BlobRole, BlobVerdict, StorageVerdict, VerifierError};
use crate::lifecycle::Unwritable;

fn noop_event(_: StreamingEvent) {}

/// A workspace with fast Argon2 params + its default album created (as the executor tests do).
fn signed_workspace(dir: &Path) -> Workspace {
    let mut ws = Workspace::create_with_params(
        dir,
        b"passphrase",
        Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let default = ws.default_album_id();
    ws.create_album_with_id(default, "Imports").unwrap();
    ws
}

// ── Injected upload seam mocks ──────────────────────────────────────────────

/// Always accepts the upload — the connected steady state.
struct OkUploader;
impl AssetUploader for OkUploader {
    fn upload(&self, ws: &mut Workspace, asset: &StreamedImport) -> Result<(), UploadHalt> {
        // As the real one does, which tells an original that was released from a lost one.
        crate::lifecycle::record_receipt(ws, asset.asset_id);
        Ok(())
    }
}

/// Drops the connection on the Nth upload (1-based), accepting every other call. Models a
/// mid-stream disconnect.
struct DisconnectOnNth {
    n: u32,
    seen: Cell<u32>,
}
impl AssetUploader for DisconnectOnNth {
    fn upload(&self, ws: &mut Workspace, asset: &StreamedImport) -> Result<(), UploadHalt> {
        let seen = self.seen.get() + 1;
        self.seen.set(seen);
        if seen == self.n {
            Err(UploadHalt::Disconnected("socket closed".into()))
        } else {
            OkUploader.upload(ws, asset)
        }
    }
}

// ── Injected verify seam mock (the StorageVerifier) ────────────────────

/// Returns a canned verdict + receipt fact, building one safely-stored (or not) blob verdict
/// per declared hash so the gate's per-blob re-check is exercised.
struct MockVerifier {
    durable: bool,
    receipt: bool,
}
impl StorageVerifier for MockVerifier {
    fn verify(
        &self,
        asset_id: Uuid,
        blob_hashes: &[Hash32],
    ) -> Result<StorageVerdict, VerifierError> {
        let blobs = blob_hashes
            .iter()
            .map(|h| BlobVerdict {
                hash: *h,
                role: BlobRole::Original,
                stored: self.durable,
                indexed: self.durable,
                retrievable: self.durable,
                deep: Some(crate::library::DeepResult::Intact),
            })
            .collect();
        Ok(StorageVerdict {
            asset_id,
            durable: self.durable,
            blobs,
            checked_at: "2026-07-10T00:00:00Z".into(),
        })
    }

    fn receipt_verified(&self, _: Uuid, _: &[Hash32]) -> Result<bool, VerifierError> {
        Ok(self.receipt)
    }
}

fn write_sources(dir: &Path, n: usize) -> Vec<std::path::PathBuf> {
    (0..n)
        .map(|i| {
            let p = dir.join(format!("photo_{i}.jpg"));
            // Distinct contents so each is a distinct hash (no accidental dedup).
            fs::write(&p, format!("streamed jpeg content number {i}").into_bytes()).unwrap();
            p
        })
        .collect()
}

/// What a run had to keep is released by the next one: an original whose upload paused the window
/// and one the gate kept are both listed, go only through the gate, and leave the list with it.
/// An original imported the ordinary way is never on it.
#[test]
fn what_a_run_kept_is_released_by_the_next_and_nothing_else_is() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let sources = write_sources(src.path(), 3);
    let mut ws = signed_workspace(lib.path());
    let ordinary = ws.import_asset(ws.default_album_id(), &sources[0]).unwrap();
    let config = ImportConfig::default();
    let planned = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();
    let refusing = MockVerifier {
        durable: false,
        receipt: true,
    };
    let report = execute_streaming(
        &planned,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &DisconnectOnNth {
                n: 2,
                seen: Cell::new(0),
            },
            verifier: &refusing,
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();
    assert_eq!(report.retained_count(), 2);
    assert!(report.is_halted());

    let left = ws.unreleased_streamed().unwrap();
    assert_eq!(left.len(), 2);
    assert!(!left.contains(&ordinary));
    assert!(
        !ws.release_streamed_original(&refusing, left[0])
            .unwrap()
            .is_release()
    );
    assert_eq!(ws.unreleased_streamed().unwrap(), left, "still listed");
    assert!(ws.has_original(&left[0]));

    let holding = MockVerifier {
        durable: true,
        receipt: true,
    };
    for id in &left {
        assert!(
            ws.release_streamed_original(&holding, *id)
                .unwrap()
                .is_release()
        );
        assert!(!ws.has_original(id));
    }
    assert!(ws.unreleased_streamed().unwrap().is_empty());
    assert!(ws.has_original(&ordinary));
}

/// A process killed right after an import committed has listed it already, and one killed before
/// leaves an entry that names nothing and goes.
#[test]
fn an_original_is_listed_before_its_import_commits() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let sources = write_sources(src.path(), 1);
    let mut ws = signed_workspace(lib.path());
    let album = ws.default_album_id();
    let gone = src.path().join("gone.jpg");
    let mut import =
        |path: &Path| ws.import_asset_streaming(Uuid::now_v7(), album, path, Default::default());
    assert!(import(&gone).is_err());
    let imported = import(&sources[0]).unwrap();
    let list = crate::library::paths::streaming_dir(lib.path());
    assert_eq!(fs::read_dir(&list).unwrap().count(), 2);
    assert_eq!(ws.unreleased_streamed().unwrap(), [imported.asset_id]);
    assert_eq!(fs::read_dir(&list).unwrap().count(), 1);
}

/// Streaming release gating: a `durable` verdict + verified receipt releases each
/// local original (its owned-original row dropped, its file deleted) while the asset row
/// survives; a non-`durable` verdict leaves every local copy in place.
#[test]
fn streaming_release_gates_on_durable_verdict() {
    // ── Durable: every original is released. ───────────────────────────────
    {
        let src = TempDir::new().unwrap();
        let lib = TempDir::new().unwrap();
        write_sources(src.path(), 3);
        let mut ws = signed_workspace(lib.path());
        let plan = plan(
            &scan(&[src.path().to_path_buf()]).unwrap(),
            ws.db(),
            &ImportConfig::default(),
        )
        .unwrap();
        assert_eq!(plan.counts.to_import, 3);

        let verifier = MockVerifier {
            durable: true,
            receipt: true,
        };
        let report = execute_streaming(
            &plan,
            &mut ws,
            StreamingOptions {
                config: &ImportConfig::default(),
                source: &SourceMetadataIndex::empty(),
                uploader: &OkUploader,
                verifier: &verifier,
                headroom_margin: 0,
                cancel: &CancellationToken::new(),
            },
            noop_event,
        )
        .unwrap();

        assert_eq!(report.released_count(), 3, "all three released on durable");
        assert_eq!(report.retained_count(), 0);
        assert!(!report.is_halted());
        // The asset rows survive release (server-only, re-fetchable); the owned-original
        // representation rows are gone (bytes released) and the media files deleted.
        assert_eq!(ws.asset_ids().len(), 3);
        for id in ws.asset_ids() {
            let reps = ws.db().representations_for(&id.to_string()).unwrap();
            assert!(
                reps.is_empty(),
                "owned-original row should be dropped after release"
            );
        }
    }

    // ── Not durable: nothing is released; every local copy is retained. ────
    {
        let src = TempDir::new().unwrap();
        let lib = TempDir::new().unwrap();
        write_sources(src.path(), 3);
        let mut ws = signed_workspace(lib.path());
        let plan = plan(
            &scan(&[src.path().to_path_buf()]).unwrap(),
            ws.db(),
            &ImportConfig::default(),
        )
        .unwrap();

        let verifier = MockVerifier {
            durable: false,
            receipt: true,
        };
        let report = execute_streaming(
            &plan,
            &mut ws,
            StreamingOptions {
                config: &ImportConfig::default(),
                source: &SourceMetadataIndex::empty(),
                uploader: &OkUploader,
                verifier: &verifier,
                headroom_margin: 0,
                cancel: &CancellationToken::new(),
            },
            noop_event,
        )
        .unwrap();

        assert_eq!(
            report.released_count(),
            0,
            "a non-durable verdict releases nothing"
        );
        assert_eq!(report.retained_count(), 3);
        for o in &report.outcomes {
            assert_eq!(o.state, StreamedState::Retained(RetainReason::NotDurable));
        }
        // Local originals remain: owned-original rows present and the files still on disk.
        for id in ws.asset_ids() {
            let reps = ws.db().representations_for(&id.to_string()).unwrap();
            assert_eq!(reps.len(), 1, "owned original retained when not durable");
            assert!(
                Path::new(&reps[0].path).exists(),
                "retained file must stay on disk"
            );
        }
    }
}

/// Move-mode streaming release: the external source is deleted only on a durable verdict, and
/// retained otherwise (the verify-before-destroy rule per asset).
#[test]
fn streaming_move_source_released_only_on_durable() {
    // Durable → external source deleted.
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let sources = write_sources(src.path(), 1);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig {
        import_mode: ImportMode::Move,
        ..Default::default()
    };
    let plan_a = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();
    let report = execute_streaming(
        &plan_a,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();
    assert_eq!(report.released_count(), 1);
    assert!(
        !sources[0].exists(),
        "Move source deleted on durable release"
    );

    // Not durable → external source retained.
    let src2 = TempDir::new().unwrap();
    let lib2 = TempDir::new().unwrap();
    let sources2 = write_sources(src2.path(), 1);
    let mut ws2 = signed_workspace(lib2.path());
    let plan2 = plan(
        &scan(&[src2.path().to_path_buf()]).unwrap(),
        ws2.db(),
        &config,
    )
    .unwrap();
    execute_streaming(
        &plan2,
        &mut ws2,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: false,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();
    assert!(
        sources2[0].exists(),
        "Move source retained when not durable"
    );
}

/// Accepts every upload, and overwrites the Move source while it is in flight — a source
/// edited between its import and its release.
struct EditsSourceDuringUpload;
impl AssetUploader for EditsSourceDuringUpload {
    fn upload(&self, _: &mut Workspace, imported: &StreamedImport) -> Result<(), UploadHalt> {
        if let Some(src) = &imported.move_source {
            fs::write(src, b"edited while uploading").unwrap();
        }
        Ok(())
    }
}

/// The read-back half of invariant 7 holds in streaming mode too: a source that no longer
/// hashes to the signed original is kept on full custody, and so is the local original —
/// the one copy of what was imported known to be intact.
#[test]
fn streaming_keeps_a_move_source_that_fails_the_read_back() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let sources = write_sources(src.path(), 1);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig {
        import_mode: ImportMode::Move,
        ..Default::default()
    };
    let plan_result = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();

    let report = execute_streaming(
        &plan_result,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &EditsSourceDuringUpload,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();

    assert_eq!(report.released_count(), 0);
    assert_eq!(
        report.outcomes[0].state,
        StreamedState::Retained(RetainReason::ReadBackMismatch)
    );
    assert_eq!(fs::read(&sources[0]).unwrap(), b"edited while uploading");
    let asset = report.outcomes[0].asset_id.unwrap();
    assert!(
        ws.read_plaintext(&asset).is_ok(),
        "the local original is kept too"
    );
}

/// Streaming halt-on-disconnect: dropping the connection mid-stream stops the window
/// from admitting new source files (bounded local growth), and a reconnect run re-derives the
/// remaining work without re-importing completed assets.
#[test]
fn streaming_halts_on_disconnect_then_resumes_without_reimport() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_sources(src.path(), 3);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig::default();

    // Disconnect on the 2nd upload: asset #1 imports+releases, asset #2 imports then the
    // window pauses, asset #3 is never admitted.
    let uploader = DisconnectOnNth {
        n: 2,
        seen: Cell::new(0),
    };
    let plan1 = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();
    assert_eq!(plan1.counts.to_import, 3);

    let report = execute_streaming(
        &plan1,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &uploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();

    assert_eq!(
        report.halted,
        Some(StreamHalt::Disconnected("socket closed".into())),
        "the window halts on disconnect"
    );
    assert_eq!(
        report.released_count(),
        1,
        "the first asset uploaded+released before the drop"
    );
    assert_eq!(
        report.retained_count(),
        1,
        "the in-flight asset is retained locally"
    );
    // Bounded local growth: only the two admitted assets ever entered the library; the third
    // source file was never imported.
    assert_eq!(
        ws.asset_ids().len(),
        2,
        "no unbounded local growth past the window"
    );

    // ── Reconnect: re-derive the plan and resume. ───────────────────────────
    // The run finds the two already-imported assets in the index (by hash) and skips them; only
    // the never-admitted third file is imported now.
    let plan2 = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();

    let report2 = execute_streaming(
        &plan2,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();
    assert!(!report2.is_halted());
    assert_eq!(report2.released_count(), 1, "the resumed file completes");
    let skipped = report2.outcomes.iter();
    let skipped = skipped.filter(|o| o.state == StreamedState::Duplicate);
    assert_eq!(skipped.count(), 2, "completed assets are skipped");
    // Exactly one new import happened (2 → 3): completed assets were not re-imported.
    assert_eq!(ws.asset_ids().len(), 3);
}

/// The minimum-headroom hard error: when the largest single asset cannot fit within available
/// space (here forced with an impossibly large headroom margin), the run fails *before* any
/// file is imported.
#[test]
fn insufficient_headroom_is_a_hard_error_before_import() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_sources(src.path(), 1);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig::default();
    let plan = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();

    // A headroom margin larger than any real volume forces the largest-asset check to fail.
    let err = execute_streaming(
        &plan,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: u64::MAX,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap_err();

    assert!(
        matches!(err, StreamingError::InsufficientHeadroom { .. }),
        "expected a hard headroom error, got {err:?}"
    );
    // Nothing was imported — the failure surfaced at pre-flight.
    assert_eq!(
        ws.asset_ids().len(),
        0,
        "no file imported when headroom is insufficient"
    );
}

/// **Staged × streaming exclusion (by construction).** A run configured with the
/// [`UploadPolicy::Staged`](crate::import::UploadPolicy) policy can never
/// enter the streaming window: `execute_streaming` refuses it *before* any file
/// is imported, mirroring the planner's confirmation-time rejection. (SSoT:
/// transfer upload doc — staged uploads are mutually exclusive with streaming.)
#[test]
fn staged_policy_cannot_enter_the_streaming_window() {
    use capsule_core::import::upload::{StagedStreamingConflict, UploadPolicy};

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_sources(src.path(), 2);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig {
        upload_policy: UploadPolicy::Staged,
        ..Default::default()
    };
    let plan = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();

    let err = execute_streaming(
        &plan,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap_err();

    assert!(
        matches!(
            err,
            StreamingError::StagedPolicyConflict(StagedStreamingConflict)
        ),
        "a staged policy must be refused before the window, got {err:?}"
    );
    // The refusal is before any import — no local growth, no partial run.
    assert_eq!(
        ws.asset_ids().len(),
        0,
        "no file imported when the staged policy is refused"
    );
}

// ── Third-party enrichment through the window ───────────────────────
//
// The adapter's folded metadata reaches the signed sidecar through the streaming window
// exactly as through the *bulk* executor — a streamed Takeout import must not silently
// discard what the adapter recovered. These two tests are the contract for that:
//
// - `a_streamed_import_carries_the_exporter_metadata_into_the_signed_sidecar` — a file the
//   index covers lands its exporter caption, favorite rating, album tags, capture time and
//   GPS inside the signed sidecar, and still verifies.
// - `a_streamed_import_the_index_does_not_cover_is_unenriched` — the plain-filesystem
//   arm: the wrapper's empty index leaves every enriched register at its default.

/// One entry covering `path` with a full exporter record.
fn covering_index(path: &Path) -> SourceMetadataIndex {
    let entry = SourceEntry {
        candidate: ImportCandidate {
            source_paths: vec![path.to_path_buf()],
            detected_type: AssetType::Photo,
            stack_type: None,
            detection_method: None,
            detection_key: None,
            members: vec![(path.to_path_buf(), MemberRole::Primary)],
        },
        metadata: ExtractedMetadata {
            taken_time: Timestamp::from_second(1_609_502_400)
                .ok()
                .map(crate::exif::ResolvedCapture::outside),
            taken_time_source: FoldSource::Exporter,
            gps: Some(GeoPoint {
                lat: 21.3,
                lon: -157.8,
            }),
            gps_source: FoldSource::Exporter,
            description: Some("Snowy morning".into()),
            favorite: true,
            albums: vec!["Vacation 2021".to_string()],
            ..ExtractedMetadata::default()
        },
    };
    SourceMetadataIndex::from_extracted(&ExtractedImport {
        entries: vec![entry],
        ..ExtractedImport::default()
    })
}

/// Stream-import everything under `src` with `index` attached. The verifier withholds the
/// `durable` verdict on purpose: release deletes the local original, and the enrichment
/// assertions below end with a full `verify_asset` pass, which needs those bytes. The window
/// itself — import → upload → verify → gate — runs in full either way.
fn stream_with(index: &SourceMetadataIndex, src: &Path, ws: &mut Workspace) -> StreamingReport {
    let scanned = scan(&[src.to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &ImportConfig::default()).unwrap();
    stream_plan(&planned, index, ws, noop_event)
}

/// [`stream_with`], of a plan that was made.
pub(crate) fn stream_plan(
    plan: &ImportActionPlan,
    index: &SourceMetadataIndex,
    ws: &mut Workspace,
    on_event: impl Fn(StreamingEvent),
) -> StreamingReport {
    execute_streaming(
        plan,
        ws,
        StreamingOptions {
            config: &ImportConfig::default(),
            source: index,
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: false,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        on_event,
    )
    .unwrap()
}

/// Pipeline T2: files of a size that may be a copy are not refused up front. The window pauses at the
/// first that has no room, comes to no other, and the next run goes on.
#[test]
fn a_streamed_run_pauses_at_the_file_that_has_no_room() {
    use crate::import::steady::faults::bytes_read;
    use crate::library::space::room;

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib.path());
    // The library has a file of each size, and the run has no two of one, so each is read in turn.
    let held = lib.path().join("held.bin");
    for (name, len) in [("1.bin", 101), ("2.bin", 102), ("3.bin", 103)] {
        fs::write(src.path().join(name), vec![1; len]).unwrap();
        fs::write(&held, vec![2; len]).unwrap();
        ws.import_asset(ws.default_album_id(), &held).unwrap();
    }
    let index = SourceMetadataIndex::empty();
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &ImportConfig::default()).unwrap();
    let second = planned.actions[1].0.primary_path();
    let needed = fs::metadata(second).unwrap().len();
    room::say(lib.path(), 200);
    let report = stream_plan(&planned, &index, &mut ws, |event| {
        if matches!(event, StreamingEvent::Imported { .. }) {
            room::say(lib.path(), 99);
        }
    });
    let space = NotEnoughSpace {
        needed,
        available: 99,
        no_more_files: false,
    };
    assert_eq!(report.halted, Some(StreamHalt::NoSpace(space)));
    assert_eq!(report.outcomes.len(), 1, "{:?}", report.outcomes);
    assert_eq!(ws.asset_ids().len(), 3 + 1);
    let (last, _) = planned.actions.last().unwrap();
    assert_eq!(bytes_read(last.primary_path()), 0, "not come to");

    room::say(lib.path(), 1 << 30);
    let rest = stream_with(&index, src.path(), &mut ws);
    assert_eq!(rest.halted, None);
    assert_eq!(ws.asset_ids().len(), 3 + 3);
}

#[test]
fn a_streamed_import_carries_the_exporter_metadata_into_the_signed_sidecar() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let photo = src.path().join("photo_0.jpg");
    fs::write(&photo, b"streamed bytes with no exif of their own").unwrap();
    let mut ws = signed_workspace(lib.path());

    let report = stream_with(&covering_index(&photo), src.path(), &mut ws);
    assert_eq!(report.retained_count(), 1, "the window ran the whole step");

    let id = ws.asset_ids().into_iter().next().expect("one asset");
    let sidecar = &ws.asset(&id).expect("asset").sidecar;

    assert_eq!(
        sidecar.caption.get().map(String::as_str),
        Some("Snowy morning"),
        "the exporter description must survive the streaming window"
    );
    assert_eq!(
        sidecar.rating.get(),
        Some(&crate::import::enrichment::FAVORITE_RATING)
    );
    assert!(sidecar.tags_user.value().contains("Vacation 2021"));
    assert_eq!(
        sidecar
            .capture_timestamp
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second(),
        1_609_502_400,
        "these bytes carry no EXIF, so the exporter's taken-time fills the gap"
    );
    let gps = sidecar.gps.as_ref().expect("the exporter's fix");
    assert_eq!((gps.lat, gps.lon), (21.3, -157.8));
    assert_eq!(
        gps.source,
        capsule_core::sidecar::sidecar_v1::GpsSource::Manual,
        "an exporter-sourced fix must not claim to be this file's EXIF"
    );

    // Enrichment happens inside the signed sidecar, so the asset must still verify.
    assert_eq!(
        ws.verify(&id).expect("verify"),
        capsule_core::crypto::verify_asset::VerifyOutcome::Accept
    );
}

/// The dates of a copy the source adapter made are not those of the photo.
#[test]
fn a_streamed_staged_copy_records_no_dates() {
    for staged_copies in [false, true] {
        let src = TempDir::new().unwrap();
        let lib = TempDir::new().unwrap();
        write_sources(src.path(), 1);
        let mut ws = signed_workspace(lib.path());
        let index = SourceMetadataIndex::from_extracted(&ExtractedImport {
            staged_copies,
            ..ExtractedImport::default()
        });
        stream_with(&index, src.path(), &mut ws);
        let id = ws.asset_ids().into_iter().next().expect("one asset");
        let sidecar = &ws.asset(&id).expect("asset").sidecar;
        assert_eq!(sidecar.source_times.is_none(), staged_copies);
    }
}

/// A streamed run attaches a photo's files as the bulk one does, whichever run brings them.
#[test]
fn a_streamed_file_is_attached_to_its_photo() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib.path());
    let none = SourceMetadataIndex::empty();
    for (new, bytes) in [("a.dop", "alone"), ("a.arw", "raw"), ("a.arw.dop", "later")] {
        fs::write(src.path().join(new), bytes).unwrap();
        stream_with(&none, src.path(), &mut ws);
    }
    let shown = ws.db().query_timeline(0, 10).unwrap();
    assert_eq!(shown.len(), 1, "the photo alone");
    let photo = shown[0].uuid.parse().unwrap();
    let files = ws.attached_files(&photo).into_iter();
    let names: Vec<_> = files.map(|file| file.name.unwrap()).collect();
    assert_eq!(names, ["a.arw.dop", "a.dop"]);
}

#[test]
fn a_streamed_import_the_index_does_not_cover_is_unenriched() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_sources(src.path(), 1);
    let mut ws = signed_workspace(lib.path());

    // The `execute_streaming` wrapper — the plain filesystem drive — passes an empty index.
    let plan = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &ImportConfig::default(),
    )
    .unwrap();
    execute_streaming(
        &plan,
        &mut ws,
        StreamingOptions {
            config: &ImportConfig::default(),
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();

    let id = ws.asset_ids().into_iter().next().expect("one asset");
    let sidecar = &ws.asset(&id).expect("asset").sidecar;
    assert_eq!(sidecar.caption.get(), None);
    assert_eq!(sidecar.rating.get(), None);
    assert!(sidecar.tags_user.value().is_empty());
    assert!(
        sidecar.gps.is_none(),
        "no exporter record and no EXIF means no fix at all"
    );
}

/// The window imports and uploads identical files once, and each other copy names the asset. When
/// the first cannot be imported, the next one is.
#[test]
fn identical_files_stream_once_and_a_failed_copy_is_replaced() {
    for first_fails in [false, true] {
        let src = TempDir::new().unwrap();
        let lib = TempDir::new().unwrap();
        for name in ["1.jpg", "2.jpg", "3.jpg"] {
            fs::write(src.path().join(name), b"one photo").unwrap();
        }
        let mut ws = signed_workspace(lib.path());
        let config = ImportConfig::default();
        let scanned = scan(&[src.path().to_path_buf()]).unwrap();
        let planned = plan(&scanned, ws.db(), &config).unwrap();
        if first_fails {
            fs::remove_file(planned.actions[0].0.primary_path()).unwrap();
        }
        let report = execute_streaming(
            &planned,
            &mut ws,
            StreamingOptions {
                config: &config,
                source: &SourceMetadataIndex::empty(),
                uploader: &OkUploader,
                verifier: &MockVerifier {
                    durable: true,
                    receipt: true,
                },
                headroom_margin: 0,
                cancel: &CancellationToken::new(),
            },
            noop_event,
        )
        .unwrap();

        let ids = ws.asset_ids();
        assert_eq!(ids.len(), 1);
        let mut outcomes = report.outcomes.iter();
        if first_fails {
            let failed = &outcomes.next().unwrap().state;
            assert!(
                matches!(failed, StreamedState::ImportFailed(_)),
                "{failed:?}"
            );
        }
        let rest: Vec<_> = outcomes.map(|o| (&o.state, o.asset_id)).collect();
        assert_eq!(rest[0], (&StreamedState::Released, Some(ids[0])));
        assert_eq!(rest.len(), if first_fails { 2 } else { 3 });
        for copy in &rest[1..] {
            assert_eq!(*copy, (&StreamedState::Duplicate, Some(ids[0])));
        }
    }
}

/// Metadata M2 in this drive mode: of identical files the earliest date is taken.
#[test]
fn a_streamed_file_is_dated_by_the_earliest_of_its_copies() {
    use crate::import::executor::tests::{assert_dated_by_the_earliest_copy, copies_of_one_photo};

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    copies_of_one_photo(src.path());
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig::default();
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    let report = execute_streaming(
        &planned,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            // Nothing is durable, so the original stays to be looked at.
            verifier: &MockVerifier {
                durable: false,
                receipt: false,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();
    assert!(report.outcomes[0].source_path.ends_with("stale.jpg"));
    let duplicates = report.outcomes.iter();
    let duplicates = duplicates.filter(|o| o.state == StreamedState::Duplicate);
    assert_eq!(duplicates.count(), 2);
    assert_dated_by_the_earliest_copy(&ws);
}

/// Pipeline R1 in this drive mode: each file is read once, copies included, and nothing stays in
/// staging.
#[test]
fn a_streamed_import_reads_each_source_file_once() {
    use crate::import::steady::faults::bytes_read;

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let files: [(&str, &[u8]); 4] = [
        ("a.jpg", b"a photo"),
        ("a.arw", b"the raw of a photo"),
        ("copy.jpg", b"a photo"),
        ("held.jpg", b"held already"),
    ];
    for (name, bytes) in files {
        fs::write(src.path().join(name), bytes).unwrap();
    }
    let mut ws = signed_workspace(lib.path());
    let elsewhere = lib.path().join("held elsewhere.jpg");
    fs::write(&elsewhere, b"held already").unwrap();
    let held = ws.import_asset(ws.default_album_id(), &elsewhere).unwrap();
    let config = ImportConfig::default();
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    let report = execute_streaming(
        &planned,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();
    assert_eq!(report.released_count(), 2);
    let duplicates = report.outcomes.iter();
    let duplicates = duplicates.filter(|o| o.state == StreamedState::Duplicate);
    let named: Vec<_> = duplicates.map(|o| o.asset_id).collect();
    assert_eq!(named.len(), 2);
    assert!(named.contains(&Some(held)));
    for (name, bytes) in files {
        let read = bytes_read(&src.path().join(name));
        assert_eq!(read, bytes.len() as u64, "{name}");
    }
    let staging = lib.path().join(".library/staging");
    assert_eq!(fs::read_dir(staging).unwrap().count(), 0);
}

/// Pipeline S11 in this drive mode, and a file that changes while it is read.
#[test]
fn a_streamed_run_stops_when_its_source_is_gone_and_refuses_a_changed_file() {
    use crate::import::steady::faults::{self, Op, fail};

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_sources(src.path(), 3);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig::default();
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    let in_order: Vec<_> = planned
        .actions
        .iter()
        .map(|(candidate, _)| candidate.primary_path())
        .collect();
    faults::edit_during_read(in_order[0], b"edited");
    fail(in_order[1], Op::Open, 100);
    fail(src.path(), Op::Stat, 4);
    let report = execute_streaming(
        &planned,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap();
    assert!(
        matches!(&report.outcomes[0].state, StreamedState::ImportFailed(why) if why.contains("changed")),
        "{:?}",
        report.outcomes[0]
    );
    let gone = SourceGone(src.path().to_path_buf(), Some(in_order[1].clone()));
    assert_eq!(report.halted, Some(StreamHalt::SourceGone(gone)));
    // The second may have been a copy of it, and was not read, so the run ends with the first.
    assert_eq!(report.outcomes.len(), 1);
    assert!(ws.asset_ids().is_empty());
}

/// An empty file is not uploaded in place of a photo, nor a duplicate of another empty one.
#[test]
fn a_streamed_run_leaves_empty_and_damaged_files_and_streams_those_beside_them() {
    let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = signed_workspace(lib_dir.path());
    let files: [(&str, &[u8]); 5] = [
        ("a.jpg", b""),
        ("a.arw", b"raw"),
        ("b.mp4", b""),
        ("c.heic", &[0; 9000]),
        ("d.mp4", b"\0\0\0\x10ftypisom\0\0\0\0\0\0\0\x63mdat"),
    ];
    write_newest_first(src.path(), &files);
    let report = stream(&mut ws, src.path());
    let state = |name: &str| {
        let of = report
            .outcomes
            .iter()
            .find(|o| o.source_path.ends_with(name));
        of.unwrap().state.clone()
    };
    assert_eq!(state("a.jpg"), StreamedState::Empty(EmptyFile::NoBytes));
    assert_eq!(state("b.mp4"), StreamedState::Empty(EmptyFile::NoBytes));
    assert_eq!(
        state("c.heic"),
        StreamedState::Empty(EmptyFile::OnlyZeros(9000))
    );
    let unfinished = DamagedFile::Itself(Damage::Unfinished);
    assert_eq!(state("d.mp4"), StreamedState::Damaged(unfinished));
    assert!(report.damaged.contains_key(&src.path().join("d.mp4")));
    assert_eq!(state("a.arw"), StreamedState::Released);
    assert_eq!(report.outcomes.len(), 5);
    assert_eq!(ws.asset_ids().len(), 1);
    assert!(src.path().join("b.mp4").exists());
}

/// Pipeline E11 in this drive mode: a run that is cancelled during a file finishes that file, comes
/// to no other, and the next run goes on.
#[test]
fn a_streamed_run_that_is_cancelled_finishes_the_file_in_hand() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_sources(src.path(), 3);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig::default();
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    let cancel = CancellationToken::new();
    let report = execute_streaming(
        &planned,
        &mut ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &cancel,
        },
        |event| {
            if matches!(event, StreamingEvent::Imported { .. }) {
                cancel.cancel();
            }
        },
    )
    .unwrap();
    assert_eq!(report.halted, Some(StreamHalt::Cancelled));
    let states: Vec<_> = report.outcomes.iter().map(|o| &o.state).collect();
    assert_eq!(states, [&StreamedState::Released]);
    assert_eq!(ws.asset_ids().len(), 1);

    let rest = stream_with(&SourceMetadataIndex::empty(), src.path(), &mut ws);
    assert_eq!(rest.halted, None);
    assert_eq!(ws.asset_ids().len(), 3);
}

/// The record does not depend on the drive mode: imported, a second copy, and a paused run.
#[test]
fn a_streamed_run_is_recorded_like_any_other() {
    use crate::import::record::{ImportRecords, RecordedOutcome, RunState};

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let sources = write_sources(src.path(), 1);
    fs::create_dir(src.path().join("again")).unwrap();
    fs::copy(&sources[0], src.path().join("again/copy.jpg")).unwrap();
    let mut ws = signed_workspace(lib.path());
    let index = SourceMetadataIndex::empty();
    stream_with(&index, src.path(), &mut ws);

    let cancel = CancellationToken::new();
    cancel.cancel();
    let config = ImportConfig::default();
    let plan = plan(
        &scan(&[src.path().to_path_buf()]).unwrap(),
        ws.db(),
        &config,
    )
    .unwrap();
    let verifier = MockVerifier {
        durable: true,
        receipt: true,
    };
    let options = StreamingOptions {
        config: &config,
        source: &index,
        uploader: &OkUploader,
        verifier: &verifier,
        headroom_margin: 0,
        cancel: &cancel,
    };
    execute_streaming(&plan, &mut ws, options, noop_event).unwrap();

    let records = ImportRecords::of(lib.path());
    let runs = records.run_ids().unwrap();
    let first = records.run(runs[0]).unwrap();
    assert_eq!(first.state, RunState::Completed);
    assert_eq!(first.counts()[&RecordedOutcome::Imported], 1);
    assert_eq!(first.counts()[&RecordedOutcome::Duplicate], 1);
    let asset = ws.asset_ids()[0];
    assert!(first.files.iter().all(|f| f.asset_id == Some(asset)));
    assert_eq!(records.run(runs[1]).unwrap().state, RunState::Stopped);
}

/// Rule J2 in the streaming window: a file whose line cannot be written is not imported and is
/// reported as failed, a move keeps its source, and the file after it goes on.
#[test]
fn a_streamed_file_that_cannot_be_recorded_is_not_imported() {
    use crate::import::record::tests::fail_write_after;
    use crate::import::record::{ImportRecords, RecordedOutcome};

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_sources(src.path(), 2);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig {
        import_mode: ImportMode::Move,
        ..Default::default()
    };
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let plan = plan(&scanned, ws.db(), &config).unwrap();
    let options = StreamingOptions {
        config: &config,
        source: &SourceMetadataIndex::empty(),
        uploader: &OkUploader,
        verifier: &MockVerifier {
            durable: true,
            receipt: true,
        },
        headroom_margin: 0,
        cancel: &CancellationToken::new(),
    };

    // The first line of the first file.
    fail_write_after(0);
    let report = execute_streaming(&plan, &mut ws, options, noop_event).unwrap();

    let [unrecorded, imported] = &report.outcomes[..] else {
        panic!("{:?}", report.outcomes);
    };
    assert!(
        matches!(unrecorded.state, StreamedState::ImportFailed(_)),
        "{unrecorded:?}"
    );
    assert_eq!(unrecorded.asset_id, None);
    assert!(unrecorded.source_path.exists(), "the source is kept");
    assert_eq!(imported.state, StreamedState::Released);
    assert_eq!(ws.asset_ids(), [imported.asset_id.unwrap()]);

    let records = ImportRecords::of(lib.path());
    let run = records.run(records.run_ids().unwrap()[0]).unwrap();
    assert_eq!(run.damaged_lines, 1);
    assert_eq!(run.counts()[&RecordedOutcome::Failed], 1);
    assert_eq!(run.counts()[&RecordedOutcome::Imported], 1);
}

/// A file the library already holds is recorded once, naming the asset that has its bytes, and the
/// new file beside it as imported.
#[test]
fn a_streamed_run_records_a_file_the_library_already_holds() {
    use crate::import::record::{ImportRecords, RecordedOutcome, RunState};

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_sources(src.path(), 1);
    let mut ws = signed_workspace(lib.path());
    let index = SourceMetadataIndex::empty();
    stream_with(&index, src.path(), &mut ws);
    let held = ws.asset_ids()[0];

    // The first of these is the file the run above imported.
    let sources = write_sources(src.path(), 2);
    let report = stream_with(&index, src.path(), &mut ws);
    let new = report
        .outcomes
        .iter()
        .find(|o| o.source_path == sources[1])
        .and_then(|o| o.asset_id)
        .unwrap();

    let records = ImportRecords::of(lib.path());
    let run_ids = records.run_ids().unwrap();
    assert_eq!(run_ids.len(), 2);
    let mut run = records.run(run_ids[1]).unwrap();
    assert_eq!(run.state, RunState::Completed);
    assert_eq!(run.damaged_lines, 0);
    run.files.sort_by(|a, b| a.path.cmp(&b.path));
    let lines: Vec<_> = run
        .files
        .iter()
        .map(|f| (&f.path, f.outcome, f.asset_id, f.sha256.clone()))
        .collect();
    let hash = |id| Some(ws.asset(&id).unwrap().sidecar.hash.to_hex());
    assert_eq!(
        lines,
        [
            (
                &sources[0],
                RecordedOutcome::Duplicate,
                Some(held),
                hash(held)
            ),
            (&sources[1], RecordedOutcome::Imported, Some(new), hash(new)),
        ]
    );
}

/// A file whose import fails is recorded as failed with the reason the report gives and no asset,
/// and the run still ends as completed.
#[test]
fn a_streamed_run_records_a_file_whose_import_fails() {
    use crate::import::record::{ImportRecords, RecordedOutcome, RunState};

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let sources = write_sources(src.path(), 1);
    let mut ws = signed_workspace(lib.path());
    let config = ImportConfig::default();
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let plan = plan(&scanned, ws.db(), &config).unwrap();
    // Gone after the plan, so its line is written and only its import fails.
    fs::remove_file(&sources[0]).unwrap();
    let options = StreamingOptions {
        config: &config,
        source: &SourceMetadataIndex::empty(),
        uploader: &OkUploader,
        verifier: &MockVerifier {
            durable: true,
            receipt: true,
        },
        headroom_margin: 0,
        cancel: &CancellationToken::new(),
    };
    let report = execute_streaming(&plan, &mut ws, options, noop_event).unwrap();
    let StreamedState::ImportFailed(reason) = &report.outcomes[0].state else {
        panic!("{:?}", report.outcomes);
    };

    let records = ImportRecords::of(lib.path());
    let run = records.run(records.run_ids().unwrap()[0]).unwrap();
    assert_eq!(run.state, RunState::Completed);
    assert_eq!(run.damaged_lines, 0);
    let [file] = &run.files[..] else {
        panic!("{:?}", run.files);
    };
    assert_eq!(file.path, sources[0]);
    assert_eq!(file.outcome, RecordedOutcome::Failed);
    assert_eq!(file.reason.as_ref(), Some(reason));
    assert_eq!(file.asset_id, None);
    assert_eq!(file.sha256, None);
}

/// The record names what the plan reported without importing: the notes of the source read, and the
/// files the plan could not read.
#[test]
fn a_streamed_run_records_the_notes_and_the_unreadable_files_of_its_plan() {
    use crate::import::record::tests::{
        assert_notes_and_unreadable_files_recorded, plan_with_notes_and_unreadable_files,
    };

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib.path());
    let plan = plan_with_notes_and_unreadable_files(src.path(), &ws);
    let options = StreamingOptions {
        config: &ImportConfig::default(),
        source: &SourceMetadataIndex::empty(),
        uploader: &OkUploader,
        verifier: &MockVerifier {
            durable: true,
            receipt: true,
        },
        headroom_margin: 0,
        cancel: &CancellationToken::new(),
    };

    execute_streaming(&plan, &mut ws, options, noop_event).unwrap();

    assert_notes_and_unreadable_files_recorded(src.path(), &ws);
}

/// Import `src` with its folders as albums through the window, after `spoil` changed the sources
/// that were planned.
fn stream_folders(ws: &mut Workspace, src: &Path, spoil: impl FnOnce()) -> StreamingReport {
    let sources = [src.to_path_buf()];
    let scanned = scan(&sources).unwrap();
    let config = ImportConfig {
        folders: Some(FolderAlbums::new(&scanned, &sources, &ws.albums()).unwrap()),
        cull: CullFlag::Pick,
        ..ImportConfig::default()
    };
    let planned = plan(&scanned, ws.db(), &config).unwrap();
    spoil();
    execute_streaming(
        &planned,
        ws,
        StreamingOptions {
            config: &config,
            source: &SourceMetadataIndex::empty(),
            uploader: &OkUploader,
            verifier: &MockVerifier {
                durable: true,
                receipt: true,
            },
            headroom_margin: 0,
            cancel: &CancellationToken::new(),
        },
        noop_event,
    )
    .unwrap()
}

/// Write `files` under `dir`, making their folders. An earlier one is newer, so it is planned first.
fn write_newest_first(dir: &Path, files: &[(&str, &[u8])]) {
    for (age, (name, bytes)) in (0..).zip(files) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1000 - age);
        let file = fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(at).unwrap();
    }
}

/// The window makes no album for a file that is gone by its turn.
#[test]
fn a_file_that_is_gone_makes_no_album_when_streamed() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_newest_first(src.path(), &[("a/1.jpg", b"one"), ("b/2.jpg", b"two")]);
    let mut ws = signed_workspace(lib.path());
    let report = stream_folders(&mut ws, src.path(), || {
        fs::remove_file(src.path().join("a/1.jpg")).unwrap();
    });
    assert_eq!(report.released_count(), 1);
    let mut names: Vec<String> = ws.albums().into_iter().map(|(_, name)| name).collect();
    names.sort();
    assert_eq!(names, ["Imports", "b"]);
}

/// The window stacks a pair that lies apart under one folder and together in another, in the album of
/// the one that has it together.
#[test]
fn a_streamed_pair_apart_in_one_album_is_stacked_by_its_copy() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let files: [(&str, &[u8]); 4] = [
        ("x/raw/1.arw", b"the raw"),
        ("x/jpg/1.jpg", b"the jpeg"),
        ("y/1.arw", b"the raw"),
        ("y/1.jpg", b"the jpeg"),
    ];
    write_newest_first(src.path(), &files);
    let mut ws = signed_workspace(lib.path());
    let report = stream_folders(&mut ws, src.path(), || ());
    assert_eq!(report.released_count(), 2);
    let stacks: Vec<_> = ws
        .asset_ids()
        .iter()
        .map(|id| ws.asset(id).unwrap())
        .map(|asset| {
            assert_eq!(ws.album_name(&asset.album_id), Some("y"));
            let stack = asset.sidecar.stack_membership.get();
            stack.and_then(Option::as_ref).map(|stack| stack.stack_id)
        })
        .collect();
    assert_eq!(stacks.len(), 2);
    assert!(stacks[0].is_some());
    assert_eq!(stacks[0], stacks[1]);
}

/// Streaming files into the albums of their folders and flags them as the bulk executor does.
#[test]
fn a_streamed_folder_becomes_an_album_and_its_files_have_the_flag() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    for (name, bytes) in [
        ("a/1.jpg", b"one"),
        ("a/2.jpg", b"two"),
        ("a/2.jpg.dop", b"dop"),
        ("3.jpg", b"333"),
    ] {
        let path = src.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let mut ws = signed_workspace(lib.path());
    let report = stream_folders(&mut ws, src.path(), || ());

    assert_eq!(report.released_count(), 4);
    for outcome in &report.outcomes {
        let id = outcome.asset_id.unwrap();
        // A file attached to a photo is not culled for itself.
        let attached = outcome.source_path.ends_with("2.jpg.dop");
        assert_eq!(ws.photo_of(&id).is_some(), attached);
        let flag = if attached {
            CullFlag::Neutral
        } else {
            CullFlag::Pick
        };
        assert_eq!(ws.cull_flag(&id), flag);
        let album = ws.asset(&id).unwrap().album_id;
        let expected = if outcome.source_path.ends_with("3.jpg") {
            "Imports"
        } else {
            "a"
        };
        assert_eq!(ws.album_name(&album), Some(expected));
    }
    assert_eq!(ws.albums().len(), 2);
}

/// Import `src` in the streaming window, with everything it uploads held by the server.
pub(crate) fn stream(ws: &mut Workspace, src: &Path) -> StreamingReport {
    let config = ImportConfig::default();
    let scanned = scan(&[src.to_path_buf()]).unwrap();
    let plan = plan(&scanned, ws.db(), &config).unwrap();
    let options = StreamingOptions {
        config: &config,
        source: &SourceMetadataIndex::empty(),
        uploader: &OkUploader,
        verifier: &MockVerifier {
            durable: true,
            receipt: true,
        },
        headroom_margin: 0,
        cancel: &CancellationToken::new(),
    };
    execute_streaming(&plan, ws, options, noop_event).unwrap()
}

/// Rule J3 in the streaming window.
#[test]
fn a_streamed_file_that_fails_after_it_was_written_is_settled_by_the_next_open() {
    use crate::import::record::tests::{allow_rows, refuse_rows};
    use crate::import::record::{ImportRecords, RecordedOutcome};

    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    write_sources(src.path(), 1);
    let mut ws = signed_workspace(lib.path());
    refuse_rows(&ws);
    let report = stream(&mut ws, src.path());
    assert!(
        matches!(report.outcomes[0].state, StreamedState::ImportFailed(_)),
        "{report:?}"
    );
    allow_rows(&ws);
    // It is held until then, so no copy of it is stored.
    let again = TempDir::new().unwrap();
    write_sources(again.path(), 1);
    let report = stream(&mut ws, again.path());
    assert_eq!(report.outcomes[0].state, StreamedState::Duplicate);
    drop(ws);

    let params = Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let ws = Workspace::open(lib.path(), b"passphrase", params).unwrap();
    let records = ImportRecords::of(lib.path());
    let mut runs = records.run_ids().unwrap();
    runs.sort();
    let run = records.run(runs[0]).unwrap();
    assert_eq!(run.files[0].outcome, RecordedOutcome::Imported);
    assert_eq!(ws.asset_ids(), [run.files[0].asset_id.unwrap()]);
}

/// Removes the staged copy of a file once its processing is announced.
struct TakesTheCopy {
    staging: std::path::PathBuf,
    stages: std::sync::Mutex<Vec<crate::import::ImportStage>>,
}

impl crate::import::StageObserver for TakesTheCopy {
    fn now(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    fn stage(&self, event: crate::import::StageEvent) {
        self.stages.lock().unwrap().push(event.stage);
        if event.stage == crate::import::ImportStage::Processing {
            for copy in fs::read_dir(&self.staging).unwrap() {
                fs::remove_file(copy.unwrap().path()).unwrap();
            }
        }
    }
}

/// A file read in its turn is announced before it is decoded: taken away between the two, it makes no
/// thumbnail.
#[test]
fn a_streamed_file_is_announced_before_it_is_read() {
    use crate::import::ImportStage::{Failed, Processing, Queued};

    let (src, lib) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let picture = crate::lifecycle::derivative_fixtures::jpeg(64, 48, None);
    fs::write(src.path().join("a.jpg"), picture).unwrap();
    let mut ws = signed_workspace(lib.path());
    let observer = std::sync::Arc::new(TakesTheCopy {
        staging: lib.path().join(".library/staging"),
        stages: std::sync::Mutex::default(),
    });
    ws.observe_import(Some(observer.clone()));

    let report = stream(&mut ws, src.path());

    assert!(
        matches!(report.outcomes[0].state, StreamedState::ImportFailed(_)),
        "{report:?}"
    );
    assert_eq!(
        *observer.stages.lock().unwrap(),
        [Queued, Processing, Failed]
    );
}

/// As without the window: what cannot be put with the photo beside it is named, and the same import
/// does it later.
#[test]
fn a_streamed_late_file_that_cannot_be_joined_is_named_and_joined_by_the_next_import() {
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib.path());
    write_newest_first(
        src.path(),
        &[("1.jpg", b"the jpeg"), ("2.dop", b"a sidecar")],
    );
    assert_eq!(stream(&mut ws, src.path()).released_count(), 2);
    let ids = ws.asset_ids();
    let broken: Vec<_> = ids.iter().map(|id| Unwritable::make(&ws, id)).collect();
    write_newest_first(src.path(), &[("1.arw", b"the raw"), ("2.arw", b"two")]);
    for released in [2, 0] {
        let report = stream(&mut ws, src.path());
        assert_eq!(report.released_count(), released);
        let named = |name: &str| {
            let path = src.path().join(name);
            let mut found = report.not_joined.iter().filter(|file| file.path == path);
            found.next().map(|file| file.kind)
        };
        assert_eq!(named("1.jpg"), Some(JoinKind::Stack));
        assert_eq!(named("2.dop"), Some(JoinKind::Photo));
        assert_eq!(named("2.arw"), None);
    }

    broken.into_iter().for_each(Unwritable::mend);
    assert_eq!(stream(&mut ws, src.path()).not_joined, []);
    assert_eq!(ws.db().query_timeline(0, 10).unwrap().len(), 2);
    let attached = ws
        .asset_ids()
        .into_iter()
        .filter(|id| ws.photo_of(id).is_some());
    assert_eq!(attached.count(), 1);
}

/// The window lets the same file stand for a stack as the bulk executor does.
#[test]
fn a_streamed_jpeg_stands_for_a_heic_and_a_raw_in_every_order_of_runs() {
    crate::import::executor::tests::assert_the_jpeg_stands(|ws, src| {
        stream(ws, src);
    });
}

/// Issue #2109, for a run that uploads: a released original is away on purpose, so its source is a
/// copy. One that is lost is put back.
#[test]
fn a_streamed_run_tells_a_released_original_from_a_lost_one() {
    let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = signed_workspace(lib_dir.path());
    fs::write(src.path().join("a.jpg"), b"streamed").unwrap();
    for state in [StreamedState::Released, StreamedState::Duplicate] {
        assert_eq!(stream(&mut ws, src.path()).outcomes[0].state, state);
    }

    let local = TempDir::new().unwrap();
    fs::write(local.path().join("b.jpg"), b"imported here").unwrap();
    let summary = crate::import::executor::tests::import_all(&mut ws, local.path());
    let [(_, ImportOutcome::Imported { asset_id, .. })] = &summary.outcomes[..] else {
        panic!("{:?}", summary.outcomes);
    };
    let original = ws.original_path(asset_id).unwrap();
    fs::remove_file(&original).unwrap();
    let report = stream(&mut ws, local.path());
    assert_eq!(report.outcomes[0].state, StreamedState::OriginalPutBack);
    assert_eq!(report.outcomes[0].asset_id, Some(*asset_id));
    assert_eq!(fs::read(original).unwrap(), b"imported here");
}

/// Issue #2145, for a run that uploads and deletes its sources: the copy in the trash goes with the
/// trash, on the server too, so the source stays although the server holds it.
#[test]
fn a_streamed_move_keeps_a_source_whose_copy_is_in_the_trash() {
    let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let mut ws = signed_workspace(lib_dir.path());
    let photo = src.path().join("a.jpg");
    fs::write(&photo, b"thrown away").unwrap();
    crate::import::executor::tests::import_all(&mut ws, src.path());
    let asset = ws.asset_ids()[0];
    ws.soft_delete(&asset, 30).unwrap();
    let config = ImportConfig {
        import_mode: ImportMode::Move,
        ..ImportConfig::default()
    };
    let scanned = scan(&[src.path().to_path_buf()]).unwrap();
    let plan = plan(&scanned, ws.db(), &config).unwrap();
    let options = StreamingOptions {
        config: &config,
        source: &SourceMetadataIndex::empty(),
        uploader: &OkUploader,
        verifier: &MockVerifier {
            durable: true,
            receipt: true,
        },
        headroom_margin: 0,
        cancel: &CancellationToken::new(),
    };
    let report = execute_streaming(&plan, &mut ws, options, noop_event).unwrap();
    assert_eq!(report.outcomes[0].state, StreamedState::DuplicateInTrash);
    assert_eq!(report.outcomes[0].asset_id, Some(asset));
    assert!(photo.exists());
    assert!(ws.is_trashed(&asset));
}

/// Nothing is left of the photo, and the one that takes its place is only on the server. The row of
/// the lost one goes all the same, or the check would miss it for good.
#[test]
fn a_streamed_photo_takes_the_place_of_one_of_which_nothing_is_left() {
    let (src, lib_dir) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    fs::write(src.path().join("a.jpg"), b"lost, then streamed").unwrap();
    let mut ws = signed_workspace(lib_dir.path());
    let summary = crate::import::executor::tests::import_all(&mut ws, src.path());
    let [(_, ImportOutcome::Imported { asset_id: lost, .. })] = &summary.outcomes[..] else {
        panic!("{:?}", summary.outcomes);
    };
    let folder = ws.original_path(lost).unwrap();
    let folder = folder.parent().unwrap().to_path_buf();
    drop(ws);
    for entry in fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy();
        if name.starts_with(&lost.simple().to_string()) {
            fs::remove_file(&path).unwrap();
        }
    }
    let kdf = capsule_core::crypto::primitives::Argon2Params {
        mem_kib: 64,
        t_cost: 1,
        p_cost: 1,
    };
    let mut ws = Workspace::open(lib_dir.path(), b"passphrase", kdf).unwrap();
    assert_eq!(ws.check(false).findings.len(), 1, "the check misses it");

    let report = stream(&mut ws, src.path());
    assert_eq!(report.outcomes[0].state, StreamedState::Released);
    assert_eq!(report.lost_before, 1);
    let row = ws.db().find_by_uuid(&lost.to_string()).unwrap();
    assert!(row.is_none(), "its row is gone");
    assert_eq!(ws.check(false).findings, []);
}

/// #2158, through the window: a newer copy does not part a pair, and one that came before is named.
#[test]
fn a_newer_copy_does_not_part_a_streamed_pair() {
    let copy: (&str, &[u8]) = ("b/1.jpg", b"the jpeg");
    let pair: [(&str, &[u8]); 2] = [("a/1.arw", b"the raw"), ("a/1.jpg", b"the jpeg")];
    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    write_newest_first(src.path(), &[copy, pair[0], pair[1]]);
    let mut ws = signed_workspace(lib.path());
    let report = stream_folders(&mut ws, src.path(), || ());
    assert_eq!((report.released_count(), report.not_joined), (2, vec![]));
    for id in ws.asset_ids() {
        let asset = ws.asset(&id).unwrap();
        assert_eq!(ws.album_name(&asset.album_id), Some("a"));
    }

    let src = TempDir::new().unwrap();
    let lib = TempDir::new().unwrap();
    let mut ws = signed_workspace(lib.path());
    write_newest_first(src.path(), &[copy]);
    stream_folders(&mut ws, src.path(), || ());
    write_newest_first(src.path(), &pair);
    let report = stream_folders(&mut ws, src.path(), || ());
    let [apart] = &report.not_joined[..] else {
        panic!("{:?}", report.not_joined);
    };
    assert_eq!(apart.path, src.path().join("a/1.arw"));
    assert_eq!(stream_folders(&mut ws, src.path(), || ()).not_joined, []);
}
