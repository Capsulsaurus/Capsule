use super::*;

/// 2100-01-01, in Unix seconds: when a session no test may refresh expires.
pub(crate) const FAR_FUTURE_UNIX: i64 = 4_102_444_800;

/// 2100-01-01: after every retention window and rotation interval a test opens.
fn far_future() -> jiff::Timestamp {
    jiff::Timestamp::from_second(FAR_FUTURE_UNIX).expect("in range")
}

/// 2026-01-01: before every retention window a test opens has closed.
fn early() -> jiff::Timestamp {
    "2026-01-01T00:00:00Z".parse().expect("a timestamp")
}

/// The write-back that closes the CLI's session-persistence bug.
///
/// The server rotates on refresh and closes the old session, so a command that refreshed and
/// then dropped the rotated pair left the store holding a dead refresh token — and roughly
/// fifteen minutes after signing in every command demanded an interactive login. This is the
/// plumbing half: whatever the session holds when the work is done reaches the store.
#[tokio::test]
async fn a_checkpoint_writes_the_sessions_current_pair_back_to_the_store() {
    let dir = std::env::temp_dir().join(format!("capsule-cli-checkpoint-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temp dir");
    let store = SessionStore::new(dir.join("session.json"));

    let persisted = capsule_sdk::auth::PersistedSession {
        access_token: "access-1".to_owned().into(),
        refresh_token: "refresh-1".to_owned().into(),
        access_expires_at_unix: FAR_FUTURE_UNIX,
    };
    store.save(&persisted).expect("the store writes");

    let client = AuthClient::new("http://127.0.0.1:1/v1/auth").expect("a base url");
    let expected_refresh = {
        use secrecy::ExposeSecret as _;
        persisted.refresh_token.expose_secret().to_owned()
    };
    let session = client.resume(persisted).expect("a resumed session");
    checkpoint(&store, &session).await;

    let reloaded = store
        .load()
        .expect("the store reads")
        .expect("a session is stored");
    use secrecy::ExposeSecret as _;
    assert_eq!(reloaded.refresh_token.expose_secret(), expected_refresh);

    // And a session with nothing left to export leaves the store as it was, rather than
    // clearing it: logging out is `auth_logout`'s job and nobody else's.
    std::fs::remove_dir_all(&dir).ok();
}

/// `from_env` reads process-wide state, so these run under one lock and restore what they
/// touched — otherwise a parallel test would see another's variables.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Clear every endpoint variable, run `f`, and restore the prior values.
fn with_clean_env<T>(f: impl FnOnce() -> T) -> T {
    const VARS: [&str; 6] = [
        "CAPSULE_CA_FILE",
        "CAPSULE_ENDPOINT",
        "CAPSULE_AUTH_ENDPOINT",
        "CAPSULE_SYNC_ENDPOINT",
        "CAPSULE_UPLOAD_ENDPOINT",
        "CAPSULE_PROTOCOL",
    ];
    let guard = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let saved: Vec<_> = VARS.iter().map(|k| (*k, std::env::var(k).ok())).collect();
    for k in VARS {
        unsafe { std::env::remove_var(k) };
    }
    let out = f();
    for (k, v) in saved {
        match v {
            Some(v) => unsafe { std::env::set_var(k, v) },
            None => unsafe { std::env::remove_var(k) },
        }
    }
    drop(guard);
    out
}

#[test]
fn endpoint_defaults_target_a_single_origin() {
    let cfg = with_clean_env(RemoteConfig::from_env);
    // The old defaults were :8080 and :8081 — two ports that exist only in the
    // integration harness. A real server serves everything from one.
    assert_eq!(cfg.auth_endpoint, "http://127.0.0.1:3000/v1/auth");
    assert_eq!(cfg.sync_endpoint, "http://127.0.0.1:3000");
    assert_eq!(cfg.upload_endpoint, "http://127.0.0.1:3000/v1/upload");
}

/// One protocol version per binary (system invariant 8, issue #674): the CLI speaks
/// `capsule-core`'s, the same date the SDK transport sends on every other request, and the
/// environment cannot move it.
#[test]
fn the_protocol_version_is_the_build_s_and_not_configurable() {
    let handshake = with_clean_env(|| {
        unsafe { std::env::set_var("CAPSULE_PROTOCOL", "2026-12-31") };
        capsule_sdk::net::protocol_headers()
    });
    assert_eq!(
        handshake
            .get(capsule_sdk::net::negotiation::PROTOCOL_HEADER)
            .and_then(|value| value.to_str().ok()),
        Some(capsule_core::crypto::primitives::PROTOCOL_VERSION),
        "nothing but the core's constant decides the date a request carries"
    );
}

#[test]
fn a_single_base_derives_every_surface() {
    let cfg = with_clean_env(|| {
        unsafe { std::env::set_var("CAPSULE_ENDPOINT", "https://capsule.example.com") };
        RemoteConfig::from_env()
    });
    assert_eq!(cfg.auth_endpoint, "https://capsule.example.com/v1/auth");
    assert_eq!(cfg.sync_endpoint, "https://capsule.example.com");
    assert_eq!(cfg.upload_endpoint, "https://capsule.example.com/v1/upload");
}

#[test]
fn a_trailing_slash_does_not_double_up() {
    let cfg = with_clean_env(|| {
        unsafe { std::env::set_var("CAPSULE_ENDPOINT", "http://host:3000/") };
        RemoteConfig::from_env()
    });
    assert_eq!(cfg.auth_endpoint, "http://host:3000/v1/auth");
    assert_eq!(cfg.sync_endpoint, "http://host:3000");
    assert_eq!(cfg.upload_endpoint, "http://host:3000/v1/upload");
}

/// `CAPSULE_CA_FILE` is trusted for the configured server and no other, and a file that cannot
/// be used trusts nothing rather than failing a command that may reach no server.
#[test]
fn a_ca_file_is_trusted_for_the_configured_server_alone() {
    use capsule_sdk::net::trust::anchors_for;

    let trust = |file: &str| {
        let file = format!("{}/tests/fixtures/{file}", env!("CARGO_MANIFEST_DIR"));
        with_clean_env(|| {
            unsafe {
                std::env::set_var("CAPSULE_ENDPOINT", "https://private.example:8443");
                std::env::set_var("CAPSULE_CA_FILE", &file);
            }
            RemoteConfig::from_env().trust_configured_ca();
        });
    };
    trust("no-such-file.pem");
    assert!(anchors_for("https://private.example:8443").is_empty());
    trust("private-ca.pem");
    assert_eq!(anchors_for("https://private.example:8443/v1/auth").len(), 1);
    assert!(anchors_for("https://private.example").is_empty());
}

/// Split deployments (auth behind one ingress, sync behind another) stay expressible.
#[test]
fn per_surface_overrides_win_over_the_base() {
    let cfg = with_clean_env(|| {
        unsafe {
            std::env::set_var("CAPSULE_ENDPOINT", "http://ignored:1");
            std::env::set_var("CAPSULE_AUTH_ENDPOINT", "https://auth.example.com/v1/auth");
            std::env::set_var("CAPSULE_SYNC_ENDPOINT", "https://sync.example.com");
            std::env::set_var(
                "CAPSULE_UPLOAD_ENDPOINT",
                "https://upload.example.com/v1/upload",
            );
        }
        RemoteConfig::from_env()
    });
    assert_eq!(cfg.auth_endpoint, "https://auth.example.com/v1/auth");
    assert_eq!(cfg.sync_endpoint, "https://sync.example.com");
    assert_eq!(cfg.upload_endpoint, "https://upload.example.com/v1/upload");
}

/// The sync endpoint must stay a bare origin. tonic's `AddOrigin` keeps only the scheme
/// and authority of the endpoint URI and lets the generated stub write the path, so any
/// prefix here is silently dropped and the request lands on a path the server does not
/// serve. This is the regression guard for that.
#[test]
fn the_default_sync_endpoint_carries_no_path() {
    let cfg = with_clean_env(RemoteConfig::from_env);
    let after_scheme = cfg
        .sync_endpoint
        .split_once("://")
        .expect("sync endpoint has a scheme")
        .1;
    assert!(
        !after_scheme.contains('/'),
        "sync endpoint must be a bare origin, got {}",
        cfg.sync_endpoint
    );
}

/// A minted secret is shown as hex and wrapped under its bytes, so the decoded bytes are
/// tried first; the text as typed is still tried, because a chosen passphrase may happen
/// to be 64 hex characters.
#[test]
fn a_hex_recovery_secret_is_tried_decoded_and_then_as_typed() {
    let hex = "00ff".repeat(16);
    let candidates = recovery_secret_candidates(&format!("  {hex}\n"));
    assert_eq!(
        candidates,
        vec![[0x00, 0xff].repeat(16), hex.as_bytes().to_vec()]
    );
}

/// A library laid out the way a recovery leaves one: nested directories and files.
fn lay_out_a_library(root: &std::path::Path) {
    std::fs::create_dir_all(root.join(".library/keys")).expect("the skeleton creates");
    std::fs::write(root.join(".library/keys/device.key"), b"k").expect("a key file writes");
    std::fs::write(root.join("library.toml"), b"name").expect("a top-level file writes");
}

/// A recovery that created its root removes it whole when the directory join fails, so the
/// path is absent again and a rerun starts from nothing.
#[test]
fn a_failed_join_removes_the_root_the_recovery_created() {
    let parent = std::env::temp_dir().join(format!(
        "capsule-cli-discard-created-{}",
        std::process::id()
    ));
    let root = parent.join("recovered");
    lay_out_a_library(&root);

    discard_new_library(&root, false);

    assert!(!root.exists(), "the created root is gone");
    assert!(parent.exists(), "and nothing above it is touched");
    std::fs::remove_dir_all(&parent).ok();
}

/// A recovery into an empty directory the user made leaves that directory, empty, in place.
#[test]
fn a_failed_join_empties_a_root_that_existed_and_keeps_it() {
    let root = std::env::temp_dir().join(format!(
        "capsule-cli-discard-existing-{}",
        std::process::id()
    ));
    lay_out_a_library(&root);

    discard_new_library(&root, true);

    assert!(root.is_dir(), "the user's directory stays");
    assert_eq!(
        std::fs::read_dir(&root).expect("it reads").count(),
        0,
        "and is empty again, as it was before the recovery"
    );
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn a_chosen_recovery_secret_is_tried_as_typed_only() {
    assert_eq!(
        recovery_secret_candidates("seven words the user wrote down"),
        vec![b"seven words the user wrote down".to_vec()]
    );
    // Hex of the wrong length is not a minted secret.
    assert_eq!(recovery_secret_candidates("00ff"), vec![b"00ff".to_vec()]);
    // 64 characters that are not hex.
    let not_hex = "z".repeat(64);
    assert_eq!(
        recovery_secret_candidates(&not_hex),
        vec![not_hex.as_bytes().to_vec()]
    );
}

/// A verified asset and a failed one, as a run that carried on past the failure records them.
fn mixed_run() -> PushSummary {
    let mut summary = PushSummary {
        assets: 2,
        ..Default::default()
    };
    let mut verified = AssetPushOutcome::new(Uuid::from_u128(1), AssetPushStatus::Verified);
    verified.uploaded = 3;
    verified.bytes = 4096;
    verified.receipts = 3;
    summary.record(verified);

    let mut failed = AssetPushOutcome::new(Uuid::from_u128(2), AssetPushStatus::Failed);
    failed.uploaded = 2;
    failed.error = Some(
        AssetError::from(PushError::NotDurable {
            asset_id: Uuid::from_u128(2).to_string(),
            not_durable: vec!["ab".repeat(32)],
        })
        .failure(),
    );
    summary.record(failed);
    summary
}

/// One asset's failure is that asset's: the run's totals count both, the failure is listed,
/// and the run is reported as failed — which is what makes the command exit non-zero.
#[test]
fn a_failed_asset_is_counted_listed_and_fails_the_run() {
    let summary = mixed_run();
    assert_eq!(summary.verified_assets, 1);
    assert_eq!(summary.failed_assets, 1);
    assert_eq!(summary.pushed_assets, 2, "both opened sessions");
    assert_eq!(summary.uploaded_blobs, 5);
    assert_eq!(summary.receipts, 3);

    let failures: Vec<_> = summary.failures().collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].asset_id, Uuid::from_u128(2).to_string());
    assert!(failure_line(failures[0]).contains("does not durably hold"));
    assert_eq!(
        failed_run_reason(&summary).as_deref(),
        Some("1 of 2 assets did not reach verified custody")
    );
    assert_eq!(
        custody_line(&summary),
        "Custody verified for 1 of 2 assets; 3 receipts stored in the library."
    );
}

/// A run with no failure exits zero.
#[test]
fn a_run_with_no_failure_is_not_failed() {
    let mut summary = PushSummary {
        assets: 1,
        ..Default::default()
    };
    summary.record(AssetPushOutcome::new(
        Uuid::from_u128(1),
        AssetPushStatus::Verified,
    ));
    assert_eq!(failed_run_reason(&summary), None);
}

/// **The `--json` contract.** One document: the totals, and per asset its status, counts,
/// receipts, and — for a failed one — a stable `kind`, the server's code, and the detail.
#[test]
fn the_json_report_lists_each_assets_outcome() {
    let json = serde_json::to_value(mixed_run()).expect("the summary serializes");
    assert_eq!(json["assets"], 2);
    assert_eq!(json["verified_assets"], 1);
    assert_eq!(json["failed_assets"], 1);
    assert_eq!(json["receipts"], 3);
    assert_eq!(json["dry_run"], false);

    let outcomes = json["outcomes"].as_array().expect("an outcome per asset");
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0]["asset_id"], Uuid::from_u128(1).to_string());
    assert_eq!(outcomes[0]["status"], "verified");
    assert_eq!(outcomes[0]["receipts"], 3);
    assert!(outcomes[0]["error"].is_null());

    assert_eq!(outcomes[1]["status"], "failed");
    assert_eq!(outcomes[1]["error"]["kind"], "not_durable");
    assert!(outcomes[1]["error"]["code"].is_null());
    assert!(
        outcomes[1]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("does not durably hold 1 of its blobs")
    );
}

/// A server's stable code rides the failure, so a client can localize it.
#[test]
fn a_rejected_upload_carries_the_servers_code() {
    let failure = AssetError::from(PushError::Upload(
        capsule_sdk::upload::UploadError::Rejected {
            status: 500,
            code: Some("error.upload.unavailable".into()),
            message: "the asset index could not answer".into(),
        },
    ))
    .failure();
    assert_eq!(failure.kind, "upload");
    assert_eq!(failure.code.as_deref(), Some("error.upload.unavailable"));

    // A coded answer the transfer waited out and gave up on keeps its code too.
    let failure = AssetError::from(PushError::Upload(
        capsule_sdk::upload::UploadError::WaitsExhausted {
            status: 500,
            code: Some("error.upload.storage_inconsistent".into()),
            message: "the staged upload and the session's byte count disagree".into(),
            reason: "server-requested wait: exceeded 64 recovery attempts".into(),
        },
    ))
    .failure();
    assert_eq!(failure.kind, "upload");
    assert_eq!(
        failure.code.as_deref(),
        Some("error.upload.storage_inconsistent")
    );
}

/// **The terminal outcome reaches `--json`.** No request waits on finalization, so the SDK reads
/// a refused finalization from `HEAD` — the `200` that reported `failed_processing` and its
/// `X-Capsule-Upload-Error` code — and the report names the asset failed with that code.
#[test]
fn a_finalization_the_server_refused_reaches_the_json_report_with_its_code() {
    let mut summary = PushSummary {
        assets: 1,
        ..Default::default()
    };
    let mut failed = AssetPushOutcome::new(Uuid::from_u128(3), AssetPushStatus::Failed);
    failed.error = Some(
        AssetError::from(PushError::Upload(UploadError::Rejected {
            status: 200,
            code: Some("error.upload.content_hash_mismatch".into()),
            message: "the server refused session s at finalization \
                      (error.upload.content_hash_mismatch)"
                .into(),
        }))
        .failure(),
    );
    summary.record(failed);

    let json = serde_json::to_value(&summary).expect("the summary serializes");
    let outcome = &json["outcomes"][0];
    assert_eq!(outcome["status"], "failed");
    assert_eq!(
        outcome["uploaded"], 0,
        "a refused blob is not counted uploaded"
    );
    assert_eq!(outcome["error"]["kind"], "upload");
    assert_eq!(
        outcome["error"]["code"], "error.upload.content_hash_mismatch",
        "the session's terminal failure code"
    );
    assert_eq!(json["failed_assets"], 1);
}

/// **A source that changed mid-upload is named in `--json`.** The SDK stops the blob with its
/// typed source-changed error; the report names the failure `source_changed`, with the client's
/// own `error.upload.source_changed` code a localizing client switches on.
#[test]
fn a_source_that_changed_mid_upload_reaches_the_json_report_typed() {
    let mut summary = PushSummary {
        assets: 1,
        ..Default::default()
    };
    let mut failed = AssetPushOutcome::new(Uuid::from_u128(4), AssetPushStatus::Failed);
    failed.error = Some(
        AssetError::from(PushError::Upload(UploadError::SourceChanged(
            capsule_sdk::upload::SourceChanged::new("the original's modification time moved"),
        )))
        .failure(),
    );
    summary.record(failed);

    let json = serde_json::to_value(&summary).expect("the summary serializes");
    let error = &json["outcomes"][0]["error"];
    assert_eq!(error["kind"], "source_changed");
    assert_eq!(error["code"], "error.upload.source_changed");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("modification time")),
        "the reason rides the message: {error}"
    );
    assert_eq!(json["failed_assets"], 1);
}

/// The server's refusal of a create, as finalization answers it (issue #822).
fn refused_create() -> UploadError {
    UploadError::Rejected {
        status: 400,
        code: Some("error.upload.envelope_rejected".into()),
        message: "the manifest envelope did not survive re-validation at finalization".into(),
    }
}

/// **No newer epoch to re-seal at.** A refused create this device cannot re-seal because it
/// holds no newer album epoch keeps the `upload` kind any refusal has and the server's code.
/// Its detail must not claim a key is missing: the same refusal answers a revoked device,
/// withdrawn write access or a role conflict, where no key is missing at all. A re-seal that
/// failed for any other reason is `reseal`.
#[test]
fn a_create_with_no_newer_epoch_stays_an_upload_refusal() {
    let asset_id = Uuid::from_u128(7);
    let failure = AssetError::Reseal {
        refused: refused_create(),
        error: LifecycleError::ResealRefused {
            asset_id,
            reason: ResealRefusal::NoNewerEpoch {
                sealed: 1,
                current: 1,
            },
        },
    }
    .failure();
    assert_eq!(failure.kind, "upload");
    assert_eq!(
        failure.code.as_deref(),
        Some("error.upload.envelope_rejected")
    );
    assert!(
        failure.message.contains("no newer epoch to re-seal it at"),
        "{}",
        failure.message
    );
    assert!(
        !failure.message.contains("key"),
        "the detail must not claim a key is missing: {}",
        failure.message
    );

    let other = AssetError::Reseal {
        refused: refused_create(),
        error: LifecycleError::ResealRefused {
            asset_id,
            reason: ResealRefusal::NotALoneCreate,
        },
    }
    .failure();
    assert_eq!(other.kind, "reseal");
    assert_eq!(
        other.code.as_deref(),
        Some("error.upload.envelope_rejected")
    );
}

/// A second refusal after the re-seal fails the asset as the refusal it is.
#[test]
fn a_refused_create_that_reaches_the_report_is_named() {
    let failure = AssetError::from(PushError::CreateRefused {
        asset_id: Uuid::from_u128(7).to_string(),
        amk_version: 2,
        source: Box::new(refused_create()),
    })
    .failure();
    assert_eq!(failure.kind, "create_refused");
    assert_eq!(
        failure.code.as_deref(),
        Some("error.upload.envelope_rejected")
    );
}

// ── Move release (#671) ─────────────────────────────────────────────────

/// A scratch directory that removes itself.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("capsule-cli-move-{}", nanoid::nanoid!()));
        std::fs::create_dir_all(&path).expect("a temp dir");
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// A library holding `files.len()` assets imported in Move mode, their sources left in
/// place, and the `MovedSource` for each.
fn moved_library(scratch: &Scratch, files: &[&[u8]]) -> (Workspace, Vec<MovedSource>) {
    let lib = scratch.0.join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let mut ws = Workspace::create_with_params(
        &lib,
        b"passphrase",
        capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Imports").unwrap();
    let opts = capsule_library::lifecycle::SignedImportOptions {
        move_source: true,
        defer_source_release: true,
        ..Default::default()
    };
    let moved = files
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            let source = scratch.0.join(format!("photo-{i}.jpg"));
            std::fs::write(&source, bytes).unwrap();
            let asset_id = ws
                .import_asset_with(album, &source, &opts)
                .unwrap()
                .asset_id;
            MovedSource { source, asset_id }
        })
        .collect();
    (ws, moved)
}

/// A server that holds the assets in `durable` and nothing else.
struct HoldsOnly(Vec<Uuid>);

impl StorageVerifier for HoldsOnly {
    fn verify(
        &self,
        asset_id: Uuid,
        blob_hashes: &[capsule_core::crypto::hash::Hash32],
    ) -> Result<capsule_library::library::StorageVerdict, capsule_library::library::VerifierError>
    {
        let durable = self.0.contains(&asset_id);
        Ok(capsule_library::library::StorageVerdict {
            asset_id,
            durable,
            blobs: blob_hashes
                .iter()
                .map(|hash| capsule_library::library::BlobVerdict {
                    hash: *hash,
                    role: capsule_library::library::BlobRole::Original,
                    stored: durable,
                    indexed: durable,
                    retrievable: durable,
                    deep: Some(capsule_library::library::DeepResult::Intact),
                })
                .collect(),
            checked_at: "2026-10-22T00:00:00Z".into(),
        })
    }

    fn receipt_verified(
        &self,
        asset_id: Uuid,
        _blob_hashes: &[capsule_core::crypto::hash::Hash32],
    ) -> Result<bool, capsule_library::library::VerifierError> {
        Ok(self.0.contains(&asset_id))
    }
}

/// Only the source whose asset the server holds is deleted; the other is kept and says why.
#[test]
fn a_move_release_deletes_only_the_sources_the_server_holds() {
    let scratch = Scratch::new();
    let (ws, moved) = moved_library(&scratch, &[b"held", b"not yet held"]);

    let mut summary = MoveReleaseSummary::default();
    release_sources(
        &HoldsOnly(vec![moved[0].asset_id]),
        read_back(&ws, moved.iter()),
        &mut summary,
    );

    assert_eq!((summary.released, summary.kept), (1, 1));
    assert!(
        !moved[0].source.exists(),
        "the held asset's source is released"
    );
    assert!(
        moved[1].source.exists(),
        "the unconfirmed asset's source is kept"
    );
    assert!(summary.outcomes[0].released);
    assert_eq!(summary.outcomes[1].kept_because, Some("not_durable"));
    assert_eq!(
        kept_source_line(&summary.outcomes[1]),
        format!("kept {}: not_durable", moved[1].source.display())
    );
    assert_eq!(
        move_release_line(&summary),
        "Deleted 1 source files the server holds; kept 1."
    );
}

/// An asset the library does not hold is reported, and its source left alone.
#[test]
fn a_source_naming_an_unknown_asset_is_kept() {
    let scratch = Scratch::new();
    let (ws, mut moved) = moved_library(&scratch, &[b"orphan"]);
    moved[0].asset_id = Uuid::now_v7();

    let mut summary = MoveReleaseSummary::default();
    release_sources(
        &HoldsOnly(vec![moved[0].asset_id]),
        read_back(&ws, moved.iter()),
        &mut summary,
    );

    assert_eq!(summary.outcomes[0].kept_because, Some("unknown_asset"));
    assert!(moved[0].source.exists());
}

/// One custody question per asset, declaring the original, its metadata blob and its signed
/// manifest, and none for an asset the library does not hold.
#[test]
fn held_releases_asks_once_per_asset_about_its_original() {
    let scratch = Scratch::new();
    let (ws, mut moved) = moved_library(&scratch, &[b"one asset"]);
    moved.push(moved[0].clone());
    moved.push(MovedSource {
        source: scratch.0.join("absent.jpg"),
        asset_id: Uuid::now_v7(),
    });

    let releases = held_releases(&read_back(&ws, moved.iter()));

    assert_eq!(releases.len(), 1);
    assert_eq!(releases[0].asset_id, moved[0].asset_id);
    let roles: Vec<_> = releases[0].blobs.iter().map(|b| b.role).collect();
    assert_eq!(
        roles,
        vec![
            capsule_library::library::BlobRole::Original,
            capsule_library::library::BlobRole::Metadata,
            capsule_library::library::BlobRole::Provenance,
        ]
    );
}

/// An asset edited since its create is still asked about, and about its chain head's blobs:
/// exactly what the release gate declares, so the server's answer can release its source.
#[test]
fn held_releases_asks_about_an_edited_assets_head() {
    let scratch = Scratch::new();
    let (mut ws, moved) = moved_library(&scratch, &[b"edited"]);
    ws.tag_add(&moved[0].asset_id, "beach").expect("tagged");
    let head = ws
        .asset(&moved[0].asset_id)
        .unwrap()
        .chain
        .records()
        .last()
        .unwrap()
        .manifest
        .core
        .clone();
    assert_ne!(
        ws.upload_bundle(&moved[0].asset_id)
            .expect("the create's bundle")
            .metadata_blob_hash,
        head.metadata_blob_hash,
        "the edit superseded the create's metadata blob, which the upload still carries"
    );

    let releases = held_releases(&read_back(&ws, moved.iter()));

    assert_eq!(releases.len(), 1, "{releases:#?}");
    let hashes: Vec<_> = releases[0]
        .blobs
        .iter()
        .map(|b| b.ciphertext_hash)
        .collect();
    assert_eq!(
        hashes,
        vec![
            head.ciphertext_hash,
            head.metadata_blob_hash
                .expect("an edit binds a metadata blob"),
            ws.asset(&moved[0].asset_id)
                .unwrap()
                .chain
                .records()
                .last()
                .unwrap()
                .record_hash(),
        ]
    );
}

/// Without a server the Move import says it kept every source, and why.
#[test]
fn the_offline_line_says_every_source_was_kept_and_how_to_release_them() {
    let line = sources_kept_offline_line(3);
    assert!(line.starts_with("Kept 3 source files"), "{line}");
    assert!(line.contains("--push"), "{line}");
}

// ── Album key escrow refusals (#741) ────────────────────────────────────

/// What the escrow mock saw, and which album it refuses.
#[derive(Clone)]
struct EscrowMock {
    /// The album whose `PUT` answers `409 error.escrow.album_keys_full`.
    full_for: Uuid,
    /// Every `METHOD path` the mock answered, in order.
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl EscrowMock {
    /// The escrow `PUT`s the mock answered, as album ids.
    fn stores(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter_map(|line| line.strip_prefix("PUT /v1/auth/escrow/albums/"))
            .map(str::to_owned)
            .collect()
    }

    /// The one response for `request_line` (`METHOD path`).
    fn answer(&self, request_line: &str) -> (u16, &'static str, String) {
        self.seen.lock().unwrap().push(request_line.to_owned());
        if request_line == "GET /v1/auth/escrow/albums" {
            return (200, "application/json", r#"{"albums":[]}"#.to_owned());
        }
        // The server truth every push reads before it sends a byte: an empty feed, and the
        // attestation key the library pins on first contact.
        if request_line.starts_with("GET /v1/sync") {
            let page = serde_json::json!({
                "entries": [],
                "next_cursor": "",
                "has_more": false,
            });
            return (200, "application/json", page.to_string());
        }
        if request_line == "GET /.well-known/capsule/attestation-keys" {
            use base64::Engine as _;
            let public = base64::engine::general_purpose::STANDARD.encode(
                capsule_core::crypto::keys::HybridSigningKey::from_seed64(&[5u8; 64])
                    .verifying_key()
                    .to_bytes(),
            );
            let keys = serde_json::json!({
                "server_id": "capsule.example",
                "keys": [{
                    "key_id": "11",
                    "public": public,
                    "algorithm": "hybrid-ed25519-mldsa65",
                    "active_from": "2026-07-10T00:00:00Z",
                    "active_to": null,
                }],
            });
            return (200, "application/json", keys.to_string());
        }
        if let Some(album_id) = request_line.strip_prefix("PUT /v1/auth/escrow/albums/") {
            return if album_id == self.full_for.to_string() {
                let problem = serde_json::json!({
                    "type": "about:blank",
                    "title": "Conflict",
                    "status": 409,
                    "detail": "the account's album key escrows are full",
                    "code": "error.escrow.album_keys_full",
                });
                (409, "application/problem+json", problem.to_string())
            } else {
                let stored = serde_json::json!({
                    "album_id": album_id,
                    "stored_at": "2026-10-22T00:00:00Z",
                    "replaced": false,
                });
                (200, "application/json", stored.to_string())
            };
        }
        let problem = serde_json::json!({
            "type": "about:blank",
            "title": "Not Implemented",
            "status": 501,
            "detail": "the mock serves the escrow routes only",
            "code": "error.unexpected",
        });
        (501, "application/problem+json", problem.to_string())
    }
}

/// Serve `mock` on an ephemeral loopback port and return its origin. Each connection answers
/// one request and closes.
async fn serve_escrow_mock(mock: EscrowMock) -> String {
    serve_mock(move |line| mock.answer(line)).await
}

/// Serve `answer` on an ephemeral loopback port and return its origin: it is handed each
/// request's `METHOD path` and returns the status, content type and body. Each connection
/// answers one request and closes.
pub(crate) async fn serve_mock(
    answer: impl Fn(&str) -> (u16, &'static str, String) + Clone + Send + Sync + 'static,
) -> String {
    serve_wire_mock(move |request: &WireRequest| {
        let (status, content_type, body) = answer(&request.line);
        WireAnswer {
            status,
            headers: vec![("content-type", content_type.to_owned())],
            body,
            delay: std::time::Duration::ZERO,
        }
    })
    .await
}

/// One request a [`serve_wire_mock`] server read.
struct WireRequest {
    /// `METHOD path`.
    line: String,
    /// Every header, its name lowercased.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl WireRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// How a [`serve_wire_mock`] server answers one request.
struct WireAnswer {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
    /// How long the server waits, having read the request, before it answers.
    delay: std::time::Duration,
}

/// Serve `answer` on an ephemeral loopback port and return its origin: it is handed each whole
/// request and returns the whole answer. Each connection answers one request and closes.
async fn serve_wire_mock(
    answer: impl Fn(&WireRequest) -> WireAnswer + Clone + Send + Sync + 'static,
) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mock = answer;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port");
    let origin = format!("http://{}", listener.local_addr().expect("an address"));
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let mock = mock.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, length) = loop {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    break (end + 4, length);
                };
                while buf.len() < head_end + length {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..read]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                let mut parts = head.split_whitespace();
                let line = format!(
                    "{} {}",
                    parts.next().unwrap_or_default(),
                    parts.next().unwrap_or_default()
                );
                let headers = head
                    .lines()
                    .skip(1)
                    .filter_map(|line| line.split_once(':'))
                    .map(|(key, value)| (key.trim().to_lowercase(), value.trim().to_owned()))
                    .collect();
                let request = WireRequest {
                    line,
                    headers,
                    body: buf[head_end..head_end + length].to_vec(),
                };
                let WireAnswer {
                    status,
                    headers,
                    body,
                    delay,
                } = mock(&request);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let headers = headers.iter().fold(String::new(), |mut out, (key, value)| {
                    use std::fmt::Write as _;
                    let _ = write!(out, "{key}: {value}\r\n");
                    out
                });
                let response = format!(
                    "HTTP/1.1 {status} X\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    origin
}

/// A server answering `409 error.escrow.album_keys_full` for one album's key escrow does not
/// stop the run: that album's assets are held back with `album_keys_not_escrowed` (and never
/// reach the album or upload surfaces), while every other album's escrow is still stored and
/// its assets are not held back by it. This is the branch that differs from a refused store
/// (`RemoteError::Recovery`), which fails the whole run before any asset is sent.
#[tokio::test]
async fn a_full_escrow_holds_back_only_that_albums_assets() {
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        other_album,
        held_back,
        other,
        mock,
        remote,
        session,
    } = escrow_run().await;

    let summary = push_with(
        &remote,
        &mut ws,
        session,
        PushOptions::default(),
        PushRun::default(),
    )
    .await
    .expect("a full escrow holds assets back; it does not fail the run");

    let stores = mock.stores();
    assert_eq!(stores.len(), 2, "both albums were attempted: {stores:?}");
    assert!(stores.contains(&full_album.to_string()));
    assert!(stores.contains(&other_album.to_string()));
    assert_eq!(
        summary.album_keys_escrowed, 1,
        "only the album the server accepted counts as escrowed"
    );

    let failure_of = |asset_id: Uuid| {
        summary
            .outcomes
            .iter()
            .find(|outcome| outcome.asset_id == asset_id.to_string())
            .and_then(|outcome| outcome.error.as_ref())
            .map(|error| error.kind)
    };
    assert_eq!(failure_of(held_back), Some("album_keys_not_escrowed"));
    assert_ne!(
        failure_of(other),
        Some("album_keys_not_escrowed"),
        "an album whose escrow was stored is not held back by another's"
    );
    assert!(
        !mock
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains(&full_album.to_string()) && !line.contains("/escrow/")),
        "nothing was sent for the held-back album"
    );
}

/// A push scoped to named assets (`capsule push --asset`, the TUI's retry) considers those
/// assets and no other, in the order given with repeats dropped, and tells its observer when
/// each starts — with every blob of its bundle — and how each finished, exactly as the
/// summary records it. An id the library does not hold fails as that asset, not silently.
#[tokio::test]
async fn a_scoped_push_considers_only_the_named_assets_and_reports_each_as_it_goes() {
    let EscrowRun {
        _scratch,
        mut ws,
        held_back,
        other,
        remote,
        session,
        ..
    } = escrow_run().await;
    let missing = Uuid::now_v7();

    let mut seen = Vec::new();
    let mut observe = |progress: AssetProgress| seen.push(progress);
    let summary = push_with(
        &remote,
        &mut ws,
        session,
        PushOptions::default(),
        PushRun {
            assets: Some(vec![held_back, missing, held_back]),
            observer: Some(&mut observe),
            ..PushRun::default()
        },
    )
    .await
    .expect("the run reaches its assets");

    assert_eq!(summary.assets, 2, "the repeat is dropped");
    let ids: Vec<&str> = summary
        .outcomes
        .iter()
        .map(|o| o.asset_id.as_str())
        .collect();
    assert_eq!(ids, vec![held_back.to_string(), missing.to_string()]);
    assert!(
        !ids.contains(&other.to_string().as_str()),
        "an asset not named is not pushed"
    );
    let missing_failure = summary.outcomes[1].error.as_ref().map(|e| e.kind);
    assert_eq!(missing_failure, Some("bundle"));

    let [
        AssetProgress::Started { asset_id, blobs },
        AssetProgress::Finished(first),
        AssetProgress::Finished(second),
    ] = seen.as_slice()
    else {
        panic!("one start and two finishes, in order: {seen:?}");
    };
    assert_eq!(*asset_id, held_back);
    let bundle = ws.upload_bundle(&held_back).unwrap();
    let expected: Vec<String> = push::bundle_blobs(&bundle)
        .into_iter()
        .map(|(_, hash)| hash)
        .collect();
    assert_eq!(
        blobs, &expected,
        "every blob of the bundle, in ladder order"
    );
    assert_eq!(first, &summary.outcomes[0]);
    assert_eq!(second, &summary.outcomes[1]);
}

/// An asset handed to another device and still inside its deadline is skipped: reported
/// `delegated`, counted apart from failures, and nothing of it reaches the album or upload
/// surfaces. Every other asset is pushed as before, and a dry run reports it the same way.
#[tokio::test]
async fn a_delegated_asset_is_skipped_and_reported_while_the_rest_is_pushed() {
    for dry_run in [false, true] {
        let EscrowRun {
            _scratch,
            mut ws,
            other_album,
            held_back,
            other,
            mock,
            remote,
            session,
            ..
        } = escrow_run().await;

        let summary = push_with(
            &remote,
            &mut ws,
            session,
            PushOptions {
                dry_run,
                ..PushOptions::default()
            },
            PushRun {
                delegated: BTreeSet::from([other]),
                ..PushRun::default()
            },
        )
        .await
        .expect("the run reaches its assets");

        let status_of = |asset_id: Uuid| {
            summary
                .outcomes
                .iter()
                .find(|o| o.asset_id == asset_id.to_string())
                .map(|o| o.status)
        };
        assert_eq!(status_of(other), Some(AssetPushStatus::Delegated));
        assert_ne!(status_of(held_back), Some(AssetPushStatus::Delegated));
        assert_eq!(summary.delegated_assets, 1, "{summary:#?}");
        assert_eq!(summary.assets, 2);
        assert!(
            summary.failures().all(|o| o.asset_id != other.to_string()),
            "a delegated asset is not a failure"
        );
        let json = serde_json::to_value(&summary).expect("serializes");
        assert_eq!(json["delegated_assets"], 1);
        assert!(
            json["outcomes"]
                .as_array()
                .expect("outcomes")
                .iter()
                .any(|o| o["status"] == "delegated" && o["asset_id"] == other.to_string().as_str()),
            "{json:#}"
        );
        assert!(
            !mock.seen.lock().unwrap().iter().any(|line| {
                (line.contains(&other_album.to_string()) || line.contains(&other.to_string()))
                    && !line.contains("/escrow/")
            }),
            "nothing of the delegated asset was sent (dry run: {dry_run})"
        );
    }
}

// ── A run's bundles through the server's lane (#1094) ───────────────────

/// What the lane mock saw: each create's asset in arrival order, and the most upload sessions
/// it held open at once.
#[derive(Clone)]
struct LaneMock {
    /// The escrow, feed and attestation-key routes every push reads; it refuses no escrow.
    escrow: EscrowMock,
    /// Refuse every provenance blob at finalization (`error.upload.envelope_rejected`), the
    /// answer a create sealed at a stale album epoch meets.
    refuse_creates: bool,
    state: std::sync::Arc<std::sync::Mutex<LaneState>>,
}

#[derive(Default)]
struct LaneState {
    creates: Vec<String>,
    /// Each open session's declared size, by id: open from its create until a chunk reaches
    /// that size.
    open: std::collections::HashMap<String, u64>,
    /// The sessions the mock refuses at finalization.
    refused: HashSet<String>,
    most_open: usize,
    sessions: usize,
}

impl LaneMock {
    fn answer(&self, request: &WireRequest) -> WireAnswer {
        let json = |status, body: serde_json::Value| WireAnswer {
            status,
            headers: vec![("content-type", "application/json".to_owned())],
            body: body.to_string(),
            delay: std::time::Duration::ZERO,
        };
        let line = request.line.as_str();
        if line == "POST /v1/albums" {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            return json(
                200,
                serde_json::json!({ "album_id": body["album_id"], "protocol_version": "2026-01-01", "created": true, "retention_secs": 2_592_000 }),
            );
        }
        if line == "POST /v1/upload" {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            let mut state = self.state.lock().unwrap();
            let asset = body["manifest_envelope"]["file_id"].as_str().unwrap();
            state.creates.push(asset.to_owned());
            let id = format!("s-{}", state.sessions);
            state.sessions += 1;
            state
                .open
                .insert(id.clone(), body["size"].as_u64().unwrap());
            state.most_open = state.most_open.max(state.open.len());
            if self.refuse_creates && body["blob_role"] == "provenance" {
                state.refused.insert(id.clone());
            }
            let mut created = json(
                201,
                serde_json::json!({
                    "id": id,
                    "upload_url": format!("/v1/upload/{id}"),
                    "suggested_chunk_size": 262_144,
                }),
            );
            created.headers.push(("x-capsule-offset", "0".to_owned()));
            // A server slow to open a session: a create of another bundle on the lane arrives
            // while this one is still open.
            created.delay = std::time::Duration::from_millis(50);
            return created;
        }
        if let Some(id) = line.strip_prefix("PATCH /v1/upload/") {
            let offset: u64 = request
                .header("x-capsule-offset")
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            let reached = offset + request.body.len() as u64;
            let mut state = self.state.lock().unwrap();
            if state.open.get(id).is_some_and(|size| reached >= *size) {
                state.open.remove(id);
            }
            let mut headers = vec![("x-capsule-offset", reached.to_string())];
            if state.refused.contains(id) {
                headers.push((
                    "x-capsule-upload-status",
                    "waiting_for_processing".to_owned(),
                ));
            }
            return WireAnswer {
                status: 204,
                headers,
                body: String::new(),
                delay: std::time::Duration::ZERO,
            };
        }
        if line.starts_with("HEAD /v1/upload/") {
            // Only a refused session is ever polled: it finalized into `failed_processing`.
            return WireAnswer {
                status: 200,
                headers: vec![
                    ("x-capsule-offset", "0".to_owned()),
                    ("x-capsule-upload-status", "failed_processing".to_owned()),
                    (
                        "x-capsule-upload-error",
                        capsule_i18n::error_codes::UPLOAD_ENVELOPE_REJECTED.to_owned(),
                    ),
                ],
                body: String::new(),
                delay: std::time::Duration::ZERO,
            };
        }
        let (status, content_type, body) = self.escrow.answer(line);
        WireAnswer {
            status,
            headers: vec![("content-type", content_type.to_owned())],
            body,
            delay: std::time::Duration::ZERO,
        }
    }
}

/// How [`push_three_on_the_lane`] sets its run up.
#[derive(Clone, Copy)]
struct LaneRun {
    windows: LaneWindows,
    /// The mock refuses every create at finalization.
    refuse_creates: bool,
    /// The album moves to a newer epoch after the import, so a refused create can be re-sealed.
    rotate: bool,
}

impl LaneRun {
    fn under(windows: LaneWindows) -> Self {
        Self {
            windows,
            refuse_creates: false,
            rotate: false,
        }
    }
}

/// Import three assets into a fresh library, push them to the lane mock as `run` says, and
/// return the summary, the assets in the order the run took them, and what the mock saw.
async fn push_three_on_the_lane(run: LaneRun) -> (PushSummary, Vec<Uuid>, LaneMock, Scratch) {
    let scratch = Scratch::new();
    let lib = scratch.0.join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let mut ws = Workspace::create_with_params(
        &lib,
        b"passphrase",
        capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Lane").unwrap();
    let opts = capsule_library::lifecycle::SignedImportOptions {
        move_source: false,
        defer_source_release: false,
        ..Default::default()
    };
    for at in 0..3 {
        let source = scratch.0.join(format!("lane-{at}.jpg"));
        std::fs::write(&source, format!("lane photo {at}")).unwrap();
        ws.import_asset_with(album, &source, &opts).unwrap();
    }
    let assets = ws.asset_ids();
    if run.rotate {
        ws.rotate_epoch(album, &capsule_library::lifecycle::FeedRecords::default())
            .unwrap();
    }

    let mock = LaneMock {
        escrow: EscrowMock {
            full_for: Uuid::nil(),
            seen: std::sync::Arc::default(),
        },
        refuse_creates: run.refuse_creates,
        state: std::sync::Arc::default(),
    };
    let served = mock.clone();
    let origin = serve_wire_mock(move |request| served.answer(request)).await;
    let (remote, session) = remote_at(&origin);
    let summary = push_in_windows(
        &remote,
        &mut ws,
        session,
        PushOptions::default(),
        PushRun::default(),
        run.windows,
    )
    .await
    .expect("the run reaches its assets");
    (summary, assets, mock, scratch)
}

/// A server whose disk is full for a while makes the push wait. The person is told once which
/// server, why and until when, the report counts the waits, and the blobs go out afterwards.
#[tokio::test]
async fn a_push_a_full_server_holds_up_says_so_and_goes_on() {
    static TOLD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let scratch = Scratch::new();
    let (mut ws, _) = trash_library(&scratch);
    let mock = LaneMock {
        escrow: EscrowMock {
            full_for: Uuid::nil(),
            seen: std::sync::Arc::default(),
        },
        refuse_creates: false,
        state: std::sync::Arc::default(),
    };
    let served = mock.clone();
    let refusals = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let origin = serve_wire_mock(move |request| {
        if request.line == "POST /v1/upload"
            && refusals.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0
        {
            return WireAnswer {
                status: 507,
                headers: vec![
                    ("content-type", "application/json".to_owned()),
                    ("retry-after", "5".to_owned()),
                ],
                body: serde_json::json!({
                    "code": capsule_i18n::error_codes::UPLOAD_STORAGE_FULL,
                    "message": "no space left",
                })
                .to_string(),
                delay: std::time::Duration::ZERO,
            };
        }
        served.answer(request)
    })
    .await;
    let (remote, session) = remote_at(&origin);
    let run = PushRun {
        tell: Some(|line| TOLD.lock().unwrap().push(line.to_owned())),
        ..PushRun::default()
    };

    let summary = push_with(&remote, &mut ws, session, PushOptions::default(), run)
        .await
        .expect("the run reaches its asset");

    assert!(summary.uploaded_blobs > 0, "{summary:#?}");
    let full = summary
        .server_waits
        .iter()
        .find(|wait| wait.status == 507)
        .expect("the wait is in the report");
    assert_eq!(
        (full.code.as_deref(), full.waits, full.waited_ms),
        (
            Some(capsule_i18n::error_codes::UPLOAD_STORAGE_FULL),
            1,
            5_000
        )
    );
    let told = TOLD.lock().unwrap();
    let about_the_disk: Vec<_> = told
        .iter()
        .filter(|line| {
            line.contains(&crate::i18n::error_message(
                capsule_i18n::error_codes::UPLOAD_STORAGE_FULL,
            ))
        })
        .collect();
    assert_eq!(about_the_disk.len(), 1, "{told:?}");
    assert!(
        about_the_disk[0].starts_with(&format!("Waiting for {} until ", remote.upload_endpoint)),
        "{told:?}"
    );
}

/// Rotate what is due of `ws` when every interval has passed, after a run that left `summary`.
async fn rotate_after(summary: &mut PushSummary, ws: &mut Workspace, at: &(RemoteConfig, Session)) {
    let (remote, session) = at;
    summary
        .rotate_due_albums(remote, session.clone(), ws, far_future())
        .await
        .expect("the keystore is written");
}

/// The album is due to rotate when the run ends. It rotates if the server has all of it, and not
/// while an asset or a record of it is still to be sent.
#[tokio::test]
async fn an_album_rotates_after_a_push_that_left_nothing_to_send() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    // The feed lists what the library holds itself, so nothing of it has to be verified.
    let at = feed_of(vec![listed(&ws, &asset, 0)]).await;
    let sent = AssetPushOutcome::new(asset, AssetPushStatus::Verified);
    let mut deferred = sent.clone();
    deferred.deferred = 1;
    let failed = AssetPushOutcome::new(asset, AssetPushStatus::Failed);
    for left in [deferred, failed] {
        let mut summary = PushSummary {
            outcomes: vec![left],
            ..Default::default()
        };
        rotate_after(&mut summary, &mut ws, &at).await;
        assert_eq!(summary.rotated_albums, 0);
    }
    let failure = TrashFailure {
        kind: "unavailable",
        code: None,
        message: String::new(),
        permanent: false,
        retention_until: None,
    };
    let mut summary = PushSummary {
        outcomes: vec![sent],
        live_records: vec![failed_trash(asset, failure)],
        ..Default::default()
    };
    rotate_after(&mut summary, &mut ws, &at).await;
    assert_eq!(summary.rotated_albums, 0);
    summary.live_records.clear();
    rotate_after(&mut summary, &mut ws, &at).await;
    assert_eq!(summary.rotated_albums, 1);
    assert!(summary.waiting_rotations.is_empty());
}

/// D1 of #1532's review: an epoch closes only over a feed that was read to its head and holds
/// nothing that may still verify. Here the feed fails, then a photo whose create cannot be read
/// arrives while the first page is judged. Once the server purged that photo the album rotates.
#[tokio::test]
async fn an_album_waits_until_the_whole_feed_is_settled() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let album = ws.default_album_id().to_string();
    let elsewhere = Scratch::new();
    let (mut theirs, foreign) = trash_library(&elsewhere);
    theirs.set_caption(&foreign, "edited").expect("edited");
    // An edited head, whose create the server does not serve.
    let mut unread = listed(&theirs, &foreign, 1);
    unread["album_id"] = album.clone().into();
    let mut purged = unread.clone();
    purged["change"] = "deleted".into();
    purged["purged"] = true.into();
    purged["manifest_cbor"] = "".into();
    purged["sync_seq"] = 3.into();
    let first = listed(&ws, &asset, 0);

    let failing = remote_at(
        &serve_mock(|line| {
            let status = if line.starts_with("GET /v1/sync") {
                400
            } else {
                404
            };
            (status, "application/json", "{}".to_owned())
        })
        .await,
    );
    // Each later page is there only once the one before was taken.
    let paged = async |pages: Vec<serde_json::Value>| {
        remote_at(
            &serve_mock(move |line| {
                if !line.starts_with("GET /v1/sync") {
                    return (404, "application/json", "{}".to_owned());
                }
                let at = (0..pages.len())
                    .rev()
                    .find(|at| line.contains(&format!("cursor=page-{at}")))
                    .map_or(0, |at| at + 1);
                let page = serde_json::json!({
                    "entries": pages.get(at).into_iter().collect::<Vec<_>>(),
                    "next_cursor": format!("page-{at}"),
                    "has_more": false,
                });
                (200, "application/json", page.to_string())
            })
            .await,
        )
    };
    let unsettled = paged(vec![first.clone(), unread.clone()]).await;
    let settled = paged(vec![first, unread, purged]).await;

    for (at, reason) in [
        (&failing, RotationWaitReason::FeedUnread),
        (&unsettled, RotationWaitReason::CreatesUnsettled),
    ] {
        let mut summary = PushSummary::default();
        rotate_after(&mut summary, &mut ws, at).await;
        assert_eq!(summary.rotated_albums, 0);
        let [wait] = &summary.waiting_rotations[..] else {
            panic!("{summary:#?}");
        };
        assert_eq!((&wait.album_id, wait.reason), (&album, reason), "{wait:?}");
        assert!(custody_line(&summary).contains("1 albums are due for new keys"));
    }
    let mut summary = PushSummary::default();
    rotate_after(&mut summary, &mut ws, &settled).await;
    assert_eq!(summary.rotated_albums, 1, "{summary:#?}");
}

/// #1802: a feed entry that is damaged keeps no album at its epoch. One that a newer version of
/// Capsule wrote does, because an update may verify it.
#[tokio::test]
async fn a_damaged_feed_entry_holds_up_no_rotation_and_a_newer_one_does() {
    use base64::Engine as _;
    let newer: &[u8] = b"\xa1\x67version\x18\x63";
    for (record, rotated) in [(&b"\xff"[..], 1), (newer, 0)] {
        let scratch = Scratch::new();
        let (mut ws, asset) = trash_library(&scratch);
        let mut entry = listed(&ws, &asset, 0);
        entry["asset_id"] = Uuid::now_v7().to_string().into();
        entry["sync_seq"] = 2.into();
        entry["manifest_cbor"] = base64::engine::general_purpose::STANDARD
            .encode(record)
            .into();
        let at = feed_of(vec![listed(&ws, &asset, 0), entry]).await;
        let mut summary = PushSummary::default();
        rotate_after(&mut summary, &mut ws, &at).await;
        assert_eq!(summary.rotated_albums, rotated, "{summary:#?}");
        assert_eq!(summary.waiting_rotations.len(), 1 - rotated);
    }
}

/// The file called `name` somewhere below `dir`.
fn file_below(dir: &std::path::Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .find_map(|entry| match entry.path() {
            path if path.is_dir() => file_below(&path, name),
            path => (entry.file_name() == name).then_some(path),
        })
}

/// D11: a photo the library cannot read, and whose album it cannot read either, keeps every album
/// waiting until the feed gives its create or its purge, though the photo lies in an album that is
/// not due.
#[tokio::test]
async fn an_unreadable_photo_of_an_unknown_album_is_settled_by_the_feed() {
    for purged in [false, true] {
        let scratch = Scratch::new();
        let (mut ws, asset) = trash_library(&scratch);
        let trip = ws.create_album("Trip").expect("an album");
        let photo = ws.import_bytes(trip, "one.jpg", b"one").expect("imported");
        let other = ws.import_bytes(trip, "two.jpg", b"two").expect("imported");
        let first = listed(&ws, &asset, 0);
        let mut entry = listed(&ws, &photo, 0);
        entry["sync_seq"] = 2.into();
        if purged {
            entry["change"] = "deleted".into();
            entry["purged"] = true.into();
            entry["manifest_cbor"] = "".into();
        }
        drop(ws);
        let lib = scratch.0.join("library");
        let chain = file_below(&lib, &format!("{}.provenance.cbor", photo.simple()));
        // Records of a schema that says nothing this build reads.
        std::fs::write(chain.expect("its chain"), b"\x81\xa1\x67version\x18\x63").expect("writes");
        let params = capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        };
        let mut ws = Workspace::open(&lib, b"passphrase", params).expect("reopens");
        assert!(ws.is_unread(&photo));

        // Trip has a photo still to be sent, so only the default album is due.
        let mut summary = PushSummary {
            outcomes: vec![AssetPushOutcome::new(other, AssetPushStatus::Failed)],
            ..Default::default()
        };
        let silent = feed_of(vec![first.clone()]).await;
        rotate_after(&mut summary, &mut ws, &silent).await;
        assert_eq!(summary.rotated_albums, 0, "{summary:#?}");
        assert_eq!(summary.waiting_rotations.len(), 1);
        let settled = feed_of(vec![first, entry]).await;
        rotate_after(&mut summary, &mut ws, &settled).await;
        assert_eq!(summary.rotated_albums, 1, "purged {purged}: {summary:#?}");
    }
}

/// **A refused create is re-sealed and sent through the lane once more.** With a newer epoch to
/// re-seal at, each asset whose create the server refused is re-sealed and pushed again, and a
/// second refusal fails it as `create_refused`; with none, it fails as the `upload` refusal it
/// was, carrying the server's code, and is sent once. Either way no rung past the refused
/// provenance blob is opened.
#[tokio::test]
async fn a_refused_create_is_resealed_and_pushed_through_the_lane_again() {
    for rotate in [true, false] {
        let (summary, assets, mock, _scratch) = push_three_on_the_lane(LaneRun {
            windows: LaneWindows::default(),
            refuse_creates: true,
            rotate,
        })
        .await;
        let state = mock.state.lock().unwrap();

        assert_eq!(summary.outcomes.len(), assets.len());
        for outcome in &summary.outcomes {
            assert_eq!(outcome.status, AssetPushStatus::Failed, "{outcome:?}");
            assert_eq!(outcome.resealed, rotate, "{outcome:?}");
            let error = outcome.error.as_ref().expect("a failure");
            assert_eq!(
                error.kind,
                if rotate { "create_refused" } else { "upload" },
                "{outcome:?}"
            );
            assert_eq!(
                error.code.as_deref(),
                Some(capsule_i18n::error_codes::UPLOAD_ENVELOPE_REJECTED)
            );
            let sent = state
                .creates
                .iter()
                .filter(|asset| **asset == outcome.asset_id)
                .count();
            assert_eq!(
                sent,
                if rotate { 2 } else { 1 },
                "one provenance create per bundle sent: {outcome:?}"
            );
        }
        assert_eq!(
            state.refused.len(),
            state.creates.len(),
            "only creates sent"
        );
    }
}

/// **A run pushes W of its assets at once.** Under the default window the server holds more
/// than one of the run's upload sessions open at once; under a window of one it holds one at a
/// time and sees each asset's sessions one after another. Either way every asset's outcome is
/// reported, in the run's order, with every blob it sent counted: the transfer is the same and
/// the mock's refused custody check fails each asset the same way.
#[tokio::test]
async fn a_push_runs_w_assets_at_once_and_a_window_of_one_runs_them_in_turn() {
    for (windows, concurrent) in [
        (LaneWindows::default(), true),
        (LaneWindows::new(1, 4), false),
    ] {
        let (summary, assets, mock, _scratch) =
            push_three_on_the_lane(LaneRun::under(windows)).await;
        let state = mock.state.lock().unwrap();

        let reported: Vec<String> = summary
            .outcomes
            .iter()
            .map(|o| o.asset_id.clone())
            .collect();
        let expected: Vec<String> = assets.iter().map(Uuid::to_string).collect();
        assert_eq!(
            reported, expected,
            "one outcome per asset, in the run's order"
        );
        for outcome in &summary.outcomes {
            assert_eq!(outcome.status, AssetPushStatus::Failed, "{outcome:?}");
            assert_eq!(
                outcome.error.as_ref().map(|e| e.kind),
                Some("verify_unavailable"),
                "{outcome:?}"
            );
            let sent = state
                .creates
                .iter()
                .filter(|asset| **asset == outcome.asset_id)
                .count();
            assert!(sent > 0, "{outcome:?}");
            assert_eq!(outcome.uploaded, sent, "every session counted: {outcome:?}");
            assert!(!outcome.resealed);
        }
        assert_eq!(summary.pushed_assets, 3);
        assert!(state.open.is_empty(), "every session completed");

        if concurrent {
            assert!(
                state.most_open > 1,
                "more than one session open at once: {}",
                state.most_open
            );
        } else {
            assert_eq!(state.most_open, 1, "one session at a time");
            let mut runs = state.creates.clone();
            runs.dedup();
            assert_eq!(
                runs, expected,
                "each asset's sessions one after another: {:?}",
                state.creates
            );
        }
    }
}

#[test]
fn the_custody_line_counts_the_assets_left_to_their_delegate() {
    let mut summary = PushSummary {
        assets: 3,
        verified_assets: 2,
        receipts: 4,
        ..PushSummary::default()
    };
    assert_eq!(
        custody_line(&summary),
        "Custody verified for 2 of 3 assets; 4 receipts stored in the library."
    );
    summary.delegated_assets = 1;
    assert_eq!(
        custody_line(&summary),
        "Custody verified for 2 of 3 assets; 4 receipts stored in the library. Skipped 1 \
         handed to another device; `capsule peer status` follows them."
    );
}

/// A deleted asset's lifecycle op carries the delete record's canonical CBOR, an envelope that
/// projects that record (action `delete`, its signed retention floor, the album the path names,
/// no derivative), and the sealed metadata blob exactly when the record binds one. An asset
/// whose head is not a delete, or one the library does not hold, has none.
#[tokio::test]
async fn a_delete_op_carries_the_signed_delete_record_and_its_projection() {
    use base64::Engine as _;
    let EscrowRun {
        _scratch,
        mut ws,
        other,
        ..
    } = escrow_run().await;
    assert_eq!(delete_op(&ws, &other).expect("encodes"), None);
    assert_eq!(delete_op(&ws, &Uuid::now_v7()).expect("encodes"), None);

    ws.soft_delete(&other, 30).expect("deletes");
    let op = delete_op(&ws, &other)
        .expect("encodes")
        .expect("the head is a delete");
    let request: capsule_sdk::rest::types::OpRequest =
        serde_json::from_slice(&op).expect("the held op is the request body");
    let asset = ws.asset(&other).expect("held");
    let head = asset.chain.records().last().expect("a head");
    let core = &head.manifest.core;
    let base64 = base64::engine::general_purpose::STANDARD;
    assert_eq!(
        base64.decode(&request.manifest_cbor).expect("base64"),
        capsule_core::cbor::to_canonical_vec(head).expect("encodes")
    );
    let envelope = &request.manifest_envelope;
    assert_eq!(envelope.action, "delete");
    assert_eq!(
        envelope.album_id.clone().into_option(),
        Some(core.album_id.to_string())
    );
    assert_eq!(envelope.file_id, other.to_string());
    assert_eq!(
        envelope.retention_until.clone().into_option(),
        core.retention_until
    );
    assert!(
        envelope.retention_until.is_value(),
        "the signed floor rides along"
    );
    assert_eq!(
        envelope.prior_provenance_hash.clone().into_option(),
        core.prior_provenance_hash.map(|h| h.to_hex())
    );
    assert_eq!(envelope.ciphertext_hash, core.ciphertext_hash.to_hex());
    assert!(!envelope.derivative_role.is_value());
    assert_eq!(
        envelope.metadata_blob_hash.clone().into_option(),
        core.metadata_blob_hash.map(|h| h.to_hex())
    );
    assert_eq!(
        request
            .metadata_blob
            .into_option()
            .map(|blob| base64.decode(blob).expect("base64")),
        core.metadata_blob_hash
            .map(|_| ws.sealed_metadata(&other).expect("its blob"))
    );
}

/// An op whose metadata blob cannot be read as it was is not made: a server would refuse it for good
/// without the blob. It is made once the file is back.
#[tokio::test]
async fn an_op_is_not_made_without_the_metadata_blob_its_record_binds() {
    let EscrowRun {
        _scratch,
        mut ws,
        other,
        ..
    } = escrow_run().await;
    ws.tag_add(&other, "beach").expect("edits");
    let op = head_op(&ws, &other);
    let refused = |ws: &Workspace| {
        let head = ws.asset(&other).expect("held").chain.records().last();
        encode_op(ws, &other, head.expect("a head")).expect_err("no op without its blob")
    };
    let sound = ws.sealed_metadata(&other).expect("its blob");
    let month = ws.original_path(&other).expect("a path");
    let month = month.parent().expect("a folder");
    let blob = month.join(format!("{}.metadata.bin", other.simple()));
    std::fs::remove_file(&blob).expect("removes");

    let refused = refused(&ws);
    assert!(
        matches!(refused, LifecycleError::MetadataChanged { asset_id, .. } if asset_id == other),
        "{refused:?}"
    );

    std::fs::write(&blob, sound).expect("puts it back");
    assert_eq!(head_op(&ws, &other), op);
}

/// A delete that the library refuses because the photo's sealed metadata does not read is not told as
/// one that is never tried again.
#[tokio::test]
async fn a_delete_refused_for_a_file_that_does_not_read_may_be_tried_again() {
    let EscrowRun {
        _scratch,
        mut ws,
        other,
        ..
    } = escrow_run().await;
    let original = ws.original_path(&other).expect("a path");
    let blob = original.with_file_name(format!("{}.metadata.bin", other.simple()));
    std::fs::remove_file(blob).expect("removes");
    let request = request(TrashAction::Delete, other);
    let now = "2026-10-01T00:00:00Z".parse().expect("a timestamp");
    let refused = prepare_trash_op(&mut ws, &other, &request, None, now).expect_err("refused");
    assert_eq!(refused.kind, "library");
    assert!(!refused.permanent, "{refused:?}");
}

/// So is one that is refused because what an earlier write left cannot be settled yet.
#[tokio::test]
async fn a_delete_refused_for_an_unsettled_write_may_be_tried_again() {
    let EscrowRun {
        _scratch,
        mut ws,
        other,
        ..
    } = escrow_run().await;
    let commits = _scratch.0.join("library/.library/commits");
    std::fs::create_dir_all(&commits).expect("a folder");
    std::fs::write(commits.join("left.cbor"), b"not read by this build").expect("a record");
    let request = request(TrashAction::Delete, other);
    let now = "2026-10-01T00:00:00Z".parse().expect("a timestamp");
    let refused = prepare_trash_op(&mut ws, &other, &request, None, now).expect_err("refused");
    assert!(refused.message.contains("commit record"), "{refused:?}");
    assert!(!refused.permanent, "{refused:?}");
}

/// A file that does not go with its photo is named by `trash`, the run is partial, and the same command
/// again takes it along once it can be written.
#[test]
fn a_trash_run_names_a_file_that_stays_and_takes_it_along_later() {
    use crate::left_behind::tests::{held, status};

    let mut held = held();
    let ws = &mut held.ws;
    let delete = request(TrashAction::Delete, held.photo);
    let restore = request(TrashAction::TrashRestore, held.photo);
    for (request, in_trash) in [(&delete, false), (&restore, true)] {
        ws.hold_newer(vec![held.file]);
        let left = trash_in_library(ws, request);
        assert_eq!((left.local, left.failed), (1, 0));
        assert_eq!(left.left_behind.len(), 1, "{:?}", request.action);
        assert_eq!(left.left_behind[0].in_trash, in_trash);
        assert_eq!(status(&left), 8);

        ws.hold_newer(vec![]);
        let records = chain_len(ws, &held.photo);
        let again = trash_in_library(ws, request);
        assert_eq!((again.local, again.left_behind.len()), (1, 0));
        assert_eq!(status(&again), 0);
        assert_eq!(ws.is_trashed(&held.file), !in_trash);
        assert_eq!(
            chain_len(ws, &held.photo),
            records,
            "the photo is not signed again"
        );
    }
}

/// Restoring a photo whose file was left in the trash brings a copy of the file. The photo itself was
/// never in the trash where it is now, so all it has to send is the mark that it got the copy.
#[test]
fn a_restore_that_only_brings_a_file_sends_the_mark_of_its_copy() {
    use capsule_core::crypto::provenance::Action;

    let (mut held, entry, _) = crate::left_behind::tests::moved_without_its_file();
    let restore = request(TrashAction::TrashRestore, entry);
    let now = jiff::Timestamp::UNIX_EPOCH;
    let prepared = prepare_trash_op(&mut held.ws, &entry, &restore, None, now).expect("prepared");
    assert!(!prepared.is_level);
    let records = held.ws.asset(&entry).unwrap().chain.records();
    let actions: Vec<_> = records.iter().map(|r| r.manifest.core.action).collect();
    assert_eq!(actions, [Action::Create, Action::MetadataUpdate]);
    assert_eq!(held.ws.attached_files(&entry).len(), 1);
    let refused = prepare_trash_op(&mut held.ws, &entry, &restore, None, now);
    assert_eq!(
        refused.expect_err("nothing to restore").kind,
        "not_in_trash"
    );
}

/// A restore that also gives the photo a copy of a file ends in the mark of that copy. When it could not
/// be sent, the same command again sends both records and signs nothing.
#[tokio::test]
async fn a_restore_with_a_marked_copy_is_sent_again_after_a_failed_send() {
    use capsule_core::crypto::provenance::Action;

    let mut held = crate::left_behind::tests::held();
    let (ws, photo) = (&mut held.ws, held.photo);
    // The file goes to the trash with its photo, and cannot come back itself.
    ws.hold_newer(vec![]);
    ws.soft_delete(&photo, 0).expect("deleted");
    ws.hold_newer(vec![held.file]);
    let feed = vec![listed(ws, &photo, 1)];
    let restore = request(TrashAction::TrashRestore, photo);

    let problem = serde_json::json!({ "type": "about:blank", "title": "Down", "status": 503 });
    let (remote, session, _) = ops_mock(503, problem, feed.clone()).await;
    let summary = trash_with(&remote, ws, session, &restore).await;
    assert_eq!((summary.applied, summary.failed), (0, 1), "{summary:#?}");
    let signed = ws.asset(&photo).expect("held").chain.records().iter();
    let signed: Vec<_> = signed.map(|r| r.manifest.core.action).collect();
    let expected = [
        Action::Create,
        Action::Delete,
        Action::TrashRestore,
        Action::MetadataUpdate,
    ];
    assert_eq!(signed, expected);

    let (remote, session, seen) = ops_mock(200, applied_body(photo, "metadata-update"), feed).await;
    let summary = trash_with(&remote, ws, session, &restore).await;
    assert_eq!((summary.applied, summary.failed), (1, 0), "{summary:#?}");
    assert_eq!(posted_ops(&seen), 2, "the restore, then the mark");
    assert_eq!(chain_len(ws, &photo), expected.len(), "nothing new signed");
}

/// A library of two albums against the escrow mock, which refuses one album's escrow as
/// full: one asset in each album, and a resumed session against the mock.
struct EscrowRun {
    _scratch: Scratch,
    ws: Workspace,
    full_album: Uuid,
    other_album: Uuid,
    held_back: Uuid,
    other: Uuid,
    mock: EscrowMock,
    remote: RemoteConfig,
    session: Session,
}

async fn escrow_run() -> EscrowRun {
    let scratch = Scratch::new();
    let lib = scratch.0.join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let mut ws = Workspace::create_with_params(
        &lib,
        b"passphrase",
        capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let full_album = ws.default_album_id();
    let other_album = Uuid::now_v7();
    ws.ensure_album(full_album, "Full").unwrap();
    ws.ensure_album(other_album, "Other").unwrap();
    let opts = capsule_library::lifecycle::SignedImportOptions {
        move_source: false,
        defer_source_release: false,
        ..Default::default()
    };
    let mut import = |album: Uuid, name: &str, bytes: &[u8]| {
        let source = scratch.0.join(name);
        std::fs::write(&source, bytes).unwrap();
        ws.import_asset_with(album, &source, &opts)
            .unwrap()
            .asset_id
    };
    let held_back = import(full_album, "full.jpg", b"full album photo");
    let other = import(other_album, "other.jpg", b"other album photo");

    let mock = EscrowMock {
        full_for: full_album,
        seen: std::sync::Arc::default(),
    };
    let origin = serve_escrow_mock(mock.clone()).await;
    let (remote, session) = remote_at(&origin);
    EscrowRun {
        _scratch: scratch,
        ws,
        full_album,
        other_album,
        held_back,
        other,
        mock,
        remote,
        session,
    }
}

/// Every surface at `origin`, and a session resumed against it.
pub(crate) fn remote_at(origin: &str) -> (RemoteConfig, Session) {
    let remote = RemoteConfig {
        auth_endpoint: format!("{origin}/v1/auth"),
        sync_endpoint: origin.to_owned(),
        upload_endpoint: format!("{origin}/v1/upload"),
        albums_endpoint: format!("{origin}/v1/albums"),
    };
    let session = AuthClient::new(&remote.auth_endpoint)
        .expect("a base url")
        .resume(capsule_sdk::auth::PersistedSession {
            access_token: "access".to_owned().into(),
            refresh_token: "refresh".to_owned().into(),
            access_expires_at_unix: FAR_FUTURE_UNIX,
        })
        .expect("a resumed session");
    (remote, session)
}

// ── Trash (`capsule trash delete|restore`, #875) ────────────────────────

/// A library holding one imported asset, in the default album.
fn trash_library(scratch: &Scratch) -> (Workspace, Uuid) {
    let lib = scratch.0.join("library");
    std::fs::create_dir_all(&lib).unwrap();
    let mut ws = Workspace::create_with_params(
        &lib,
        b"passphrase",
        capsule_core::crypto::primitives::Argon2Params {
            mem_kib: 64,
            t_cost: 1,
            p_cost: 1,
        },
    )
    .unwrap();
    let album = ws.default_album_id();
    ws.ensure_album(album, "Default").unwrap();
    let source = scratch.0.join("photo.jpg");
    std::fs::write(&source, b"a photo").unwrap();
    let opts = capsule_library::lifecycle::SignedImportOptions {
        move_source: false,
        defer_source_release: false,
        ..Default::default()
    };
    let asset = ws
        .import_asset_with(album, &source, &opts)
        .unwrap()
        .asset_id;
    (ws, asset)
}

fn request(action: TrashAction, asset: Uuid) -> TrashRequest {
    TrashRequest {
        action,
        assets: vec![asset],
        retain_days: Some(30),
    }
}

fn chain_len(ws: &Workspace, asset: &Uuid) -> usize {
    ws.asset(asset).expect("held").chain.records().len()
}

/// The op body for `asset`'s chain head, as a delivery sends it.
fn head_op(ws: &Workspace, asset: &Uuid) -> Vec<u8> {
    let state = ws.asset(asset).expect("held");
    encode_op(ws, asset, state.chain.records().last().expect("a head")).expect("encodes")
}

fn head_action(ws: &Workspace, asset: &Uuid) -> capsule_core::crypto::provenance::Action {
    ws.asset(asset)
        .expect("held")
        .chain
        .records()
        .last()
        .expect("a head")
        .manifest
        .core
        .action
}

/// A delete signs one record carrying its retention floor, and its op is that record. Run again
/// (a send that did not land), it resends the same head rather than signing a second delete.
#[test]
fn a_trash_delete_signs_one_delete_and_resends_it_on_a_rerun() {
    use capsule_core::crypto::provenance::Action;
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let before = chain_len(&ws, &asset);
    let now = early();

    let first = prepare_trash_op(
        &mut ws,
        &asset,
        &request(TrashAction::Delete, asset),
        None,
        now,
    )
    .expect("prepared");
    assert_eq!(head_action(&ws, &asset), Action::Delete);
    assert_eq!(chain_len(&ws, &asset), before + 1);
    let first_op = head_op(&ws, &asset);
    let sent: capsule_sdk::rest::types::OpRequest =
        serde_json::from_slice(&first_op).expect("an op");
    assert_eq!(sent.manifest_envelope.action, "delete");
    assert!(sent.manifest_envelope.retention_until.is_value());
    assert_eq!(
        first.retention_until,
        sent.manifest_envelope.retention_until.into_option()
    );

    let again = prepare_trash_op(
        &mut ws,
        &asset,
        &request(TrashAction::Delete, asset),
        None,
        now,
    )
    .expect("prepared");
    assert_eq!(chain_len(&ws, &asset), before + 1, "no second delete");
    assert_eq!(again.retention_until, first.retention_until);
    assert_eq!(head_op(&ws, &asset), first_op, "the same head is resent");
}

/// A restore signs a `trash-restore` onto the delete it undoes.
#[test]
fn a_trash_restore_signs_a_restore_onto_the_delete() {
    use capsule_core::crypto::provenance::Action;
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    ws.soft_delete(&asset, 30).expect("deleted");
    let prepared = prepare_trash_op(
        &mut ws,
        &asset,
        &request(TrashAction::TrashRestore, asset),
        None,
        early(),
    )
    .expect("prepared");
    assert_eq!(head_action(&ws, &asset), Action::TrashRestore);
    let sent: capsule_sdk::rest::types::OpRequest =
        serde_json::from_slice(&head_op(&ws, &asset)).expect("an op");
    assert_eq!(sent.manifest_envelope.action, "trash-restore");
    assert!(prepared.retention_until.is_some(), "the delete's floor");
}

/// What the library already knows refuses before anything is signed: an asset it does not
/// hold, a restore of an asset not in the trash, and a restore after the delete's signed
/// retention floor — the last as `retention_elapsed` with the server's code and that floor.
#[test]
fn a_trash_run_refuses_locally_what_it_already_knows_without_signing() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let now = early();
    let restore = request(TrashAction::TrashRestore, asset);

    let unknown = Uuid::now_v7();
    let failure = prepare_trash_op(&mut ws, &unknown, &restore, None, now).expect_err("unknown");
    assert_eq!(failure.kind, "not_found");

    let before = chain_len(&ws, &asset);
    let failure = prepare_trash_op(&mut ws, &asset, &restore, None, now).expect_err("not trashed");
    assert_eq!(failure.kind, "not_in_trash");
    assert!(failure.permanent);
    assert_eq!(chain_len(&ws, &asset), before, "nothing signed");

    ws.soft_delete(&asset, 1).expect("deleted");
    let before = chain_len(&ws, &asset);
    let later = far_future();
    let failure = prepare_trash_op(&mut ws, &asset, &restore, None, later).expect_err("too late");
    assert_eq!(failure.kind, "retention_elapsed");
    assert_eq!(
        failure.code.as_deref(),
        Some(capsule_i18n::error_codes::UPLOAD_RETENTION_ELAPSED)
    );
    assert!(failure.permanent);
    assert_eq!(
        failure.retention_until,
        trashed_until(ws.asset(&asset).expect("held"))
    );
    assert!(failure.retention_until.is_some());
    assert_eq!(chain_len(&ws, &asset), before, "nothing signed");

    // The server received the delete later than it was signed, so its window is still open.
    let feed = capsule_sdk::sync::FeedEntry {
        album_id: Vec::new(),
        sync_seq: 2,
        protocol_version: String::new(),
        kind: capsule_sdk::sync::ChangeKind::Deleted,
        asset_id: asset.to_string().into_bytes(),
        manifest_cbor: Vec::new(),
        metadata_blob: Vec::new(),
        blobs: capsule_sdk::sync::BlobManifest::default(),
        derivative_manifests: Vec::new(),
        original_held: true,
        purged: false,
        retention_secs: Some(60),
        changed_at: later.to_string(),
    };
    let chains = held::ServerChains::from_feed(&[feed]);
    prepare_trash_op(&mut ws, &asset, &restore, Some(&chains), later).expect("in time");
    assert_eq!(chain_len(&ws, &asset), before + 1);
}

/// **With no account signed in, the trash works on the library alone.** Both ways sign their record
/// and say that no server was told; what the library refuses is a failure as ever, and no server
/// is named in it.
#[tokio::test]
async fn a_trash_run_without_a_session_signs_in_the_library_alone() {
    use capsule_core::crypto::provenance::Action;
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let store = SessionStore::new(scratch.0.join("session.json"));
    let remote = RemoteConfig::from_env();
    for (action, signed, line) in [
        (
            TrashAction::Delete,
            Action::Delete,
            "1 asset moved to the trash in the library;",
        ),
        (
            TrashAction::TrashRestore,
            Action::TrashRestore,
            "1 asset restored from the trash in the library;",
        ),
    ] {
        let summary = trash(&remote, &store, &mut ws, &request(action, asset))
            .await
            .expect("a run");
        assert_eq!((summary.local, summary.failed), (1, 0), "{summary:#?}");
        let outcome = &summary.outcomes[0];
        assert_eq!(outcome.status, TrashStatus::Local);
        assert_eq!(
            outcome.retention_until.is_some(),
            action == TrashAction::Delete
        );
        assert_eq!(head_action(&ws, &asset), signed);
        assert!(trash_line(&summary).starts_with(line), "{summary:#?}");
    }

    ws.soft_delete(&asset, 0).expect("deleted");
    let restore = request(TrashAction::TrashRestore, asset);
    let summary = trash(&remote, &store, &mut ws, &restore)
        .await
        .expect("a run");
    let error = summary.outcomes[0].error.as_ref().expect("too late");
    assert_eq!(error.kind, "retention_elapsed");
    assert!(!error.message.contains("server"), "{}", error.message);
    assert_eq!(head_action(&ws, &asset), Action::Delete, "nothing signed");
}

/// Every `METHOD path` a mock answered, in order, but the feed pulls.
type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// The feed entry naming `asset` indexed on the server, its head the record at `at` of the
/// library's chain.
fn listed(ws: &Workspace, asset: &Uuid, at: usize) -> serde_json::Value {
    use base64::Engine as _;
    let state = ws.asset(asset).expect("held");
    let record = &state.chain.records()[at];
    let cbor = capsule_core::cbor::to_canonical_vec(record).expect("encodes");
    serde_json::json!({
        "asset_id": asset.to_string(),
        "album_id": state.album_id.to_string(),
        "protocol_version": capsule_core::crypto::primitives::PROTOCOL_VERSION,
        "sync_seq": at + 1,
        "change": if at == 0 { "created" } else { "updated" },
        "manifest_cbor": base64::engine::general_purpose::STANDARD.encode(cbor),
        "metadata_blob": "metadata",
        "blobs": [],
        "original_held": true,
        "changed_at": "2026-10-01T00:00:00Z",
    })
}

/// The feed's answer to `line` when it is a feed pull: `entries` on the first page, then an
/// empty one. `None` for any other request.
fn feed_answer(line: &str, entries: &[serde_json::Value]) -> Option<(u16, &'static str, String)> {
    if !line.starts_with("GET /v1/sync") {
        return None;
    }
    let first = !line.contains("cursor=");
    let page = serde_json::json!({
        "entries": if first { entries.to_vec() } else { Vec::new() },
        "next_cursor": "after-the-listing",
        "has_more": false,
    });
    Some((200, "application/json", page.to_string()))
}

/// Serve a mock whose feed lists `feed`, and which answers every other request with `status`
/// and `body`; return the endpoints and a session against it, with the requests it answered.
async fn ops_mock(
    status: u16,
    body: serde_json::Value,
    feed: Vec<serde_json::Value>,
) -> (RemoteConfig, Session, Seen) {
    let seen = Seen::default();
    let sink = seen.clone();
    let answer = move |line: &str| {
        if let Some(page) = feed_answer(line, &feed) {
            return page;
        }
        sink.lock().unwrap().push(line.to_owned());
        let content_type = if status == 200 {
            "application/json"
        } else {
            "application/problem+json"
        };
        (status, content_type, body.to_string())
    };
    let (remote, session) = remote_at(&serve_mock(answer).await);
    (remote, session, seen)
}

/// **The refusal this command exists to surface.** The server answers a restore with
/// `409 error.upload.retention_elapsed` — its clock is past the floor this device's was not.
/// The asset is reported failed with the stable `retention_elapsed` kind, the server's code and
/// the delete's signed floor, permanent, and the op was sent exactly once.
#[tokio::test]
async fn a_restore_the_server_refuses_as_too_late_is_a_permanent_retention_elapsed() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    ws.soft_delete(&asset, 30).expect("deleted");
    let (remote, session, seen) = ops_mock(
        409,
        serde_json::json!({
            "type": "about:blank",
            "title": "Retention elapsed",
            "status": 409,
            "detail": "this asset's retention window has closed, so it can no longer be restored",
            "code": "error.upload.retention_elapsed",
            "retention_until": "2026-09-01T00:00:00Z",
        }),
        vec![listed(&ws, &asset, 1)],
    )
    .await;

    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::TrashRestore, asset),
    )
    .await;

    assert_eq!((summary.applied, summary.failed), (0, 1));
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.status, TrashStatus::Failed);
    let error = outcome.error.as_ref().expect("an error");
    assert_eq!(error.kind, "retention_elapsed");
    assert_eq!(
        error.code.as_deref(),
        Some("error.upload.retention_elapsed")
    );
    assert!(error.permanent, "not retried");
    assert_eq!(
        error.retention_until,
        trashed_until(ws.asset(&asset).expect("held"))
    );
    let album = ws.asset(&asset).expect("held").album_id;
    assert_eq!(
        *seen.lock().unwrap(),
        vec![format!("POST /v1/albums/{album}/ops")],
        "sent once, to the asset's album"
    );

    let json = serde_json::to_value(&summary).expect("serializes");
    assert_eq!(json["action"], "trash-restore");
    assert_eq!(json["outcomes"][0]["status"], "failed");
    assert_eq!(json["outcomes"][0]["error"]["kind"], "retention_elapsed");
    assert_eq!(
        json["outcomes"][0]["error"]["code"],
        "error.upload.retention_elapsed"
    );
}

/// An applied delete is reported with the feed position the server gave it.
#[tokio::test]
async fn an_applied_delete_reports_its_feed_position() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let (remote, session, _) = ops_mock(
        200,
        serde_json::json!({
            "asset_id": asset.to_string(),
            "sync_seq": 7,
            "action": "delete",
            "replayed": false,
        }),
        vec![listed(&ws, &asset, 0)],
    )
    .await;

    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::Delete, asset),
    )
    .await;

    assert_eq!((summary.applied, summary.failed), (1, 0));
    assert_eq!(summary.outcomes[0].status, TrashStatus::Applied);
    assert_eq!(summary.outcomes[0].sync_seq, Some(7));
    assert!(
        summary.outcomes[0].retention_until.is_some(),
        "the sent delete's window is reported"
    );
    assert_eq!(
        trash_line(&summary),
        "1 asset moved to the trash on the server"
    );
}

/// An asset already deleted locally (as `capsule cull --sweep` does) is resent with the window
/// its delete was signed with, not `--retain-days`, and the outcome reports the window sent.
#[tokio::test]
async fn a_resent_delete_reports_the_window_it_carries_not_the_flag() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    ws.soft_delete(&asset, 5).expect("swept");
    let before = chain_len(&ws, &asset);
    let swept_until = ws
        .asset(&asset)
        .expect("held")
        .chain
        .records()
        .last()
        .expect("a head")
        .manifest
        .core
        .retention_until
        .clone()
        .expect("a delete carries its floor");
    let (remote, session, _) = ops_mock(
        200,
        serde_json::json!({
            "asset_id": asset.to_string(),
            "sync_seq": 8,
            "action": "delete",
            "replayed": false,
        }),
        vec![listed(&ws, &asset, 0)],
    )
    .await;

    // `request` asks for 30 days; the swept delete carries 5.
    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::Delete, asset),
    )
    .await;

    assert_eq!((summary.applied, summary.failed), (1, 0));
    assert_eq!(chain_len(&ws, &asset), before, "no second delete signed");
    assert_eq!(
        summary.outcomes[0].retention_until.as_deref(),
        Some(swept_until.as_str())
    );
    let json = serde_json::to_value(&summary).expect("serializes");
    assert_eq!(json["outcomes"][0]["retention_until"], swept_until);
}

/// Held bytes no resend can fix — not an op, or an op naming no album — are refused for good
/// before anything is sent.
#[tokio::test]
async fn bytes_that_are_not_a_sendable_op_are_refused_for_good() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    ws.soft_delete(&asset, 30).expect("deleted");
    let op = delete_op(&ws, &asset).expect("encodes").expect("a delete");
    let mut request: capsule_sdk::rest::types::OpRequest =
        serde_json::from_slice(&op).expect("an op");
    request.manifest_envelope.album_id = capsule_sdk::rest::Nullable::Absent;
    let albumless = serde_json::to_vec(&request).expect("encodes");
    let (remote, session, seen) = ops_mock(500, serde_json::json!({}), Vec::new()).await;

    for bytes in [b"not an op".to_vec(), albumless] {
        let failure = send_op(&remote, session.clone(), &bytes)
            .await
            .expect_err("refused");
        assert_eq!(failure.kind, "not_an_op");
        assert!(failure.permanent);
    }
    assert!(seen.lock().unwrap().is_empty(), "nothing was sent");
}

/// A server fault is not a judgement of the op: it fails the asset without being permanent,
/// so a re-run resends the same head.
#[tokio::test]
async fn a_server_fault_is_a_transient_failure() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let (remote, session, _) = ops_mock(
        500,
        serde_json::json!({
            "type": "about:blank",
            "status": 500,
            "detail": "the lifecycle write could not be applied",
            "code": "error.internal",
        }),
        vec![listed(&ws, &asset, 0)],
    )
    .await;

    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::Delete, asset),
    )
    .await;

    let error = summary.outcomes[0].error.as_ref().expect("an error");
    assert_eq!(error.kind, "unavailable");
    assert!(!error.permanent);
    assert_eq!(error.retention_until, None);
}

// ── Redaction (#994) ────────────────────────────────────────────────────

/// A server holding three upload sessions — two of `asset`'s, one of another asset's — whose
/// cancel answers `204` for `s-open` and `409 session_not_active` for `s-final`, and which
/// applies every lifecycle op; its feed lists `feed`.
async fn redaction_mock(
    asset: Uuid,
    feed: Vec<serde_json::Value>,
) -> (RemoteConfig, Session, Seen) {
    let seen = Seen::default();
    let sink = seen.clone();
    let answer = move |line: &str| {
        if let Some(page) = feed_answer(line, &feed) {
            return page;
        }
        sink.lock().unwrap().push(line.to_owned());
        let session = |id: &str, asset_id: &str, status: &str| {
            serde_json::json!({
                "id": id, "asset_id": asset_id, "album_id": null, "blob_role": "original",
                "status": status, "received_bytes": 4096, "total_size": 8192,
                "created_at": "2026-10-01T00:00:00Z", "last_progress_at": "2026-10-01T00:00:00Z",
            })
        };
        match line {
            "GET /v1/upload/sessions" => {
                let body = serde_json::json!({ "sessions": [
                    session("s-open", &asset.to_string(), "uploading"),
                    session("s-elsewhere", &Uuid::now_v7().to_string(), "uploading"),
                    session("s-final", &asset.to_string(), "waiting_for_processing"),
                ]});
                (200, "application/json", body.to_string())
            }
            "DELETE /v1/upload/s-open" => (204, "application/json", String::new()),
            "DELETE /v1/upload/s-final" => {
                let problem = serde_json::json!({
                    "type": "about:blank", "status": 409, "detail": "Session not active",
                    "code": "error.upload.session_not_active",
                });
                (409, "application/problem+json", problem.to_string())
            }
            line if line.starts_with("POST /v1/albums/") => {
                let applied = serde_json::json!({
                    "asset_id": asset.to_string(), "sync_seq": 9, "action": "delete",
                    "replayed": false,
                });
                (200, "application/json", applied.to_string())
            }
            _ => (501, "application/problem+json", "{}".to_owned()),
        }
    };
    let (remote, session) = remote_at(&serve_mock(answer).await);
    (remote, session, seen)
}

/// **A delete redacts the asset's in-flight upload before the delete is sent.** Each of the
/// asset's open sessions is cancelled, another asset's is not touched, and a session that was
/// already finalizing (`409`) is reported as such rather than failing the delete, which is
/// sent after it so it supersedes the create that session completes.
#[tokio::test]
async fn a_delete_aborts_the_assets_open_upload_sessions_before_sending_the_delete() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let (remote, session, seen) = redaction_mock(asset, vec![listed(&ws, &asset, 0)]).await;

    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::Delete, asset),
    )
    .await;

    assert_eq!((summary.applied, summary.failed), (1, 0), "{summary:#?}");
    assert_eq!(
        summary.outcomes[0].redaction,
        Some(TrashRedaction {
            cancelled: 1,
            finalizing: 1,
            error: None,
        })
    );
    let album = ws.asset(&asset).expect("held").album_id;
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            "GET /v1/upload/sessions".to_owned(),
            "DELETE /v1/upload/s-open".to_owned(),
            "DELETE /v1/upload/s-final".to_owned(),
            format!("POST /v1/albums/{album}/ops"),
        ],
        "the sessions are aborted first, then the delete is sent once"
    );
    let json = serde_json::to_value(&summary).expect("serializes");
    assert_eq!(json["outcomes"][0]["redaction"]["cancelled"], 1);
    assert_eq!(json["outcomes"][0]["redaction"]["finalizing"], 1);
}

/// A redaction that cannot reach the session listing is reported, and the delete is still
/// sent: this device uploads nothing more of a trashed asset either way. A restore redacts
/// nothing.
#[tokio::test]
async fn a_failed_redaction_is_reported_and_the_delete_still_sent() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let (remote, session, seen) = ops_mock(
        200,
        serde_json::json!({
            "asset_id": asset.to_string(),
            "sync_seq": 7,
            "action": "delete",
            "replayed": false,
        }),
        vec![listed(&ws, &asset, 0)],
    )
    .await;

    let summary = trash_with(
        &remote,
        &mut ws,
        session.clone(),
        &request(TrashAction::Delete, asset),
    )
    .await;
    assert_eq!(summary.outcomes[0].status, TrashStatus::Applied);
    let redaction = summary.outcomes[0].redaction.as_ref().expect("a redaction");
    assert!(redaction.error.is_some(), "{redaction:?}");
    assert_eq!((redaction.cancelled, redaction.finalizing), (0, 0));
    assert!(
        seen.lock()
            .unwrap()
            .last()
            .is_some_and(|line| line.starts_with("POST /v1/albums/")),
        "the delete was sent"
    );

    let restored = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::TrashRestore, asset),
    )
    .await;
    assert_eq!(
        restored.outcomes[0].redaction, None,
        "a restore redacts nothing"
    );
}

/// **A push skips a trashed asset.** Its upload is redacted: nothing of it is planned or sent,
/// it has no outcome, and the summary counts it apart. A dry run reports it the same way.
#[tokio::test]
async fn a_trashed_asset_is_skipped_by_a_push() {
    for dry_run in [false, true] {
        let EscrowRun {
            _scratch,
            mut ws,
            other_album,
            held_back,
            other,
            mock,
            remote,
            session,
            ..
        } = escrow_run().await;
        ws.soft_delete(&other, 30).expect("deletes");

        let summary = push_with(
            &remote,
            &mut ws,
            session,
            PushOptions {
                dry_run,
                ..PushOptions::default()
            },
            PushRun::default(),
        )
        .await
        .expect("the run reaches its assets");

        assert_eq!(summary.trashed_assets, 1, "{summary:#?}");
        assert_eq!(summary.assets, 2);
        let ids: Vec<&str> = summary
            .outcomes
            .iter()
            .map(|o| o.asset_id.as_str())
            .collect();
        assert_eq!(ids, vec![held_back.to_string()], "dry run: {dry_run}");
        let json = serde_json::to_value(&summary).expect("serializes");
        assert_eq!(json["trashed_assets"], 1);
        assert!(
            custody_line(&summary).contains("Skipped 1 in the trash"),
            "{}",
            custody_line(&summary)
        );
        // The feed lists nothing, so the trashed asset's delete stays held; a dry run reads no
        // server truth for it at all.
        let held: Vec<_> = summary
            .held_records
            .iter()
            .map(|o| {
                (
                    o.asset_id.clone(),
                    o.status,
                    o.held.as_ref().map(|h| h.reason),
                )
            })
            .collect();
        let expected = if dry_run {
            Vec::new()
        } else {
            vec![(
                other.to_string(),
                TrashStatus::Held,
                Some(HoldReason::NotIndexed),
            )]
        };
        assert_eq!(held, expected, "dry run: {dry_run}");
        assert!(
            !mock.seen.lock().unwrap().iter().any(|line| {
                (line.contains(&other_album.to_string()) || line.contains(&other.to_string()))
                    && !line.contains("/escrow/")
            }),
            "nothing of the trashed asset was sent (dry run: {dry_run})"
        );
    }
}

// ── Held lifecycle records (#1029) ──────────────────────────────────────

fn applied_body(asset: Uuid, action: &str) -> serde_json::Value {
    serde_json::json!({
        "asset_id": asset.to_string(),
        "sync_seq": 11,
        "action": action,
        "replayed": false,
    })
}

fn posted_ops(seen: &Seen) -> usize {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|line| line.starts_with("POST /v1/albums/"))
        .count()
}

/// **The server never sees a delete for an asset it has not indexed.** The feed does not list
/// the asset, so its delete is signed in the library and held there: the upload is still
/// redacted, nothing is posted to the ops surface, and the run neither applies nor fails it.
#[tokio::test]
async fn a_delete_of_an_asset_the_server_has_not_indexed_is_held() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let (remote, session, seen) = ops_mock(200, applied_body(asset, "delete"), Vec::new()).await;

    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::Delete, asset),
    )
    .await;

    assert_eq!(
        (summary.applied, summary.held, summary.failed),
        (0, 1, 0),
        "{summary:#?}"
    );
    let outcome = &summary.outcomes[0];
    assert_eq!(outcome.status, TrashStatus::Held);
    assert_eq!(
        outcome.held,
        Some(TrashHold {
            reason: HoldReason::NotIndexed,
            retention_until: None,
        })
    );
    assert!(outcome.redaction.is_some(), "the upload is still redacted");
    assert!(outcome.retention_until.is_some(), "the signed window");
    assert_eq!(
        head_action(&ws, &asset),
        capsule_core::crypto::provenance::Action::Delete,
        "the delete is signed and kept in the library"
    );
    assert_eq!(posted_ops(&seen), 0, "nothing reached the ops surface");
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|line| line == "GET /v1/upload/sessions"),
        "the redaction ran"
    );
    assert_eq!(
        trash_line(&summary),
        "0 assets moved to the trash on the server, 1 held in the library until the server may \
         take it"
    );
    let json = serde_json::to_value(&summary).expect("serializes");
    assert_eq!(json["held"], 1);
    assert_eq!(json["outcomes"][0]["status"], "held");
    assert_eq!(json["outcomes"][0]["held"]["reason"], "not_indexed");
}

/// A feed that cannot be read says nothing about what the server indexed, so nothing is sent:
/// the asset fails as `unavailable`, which a re-run can clear, and its record stays signed.
#[tokio::test]
async fn an_unreadable_feed_sends_nothing_and_fails_transiently() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let seen = Seen::default();
    let sink = seen.clone();
    let answer = move |line: &str| {
        sink.lock().unwrap().push(line.to_owned());
        let problem = serde_json::json!({
            "type": "about:blank", "status": 500, "detail": "down", "code": "error.internal",
        });
        (500, "application/problem+json", problem.to_string())
    };
    let (remote, session) = remote_at(&serve_mock(answer).await);

    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::Delete, asset),
    )
    .await;

    assert_eq!((summary.applied, summary.held, summary.failed), (0, 0, 1));
    let error = summary.outcomes[0].error.as_ref().expect("an error");
    assert_eq!(error.kind, "unavailable");
    assert!(!error.permanent, "a re-run can send it");
    assert_eq!(posted_ops(&seen), 0, "nothing reached the ops surface");
    assert_eq!(
        head_action(&ws, &asset),
        capsule_core::crypto::provenance::Action::Delete
    );
}

/// Once the create is indexed, a restore made after a held delete sends both, the delete
/// first, so each chains onto the server's head in turn.
#[tokio::test]
async fn a_restore_after_a_held_delete_sends_the_delete_then_the_restore() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let at_create = listed(&ws, &asset, 0);
    ws.soft_delete(&asset, 30).expect("deleted");
    let (remote, session, seen) =
        ops_mock(200, applied_body(asset, "trash-restore"), vec![at_create]).await;

    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::TrashRestore, asset),
    )
    .await;

    assert_eq!(
        (summary.applied, summary.held, summary.failed),
        (1, 0, 0),
        "{summary:#?}"
    );
    assert_eq!(posted_ops(&seen), 2, "the held delete, then the restore");
}

/// **A restore of a held delete that asks for no time is never sent.** Sending the pair would have
/// the server apply the delete, refuse the restore and purge the asset. Nothing is sent, the asset
/// is reported held with the closed window, and the library keeps both records.
#[tokio::test]
async fn a_restore_of_a_held_delete_with_no_window_is_withheld() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let at_create = listed(&ws, &asset, 0);
    ws.soft_delete(&asset, 0).expect("deleted");
    let until = trashed_until(ws.asset(&asset).expect("held"));
    ws.restore_judged(&asset).expect("restored");
    let before = chain_len(&ws, &asset);
    let (remote, session, seen) =
        ops_mock(200, applied_body(asset, "trash-restore"), vec![at_create]).await;

    let summary = trash_with(
        &remote,
        &mut ws,
        session,
        &request(TrashAction::TrashRestore, asset),
    )
    .await;

    assert_eq!((summary.applied, summary.held, summary.failed), (0, 1, 0));
    assert_eq!(
        summary.outcomes[0].held,
        Some(TrashHold {
            reason: HoldReason::RestoreTooLate,
            retention_until: until,
        })
    );
    assert_eq!(posted_ops(&seen), 0);
    assert_eq!(chain_len(&ws, &asset), before, "nothing signed or dropped");
}

/// **A push sends a held delete once another device's upload is indexed.** The trashed asset's
/// create is on the feed, so its delete goes to the ops surface, once; the asset is still not
/// uploaded. A second push finds the server level with the library and sends nothing.
#[tokio::test]
async fn a_push_sends_a_held_delete_once_the_create_is_indexed() {
    let EscrowRun {
        _scratch,
        mut ws,
        other,
        ..
    } = escrow_run().await;
    let at_create = listed(&ws, &other, 0);
    ws.soft_delete(&other, 30).expect("deleted");
    let at_delete = listed(&ws, &other, 1);
    let escrow = EscrowMock {
        full_for: Uuid::now_v7(),
        seen: std::sync::Arc::default(),
    };
    let feed = std::sync::Arc::new(std::sync::Mutex::new(vec![at_create]));
    let (seen, listing) = (escrow.seen.clone(), feed.clone());
    let answer = move |line: &str| {
        let entries = listing.lock().unwrap().clone();
        if let Some(page) = feed_answer(line, &entries) {
            return page;
        }
        if line.starts_with("POST /v1/albums/") {
            escrow.seen.lock().unwrap().push(line.to_owned());
            return (
                200,
                "application/json",
                applied_body(other, "delete").to_string(),
            );
        }
        escrow.answer(line)
    };
    let (remote, session) = remote_at(&serve_mock(answer).await);
    let only_other = || PushRun {
        assets: Some(vec![other]),
        ..PushRun::default()
    };

    let summary = push_with(
        &remote,
        &mut ws,
        session.clone(),
        PushOptions::default(),
        only_other(),
    )
    .await
    .expect("the run completes");

    assert_eq!(summary.trashed_assets, 1);
    assert!(summary.outcomes.is_empty(), "nothing of it is uploaded");
    let statuses: Vec<_> = summary.held_records.iter().map(|o| o.status).collect();
    assert_eq!(statuses, vec![TrashStatus::Applied], "{summary:#?}");
    assert_eq!(posted_ops(&seen), 1, "the delete, once");
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("/v1/upload")),
        "no upload session was opened"
    );
    assert!(
        custody_line(&summary).contains("Sent the held delete of 1"),
        "{}",
        custody_line(&summary)
    );

    *feed.lock().unwrap() = vec![at_delete];
    let again = push_with(
        &remote,
        &mut ws,
        session,
        PushOptions::default(),
        only_other(),
    )
    .await
    .expect("the run completes");
    assert!(again.held_records.is_empty(), "{again:#?}");
    assert_eq!(posted_ops(&seen), 1, "nothing sent again");
}

// ── Records after a live asset's create (#1053) ─────────────────────────

/// A mock whose feed lists `feed`, answering every lifecycle op as applied and everything else
/// as the escrow mock does (which refuses `full_for`'s escrow, so that album's assets are never
/// uploaded). Returns the endpoints, a session, and what the mock saw.
async fn live_records_mock(
    asset: Uuid,
    full_for: Uuid,
    feed: Vec<serde_json::Value>,
) -> (RemoteConfig, Session, Seen) {
    let escrow = EscrowMock {
        full_for,
        seen: std::sync::Arc::default(),
    };
    let seen = escrow.seen.clone();
    let answer = move |line: &str| {
        if let Some(page) = feed_answer(line, &feed) {
            return page;
        }
        if line.starts_with("POST /v1/albums/") {
            escrow.seen.lock().unwrap().push(line.to_owned());
            return (
                200,
                "application/json",
                applied_body(asset, "trash-restore").to_string(),
            );
        }
        escrow.answer(line)
    };
    let (remote, session) = remote_at(&serve_mock(answer).await);
    (remote, session, seen)
}

/// **A live asset's chain past its create reaches the server as lifecycle ops** (issue #1053).
/// The asset was deleted and restored after its create; the server indexes the create, so the
/// push sends the delete and then the restore, each chaining onto the one before, and reports
/// them applied. A second push against a server level with the library sends nothing more.
#[tokio::test]
async fn a_push_sends_a_live_assets_records_after_its_indexed_create() {
    use capsule_core::crypto::provenance::Action;
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        held_back,
        ..
    } = escrow_run().await;
    let at_create = listed(&ws, &held_back, 0);
    ws.soft_delete(&held_back, 30).expect("deleted");
    ws.restore(&held_back).expect("restored");
    assert_eq!(chain_len(&ws, &held_back), 3);
    let bundle = ws.upload_bundle(&held_back).expect("the create's bundle");
    assert_eq!(
        bundle.action,
        Action::Create,
        "an upload carries the create"
    );
    let (remote, session, seen) = live_records_mock(held_back, full_album, vec![at_create]).await;
    let only = || PushRun {
        assets: Some(vec![held_back]),
        ..PushRun::default()
    };

    let summary = push_with(&remote, &mut ws, session, PushOptions::default(), only())
        .await
        .expect("the run completes");

    assert_eq!(summary.trashed_assets, 0);
    let live: Vec<_> = summary
        .live_records
        .iter()
        .map(|o| (o.asset_id.clone(), o.status, o.retention_until.clone()))
        .collect();
    assert_eq!(
        live,
        vec![(held_back.to_string(), TrashStatus::Applied, None)],
        "{summary:#?}"
    );
    assert_eq!(posted_ops(&seen), 2, "the delete, then the restore");
    assert!(
        custody_line(&summary).contains("Sent the records after the create of 1 assets"),
        "{}",
        custody_line(&summary)
    );
    let json = serde_json::to_value(&summary).expect("serializes");
    assert_eq!(json["live_records"][0]["status"], "applied");

    let at_restore = listed(&ws, &held_back, 2);
    let (remote, session, seen) = live_records_mock(held_back, full_album, vec![at_restore]).await;
    let again = push_with(&remote, &mut ws, session, PushOptions::default(), only())
        .await
        .expect("the run completes");
    assert!(again.live_records.is_empty(), "{again:#?}");
    assert_eq!(posted_ops(&seen), 0, "level with the server: nothing sent");
}

/// A record the album's epoch closed before it was sent is signed again under the new epoch, which
/// is the only one the server takes, and is then sent.
#[tokio::test]
async fn a_push_signs_the_unsent_records_of_a_closed_epoch_again() {
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        held_back,
        ..
    } = escrow_run().await;
    let at_create = listed(&ws, &held_back, 0);
    ws.soft_delete(&held_back, 30).expect("deleted");
    ws.restore(&held_back).expect("restored");
    ws.set_caption(&held_back, "kept").expect("edited");
    let album = ws.asset(&held_back).expect("held").album_id;
    let rotated = ws.rotate_albums(
        &[album],
        &capsule_library::lifecycle::FeedRecords::default(),
    );
    assert_eq!(rotated.expect("rotates").rotated, [album]);
    let (remote, session, seen) = live_records_mock(held_back, full_album, vec![at_create]).await;
    let only = PushRun {
        assets: Some(vec![held_back]),
        ..PushRun::default()
    };

    let summary = push_with(&remote, &mut ws, session, PushOptions::default(), only)
        .await
        .expect("the run completes");

    let live: Vec<_> = summary.live_records.iter().map(|o| o.status).collect();
    assert_eq!(live, [TrashStatus::Applied], "{summary:#?}");
    assert_eq!(
        posted_ops(&seen),
        1,
        "one edit is left of the three records"
    );
    let records = ws.asset(&held_back).expect("held").chain.records();
    let epochs: Vec<u32> = records
        .iter()
        .map(|record| record.manifest.core.amk_version.0)
        .collect();
    assert_eq!(epochs, [1, 2]);
}

/// Move `asset`'s album to a new epoch, which closes the one its records are of.
fn rotate_album_of(ws: &mut Workspace, asset: &Uuid) {
    let album = ws.asset(asset).expect("held").album_id;
    let feed = capsule_library::lifecycle::FeedRecords::default();
    let rotated = ws.rotate_albums(&[album], &feed).expect("rotates");
    assert_eq!(rotated.rotated, [album]);
}

/// A delete and the restore that undid it come to nothing once their epoch closed. The server holds
/// the create, which is no op, so nothing is sent and nothing fails, whichever command delivers.
#[tokio::test]
async fn a_delete_taken_back_before_its_epoch_closed_sends_nothing() {
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        held_back,
        ..
    } = escrow_run().await;
    let at_create = listed(&ws, &held_back, 0);
    ws.soft_delete(&held_back, 30).expect("deleted");
    ws.restore(&held_back).expect("restored");
    rotate_album_of(&mut ws, &held_back);
    let feed = vec![at_create];
    let (remote, session, seen) = live_records_mock(held_back, full_album, feed.clone()).await;
    let only = PushRun {
        assets: Some(vec![held_back]),
        ..PushRun::default()
    };

    let summary = push_with(&remote, &mut ws, session, PushOptions::default(), only)
        .await
        .expect("the run completes");

    assert!(summary.live_records.is_empty(), "{summary:#?}");
    assert_eq!(posted_ops(&seen), 0);
    assert_eq!(chain_len(&ws, &held_back), 1);

    ws.soft_delete(&held_back, 30).expect("deleted");
    rotate_album_of(&mut ws, &held_back);
    let (remote, session, seen) = live_records_mock(held_back, full_album, feed).await;
    let restore = request(TrashAction::TrashRestore, held_back);
    let summary = trash_with(&remote, &mut ws, session, &restore).await;
    assert_eq!((summary.applied, summary.failed), (1, 0), "{summary:#?}");
    assert_eq!(summary.outcomes[0].sync_seq, None);
    assert_eq!(posted_ops(&seen), 0);
}

/// A delete signed again on the way out has a new date, and that is the one reported.
#[tokio::test]
async fn a_delete_signed_again_reports_the_date_that_was_sent() {
    for push in [false, true] {
        let EscrowRun {
            _scratch,
            mut ws,
            full_album,
            held_back,
            ..
        } = escrow_run().await;
        let feed = vec![listed(&ws, &held_back, 0)];
        ws.soft_delete(&held_back, 30).expect("deleted");
        let first = trashed_until(ws.asset(&held_back).expect("held"));
        rotate_album_of(&mut ws, &held_back);
        let (remote, session, _) = live_records_mock(held_back, full_album, feed).await;

        let outcomes = if push {
            let run = PushRun::default();
            push_with(&remote, &mut ws, session, PushOptions::default(), run)
                .await
                .expect("the run completes")
                .held_records
        } else {
            let delete = request(TrashAction::Delete, held_back);
            trash_with(&remote, &mut ws, session, &delete)
                .await
                .outcomes
        };

        let sent = trashed_until(ws.asset(&held_back).expect("held"));
        assert_ne!(sent, first, "signed again");
        let reported: Vec<_> = outcomes
            .iter()
            .map(|outcome| (outcome.status, outcome.retention_until.clone()))
            .collect();
        assert_eq!(reported, [(TrashStatus::Applied, sent)], "push: {push}");
    }
}

/// Until the server indexes the create, a live asset's later records are held in the library:
/// nothing reaches the ops surface, the asset is reported held as `not_indexed`, and a lone
/// create, which the upload itself delivers, has no entry at all.
#[tokio::test]
async fn a_live_assets_records_wait_for_its_create_to_be_indexed() {
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        held_back,
        other,
        ..
    } = escrow_run().await;
    ws.soft_delete(&held_back, 30).expect("deleted");
    ws.restore(&held_back).expect("restored");
    let (remote, session, seen) = live_records_mock(held_back, full_album, Vec::new()).await;

    let summary = push_with(
        &remote,
        &mut ws,
        session,
        PushOptions::default(),
        PushRun {
            assets: Some(vec![held_back, other]),
            ..PushRun::default()
        },
    )
    .await
    .expect("the run completes");

    let live: Vec<_> = summary
        .live_records
        .iter()
        .map(|o| {
            (
                o.asset_id.clone(),
                o.status,
                o.held.as_ref().map(|h| h.reason),
            )
        })
        .collect();
    assert_eq!(
        live,
        vec![(
            held_back.to_string(),
            TrashStatus::Held,
            Some(HoldReason::NotIndexed)
        )],
        "{summary:#?}"
    );
    assert_eq!(posted_ops(&seen), 0, "nothing reached the ops surface");
    assert!(
        custody_line(&summary)
            .contains("1 assets keep the records after their create held in the library"),
        "{}",
        custody_line(&summary)
    );
}

/// `listed`, with the feed also holding the original the create pins.
fn listed_with_original(ws: &Workspace, asset: &Uuid, at: usize) -> serde_json::Value {
    let state = ws.asset(asset).expect("held");
    let create = &state.chain.records()[0].manifest.core;
    let mut entry = listed(ws, asset, at);
    entry["blobs"] = serde_json::json!([{
        "hash": create.ciphertext_hash.to_hex(),
        "role": "original",
        "size": capsule_core::crypto::encryption::ciphertext_len(create.plaintext_size),
    }]);
    entry
}

/// **An asset edited since the server indexed its create is not a failure** (D1 of #1092's
/// review), whether the library kept the create's metadata blob (#1091) or was edited before it
/// kept one. The feed lists the asset and holds its original, so nothing of the create is left
/// to upload. The push reports it `indexed`, sends the edit as a lifecycle op, and exits zero; a
/// dry run plans it the same way.
#[tokio::test]
async fn a_push_skips_an_indexed_create_an_edit_superseded_and_sends_the_edit() {
    indexed_create_an_edit_superseded(false).await;
}

/// [`a_push_skips_an_indexed_create_an_edit_superseded_and_sends_the_edit`] for a library edited
/// before the create's blob was kept: still `indexed` while listed, and, not listed, a failure
/// of kind `bundle`, because its create has to be uploaded and cannot be.
#[tokio::test]
async fn an_indexed_create_with_no_kept_blob_is_skipped_and_fails_once_unlisted() {
    indexed_create_an_edit_superseded(true).await;
}

/// **An evicted original is not a failed push.** An asset whose create the server indexed and
/// whose original has left this device has nothing here to upload, so a push skips it as
/// `indexed`; one the server does not list still fails, because its create has to be uploaded.
#[tokio::test]
async fn an_indexed_asset_without_its_original_here_is_skipped_and_fails_once_unlisted() {
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        held_back,
        ..
    } = escrow_run().await;
    let at_create = listed_with_original(&ws, &held_back, 0);
    std::fs::remove_file(ws.original_path(&held_back).expect("held")).expect("the original goes");
    let only = || PushRun {
        assets: Some(vec![held_back]),
        ..PushRun::default()
    };

    let (remote, session, _seen) = live_records_mock(held_back, full_album, vec![at_create]).await;
    let listed = push_with(&remote, &mut ws, session, PushOptions::default(), only())
        .await
        .expect("the run completes");
    assert_eq!(
        listed.outcomes[0].status,
        AssetPushStatus::Indexed,
        "{listed:#?}"
    );
    assert_eq!(failed_run_reason(&listed), None);

    let (remote, session, _seen) = live_records_mock(held_back, full_album, Vec::new()).await;
    let unlisted = push_with(&remote, &mut ws, session, PushOptions::default(), only())
        .await
        .expect("the run completes");
    assert_eq!(unlisted.failed_assets, 1, "{unlisted:#?}");
    assert_eq!(
        unlisted.outcomes[0].error.as_ref().map(|e| e.kind),
        Some("bundle")
    );
}

/// The shared body of the two tests above; `legacy` removes the kept copy of the create's blob.
async fn indexed_create_an_edit_superseded(legacy: bool) {
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        held_back,
        ..
    } = escrow_run().await;
    let at_create = listed_with_original(&ws, &held_back, 0);
    ws.tag_add(&held_back, "beach").expect("tagged");
    let kept = ws.create_metadata_blob_path(&held_back).expect("held");
    if legacy {
        std::fs::remove_file(&kept).expect("the edit kept the create's blob");
        assert!(matches!(
            ws.upload_bundle(&held_back),
            Err(LifecycleError::CreateMetadataSuperseded(_))
        ));
    } else {
        let bundle = ws.upload_bundle(&held_back).expect("the create's bundle");
        assert_eq!(
            bundle.metadata_blob_hash,
            ws.asset(&held_back).unwrap().chain.records()[0]
                .manifest
                .core
                .metadata_blob_hash,
            "the bundle carries the blob the create binds, kept by the edit"
        );
    }
    let only = || PushRun {
        assets: Some(vec![held_back]),
        ..PushRun::default()
    };

    let (remote, session, seen) =
        live_records_mock(held_back, full_album, vec![at_create.clone()]).await;
    let dry = push_with(
        &remote,
        &mut ws,
        session,
        PushOptions {
            dry_run: true,
            ..PushOptions::default()
        },
        only(),
    )
    .await
    .expect("the dry run completes");
    assert_eq!(dry.outcomes[0].status, AssetPushStatus::Indexed, "{dry:#?}");
    assert_eq!(dry.failed_assets, 0);
    assert_eq!(posted_ops(&seen), 0, "a dry run sends nothing");

    let (remote, session, seen) = live_records_mock(held_back, full_album, vec![at_create]).await;
    let summary = push_with(&remote, &mut ws, session, PushOptions::default(), only())
        .await
        .expect("the run completes");

    assert_eq!(
        summary.outcomes[0].status,
        AssetPushStatus::Indexed,
        "{summary:#?}"
    );
    assert_eq!((summary.indexed_assets, summary.failed_assets), (1, 0));
    assert_eq!(failed_run_reason(&summary), None);
    let live: Vec<_> = summary
        .live_records
        .iter()
        .map(|o| (o.asset_id.clone(), o.status))
        .collect();
    assert_eq!(live, vec![(held_back.to_string(), TrashStatus::Applied)]);
    assert_eq!(posted_ops(&seen), 1, "the edit");
    assert!(
        custody_line(&summary).contains("Skipped 1 the server already holds"),
        "{}",
        custody_line(&summary)
    );
    let json = serde_json::to_value(&summary).expect("serializes");
    assert_eq!(json["outcomes"][0]["status"], "indexed");

    let (remote, session, _seen) = live_records_mock(held_back, full_album, Vec::new()).await;
    let unlisted = push_with(&remote, &mut ws, session, PushOptions::default(), only())
        .await
        .expect("the run completes");
    let kind = unlisted.outcomes[0].error.as_ref().map(|e| e.kind);
    if legacy {
        assert_eq!(unlisted.failed_assets, 1, "{unlisted:#?}");
        assert_eq!(kind, Some("bundle"));
    } else {
        assert_ne!(
            kind,
            Some("bundle"),
            "the kept blob builds the create's bundle"
        );
    }
}

/// **A feed that cannot be read after the uploads sends nothing** (`deliver_live_records`):
/// whether the server indexed the create is unknown, so each live asset with records past its
/// create is reported `unavailable`, not permanent, and a re-run clears it.
#[tokio::test]
async fn a_live_assets_records_are_unavailable_when_the_redrain_fails() {
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        held_back,
        ..
    } = escrow_run().await;
    let at_create = listed(&ws, &held_back, 0);
    ws.soft_delete(&held_back, 30).expect("deleted");
    ws.restore(&held_back).expect("restored");
    let escrow = EscrowMock {
        full_for: full_album,
        seen: std::sync::Arc::default(),
    };
    let seen = escrow.seen.clone();
    let drains = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let answer = move |line: &str| {
        if line.starts_with("GET /v1/sync") && !line.contains("cursor=") {
            // The drain before the uploads reads the listing; the one after them fails.
            let drain = drains.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if drain > 0 {
                let problem = serde_json::json!({
                    "type": "about:blank",
                    "title": "Bad Request",
                    "status": 400,
                    "detail": "the feed is unavailable",
                });
                return (400, "application/problem+json", problem.to_string());
            }
        }
        if let Some(page) = feed_answer(line, std::slice::from_ref(&at_create)) {
            return page;
        }
        escrow.answer(line)
    };
    let (remote, session) = remote_at(&serve_mock(answer).await);

    let summary = push_with(
        &remote,
        &mut ws,
        session,
        PushOptions::default(),
        PushRun {
            assets: Some(vec![held_back]),
            ..PushRun::default()
        },
    )
    .await
    .expect("the run completes");

    let live: Vec<_> = summary
        .live_records
        .iter()
        .map(|o| {
            (
                o.asset_id.clone(),
                o.status,
                o.error.as_ref().map(|e| (e.kind, e.permanent)),
            )
        })
        .collect();
    assert_eq!(
        live,
        vec![(
            held_back.to_string(),
            TrashStatus::Failed,
            Some(("unavailable", false))
        )],
        "{summary:#?}"
    );
    assert_eq!(posted_ops(&seen), 0, "nothing reached the ops surface");
}

/// An asset handed to another device is left to its hand-off: its records after the create are
/// neither sent nor reported, even when the server indexes the create.
#[tokio::test]
async fn a_delegated_assets_records_are_left_to_its_hand_off() {
    let EscrowRun {
        _scratch,
        mut ws,
        full_album,
        held_back,
        ..
    } = escrow_run().await;
    let at_create = listed(&ws, &held_back, 0);
    ws.soft_delete(&held_back, 30).expect("deleted");
    ws.restore(&held_back).expect("restored");
    let (remote, session, seen) = live_records_mock(held_back, full_album, vec![at_create]).await;

    let summary = push_with(
        &remote,
        &mut ws,
        session,
        PushOptions::default(),
        PushRun {
            assets: Some(vec![held_back]),
            delegated: BTreeSet::from([held_back]),
            ..PushRun::default()
        },
    )
    .await
    .expect("the run completes");

    assert_eq!(summary.outcomes[0].status, AssetPushStatus::Delegated);
    assert!(summary.live_records.is_empty(), "{summary:#?}");
    assert_eq!(posted_ops(&seen), 0, "nothing reached the ops surface");
}

/// A feed entry naming `asset` at `record`, a record of its chain read before a purge.
fn listed_record(
    album: Uuid,
    asset: Uuid,
    record: &capsule_core::crypto::provenance::ProvenanceRecord,
    seq: usize,
) -> serde_json::Value {
    use base64::Engine as _;
    let cbor = capsule_core::cbor::to_canonical_vec(record).expect("encodes");
    serde_json::json!({
        "asset_id": asset.to_string(),
        "album_id": album.to_string(),
        "protocol_version": capsule_core::crypto::primitives::PROTOCOL_VERSION,
        "sync_seq": seq,
        "change": "updated",
        "manifest_cbor": base64::engine::general_purpose::STANDARD.encode(cbor),
        "metadata_blob": "metadata",
        "blobs": [],
        "original_held": true,
        "changed_at": "2026-10-01T00:00:00Z",
    })
}

/// **A purged asset's held records are sent from its tombstone.** The origin deleted and then
/// purged the asset before any upload of it was indexed, so the delete and the early purge's
/// shorter-retention re-issue were both held. Once another device's upload of the create is on
/// the feed, a push sends both from the kept chain, in chain order, and reports the asset sent;
/// the server then purges by the re-issued window. A second push finds the server level with
/// the tombstone and sends nothing. While the feed does not list the asset, nothing is sent and
/// nothing is reported.
#[tokio::test]
async fn a_push_sends_a_purged_assets_held_records_from_its_tombstone() {
    use capsule_core::crypto::provenance::Action;
    let EscrowRun {
        _scratch,
        mut ws,
        other_album,
        held_back,
        other,
        ..
    } = escrow_run().await;
    // In the trash too, so a whole-library run uploads nothing and reads only held records.
    ws.soft_delete(&held_back, 30).expect("deleted");
    let at_create = listed(&ws, &other, 0);
    ws.soft_delete(&other, 30).expect("deleted");
    let reissue = ws
        .purge(&other)
        .expect("purged early")
        .reissue
        .expect("a shorter-retention re-issue");
    assert!(ws.asset(&other).is_none(), "the asset left the library");
    let kept = ws.purged_chain(&other).expect("the tombstone").to_vec();
    let actions: Vec<_> = kept.iter().map(|r| r.manifest.core.action).collect();
    assert_eq!(
        actions,
        vec![Action::Create, Action::Delete, Action::Delete]
    );
    let at_reissue = listed_record(other_album, other, &reissue, 3);

    let escrow = EscrowMock {
        full_for: Uuid::now_v7(),
        seen: std::sync::Arc::default(),
    };
    let feed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (seen, listing) = (escrow.seen.clone(), feed.clone());
    let answer = move |line: &str| {
        let entries = listing.lock().unwrap().clone();
        if let Some(page) = feed_answer(line, &entries) {
            return page;
        }
        if line.starts_with("POST /v1/albums/") {
            escrow.seen.lock().unwrap().push(line.to_owned());
            return (
                200,
                "application/json",
                applied_body(other, "delete").to_string(),
            );
        }
        escrow.answer(line)
    };
    let (remote, session) = remote_at(&serve_mock(answer).await);

    // Not indexed: nothing to send, nothing reported.
    let unlisted = push_with(
        &remote,
        &mut ws,
        session.clone(),
        PushOptions::default(),
        PushRun::default(),
    )
    .await
    .expect("the run completes");
    assert!(
        unlisted
            .held_records
            .iter()
            .all(|o| o.asset_id != other.to_string()),
        "{unlisted:#?}"
    );
    assert_eq!(posted_ops(&seen), 0);

    *feed.lock().unwrap() = vec![at_create];
    let summary = push_with(
        &remote,
        &mut ws,
        session.clone(),
        PushOptions::default(),
        PushRun {
            assets: Some(vec![other]),
            ..PushRun::default()
        },
    )
    .await
    .expect("the run completes");
    assert_eq!(summary.assets, 0, "a purged asset has nothing to upload");
    assert!(summary.outcomes.is_empty(), "{summary:#?}");
    let held: Vec<_> = summary
        .held_records
        .iter()
        .map(|o| (o.asset_id.clone(), o.status, o.retention_until.clone()))
        .collect();
    assert_eq!(
        held,
        vec![(
            other.to_string(),
            TrashStatus::Applied,
            reissue.manifest.core.retention_until.clone()
        )],
        "sent, reporting the re-issued window"
    );
    assert_eq!(posted_ops(&seen), 2, "the held delete, then the re-issue");
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("/v1/upload")),
        "no upload session was opened"
    );

    *feed.lock().unwrap() = vec![at_reissue];
    let again = push_with(
        &remote,
        &mut ws,
        session,
        PushOptions::default(),
        PushRun::default(),
    )
    .await
    .expect("the run completes");
    assert!(
        again
            .held_records
            .iter()
            .all(|o| o.asset_id != other.to_string()),
        "{again:#?}"
    );
    assert_eq!(posted_ops(&seen), 2, "nothing sent again");
}

// ── The password switch in server-info ────────────────────────────────

/// A `server-info` record with `password_disabled` set to `flag`, or left out as a server that
/// predates the switch leaves it out.
fn server_info_record(password_disabled: Option<bool>) -> String {
    let mut auth = serde_json::json!({
        "login": "/v1/auth/login",
        "refresh": "/v1/auth/refresh",
        "logout": "/v1/auth/logout",
        "oidc": {
            "authorize": "/v1/auth/oidc/authorize",
            "callback": "/v1/auth/oidc/callback",
        },
    });
    if let Some(flag) = password_disabled {
        auth["password_disabled"] = serde_json::Value::Bool(flag);
    }
    serde_json::json!({
        "server_id": "https://capsule.example.test",
        "api_base_url": "https://capsule.example.test/v1",
        "auth": auth,
        "protocol_version": { "min": "2025-01-01", "max": "2026-01-01" },
        "signing_key": "AAAA",
        "signing_algorithm": "hybrid-ed25519-mldsa65",
        "deprecations": [],
    })
    .to_string()
}

/// A server answering its `server-info` record with `body` after `delay`, and `404` elsewhere.
async fn serve_server_info(body: String, delay: std::time::Duration) -> RemoteConfig {
    let origin = serve_wire_mock(move |request: &WireRequest| {
        if request.line == "GET /.well-known/capsule/server-info" {
            WireAnswer {
                status: 200,
                headers: vec![("content-type", "application/json".to_owned())],
                body: body.clone(),
                delay,
            }
        } else {
            WireAnswer {
                status: 404,
                headers: Vec::new(),
                body: String::new(),
                delay: std::time::Duration::ZERO,
            }
        }
    })
    .await;
    remote_at(&origin).0
}

/// Only a published `true` refuses the password; `false` and a record without the field (an
/// older server) let the prompt through.
#[tokio::test]
async fn only_a_published_true_refuses_the_password_sign_in() {
    for (published, expected) in [(Some(true), true), (Some(false), false), (None, false)] {
        let remote =
            serve_server_info(server_info_record(published), std::time::Duration::ZERO).await;
        assert_eq!(
            password_sign_in_disabled(&remote).await,
            expected,
            "published {published:?}"
        );
        let options = sign_in_options(&remote).await.expect("the record reads");
        assert_eq!(
            options.password_disabled, expected,
            "published {published:?}"
        );
        assert!(options.oidc);
    }
}

/// A server that cannot be reached, has no readable record, or does not answer within the bound
/// is read as accepting passwords: the switch is advice, and the server's own `403` stays the
/// authority.
#[tokio::test]
async fn an_unreadable_or_slow_record_lets_the_password_sign_in_through() {
    let (unreachable, _) = remote_at("http://127.0.0.1:1");
    assert!(!password_sign_in_disabled(&unreachable).await);
    assert!(sign_in_options(&unreachable).await.is_err());

    let garbled = serve_server_info("not a record".to_owned(), std::time::Duration::ZERO).await;
    assert!(!password_sign_in_disabled(&garbled).await);
    assert!(sign_in_options(&garbled).await.is_err());

    let slow = serve_server_info(
        server_info_record(Some(true)),
        std::time::Duration::from_secs(5),
    )
    .await;
    assert!(
        !password_sign_in_disabled_within(&slow, std::time::Duration::from_millis(50)).await,
        "a record that arrives after the bound is not waited for"
    );
}

// ── A resync and what is held ─────────────────────────────────────────────────

/// A server in `epoch` serving one asset at `served` of its chain, which answers a cursor from
/// the epoch before as stale, and serves the chain's records.
async fn resync_mock(
    ws: &Workspace,
    asset: &Uuid,
    served: usize,
    epoch: u64,
) -> (RemoteConfig, Session) {
    let mut entry = listed(ws, asset, served);
    let records = ws.asset(asset).expect("held").chain.records().to_vec();
    if records[served].manifest.core.action == capsule_core::crypto::provenance::Action::Delete {
        entry["change"] = "deleted".into();
    }
    entry["sync_seq"] = 1.into();
    let answer = move |request: &WireRequest| {
        let json = |status, content_type: &str, body: serde_json::Value| WireAnswer {
            status,
            headers: vec![("content-type", content_type.to_owned())],
            body: body.to_string(),
            delay: std::time::Duration::ZERO,
        };
        if request.line.contains("cursor=after-the-listing") {
            let problem = serde_json::json!({
                "type": "about:blank", "title": "Stale sync cursor", "status": 409,
                "detail": "the sync cursor predates a rebuild of this library",
                "code": "error.sync.cursor_stale", "sync_epoch": epoch,
            });
            return json(409, "application/problem+json", problem);
        }
        if request.line.starts_with("GET /v1/sync") {
            let first = !request.line.contains("cursor=");
            let page = serde_json::json!({
                "entries": if first { vec![entry.clone()] } else { Vec::new() },
                "next_cursor": "resynced",
                "has_more": false,
                "sync_epoch": epoch,
            });
            return json(200, "application/json", page);
        }
        json(
            404,
            "application/problem+json",
            serde_json::json!({
                "type": "about:blank", "title": "Not found", "status": 404,
                "code": "error.blob.not_found",
            }),
        )
    };
    remote_at(&serve_wire_mock(answer).await)
}

/// Land `asset` at its library head, one record at a time, as the syncs before the server moved
/// epoch did.
async fn land_head(db: &crate::db::LocalDb, ws: &Workspace, asset: &Uuid) {
    let records = ws.asset(asset).expect("held").chain.records();
    for (at, record) in records.iter().enumerate() {
        let mut entry = listed(ws, asset, at);
        if record.manifest.core.action == capsule_core::crypto::provenance::Action::Delete {
            entry["change"] = "deleted".into();
        }
        let (remote, session) = feed_of(vec![entry]).await;
        let summary = sync_with(&remote, db, session, Some(ws), 10, false, true)
            .await
            .expect("the first syncs");
        assert_eq!(summary.applied, 1, "{summary:?}");
    }
}

/// The server moves epoch and serves the state from before a delete this device holds: the
/// delete stands, the asset is reported, and the resync is over.
#[tokio::test]
async fn a_resync_does_not_take_back_a_held_delete() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    ws.soft_delete(&asset, 30).expect("deleted");
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;
    land_head(&db, &ws, &asset).await;
    let (remote, session) = resync_mock(&ws, &asset, 0, 1).await;

    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, false)
        .await
        .expect("the resync");
    assert!(summary.resynced);
    assert_eq!(summary.held, [asset.to_string()]);
    assert_eq!(summary.applied, 0);
    let rows = syncstore::list_assets(&db, true).await.expect("rows");
    assert!(rows.iter().all(|row| row.tombstoned), "{rows:?}");
    assert!(!syncstore::is_resyncing(&db).await.expect("reads"));

    // What the library holds is what the server is owed, the delete included.
    let held = capsule_sdk::sync::reannounce::held_manifests(&ws).expect("reads");
    let create = ws.asset(&asset).expect("held").chain.records()[0].record_hash();
    let listed = std::collections::HashMap::from([(asset.to_string(), Some(create))]);
    assert_eq!(
        capsule_sdk::sync::reannounce::behind(&held, &listed).len(),
        1
    );
}

/// The same resync applies what is the held head, and refuses an epoch that does not increase.
#[tokio::test]
async fn a_resync_applies_the_held_head_and_only_to_a_higher_epoch() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    ws.soft_delete(&asset, 30).expect("deleted");
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;
    land_head(&db, &ws, &asset).await;

    let (remote, session) = resync_mock(&ws, &asset, 1, 0).await;
    let refused = sync_with(&remote, &db, session, Some(&ws), 10, false, false).await;
    assert!(
        matches!(
            refused,
            Err(RemoteError::Sync(SyncError::EpochNotAdvanced { .. }))
        ),
        "{refused:?}"
    );
    assert!(!syncstore::is_resyncing(&db).await.expect("reads"));

    let (remote, session) = resync_mock(&ws, &asset, 1, 1).await;
    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, false)
        .await
        .expect("the resync");
    assert!(summary.resynced);
    assert!(summary.held.is_empty());
    assert_eq!(summary.applied, 1);
}

// ── What a sync lists ─────────────────────────────────────────────────────────

/// A feed serving `entries` on its first page.
async fn feed_of(entries: Vec<serde_json::Value>) -> (RemoteConfig, Session) {
    remote_at(
        &serve_mock(move |line| {
            feed_answer(line, &entries).unwrap_or((404, "application/json", "{}".to_owned()))
        })
        .await,
    )
}

/// The reason kept for each asset that is not listed.
async fn not_listed(
    db: &crate::db::LocalDb,
) -> Vec<(String, crate::syncverify::HoldState, String)> {
    syncstore::unverified(db)
        .await
        .expect("reads")
        .into_iter()
        .map(|held| (held.asset, held.state, held.reason))
        .collect()
}

/// T1 of the download design: a sync lists an asset whose original is not on this device, and leaves
/// it on the server, which holds it. Only an explicit request fetches one.
#[tokio::test]
async fn a_sync_lists_an_asset_and_never_asks_for_its_original() {
    let scratch = Scratch::new();
    let (ws, asset) = trash_library(&scratch);
    let entry = listed_with_original(&ws, &asset, 0);
    let original = entry["blobs"][0]["hash"]
        .as_str()
        .expect("a hash")
        .to_owned();
    std::fs::remove_file(ws.original_path(&asset).expect("held")).expect("it is not here");
    let asked = Seen::default();
    let sink = asked.clone();
    let (remote, session) = remote_at(
        &serve_mock(move |line| {
            sink.lock().unwrap().push(line.to_owned());
            feed_answer(line, std::slice::from_ref(&entry)).unwrap_or((
                404,
                "application/json",
                "{}".to_owned(),
            ))
        })
        .await,
    );
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;

    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, false)
        .await
        .expect("the sync");

    assert_eq!(summary.applied, 1, "{summary:?}");
    let asked = asked.lock().unwrap();
    assert!(!asked.is_empty());
    assert!(
        asked.iter().all(|line| !line.contains(&original)),
        "{asked:?}"
    );
}

/// W1: a record another account signed, offered as one of this album's, is kept and not listed.
/// So is one served under another asset's id. The honest entry beside them is listed.
#[tokio::test]
async fn a_sync_lists_only_what_verifies() {
    use crate::syncverify::HoldState;

    let scratch = Scratch::new();
    let (ws, asset) = trash_library(&scratch);
    let elsewhere = Scratch::new();
    let (stranger, foreign) = trash_library(&elsewhere);
    let album = ws.default_album_id().to_string();
    let mut forged = listed(&stranger, &foreign, 0);
    forged["album_id"] = album.into();
    forged["sync_seq"] = 2.into();
    let borrowed_id = Uuid::now_v7();
    let mut borrowed = listed(&ws, &asset, 0);
    borrowed["asset_id"] = borrowed_id.to_string().into();
    borrowed["sync_seq"] = 3.into();
    let (remote, session) = feed_of(vec![listed(&ws, &asset, 0), forged, borrowed]).await;
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;

    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, false)
        .await
        .expect("the sync");

    assert_eq!(summary.applied, 1, "{summary:?}");
    assert_eq!(summary.unverified.len(), 2, "{summary:?}");
    let rows = syncstore::list_assets(&db, true).await.expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].asset_id, asset.to_string().into_bytes());
    let mut expected = vec![
        (
            foreign.to_string(),
            HoldState::Quarantined,
            "rejected".to_owned(),
        ),
        (
            borrowed_id.to_string(),
            HoldState::Quarantined,
            "wrong_asset".to_owned(),
        ),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(not_listed(&db).await, expected);
}

/// `entry` with its record's signed protocol date moved past this build's, and the record's bytes.
fn from_a_later_protocol(mut entry: serde_json::Value) -> (serde_json::Value, Vec<u8>) {
    use base64::Engine as _;
    let base64 = base64::engine::general_purpose::STANDARD;
    let served = entry["manifest_cbor"].as_str().expect("base64");
    let mut record = capsule_core::crypto::provenance::ProvenanceRecord::decode(
        &base64.decode(served).expect("decodes"),
    )
    .expect("a record");
    record.manifest.core.protocol_version = "2999-01-01".to_owned();
    let bytes = capsule_core::cbor::to_canonical_vec(&record).expect("encodes");
    entry["manifest_cbor"] = base64.encode(&bytes).into();
    (entry, bytes)
}

/// A record of a later protocol holds its own asset and nothing else of the page: it is kept as it
/// was served, what was verified before it stands, and it is judged again after an update.
#[tokio::test]
async fn an_entry_of_a_later_protocol_is_kept_and_the_rest_of_the_page_applies() {
    use crate::syncverify::{Hold, HoldState};

    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;
    land_head(&db, &ws, &asset).await;
    let other = ws
        .import_bytes(ws.default_album_id(), "second.jpg", b"another photo")
        .expect("imported");
    ws.soft_delete(&asset, 30).expect("deleted");

    let mut edit = listed(&ws, &asset, 1);
    edit["change"] = "deleted".into();
    let (later, bytes) = from_a_later_protocol(edit);
    let mut sound = listed(&ws, &other, 0);
    sound["sync_seq"] = 3.into();
    // The feed's own date is unsigned and decides nothing.
    sound["protocol_version"] = "2999-01-01".into();
    let (remote, session) = feed_of(vec![later, sound]).await;

    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, true)
        .await
        .expect("the sync");
    assert_eq!(summary.applied, 1, "{summary:?}");
    assert_eq!(
        not_listed(&db).await,
        [(
            asset.to_string(),
            HoldState::Pending,
            Hold::NEWER.to_owned()
        )]
    );
    let rows = syncstore::list_assets(&db, true).await.expect("rows");
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|row| !row.tombstoned), "{rows:?}");
    let kept: Vec<u8> = db
        .call(|conn| conn.query_row("SELECT record FROM synced_held", [], |row| row.get(0)))
        .await
        .expect("held");
    assert_eq!(kept, bytes, "kept byte for byte");

    // It is listed with the notice, whether or not a version of it verified before.
    let unverified = syncstore::unverified(&db).await.expect("held");
    let line_of = |lines: Vec<String>, id: Uuid| {
        let named = |line: &String| line.contains(&id.to_string());
        lines.into_iter().find(named).expect("listed")
    };
    for rows in [&rows[..], &[]] {
        let line = line_of(crate::listed_lines(rows, &unverified), asset);
        assert!(line.ends_with("newer-version"), "{line}");
    }
    assert!(line_of(crate::listed_lines(&rows, &unverified), other).ends_with("active"));
    let advice = syncstore::unverified_advice(&unverified).join("\n");
    assert!(advice.contains(crate::show::MADE_BY_NEWER), "{advice}");
    assert!(!advice.contains("did not verify"), "{advice}");

    // The library beside it still has the state before it, and refuses to edit that.
    let newer = syncstore::newer_held(&scratch.0.join("sync.sqlite"));
    assert_eq!(newer, [asset]);
    ws.hold_newer(newer);
    assert!(matches!(
        ws.tag_add(&asset, "lost"),
        Err(capsule_library::lifecycle::LifecycleError::NewerVersion(id)) if id == asset
    ));
    assert_eq!(
        syncstore::newer_held(&scratch.0.join("none.sqlite")),
        [] as [Uuid; 0]
    );
}

/// The record of `entry`, under a manifest schema this build does not know: it does not decode.
fn from_a_newer_schema(mut entry: serde_json::Value) -> (serde_json::Value, Vec<u8>) {
    use base64::Engine as _;
    let base64 = base64::engine::general_purpose::STANDARD;
    let mut bytes = base64
        .decode(entry["manifest_cbor"].as_str().expect("base64"))
        .expect("decodes");
    // The record's own version is a small integer; its manifest's, under the same key, is text.
    let key = b"\x67version";
    let at = (0..bytes.len() - key.len())
        .find(|at| bytes[*at..].starts_with(key) && bytes[at + key.len()] < 0x18)
        .expect("the record names its version");
    bytes[at + key.len()] = 0x17;
    entry["manifest_cbor"] = base64.encode(&bytes).into();
    (entry, bytes)
}

/// What is held from a newer version, whether or not its record decodes, outlasts a resync: when
/// the feed serves it again, when a rebuilt server goes back to the record before it, and with no
/// library open. The edits of the asset stay refused.
#[tokio::test]
async fn a_resync_keeps_what_is_held_from_a_newer_version() {
    type Rewrite = fn(serde_json::Value) -> (serde_json::Value, Vec<u8>);
    let newer: [Rewrite; 2] = [from_a_later_protocol, from_a_newer_schema];
    for write in newer {
        for (served_again, with_library) in
            [(true, true), (true, false), (false, true), (false, false)]
        {
            let case = format!("again: {served_again}, library: {with_library}");
            let scratch = Scratch::new();
            let (mut ws, asset) = trash_library(&scratch);
            let path = scratch.0.join("sync.sqlite");
            let db = crate::db::test_support::open(&path).await;
            land_head(&db, &ws, &asset).await;
            let before = listed(&ws, &asset, 0);
            ws.tag_add(&asset, "coast").expect("tagged");
            // Two edits on, so nothing says that the served record follows the one verified here.
            ws.tag_add(&asset, "harbour").expect("tagged");
            let (later, bytes) = write(listed(&ws, &asset, 2));
            let (remote, session) = feed_of(vec![later.clone()]).await;
            sync_with(&remote, &db, session, Some(&ws), 10, false, true)
                .await
                .expect("the sync");
            assert_eq!(syncstore::newer_held(&path), [asset], "{case}");

            syncstore::begin_resync(&db, 1).await.expect("begins");
            let served = vec![if served_again { later } else { before }];
            let rebuilt = move |line: &str| {
                let Some((status, kind, body)) = feed_answer(line, &served) else {
                    return (404, "application/json", "{}".to_owned());
                };
                let mut page: serde_json::Value = serde_json::from_str(&body).expect("a page");
                page["sync_epoch"] = 1.into();
                (status, kind, page.to_string())
            };
            let (remote, session) = remote_at(&serve_mock(rebuilt).await);
            let library = with_library.then_some(&ws);
            sync_with(&remote, &db, session, library, 10, false, true)
                .await
                .expect("the resync");

            assert_eq!(syncstore::newer_held(&path), [asset], "{case}");
            let kept: Vec<u8> = db
                .call(|conn| {
                    let newer = "SELECT record FROM synced_held WHERE newer = 1";
                    conn.query_row(newer, [], |row| row.get(0))
                })
                .await
                .expect("held");
            assert_eq!(kept, bytes, "{case}: kept byte for byte");
            let rows = syncstore::list_assets(&db, true).await.expect("rows");
            assert_eq!(rows.len(), 1, "{case}: what verified stands");
        }
    }
}

/// A feed in sync epoch `epoch` serving `entries` on its first page, and no earlier record.
async fn feed_in_epoch(epoch: u64, entries: Vec<serde_json::Value>) -> (RemoteConfig, Session) {
    remote_at(
        &serve_mock(move |line| {
            let Some((status, kind, body)) = feed_answer(line, &entries) else {
                return (404, "application/json", "{}".to_owned());
            };
            let mut page: serde_json::Value = serde_json::from_str(&body).expect("a page");
            page["sync_epoch"] = epoch.into();
            (status, kind, page.to_string())
        })
        .await,
    )
}

/// `entry` at position `seq` of the feed.
fn at_seq(mut entry: serde_json::Value, seq: u64) -> serde_json::Value {
    entry["sync_seq"] = seq.into();
    entry
}

/// The hash of the head verified for `asset`.
async fn verified_head(
    db: &crate::db::LocalDb,
    asset: &Uuid,
) -> Option<capsule_core::crypto::hash::Hash32> {
    let heads = syncstore::verified_heads(db).await.expect("reads");
    heads
        .get(asset.to_string().as_bytes())
        .map(|head| head.record)
}

/// #1806: every entry of a photo on one page is judged by itself and in its order, in a resync too.
/// The one before a newer version's is applied and that one is held, and of two that cannot be
/// judged both are held. The run names the photo once.
#[tokio::test]
async fn the_entries_of_one_photo_on_a_page_are_judged_one_by_one() {
    for resync in [false, true] {
        let scratch = Scratch::new();
        let (mut ws, asset) = trash_library(&scratch);
        let path = scratch.0.join("sync.sqlite");
        let db = crate::db::test_support::open(&path).await;
        land_head(&db, &ws, &asset).await;
        for tag in ["one", "two", "three", "four"] {
            ws.tag_add(&asset, tag).expect("tagged");
        }
        let epoch = u64::from(resync);
        if resync {
            syncstore::begin_resync(&db, epoch).await.expect("begins");
        }
        let (newer, _) = from_a_later_protocol(listed(&ws, &asset, 4));
        let page = vec![
            at_seq(newer, 5),
            at_seq(listed(&ws, &asset, 1), 6),
            at_seq(listed(&ws, &asset, 2), 7),
            // Its history is not served, and nothing on the page says what it follows.
            at_seq(listed(&ws, &asset, 4), 8),
        ];
        let (remote, session) = feed_in_epoch(epoch, page).await;
        let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, true)
            .await
            .expect("the sync");

        let records = ws.asset(&asset).expect("held").chain.records();
        let head = verified_head(&db, &asset).await;
        assert_eq!(head, Some(records[2].record_hash()), "resync: {resync}");
        assert_eq!(summary.applied, 2, "{summary:?}");
        let reasons: Vec<_> = summary
            .unverified
            .iter()
            .map(|held| held.reason.as_str())
            .collect();
        assert_eq!(reasons, ["newer_version", "history_gone"], "{summary:?}");
        assert_eq!(syncstore::newer_held(&path), [asset]);
        assert_eq!(summary.held.len(), usize::from(resync), "{summary:?}");
    }
}

/// D8: an entry served while a newer version's is held, and no library is open to judge it, is
/// judged by the next sync that has one. The newer version's stays held beside it.
#[tokio::test]
async fn an_entry_served_beside_a_newer_versions_is_judged_later() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let path = scratch.0.join("sync.sqlite");
    let db = crate::db::test_support::open(&path).await;
    land_head(&db, &ws, &asset).await;
    ws.tag_add(&asset, "coast").expect("tagged");
    ws.tag_add(&asset, "harbour").expect("tagged");
    let (later, _) = from_a_later_protocol(listed(&ws, &asset, 2));
    let sync_with_library = async |feed: Vec<serde_json::Value>, library, epoch| {
        let (remote, session) = feed_in_epoch(epoch, feed).await;
        sync_with(&remote, &db, session, library, 10, false, true)
            .await
            .expect("the sync")
    };
    sync_with_library(vec![at_seq(later, 5)], Some(&ws), 0).await;
    assert_eq!(syncstore::newer_held(&path), [asset]);

    syncstore::begin_resync(&db, 1).await.expect("begins");
    sync_with_library(vec![at_seq(listed(&ws, &asset, 1), 2)], None, 1).await;
    sync_with_library(Vec::new(), Some(&ws), 1).await;

    let edited = ws.asset(&asset).expect("held").chain.records()[1].record_hash();
    assert_eq!(verified_head(&db, &asset).await, Some(edited));
    assert_eq!(syncstore::newer_held(&path), [asset]);
}

/// Mark what is held as a newer version's, as it stands after an update that can read it.
async fn after_an_update(db: &crate::db::LocalDb) {
    db.call(|conn| conn.execute("UPDATE synced_held SET newer = 1", []))
        .await
        .expect("writes");
}

/// D9: once this build reads what a newer version made, a later entry that verifies lets it go if
/// the server cannot show what it follows, and does not if it follows that entry. One this build
/// cannot read stays whatever verifies.
#[tokio::test]
async fn a_newer_versions_entry_gives_way_only_where_it_is_read_and_unproven() {
    // The record held, whether it is read, and the record that is the head in the end.
    let cases = [
        ("its history is lost", 3, true, 1, false),
        ("it follows the later entry", 2, true, 2, false),
        ("it is not read", 3, false, 1, true),
    ];
    for (case, at, read, expected, stays) in cases {
        let scratch = Scratch::new();
        let (mut ws, asset) = trash_library(&scratch);
        let path = scratch.0.join("sync.sqlite");
        let db = crate::db::test_support::open(&path).await;
        land_head(&db, &ws, &asset).await;
        for tag in ["one", "two", "three"] {
            ws.tag_add(&asset, tag).expect("tagged");
        }
        let mut newer = listed(&ws, &asset, at);
        if !read {
            newer = from_a_later_protocol(newer).0;
        }
        let sync_once = async |entry| {
            let (remote, session) = feed_of(vec![entry]).await;
            sync_with(&remote, &db, session, Some(&ws), 10, false, true)
                .await
                .expect("the sync")
        };
        sync_once(at_seq(newer, 5)).await;
        after_an_update(&db).await;
        assert_eq!(syncstore::newer_held(&path), [asset], "{case}");

        // The verified head served again is no later entry.
        sync_once(at_seq(listed(&ws, &asset, 0), 6)).await;
        assert_eq!(syncstore::newer_held(&path), [asset], "{case}");

        sync_once(at_seq(listed(&ws, &asset, 1), 7)).await;
        let records = ws.asset(&asset).expect("held").chain.records();
        let head = verified_head(&db, &asset).await;
        assert_eq!(head, Some(records[expected].record_hash()), "{case}");
        assert_eq!(!syncstore::newer_held(&path).is_empty(), stays, "{case}");
    }
}

/// D10: an asset that waits for its album's key says so after an update, and its wait begins. It
/// stays closed to edits.
#[tokio::test]
async fn an_updated_client_says_what_a_newer_versions_entry_waits_for() {
    let (theirs, mine) = (Scratch::new(), Scratch::new());
    let (other_ws, asset) = trash_library(&theirs);
    let (ws, _) = trash_library(&mine);
    let path = mine.0.join("sync.sqlite");
    let db = crate::db::test_support::open(&path).await;
    let (remote, session) = feed_of(vec![listed(&other_ws, &asset, 0)]).await;
    sync_with(&remote, &db, session, None, 10, false, true)
        .await
        .expect("the sync");
    after_an_update(&db).await;

    let (remote, session) = feed_of(Vec::new()).await;
    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, true)
        .await
        .expect("the sync");
    let [held] = &summary.unverified[..] else {
        panic!("{summary:?}");
    };
    assert_eq!(held.reason, "unknown_album");
    assert!(held.newer_version && held.waiting_since.is_some());
    assert_eq!(syncstore::newer_held(&path), [asset]);
    let advice = syncstore::unverified_advice(&summary.unverified).join("\n");
    assert!(!advice.contains("Update Capsule"), "{advice}");
}

/// A resynced entry whose chain the server cannot serve is reported and replaces nothing, and it is
/// judged again: here it proves to follow what is held once the entry between them came.
#[tokio::test]
async fn a_resynced_entry_with_no_history_is_judged_again() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;
    land_head(&db, &ws, &asset).await;
    ws.tag_add(&asset, "one").expect("tagged");
    ws.tag_add(&asset, "two").expect("tagged");
    let head = async |at: usize| {
        let records = ws.asset(&asset).expect("held").chain.records();
        assert_eq!(
            verified_head(&db, &asset).await,
            Some(records[at].record_hash())
        );
    };
    syncstore::begin_resync(&db, 1).await.expect("begins");
    for (at, seq, expected) in [(2, 1, 0), (1, 2, 2)] {
        let entry = at_seq(listed(&ws, &asset, at), seq);
        let (remote, session) = feed_in_epoch(1, vec![entry]).await;
        let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, true)
            .await
            .expect("the sync");
        assert_eq!(summary.held.len(), usize::from(at == 2), "{summary:?}");
        assert_eq!(summary.unverified.len(), usize::from(at == 2));
        head(expected).await;
    }
}

/// An asset listed as verified stays as it was when a later entry for it does not verify, and the
/// entry that does verify takes the place of the one held.
#[tokio::test]
async fn an_entry_that_does_not_verify_replaces_nothing() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;
    land_head(&db, &ws, &asset).await;
    ws.soft_delete(&asset, 30).expect("deleted");

    // The create served as a delete: the feed says what the signed record does not.
    let mut lie = listed(&ws, &asset, 0);
    lie["change"] = "deleted".into();
    lie["sync_seq"] = 2.into();
    let (remote, session) = feed_of(vec![lie]).await;
    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, true)
        .await
        .expect("the sync");
    assert_eq!(summary.applied, 0, "{summary:?}");
    assert_eq!(not_listed(&db).await[0].2, "wrong_change");
    let rows = syncstore::list_assets(&db, false).await.expect("rows");
    assert_eq!(rows.len(), 1, "what verified before stands");
    assert_eq!(rows[0].sync_seq, 1);

    let mut delete = listed(&ws, &asset, 1);
    delete["change"] = "deleted".into();
    delete["sync_seq"] = 3.into();
    let (remote, session) = feed_of(vec![delete]).await;
    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, true)
        .await
        .expect("the sync");
    assert_eq!(summary.applied, 1, "{summary:?}");
    assert!(not_listed(&db).await.is_empty());
    let rows = syncstore::list_assets(&db, true).await.expect("rows");
    assert!(rows[0].tombstoned, "{rows:?}");
}

/// What a sync kept without a library is judged by the next one that has it, though the feed
/// serves nothing new, and the position held for it is not lost in between.
#[tokio::test]
async fn an_unverified_store_is_judged_when_the_library_opens() {
    use crate::syncverify::HoldState;

    let scratch = Scratch::new();
    let (ws, asset) = trash_library(&scratch);
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;
    let (remote, session) = feed_of(vec![listed(&ws, &asset, 0)]).await;
    let summary = sync_with(&remote, &db, session, None, 10, false, false)
        .await
        .expect("the sync");
    assert_eq!(summary.applied, 0);
    assert!(
        syncstore::list_assets(&db, true)
            .await
            .expect("rows")
            .is_empty()
    );
    assert_eq!(
        not_listed(&db).await,
        [(
            asset.to_string(),
            HoldState::Pending,
            "library_not_open".to_owned()
        )]
    );
    let state = syncstore::load_sync_state(&db).await.expect("the state");
    let album = ws.default_album_id().to_string().into_bytes();
    assert_eq!(state.high_water(&album), Some(1));

    let (remote, session) = feed_of(Vec::new()).await;
    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, false)
        .await
        .expect("the second sync");
    assert!(summary.unverified.is_empty(), "{summary:?}");
    assert_eq!(
        syncstore::list_assets(&db, true).await.expect("rows").len(),
        1
    );
}

/// #1586: an asset of an album whose key is not here waits, and the wait is counted from the first
/// sync that found it, through one that had no library to judge it with. After a week it is
/// reported, with what brings the key.
#[tokio::test]
async fn an_asset_whose_key_does_not_come_is_reported_after_a_week() {
    let (theirs, mine) = (Scratch::new(), Scratch::new());
    let (other_ws, asset) = trash_library(&theirs);
    let (ws, _) = trash_library(&mine);
    let db = crate::db::test_support::open(&mine.0.join("sync.sqlite")).await;
    let sync_once = async |library: Option<&Workspace>, seq: u64| {
        let mut entry = listed(&other_ws, &asset, 0);
        entry["sync_seq"] = seq.into();
        let (remote, session) = feed_of(vec![entry]).await;
        sync_with(&remote, &db, session, library, 10, false, true)
            .await
            .expect("the sync")
    };
    let first = sync_once(Some(&ws), 1).await;
    let since = first.unverified[0].waiting_since.clone();
    assert_eq!(first.unverified[0].reason, "unknown_album");
    assert!(since.is_some() && !first.unverified[0].overdue);

    let unjudged = sync_once(None, 2).await;
    assert_eq!(unjudged.unverified[0].reason, "library_not_open");
    assert_eq!(unjudged.unverified[0].waiting_since, since);

    let began: jiff::Timestamp = since.unwrap().parse().unwrap();
    let limit = began + syncstore::KEY_WAIT_LIMIT;
    for (at, overdue) in [
        (limit - jiff::SignedDuration::from_secs(1), false),
        (limit, true),
    ] {
        let held = syncstore::unverified_at(&db, at).await.expect("reads");
        assert_eq!(held[0].overdue, overdue);
        let advice = syncstore::overdue_advice(&held);
        assert_eq!(
            advice.is_some_and(|line| line.contains("capsule push")),
            overdue
        );
    }
}

/// D3 of #1532's review: once the key is there and something else is missing, no key is waited for,
/// and a later wait for one starts anew.
#[tokio::test]
async fn a_wait_for_a_key_ends_when_the_entry_is_held_for_another_reason() {
    let scratch = Scratch::new();
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;
    let page: SyncPage = {
        let (ws, asset) = trash_library(&scratch);
        let (remote, session) = feed_of(vec![listed(&ws, &asset, 0)]).await;
        let consumer = SyncConsumer::with_session(&remote.sync_endpoint, session).unwrap();
        let mut state = SyncState::restore(SyncCursor::start(), Vec::new());
        consumer.pull_into(&mut state, 10).await.unwrap()
    };
    let hold_as = async |reason: &'static str| {
        let hold = crate::syncverify::Hold {
            state: crate::syncverify::HoldState::Pending,
            reason,
            detail: String::new(),
        };
        let landing = Landing {
            kept: false,
            hold: Some(hold),
        };
        syncstore::persist_page(&db, &page, &[landing])
            .await
            .expect("kept");
        let kept = syncstore::unverified(&db).await.expect("reads");
        assert_eq!(kept[0].reason, reason);
        kept[0].waiting_since.is_some()
    };
    for judged in ["not_admitted", "newer_manifest_version", "server_behind"] {
        assert!(hold_as("awaiting_keys").await);
        assert!(hold_as("history_unavailable").await);
        assert!(!hold_as(judged).await, "{judged}");
        assert!(!hold_as("history_unavailable").await);
    }
}

/// An asset an older build listed, which the server serves from before the head this device took:
/// no sync can verify it, so once the resync is over it says that the server is behind.
#[tokio::test]
async fn an_upgraded_asset_the_server_is_behind_on_says_so() {
    let scratch = Scratch::new();
    let (mut ws, asset) = trash_library(&scratch);
    ws.set_caption(&asset, "one").expect("edited");
    let db = crate::db::test_support::open(&scratch.0.join("sync.sqlite")).await;
    land_head(&db, &ws, &asset).await;
    // What the upgrade from version 2 leaves.
    db.call(|conn| {
        conn.execute_batch(
            "UPDATE synced_assets SET verified = 0, sync_seq = 0; \
             UPDATE sync_marks SET sync_seq = 0; \
             UPDATE sync_cursor SET cursor = x'', resyncing = 1;",
        )
    })
    .await
    .expect("writes");
    assert_eq!(not_listed(&db).await[0].2, "never_verified");

    let (remote, session) = feed_of(vec![listed(&ws, &asset, 0)]).await;
    let summary = sync_with(&remote, &db, session, Some(&ws), 10, false, false)
        .await
        .expect("the sync");

    assert_eq!(summary.held, [asset.to_string()]);
    assert_eq!(not_listed(&db).await[0].2, "server_behind");
    let advice = syncstore::unverified_advice(&summary.unverified);
    assert_eq!(advice.len(), 1);
    assert!(advice[0].contains("capsule sync reannounce"), "{advice:?}");
}

#[test]
fn a_join_code_stays_out_of_debug_and_in_the_document() {
    let shown = devices::JoinCode {
        code: "the-full-code".to_owned(),
        digits: "12345678".to_owned(),
    };
    let printed = format!("{shown:?}");
    assert!(
        !printed.contains("the-full-code") && !printed.contains("12345678"),
        "{printed}"
    );
    let document = serde_json::to_value(&shown).expect("a document");
    assert_eq!(
        document,
        serde_json::json!({ "code": "the-full-code", "digits": "12345678" })
    );
}
