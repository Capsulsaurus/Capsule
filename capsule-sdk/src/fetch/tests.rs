//! Mocked tests for the transfer download doc's client fetch Validation bullets: tiered fetch
//! correctness, cross-asset dedup, resume-after-
//! interrupt (zero duplicate bytes), above-tier permanent unavailability with the
//! degrade ladder and automatic re-fetch, the `403` authorization-change path, the
//! `awaiting-original` pending state, and content-hash self-verification. All
//! deterministic — driven through the [`BlobSource`] seam, never a live socket.

#![allow(clippy::unwrap_used)]

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use capsule_core::crypto::encryption::{NO_EPOCH, blob_commitment};
use sha2::{Digest, Sha256};

use super::*;
use crate::net::{MonotonicClock, Sleeper, StallConfig};

fn sha(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// A cache holding a fixed set of content addresses.
struct SetCache(HashSet<String>);
impl BlobCache for SetCache {
    fn contains(&self, hash: &str) -> bool {
        self.0.contains(hash)
    }
}

/// A source that serves `data` in fixed-size windows, dropping the stream (a
/// [`RangeOutcome::Partial`]) after every window but the last, and recording every
/// requested start offset so the test can prove zero duplicate bytes.
struct ChunkedSource {
    data: Vec<u8>,
    window: usize,
    requested_starts: Mutex<Vec<u64>>,
}

impl BlobSource for ChunkedSource {
    async fn get_range(&self, _hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        self.requested_starts.lock().unwrap().push(start);
        let start = start as usize;
        if start >= self.data.len() {
            return RangeOutcome::Complete { bytes: Vec::new() };
        }
        // Honor a bounded window when the client asks for one, but never exceed the
        // source's own window.
        let cap = max_len.map_or(self.window, |m| (m as usize).min(self.window));
        let end = (start + cap).min(self.data.len());
        let chunk = self.data[start..end].to_vec();
        if end == self.data.len() {
            RangeOutcome::Complete { bytes: chunk }
        } else {
            RangeOutcome::Partial { bytes: chunk }
        }
    }

    async fn stream_chunk_hashes(
        &self,
        hash: &str,
        start: u64,
        max_len: Option<u64>,
        sink: &mut RangeSink<'_>,
    ) -> StreamedRange {
        self.stream_range(hash, start, max_len, sink).await
    }
}

/// A source that always answers a fixed status (for `410`/`403`/pending).
struct AlwaysStatus {
    status: u16,
    code: Option<String>,
}

impl BlobSource for AlwaysStatus {
    async fn get_range(&self, _hash: &str, _start: u64, _max_len: Option<u64>) -> RangeOutcome {
        RangeOutcome::Status {
            status: self.status,
            code: self.code.clone(),
        }
    }
}

/// A source that answers `410 Gone` until `restored`, then serves `data` whole.
struct GoneThenServes {
    data: Vec<u8>,
    restored: Mutex<bool>,
}

impl BlobSource for GoneThenServes {
    async fn get_range(&self, _hash: &str, start: u64, _max_len: Option<u64>) -> RangeOutcome {
        if *self.restored.lock().unwrap() {
            let start = start as usize;
            RangeOutcome::Complete {
                bytes: self.data[start.min(self.data.len())..].to_vec(),
            }
        } else {
            RangeOutcome::Status {
                status: 410,
                code: None,
            }
        }
    }
}

/// A source that answers `403` for the first `deny` calls, then serves `data`.
struct ForbiddenThenServes {
    data: Vec<u8>,
    deny: Mutex<u32>,
}

impl BlobSource for ForbiddenThenServes {
    async fn get_range(&self, _hash: &str, start: u64, _max_len: Option<u64>) -> RangeOutcome {
        let mut deny = self.deny.lock().unwrap();
        if *deny > 0 {
            *deny -= 1;
            RangeOutcome::Status {
                status: 403,
                code: None,
            }
        } else {
            let start = start as usize;
            RangeOutcome::Complete {
                bytes: self.data[start.min(self.data.len())..].to_vec(),
            }
        }
    }
}

/// A source that returns bytes whose hash will not match the requested address.
struct CorruptingSource {
    len: usize,
}

impl BlobSource for CorruptingSource {
    async fn get_range(&self, _hash: &str, _start: u64, _max_len: Option<u64>) -> RangeOutcome {
        RangeOutcome::Complete {
            bytes: vec![0xFF; self.len],
        }
    }
}

// ─── Tiered fetch + dedup ────────────────────────────────────────────────────

/// **Tiered fetch correctness.** Scope = metadata + thumbnails; an entry with
/// original + thumbnail + LQIP yields exactly the thumbnail fetch — never the
/// original.
#[test]
fn tiered_fetch_plans_only_the_scoped_representations() {
    let asset = AssetBlobs {
        thumbnail: Some(RepBlob {
            hash: "thumb-hash".to_string(),
            size: 1024,
        }),
        preview: Some(RepBlob {
            hash: "preview-hash".to_string(),
            size: 4096,
        }),
        original: Some(RepBlob {
            hash: "original-hash".to_string(),
            size: 1_000_000,
        }),
        ..AssetBlobs::default()
    };

    let planned = plan_eager_fetches(FetchScope::MetadataThumbnails, &asset, &EmptyCache);
    assert_eq!(planned, vec!["thumb-hash".to_string()]);

    // Metadata-only fetches nothing eagerly (LQIP is embedded).
    assert!(plan_eager_fetches(FetchScope::MetadataOnly, &asset, &EmptyCache).is_empty());

    // The full scope adds the original but still never eagerly fetches the preview.
    let full = plan_eager_fetches(FetchScope::MetadataThumbnailsOriginal, &asset, &EmptyCache);
    assert_eq!(
        full,
        vec!["thumb-hash".to_string(), "original-hash".to_string()]
    );
    assert!(!full.contains(&"preview-hash".to_string()));
}

/// **Cross-asset dedup hit.** Two assets share a thumbnail content address; once
/// the first is cached, the second plans no fetch for it.
#[test]
fn shared_thumbnail_is_not_refetched() {
    let shared = RepBlob {
        hash: "shared-thumb".to_string(),
        size: 2048,
    };
    let asset_a = AssetBlobs {
        thumbnail: Some(shared.clone()),
        ..AssetBlobs::default()
    };
    let asset_b = AssetBlobs {
        thumbnail: Some(shared.clone()),
        ..AssetBlobs::default()
    };

    // First asset: the thumbnail is planned.
    let empty = SetCache(HashSet::new());
    assert_eq!(
        plan_eager_fetches(FetchScope::MetadataThumbnails, &asset_a, &empty),
        vec!["shared-thumb".to_string()]
    );

    // After caching it, the second asset's identical thumbnail is skipped.
    let cached = SetCache(HashSet::from(["shared-thumb".to_string()]));
    assert!(plan_eager_fetches(FetchScope::MetadataThumbnails, &asset_b, &cached).is_empty());
}

// ─── Resumable ranged fetch ──────────────────────────────────────────────────

/// **Resume after interrupt.** A large fetch is interrupted repeatedly mid-`Range`;
/// it resumes from the last persisted byte, reassembles a byte-identical result,
/// and re-fetches zero bytes it already holds.
#[tokio::test]
async fn ranged_fetch_resumes_with_zero_duplicate_bytes() {
    let data = bytes(10_000);
    let hash = sha(&data);
    let source = ChunkedSource {
        data: data.clone(),
        window: 3000,
        requested_starts: Mutex::new(Vec::new()),
    };

    let fetched = fetch_blob(&source, &hash, data.len() as u64)
        .await
        .expect("resumable fetch completes");
    assert_eq!(fetched, data, "byte-identical result");

    // Every request resumed from strictly-increasing, contiguous offsets — so no
    // byte was requested twice.
    let starts = source.requested_starts.lock().unwrap().clone();
    assert_eq!(starts, vec![0, 3000, 6000, 9000]);
    assert!(
        starts.windows(2).all(|w| w[0] < w[1]),
        "starts strictly increase"
    );
}

/// The client verifies the content address itself: bytes that do not hash to the
/// requested address are discarded.
#[tokio::test]
async fn ciphertext_hash_mismatch_is_discarded() {
    let source = CorruptingSource { len: 512 };
    let err = fetch_blob(&source, &sha(&bytes(512)), 512)
        .await
        .expect_err("integrity failure");
    assert!(matches!(err, FetchError::IntegrityFailed { .. }));
}

/// A source whose session cannot authorize anything, counting the requests it was asked for.
struct Unauthenticated(std::sync::atomic::AtomicUsize);

impl BlobSource for Unauthenticated {
    async fn get_range(&self, _hash: &str, _start: u64, _max_len: Option<u64>) -> RangeOutcome {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        RangeOutcome::Unauthenticated {
            code: None,
            message: "session expired".into(),
        }
    }
}

/// A session that cannot authorize the fetch fails it at once as `Unauthenticated` — never a
/// transient drop the resume loop retries until its budget runs out — and a `401` that
/// outlived the session's refresh-and-retry classifies the same way.
#[tokio::test]
async fn an_unauthenticated_session_fails_the_fetch_without_retrying() {
    let source = Unauthenticated(std::sync::atomic::AtomicUsize::new(0));
    let err = fetch_blob_into(&source, &sha(&bytes(512)), 512, &mut Vec::new())
        .await
        .expect_err("unauthenticated");
    assert!(
        matches!(err, FetchError::Unauthenticated { .. }),
        "got {err:?}"
    );
    assert_eq!(source.0.load(std::sync::atomic::Ordering::SeqCst), 1);

    let source = AlwaysStatus {
        status: 401,
        code: None,
    };
    let err = fetch_blob(&source, &sha(&bytes(512)), 512)
        .await
        .expect_err("unauthenticated");
    assert!(
        matches!(err, FetchError::Unauthenticated { .. }),
        "got {err:?}"
    );
}

/// The fetch error a session failure ends a fetch with, through the same classification the
/// fetch loop applies to a range outcome.
fn fetch_error_for(error: &crate::auth::AuthError) -> FetchError {
    match session_failure(error) {
        StreamedRange::Unauthenticated { code, message } => {
            FetchError::Unauthenticated { code, message }
        }
        StreamedRange::Status { status, code } => classify_status(status, code),
        other => panic!("a session failure carries no bytes, got {other:?}"),
    }
}

/// Only a session that is over tells the app to sign in again: an expired or revoked session,
/// no tokens, or a `401` from the refresh.
#[test]
fn a_session_that_is_over_is_unauthenticated() {
    use crate::auth::AuthError;
    for error in [
        AuthError::SessionExpired,
        AuthError::NotAuthenticated,
        AuthError::Unexpected {
            status: 401,
            endpoint: "refresh",
            detail: "refresh token revoked".into(),
            code: Some("error.auth.session_expired".into()),
        },
    ] {
        let fetch = fetch_error_for(&error);
        assert!(
            matches!(fetch, FetchError::Unauthenticated { .. }),
            "{error:?} became {fetch:?}"
        );
    }
}

/// A refresh that failed for a temporary reason — unreachable, rate limited, a server error —
/// is transient, never a sign-in prompt.
#[test]
fn a_temporary_refresh_failure_is_transient() {
    use crate::auth::AuthError;
    for error in [
        AuthError::Network {
            endpoint: "refresh",
            detail: "connection refused".into(),
        },
        AuthError::RateLimited {
            retry_after_secs: 30,
            code: None,
        },
        AuthError::Unexpected {
            status: 503,
            endpoint: "refresh",
            detail: "maintenance".into(),
            code: None,
        },
    ] {
        let fetch = fetch_error_for(&error);
        assert!(
            matches!(fetch, FetchError::Transient(_)),
            "{error:?} became {fetch:?}"
        );
    }
}

// ─── Degrade ladder ──────────────────────────────────────────────────────────

/// The degrade target steps down preview → thumbnail → LQIP.
#[test]
fn best_available_degrades_down_the_ladder() {
    let all = BTreeSet::from([
        Representation::Lqip,
        Representation::Thumbnail,
        Representation::Preview,
    ]);
    assert_eq!(
        best_available(Representation::Original, &all),
        Some(Representation::Preview)
    );

    let thumb_only = BTreeSet::from([Representation::Lqip, Representation::Thumbnail]);
    assert_eq!(
        best_available(Representation::Original, &thumb_only),
        Some(Representation::Thumbnail)
    );

    let lqip_only = BTreeSet::from([Representation::Lqip]);
    assert_eq!(
        best_available(Representation::Preview, &lqip_only),
        Some(Representation::Lqip)
    );
}

/// **Above-tier permanent unavailability.** With the original on-demand, `410`
/// degrades to the best locally-held representation, surfaces the unavailable
/// state, and leaves the asset intact; restoring availability re-fetches.
#[tokio::test]
async fn permanent_unavailability_degrades_then_refetches() {
    let original = bytes(4096);
    let asset = AssetBlobs {
        thumbnail: Some(RepBlob {
            hash: "t".to_string(),
            size: 256,
        }),
        preview: None,
        original: Some(RepBlob {
            hash: sha(&original),
            size: original.len() as u64,
        }),
        ..AssetBlobs::default()
    };
    let held = BTreeSet::from([Representation::Lqip, Representation::Thumbnail]);

    let source = GoneThenServes {
        data: original.clone(),
        restored: Mutex::new(false),
    };

    // While gone, opening the original degrades to the thumbnail — the asset stays
    // listed (its blob manifest is untouched: `asset` is still fully populated).
    let resolution = open_representation(
        &source,
        &asset,
        Representation::Original,
        &held,
        &no_keys(),
        async || {},
    )
    .await;
    assert_eq!(
        resolution,
        FetchResolution::Degraded {
            shown: Representation::Thumbnail,
            reason: DegradeReason::PermanentlyGone,
        }
    );
    assert!(asset.original.is_some(), "metadata/index entry left intact");

    // Availability restored → the original re-fetches automatically.
    *source.restored.lock().unwrap() = true;
    let resolution = open_representation(
        &source,
        &asset,
        Representation::Original,
        &held,
        &no_keys(),
        async || {},
    )
    .await;
    match resolution {
        FetchResolution::Fetched {
            representation,
            bytes,
        } => {
            assert_eq!(representation, Representation::Original);
            assert_eq!(bytes, original);
        }
        other => panic!("expected Fetched, got {other:?}"),
    }
}

/// A `403` triggers a membership re-sync then a retry; a still-forbidden asset
/// degrades and surfaces the authorization change (not a missing file).
#[tokio::test]
async fn forbidden_resyncs_membership_then_degrades_when_still_denied() {
    let asset = AssetBlobs {
        thumbnail: Some(RepBlob {
            hash: "t".to_string(),
            size: 64,
        }),
        preview: None,
        original: Some(RepBlob {
            hash: "o".to_string(),
            size: 4096,
        }),
        ..AssetBlobs::default()
    };
    let held = BTreeSet::from([Representation::Lqip, Representation::Thumbnail]);

    // Denied on both the initial attempt and the post-resync retry (asset unshared).
    let source = AlwaysStatus {
        status: 403,
        code: None,
    };
    let resyncs = std::cell::Cell::new(0u32);
    let resolution = open_representation(
        &source,
        &asset,
        Representation::Original,
        &held,
        &no_keys(),
        async || {
            resyncs.set(resyncs.get() + 1);
        },
    )
    .await;

    assert_eq!(
        resyncs.get(),
        1,
        "membership was re-synced before degrading"
    );
    assert_eq!(
        resolution,
        FetchResolution::Degraded {
            shown: Representation::Thumbnail,
            reason: DegradeReason::AuthorizationChanged,
        }
    );
}

/// A `403` that clears after the membership re-sync fetches on the retry.
#[tokio::test]
async fn forbidden_then_authorized_fetches_after_resync() {
    let original = bytes(2048);
    let asset = AssetBlobs {
        thumbnail: None,
        preview: None,
        original: Some(RepBlob {
            hash: sha(&original),
            size: original.len() as u64,
        }),
        ..AssetBlobs::default()
    };
    let held = BTreeSet::from([Representation::Lqip]);

    let source = ForbiddenThenServes {
        data: original.clone(),
        deny: Mutex::new(1),
    };
    let resyncs = std::cell::Cell::new(0u32);
    let resolution = open_representation(
        &source,
        &asset,
        Representation::Original,
        &held,
        &no_keys(),
        async || {
            resyncs.set(resyncs.get() + 1);
        },
    )
    .await;

    assert_eq!(resyncs.get(), 1);
    match resolution {
        FetchResolution::Fetched { bytes, .. } => assert_eq!(bytes, original),
        other => panic!("expected Fetched after re-sync, got {other:?}"),
    }
}

/// **awaiting-original semantics.** Fetching an original that has not landed yet
/// surfaces the transient pending state (distinct from `410`) and never removes the
/// asset — the badge shows at the best-held representation.
#[tokio::test]
async fn pending_upload_is_distinct_from_gone() {
    let asset = AssetBlobs {
        thumbnail: Some(RepBlob {
            hash: "t".to_string(),
            size: 64,
        }),
        preview: None,
        original: Some(RepBlob {
            hash: "o".to_string(),
            size: 4096,
        }),
        ..AssetBlobs::default()
    };
    let held = BTreeSet::from([Representation::Lqip, Representation::Thumbnail]);

    let pending = AlwaysStatus {
        status: 409,
        code: Some(capsule_i18n::error_codes::BLOB_PENDING_UPLOAD.to_string()),
    };
    let resolution = open_representation(
        &pending,
        &asset,
        Representation::Original,
        &held,
        &no_keys(),
        async || {},
    )
    .await;
    assert_eq!(
        resolution,
        FetchResolution::Pending {
            shown: Representation::Thumbnail,
        },
        "pending is a badge, never a failure or a removal"
    );

    // The same shape under `410` is a *degrade*, not pending — the two are distinct.
    let gone = AlwaysStatus {
        status: 410,
        code: None,
    };
    let resolution = open_representation(
        &gone,
        &asset,
        Representation::Original,
        &held,
        &no_keys(),
        async || {},
    )
    .await;
    assert!(matches!(
        resolution,
        FetchResolution::Degraded {
            reason: DegradeReason::PermanentlyGone,
            ..
        }
    ));
}

// ─── Adverse-network stall-cut-resume ────────────────────────────────

/// A mock monotonic clock the source advances; the fetch loop reads the same cell,
/// so the stall cut is deterministic with no wall-clock sleep.
#[derive(Clone)]
struct SharedClock(Arc<Mutex<u64>>);

impl MonotonicClock for SharedClock {
    fn now_millis(&self) -> u64 {
        *self.0.lock().unwrap()
    }
}

/// A no-op sleeper that records the backoffs it was asked to perform — proving the
/// loop backed off between stalled attempts without any real sleep.
#[derive(Clone)]
struct NoopSleeper(Arc<Mutex<Vec<Duration>>>);

impl Sleeper for NoopSleeper {
    async fn sleep(&self, dur: Duration) {
        self.0.lock().unwrap().push(dur);
    }
}

/// A source that serves `data` in bounded windows (honoring the client's `max_len`),
/// but **black-holes** the request that resumes at `blackhole_at` for the first
/// `blackholes` attempts — returning no bytes while the clock advances — before
/// finally serving. Records every window it actually serves so the test can prove
/// zero duplicate bytes.
struct BlackHoleThenResumes {
    data: Vec<u8>,
    clock: SharedClock,
    tick: u64,
    blackhole_at: u64,
    blackholes: Mutex<u32>,
    served: Mutex<Vec<(u64, usize)>>,
}

impl BlobSource for BlackHoleThenResumes {
    async fn get_range(&self, _hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        // Every read costs time (the client's stall clock advances off this).
        {
            let mut now = self.clock.0.lock().unwrap();
            *now += self.tick;
        }
        // Black-hole the resume point until the budget is spent: no bytes, so the
        // client resumes from the same offset (which must not re-fetch held bytes).
        if start == self.blackhole_at {
            let mut remaining = self.blackholes.lock().unwrap();
            if *remaining > 0 {
                *remaining -= 1;
                return RangeOutcome::Partial { bytes: Vec::new() };
            }
        }
        let start_us = start as usize;
        if start_us >= self.data.len() {
            return RangeOutcome::Complete { bytes: Vec::new() };
        }
        // The client MUST bound the window under adverse; assert it did.
        let window = max_len.expect("adverse fetch requests a bounded window") as usize;
        assert!(window > 0);
        let end = (start_us + window).min(self.data.len());
        self.served.lock().unwrap().push((start, end - start_us));
        let chunk = self.data[start_us..end].to_vec();
        if end == self.data.len() {
            RangeOutcome::Complete { bytes: chunk }
        } else {
            RangeOutcome::Partial { bytes: chunk }
        }
    }
}

/// **Stall-cut-resume with zero duplicate bytes (networking Validation).** On an
/// `adverse` link the fetcher requests bounded windows; a black-holed window is cut
/// by the no-bytes-for-T stall detector within its bound, the loop backs off through
/// the shared retry engine and resumes from the persisted offset — and every byte is
/// transferred exactly once (zero duplicates). The stall surfaces a
/// [`TransferSignal::Stall`] that folds into `adverse` promotion.
#[tokio::test]
async fn adverse_stall_cut_resumes_with_zero_duplicate_bytes() {
    let data = bytes(2000);
    let hash = sha(&data);
    let window = 512u64; // an explicit small window; the source asserts one is set

    let clock = SharedClock(Arc::new(Mutex::new(0)));
    let backoffs = Arc::new(Mutex::new(Vec::new()));
    let source = BlackHoleThenResumes {
        data: data.clone(),
        clock: clock.clone(),
        tick: 100,            // each read advances the stall clock 100 ms
        blackhole_at: window, // black-hole the request resuming after window 0
        blackholes: Mutex::new(5),
        served: Mutex::new(Vec::new()),
    };

    // Stall bound 500 ms: after window 0 lands (t=100) the black-holes at
    // t=200..600 cross the bound at t=600 → a cut within the bound.
    let fetcher = RangedFetcher::from_parts(
        ConnectionClass::Adverse,
        StallConfig::new(Duration::from_millis(500)),
        Some(window),
        NoopSleeper(backoffs.clone()),
        clock,
    );

    let (fetched, signals) = fetcher
        .fetch_with_signals(&source, &hash, data.len() as u64)
        .await
        .expect("stall-cut fetch resumes and completes");

    // Byte-identical result.
    assert_eq!(fetched, data);

    // The stall detector cut at least once (no-bytes-for-T), surfacing a Stall
    // signal for adverse promotion; and it backed off through the shared engine.
    assert!(
        signals.contains(&TransferSignal::Stall),
        "a stall must surface for adverse promotion: {signals:?}"
    );
    assert!(
        !backoffs.lock().unwrap().is_empty(),
        "the loop backed off between stalled attempts"
    );

    // Zero duplicate bytes: the served windows tile [0, len) contiguously — each
    // byte delivered exactly once, the black-holed reads served nothing.
    let served = source.served.lock().unwrap().clone();
    let mut cursor = 0u64;
    let mut total = 0usize;
    for (start, len) in &served {
        assert_eq!(
            *start, cursor,
            "every window resumes from the persisted offset"
        );
        cursor += *len as u64;
        total += *len;
    }
    assert_eq!(total, data.len(), "exactly the blob's bytes, none twice");
    assert!(
        served.iter().all(|(_, len)| *len as u64 <= window),
        "every request stayed within the bounded adverse window"
    );
}

// ─── Opening a derivative (issue #448) ───────────────────────────────────────

/// A reader holding no album key.
fn no_keys() -> BTreeMap<AmkVersion, Amk> {
    BTreeMap::new()
}

const EPOCH: AmkVersion = AmkVersion(3);
const SOURCE_ASSET: uuid::Uuid = uuid::Uuid::from_u128(0x000A_55E7);
const PREFIX: [u8; 7] = [7, 6, 5, 4, 3, 2, 1];

fn album_key() -> Amk {
    Amk::from_bytes([0x5A; 32])
}

fn reader_keys() -> BTreeMap<AmkVersion, Amk> {
    BTreeMap::from([(EPOCH, album_key())])
}

/// Seal `plaintext` the way the write half does: under
/// `AMK(epoch).derive_file_key(source_asset_id, nonce_prefix)`.
fn seal(amk: &Amk, plaintext: &[u8]) -> Vec<u8> {
    let file_key = amk.derive_file_key(&SOURCE_ASSET, &PREFIX);
    capsule_core::crypto::encryption::encrypt_asset_vec_with_prefix(
        &file_key,
        StreamId {
            key_epoch: EPOCH.0,
            nonce_prefix: PREFIX,
        },
        plaintext,
    )
    .1
}

/// A signed derivative manifest for `role`, committing to `ciphertext` in `format`.
fn manifest(role: DerivativeRole, format: &str, ciphertext: &[u8]) -> DerivativeManifest {
    use capsule_core::crypto::keys::HybridSigningKey;
    use capsule_core::crypto::provenance::{DERIVATIVE_MANIFEST_VERSION, DerivativeCore};

    let device = HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32]);
    let write = HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32]);
    DerivativeCore {
        version: DERIVATIVE_MANIFEST_VERSION.into(),
        crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
        protocol_version: Some(capsule_core::crypto::primitives::PROTOCOL_VERSION.into()),
        amk_version: Some(EPOCH),
        source_asset_id: SOURCE_ASSET,
        role,
        format: format.into(),
        ciphertext_hash: capsule_core::crypto::hash::hash_bytes(ciphertext),
        nonce_prefix: PREFIX,
        plaintext_size: 1,
        key_commitment: blob_commitment(ciphertext).unwrap_or(Hash32([0; 32])),
        chunk_root: Hash32([0; 32]),
        generated_by_device: uuid::Uuid::from_u128(0xD1),
        generated_by_client: "capsule-cli/0.1.0".into(),
        model_id: None,
        model_version: None,
        generator: None,
        generated_at: "2026-10-17T00:00:00Z".into(),
        prior_provenance_hash: None,
        unknown: Default::default(),
    }
    .sign(&device, &write)
    .unwrap()
}

/// An asset whose thumbnail is `ciphertext`, described by `manifests`.
fn thumbnail_asset(ciphertext: &[u8], manifests: Vec<DerivativeManifest>) -> AssetBlobs {
    AssetBlobs {
        thumbnail: Some(RepBlob {
            hash: sha(ciphertext),
            size: ciphertext.len() as u64,
        }),
        derivative_manifests: manifests,
        ..AssetBlobs::default()
    }
}

/// A source that serves `data` whole and records every request.
fn serving(data: &[u8]) -> ChunkedSource {
    ChunkedSource {
        data: data.to_vec(),
        window: data.len().max(1),
        requested_starts: Mutex::new(Vec::new()),
    }
}

async fn open_thumbnail(
    source: &ChunkedSource,
    asset: &AssetBlobs,
    keys: &BTreeMap<AmkVersion, Amk>,
) -> FetchResolution {
    let held = BTreeSet::from([Representation::Lqip]);
    open_representation(
        source,
        asset,
        Representation::Thumbnail,
        &held,
        keys,
        async || {},
    )
    .await
}

/// **The read half.** A fetched thumbnail is decrypted with the key its manifest selects,
/// so the caller receives the plaintext still — never AEAD ciphertext.
#[tokio::test]
async fn fetched_thumbnail_is_decrypted_with_its_manifest_key() {
    let plaintext = b"\xff\x0aJXL thumbnail bytes".repeat(400);
    let ciphertext = seal(&album_key(), &plaintext);
    let asset = thumbnail_asset(
        &ciphertext,
        vec![manifest(
            DerivativeRole::Thumbnail,
            "image/jxl",
            &ciphertext,
        )],
    );
    let source = serving(&ciphertext);

    let resolution = open_thumbnail(&source, &asset, &reader_keys()).await;

    assert_eq!(
        resolution,
        FetchResolution::Opened {
            representation: Representation::Thumbnail,
            plaintext,
        }
    );
}

/// A preview opens through its own role's manifest, not the thumbnail's.
#[tokio::test]
async fn preview_opens_through_the_preview_manifest() {
    let thumb = seal(&album_key(), b"thumb");
    let preview_plain = b"preview".repeat(100);
    let preview = seal(&album_key(), &preview_plain);
    let asset = AssetBlobs {
        thumbnail: Some(RepBlob {
            hash: sha(&thumb),
            size: thumb.len() as u64,
        }),
        preview: Some(RepBlob {
            hash: sha(&preview),
            size: preview.len() as u64,
        }),
        original: None,
        derivative_manifests: vec![
            manifest(DerivativeRole::Thumbnail, "image/jxl", &thumb),
            manifest(DerivativeRole::Preview, "image/avif", &preview),
        ],
        dimensions: None,
        content_type: None,
    };
    let source = serving(&preview);
    let held = BTreeSet::from([Representation::Lqip]);

    let resolution = open_representation(
        &source,
        &asset,
        Representation::Preview,
        &held,
        &reader_keys(),
        async || {},
    )
    .await;

    assert_eq!(
        resolution,
        FetchResolution::Opened {
            representation: Representation::Preview,
            plaintext: preview_plain,
        }
    );
}

/// **Corrupt blob.** Bytes that match their content address but fail AEAD authentication
/// under the manifest's key are discarded and surfaced as corrupt (regenerate from the
/// original) — fetched once, never handed out, never re-fetched into the same failure.
#[tokio::test]
async fn authentication_failure_is_a_corrupt_blob() {
    let foreign = Amk::from_bytes([0x11; 32]);
    let ciphertext = seal(&foreign, b"sealed under some other key");
    let asset = thumbnail_asset(
        &ciphertext,
        vec![manifest(
            DerivativeRole::Thumbnail,
            "image/jxl",
            &ciphertext,
        )],
    );
    let source = serving(&ciphertext);

    let resolution = open_thumbnail(&source, &asset, &reader_keys()).await;

    assert_eq!(
        resolution,
        FetchResolution::Degraded {
            shown: Representation::Lqip,
            reason: DegradeReason::Unreadable(Unreadable::WrongKey),
        }
    );
    assert_eq!(
        *source.requested_starts.lock().unwrap(),
        vec![0],
        "fetched exactly once"
    );
}

/// A blob that would not open after a `403` re-sync admitted the fetch is corrupt, not an
/// authorization change.
#[tokio::test]
async fn corrupt_after_resync_is_reported_as_corrupt() {
    let ciphertext = seal(&Amk::from_bytes([0x11; 32]), b"other key");
    let asset = thumbnail_asset(
        &ciphertext,
        vec![manifest(
            DerivativeRole::Thumbnail,
            "image/jxl",
            &ciphertext,
        )],
    );
    let source = ForbiddenThenServes {
        data: ciphertext.clone(),
        deny: Mutex::new(1),
    };
    let held = BTreeSet::from([Representation::Lqip]);

    let resolution = open_representation(
        &source,
        &asset,
        Representation::Thumbnail,
        &held,
        &reader_keys(),
        async || {},
    )
    .await;

    assert!(matches!(
        resolution,
        FetchResolution::Degraded {
            reason: DegradeReason::Unreadable(Unreadable::WrongKey),
            ..
        }
    ));
}

/// **A small original is its own thumbnail**, and a larger one its own preview. The sidecar's
/// dimensions say so, and no request is made. A thumbnail the feed does list is opened all the same.
#[tokio::test]
async fn an_original_within_the_cap_satisfies_the_thumbnail_without_a_fetch() {
    let jpeg = || Some("image/jpeg".to_owned());
    let small = AssetBlobs {
        dimensions: Some((256, 8)),
        content_type: jpeg(),
        ..AssetBlobs::default()
    };
    let source = serving(b"never served");
    let satisfied = FetchResolution::ReferencesOriginal {
        representation: Representation::Thumbnail,
    };
    assert_eq!(open_thumbnail(&source, &small, &no_keys()).await, satisfied);
    assert!(source.requested_starts.lock().unwrap().is_empty());

    let missing = FetchResolution::Degraded {
        shown: Representation::Lqip,
        reason: DegradeReason::PermanentlyGone,
    };
    let large = AssetBlobs {
        dimensions: Some((257, 8)),
        content_type: jpeg(),
        ..AssetBlobs::default()
    };
    assert_eq!(open_thumbnail(&source, &large, &no_keys()).await, missing);
    let preview_at = async |width| {
        let asset = AssetBlobs {
            dimensions: Some((width, 8)),
            content_type: jpeg(),
            ..AssetBlobs::default()
        };
        open_representation(
            &source,
            &asset,
            Representation::Preview,
            &BTreeSet::from([Representation::Lqip]),
            &no_keys(),
            async || {},
        )
        .await
    };
    let satisfied = FetchResolution::ReferencesOriginal {
        representation: Representation::Preview,
    };
    assert_eq!(preview_at(3072).await, satisfied);
    assert_eq!(preview_at(3073).await, missing);

    let sealed = seal(&album_key(), b"a thumbnail all the same");
    let listed = AssetBlobs {
        dimensions: Some((8, 8)),
        content_type: jpeg(),
        ..thumbnail_asset(
            &sealed,
            vec![manifest(DerivativeRole::Thumbnail, "image/jxl", &sealed)],
        )
    };
    assert!(matches!(
        open_thumbnail(&serving(&sealed), &listed, &reader_keys()).await,
        FetchResolution::Opened { .. }
    ));
}

/// **A small original that this client may not show is taken for no tier.** An earlier sender made none
/// for it, so the tier is missing. One of a type nobody gave is no different. What a sender did make
/// is opened.
#[tokio::test]
async fn a_small_original_not_every_client_shows_satisfies_no_tier() {
    let source = serving(b"never served");
    let types = ["image/heic", "image/avif", "image/x-adobe-dng"].map(|t| Some(t.to_owned()));
    for content_type in types.into_iter().chain([None]) {
        let small = AssetBlobs {
            dimensions: Some((8, 8)),
            content_type: content_type.clone(),
            ..AssetBlobs::default()
        };
        for desired in [Representation::Thumbnail, Representation::Preview] {
            let held = BTreeSet::from([Representation::Lqip]);
            let resolution =
                open_representation(&source, &small, desired, &held, &no_keys(), async || {}).await;
            let missing = FetchResolution::Degraded {
                shown: Representation::Lqip,
                reason: DegradeReason::PermanentlyGone,
            };
            assert_eq!(resolution, missing, "{content_type:?}");
        }

        let sealed = seal(&album_key(), b"its own thumbnail");
        let made = AssetBlobs {
            dimensions: Some((8, 8)),
            content_type,
            ..thumbnail_asset(
                &sealed,
                vec![manifest(DerivativeRole::Thumbnail, "image/jpeg", &sealed)],
            )
        };
        assert!(matches!(
            open_thumbnail(&serving(&sealed), &made, &reader_keys()).await,
            FetchResolution::Opened { .. }
        ));
    }
}

/// **The `original` marker is never acted on.** A peer that sends one has its tier refused.
#[tokio::test]
async fn a_received_original_marker_is_refused_before_fetching() {
    let ciphertext = seal(&album_key(), b"the original");
    let asset = thumbnail_asset(
        &ciphertext,
        vec![manifest(DerivativeRole::Thumbnail, "original", &ciphertext)],
    );
    let source = serving(&ciphertext);

    assert_eq!(
        open_thumbnail(&source, &asset, &reader_keys()).await,
        FetchResolution::Degraded {
            shown: Representation::Lqip,
            reason: DegradeReason::ManifestRejected,
        }
    );
    assert!(source.requested_starts.lock().unwrap().is_empty());
}

/// **The receiver's closed-format check.** A manifest naming a still format outside the
/// tier table is a structural rejection: nothing is fetched.
#[tokio::test]
async fn unrecognised_still_format_is_rejected_before_fetching() {
    let ciphertext = seal(&album_key(), b"future codec");
    let asset = thumbnail_asset(
        &ciphertext,
        vec![manifest(
            DerivativeRole::Thumbnail,
            "image/future-codec",
            &ciphertext,
        )],
    );
    let source = serving(&ciphertext);

    let resolution = open_thumbnail(&source, &asset, &reader_keys()).await;

    assert_eq!(
        resolution,
        FetchResolution::Degraded {
            shown: Representation::Lqip,
            reason: DegradeReason::ManifestRejected,
        }
    );
    assert!(source.requested_starts.lock().unwrap().is_empty());
}

/// A manifest with no AMK epoch cannot select a key and is rejected without a fetch.
#[tokio::test]
async fn manifest_without_an_epoch_is_rejected() {
    let ciphertext = seal(&album_key(), b"no epoch");
    let mut unbound = manifest(DerivativeRole::Thumbnail, "image/jxl", &ciphertext);
    unbound.core.amk_version = None;
    let asset = thumbnail_asset(&ciphertext, vec![unbound]);
    let source = serving(&ciphertext);

    let resolution = open_thumbnail(&source, &asset, &reader_keys()).await;

    assert!(matches!(
        resolution,
        FetchResolution::Degraded {
            reason: DegradeReason::ManifestRejected,
            ..
        }
    ));
    assert!(source.requested_starts.lock().unwrap().is_empty());
}

/// A reader that does not hold the manifest's epoch learns so without spending a fetch.
#[tokio::test]
async fn unheld_epoch_degrades_without_fetching() {
    let ciphertext = seal(&album_key(), b"locked out");
    let asset = thumbnail_asset(
        &ciphertext,
        vec![manifest(
            DerivativeRole::Thumbnail,
            "image/jxl",
            &ciphertext,
        )],
    );
    let source = serving(&ciphertext);

    let resolution = open_thumbnail(&source, &asset, &no_keys()).await;

    assert!(matches!(
        resolution,
        FetchResolution::Degraded {
            reason: DegradeReason::KeyUnavailable,
            ..
        }
    ));
    assert!(source.requested_starts.lock().unwrap().is_empty());
}

/// A thumbnail blob that no manifest describes — none at all, or one committing to other
/// bytes — has no key, so it is not fetched.
#[tokio::test]
async fn blob_without_a_describing_manifest_is_not_fetched() {
    let ciphertext = seal(&album_key(), b"undescribed");
    let other = seal(&album_key(), b"some other thumbnail");

    for manifests in [
        Vec::new(),
        vec![manifest(DerivativeRole::Thumbnail, "image/jxl", &other)],
        vec![manifest(DerivativeRole::Preview, "image/jxl", &ciphertext)],
    ] {
        let asset = thumbnail_asset(&ciphertext, manifests);
        let source = serving(&ciphertext);

        let resolution = open_thumbnail(&source, &asset, &reader_keys()).await;

        assert!(
            matches!(
                resolution,
                FetchResolution::Degraded {
                    reason: DegradeReason::NoManifest,
                    ..
                }
            ),
            "got {resolution:?}"
        );
        assert!(source.requested_starts.lock().unwrap().is_empty());
    }
}

/// An absent derivative with no manifest is the absent derivative it always was: gone,
/// degrade — and a manifest-described derivative the server does not list is the same.
#[tokio::test]
async fn absent_derivative_still_degrades_as_gone() {
    let ciphertext = seal(&album_key(), b"unlisted");
    for manifests in [
        Vec::new(),
        vec![manifest(
            DerivativeRole::Thumbnail,
            "image/jxl",
            &ciphertext,
        )],
    ] {
        let asset = AssetBlobs {
            derivative_manifests: manifests,
            ..AssetBlobs::default()
        };
        let source = serving(&ciphertext);

        let resolution = open_thumbnail(&source, &asset, &reader_keys()).await;

        assert_eq!(
            resolution,
            FetchResolution::Degraded {
                shown: Representation::Lqip,
                reason: DegradeReason::PermanentlyGone,
            }
        );
    }
}

// ─── Admitting derivative manifests (#632) ───────────────────────────────────

mod admission {
    use capsule_core::crypto::authority::ReferenceAuthority;
    use capsule_core::crypto::hash::Hash32;
    use capsule_core::crypto::keys::{
        DeviceDirectory, DeviceEntry, DirectoryCore, HybridSigningKey,
    };
    use capsule_core::crypto::provenance::{DERIVATIVE_MANIFEST_VERSION, DerivativeCore};

    use super::*;

    fn device() -> HybridSigningKey {
        HybridSigningKey::from_seed_bytes(&[1; 32], &[2; 32])
    }

    fn write_key() -> HybridSigningKey {
        HybridSigningKey::from_seed_bytes(&[3; 32], &[4; 32])
    }

    fn directory() -> DeviceDirectory {
        DirectoryCore {
            user_id: uuid::Uuid::from_u128(0x05E2),
            directory_version: 1,
            updated_at: "2026-10-01T00:00:00Z".into(),
            devices: vec![DeviceEntry {
                device_id: uuid::Uuid::from_u128(0xD1),
                dsk_public: device().verifying_key(),
                dek_public: None,
                added_at: "2026-10-01T00:00:00Z".into(),
                revoked_at: None,
                unknown: Default::default(),
            }],
            recovery: None,
            unknown: Default::default(),
        }
        .sign(&HybridSigningKey::from_seed_bytes(&[10; 32], &[11; 32]))
    }

    /// The album authority attesting [`EPOCH`] under [`write_key`], with its AMK held or not.
    fn authority(amk_present: bool) -> ReferenceAuthority {
        let admin = HybridSigningKey::from_seed_bytes(&[7; 32], &[8; 32]);
        ReferenceAuthority::new(uuid::Uuid::from_u128(0xA1), admin.verifying_key()).with_epoch(
            &admin,
            EPOCH,
            &write_key().verifying_key(),
            amk_present,
        )
    }

    /// The core the shared [`manifest`] fixture signs, for `role` chained to `prior`.
    fn core(role: DerivativeRole, prior: Option<Hash32>, ciphertext: &[u8]) -> DerivativeCore {
        DerivativeCore {
            version: DERIVATIVE_MANIFEST_VERSION.into(),
            crypto_suite_id: capsule_core::crypto::primitives::CRYPTO_SUITE_ID,
            protocol_version: Some(capsule_core::crypto::primitives::PROTOCOL_VERSION.into()),
            amk_version: Some(EPOCH),
            source_asset_id: SOURCE_ASSET,
            role,
            format: "image/jxl".into(),
            ciphertext_hash: capsule_core::crypto::hash::hash_bytes(ciphertext),
            nonce_prefix: PREFIX,
            plaintext_size: 1,
            key_commitment: blob_commitment(ciphertext).unwrap_or(Hash32([0; 32])),
            chunk_root: Hash32([0; 32]),
            generated_by_device: uuid::Uuid::from_u128(0xD1),
            generated_by_client: "capsule-cli/0.1.0".into(),
            model_id: None,
            model_version: None,
            generator: None,
            generated_at: "2026-10-17T00:00:00Z".into(),
            prior_provenance_hash: prior,
            unknown: Default::default(),
        }
    }

    fn sign(core: DerivativeCore) -> DerivativeManifest {
        core.sign(&device(), &write_key()).unwrap()
    }

    /// The exact bytes a feed entry carries for `manifest`.
    fn wire(manifest: &DerivativeManifest) -> Vec<u8> {
        capsule_core::cbor::to_canonical_vec(manifest).unwrap()
    }

    fn admit(encoded: &[Vec<u8>], amk_present: bool) -> VerifiedDerivatives {
        verify_derivative_manifests(encoded, SOURCE_ASSET, &directory(), &authority(amk_present))
    }

    fn rejected(manifest: &DerivativeManifest, reason: RejectReason) -> QuarantinedDerivative {
        QuarantinedDerivative {
            address: sha(&wire(manifest)),
            reason: DerivativeQuarantine::Rejected(reason),
        }
    }

    /// A thumbnail chain of two (a first and its `derivative-replace`) plus a preview.
    fn chain() -> (DerivativeManifest, DerivativeManifest, DerivativeManifest) {
        let first = sign(core(DerivativeRole::Thumbnail, None, b"jxl"));
        let replace = sign(core(
            DerivativeRole::Thumbnail,
            Some(first.link_hash()),
            b"avif",
        ));
        let preview = sign(core(DerivativeRole::Preview, None, b"preview"));
        (first, replace, preview)
    }

    /// The feed serves manifests in content-address order, not chain order: the chain is
    /// rebuilt from its start whatever order the bytes arrive in.
    #[test]
    fn accepts_every_role_chain_whatever_order_it_is_served_in() {
        let (first, replace, preview) = chain();
        for encoded in [
            vec![wire(&first), wire(&replace), wire(&preview)],
            vec![wire(&preview), wire(&replace), wire(&first)],
        ] {
            assert_eq!(
                admit(&encoded, true),
                VerifiedDerivatives {
                    accepted: vec![first.clone(), replace.clone(), preview.clone()],
                    pending: Vec::new(),
                    quarantined: Vec::new(),
                }
            );
        }
    }

    /// **Derivative poisoning rejection**: a `derivative-replace` that does not chain to the
    /// role's head is quarantined, and the head it tried to displace is still accepted.
    #[test]
    fn a_poisoned_replace_is_quarantined_and_the_existing_derivative_preserved() {
        let (first, replace, _) = chain();
        let poison = sign(core(
            DerivativeRole::Thumbnail,
            Some(capsule_core::crypto::hash::hash_bytes(
                b"a link nobody holds",
            )),
            b"poison",
        ));
        let verified = admit(&[wire(&first), wire(&replace), wire(&poison)], true);
        assert_eq!(verified.accepted, vec![first, replace]);
        assert_eq!(
            verified.quarantined,
            vec![rejected(&poison, RejectReason::ForgedChain)]
        );
    }

    /// A marker an older build sent is quarantined under its own name, and the derivative made
    /// after it is still reached.
    #[test]
    fn a_local_marker_is_quarantined_and_the_chain_goes_on_behind_it() {
        let marker = sign(DerivativeCore {
            format: "original".into(),
            ..core(DerivativeRole::Thumbnail, None, b"the original")
        });
        let made = sign(core(
            DerivativeRole::Thumbnail,
            Some(marker.link_hash()),
            b"jxl",
        ));
        for amk_present in [true, false] {
            let verified = admit(&[wire(&made), wire(&marker)], amk_present);
            let reached = if amk_present {
                verified.accepted
            } else {
                verified.pending
            };
            assert_eq!(reached, vec![made.clone()]);
            assert_eq!(
                verified.quarantined,
                vec![QuarantinedDerivative {
                    address: sha(&wire(&marker)),
                    reason: DerivativeQuarantine::LocalMarker,
                }]
            );
        }
    }

    /// Two replaces naming the same predecessor: the receiver cannot tell which is real, so
    /// both are refused and the common prefix stands.
    #[test]
    fn a_fork_quarantines_both_branches_and_keeps_the_prefix() {
        let (first, replace, _) = chain();
        let rival = sign(core(
            DerivativeRole::Thumbnail,
            Some(first.link_hash()),
            b"rival",
        ));
        let verified = admit(&[wire(&first), wire(&replace), wire(&rival)], true);
        assert_eq!(verified.accepted, vec![first]);
        let mut quarantined = verified.quarantined;
        quarantined.sort_by(|a, b| a.address.cmp(&b.address));
        let mut expected = vec![
            rejected(&replace, RejectReason::ForgedChain),
            rejected(&rival, RejectReason::ForgedChain),
        ];
        expected.sort_by(|a, b| a.address.cmp(&b.address));
        assert_eq!(quarantined, expected);
    }

    /// A refused link stops its role's walk: it is quarantined with its own reason, and what
    /// chains behind it cannot be placed.
    #[test]
    fn a_refused_link_quarantines_itself_and_everything_behind_it() {
        let first = sign(core(DerivativeRole::Thumbnail, None, b"jxl"));
        let reader = HybridSigningKey::from_seed_bytes(&[77; 32], &[78; 32]);
        let reader_signed = core(DerivativeRole::Thumbnail, Some(first.link_hash()), b"avif")
            .sign(&device(), &reader)
            .unwrap();
        let behind = sign(core(
            DerivativeRole::Thumbnail,
            Some(reader_signed.link_hash()),
            b"behind",
        ));
        let verified = admit(&[wire(&behind), wire(&reader_signed), wire(&first)], true);
        assert_eq!(verified.accepted, vec![first]);
        assert_eq!(
            verified.quarantined,
            vec![
                rejected(&reader_signed, RejectReason::BadWriteSig),
                rejected(&behind, RejectReason::ForgedChain),
            ]
        );
    }

    #[test]
    fn undecodable_bytes_are_quarantined_by_address() {
        let (first, ..) = chain();
        let junk = b"not a derivative manifest".to_vec();
        let verified = admit(&[junk.clone(), wire(&first)], true);
        assert_eq!(verified.accepted, vec![first]);
        assert_eq!(
            verified.quarantined,
            vec![QuarantinedDerivative {
                address: sha(&junk),
                reason: DerivativeQuarantine::Undecodable,
            }]
        );
    }

    #[test]
    fn a_derivative_of_another_asset_is_quarantined() {
        let mut transplanted = core(DerivativeRole::Thumbnail, None, b"jxl");
        transplanted.source_asset_id = uuid::Uuid::from_u128(0xBEEF);
        let transplanted = sign(transplanted);
        let verified = admit(&[wire(&transplanted)], true);
        assert!(verified.accepted.is_empty());
        assert_eq!(
            verified.quarantined,
            vec![rejected(&transplanted, RejectReason::WrongAsset)]
        );
    }

    #[test]
    fn a_manifest_without_an_epoch_is_quarantined() {
        let mut epochless = core(DerivativeRole::Thumbnail, None, b"jxl");
        epochless.amk_version = None;
        let epochless = sign(epochless);
        let verified = admit(&[wire(&epochless)], true);
        assert!(verified.accepted.is_empty());
        assert_eq!(
            verified.quarantined,
            vec![rejected(&epochless, RejectReason::Structural)]
        );
    }

    /// A manifest whose epoch AMK has not arrived is held, not quarantined — and it still
    /// places what chains behind it.
    #[test]
    fn a_missing_amk_holds_the_chain_as_pending() {
        let (first, replace, _) = chain();
        let verified = admit(&[wire(&first), wire(&replace)], false);
        assert_eq!(
            verified,
            VerifiedDerivatives {
                accepted: Vec::new(),
                pending: vec![first, replace],
                quarantined: Vec::new(),
            }
        );
    }

    /// End to end: the feed's bytes, admitted, open the thumbnail they describe.
    #[tokio::test]
    async fn admitted_manifests_open_the_thumbnail_they_describe() {
        let plaintext = b"\xff\x0aJXL thumbnail bytes".repeat(40);
        let ciphertext = seal(&album_key(), &plaintext);
        let signed = sign(core(DerivativeRole::Thumbnail, None, &ciphertext));

        let verified = admit(&[wire(&signed)], true);
        assert!(verified.quarantined.is_empty());
        let asset = thumbnail_asset(&ciphertext, verified.accepted);

        assert_eq!(
            open_thumbnail(&serving(&ciphertext), &asset, &reader_keys()).await,
            FetchResolution::Opened {
                representation: Representation::Thumbnail,
                plaintext,
            }
        );
    }
}

// ─── Streamed fetch into a sink ──────────────────────────────────────────────

/// A source serving `data`, recording every `max_len` the client asked for.
struct RecordingSource {
    data: Vec<u8>,
    asked: Mutex<Vec<Option<u64>>>,
}

impl RecordingSource {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl BlobSource for RecordingSource {
    async fn get_range(&self, _hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        self.asked.lock().unwrap().push(max_len);
        let start = start as usize;
        let end = max_len.map_or(self.data.len(), |m| {
            (start + m as usize).min(self.data.len())
        });
        RangeOutcome::Complete {
            bytes: self.data[start..end].to_vec(),
        }
    }
}

/// An original streams through `fetch_into` and a `StreamDecryptor` back to its plaintext,
/// every request bounded by the class's window — the restore path, in bounded memory.
#[tokio::test]
async fn fetch_into_restores_an_original_in_bounded_windows() {
    use capsule_core::crypto::encryption::{
        PLAINTEXT_CHUNK, StreamDecryptor, encrypt_asset_vec_full,
    };

    let key = [0x24; 32];
    let plaintext = bytes(PLAINTEXT_CHUNK * 6 + 99);
    let (meta, ciphertext) = encrypt_asset_vec_full(&key, NO_EPOCH, &plaintext);
    let source = RecordingSource::new(ciphertext.clone());

    let mut restore = StreamDecryptor::new(&key, &meta.id(), Vec::new());
    RangedFetcher::new(ConnectionClass::Adverse)
        .fetch_into(
            &source,
            &sha(&ciphertext),
            ciphertext.len() as u64,
            &mut restore,
        )
        .await
        .expect("the original fetches");
    assert_eq!(restore.finish().unwrap(), plaintext);

    let asked = source.asked.lock().unwrap().clone();
    assert!(asked.len() > 1, "more than one window: {asked:?}");
    assert!(
        asked
            .iter()
            .all(|m| m.is_some_and(|m| m <= crate::net::ADVERSE_RANGE_WINDOW)),
        "every request is bounded by the adverse window: {asked:?}"
    );
}

/// An unmetered link asks for no smaller window of its own, and every request is still bounded,
/// into a sink or a buffer: by [`SINK_WINDOW`], or by what is left of the blob.
#[tokio::test]
async fn fetch_into_bounds_an_unmetered_request() {
    let data = bytes(10_000);
    let source = RecordingSource::new(data.clone());
    let mut sink = Vec::new();
    fetch_blob_into(&source, &sha(&data), data.len() as u64, &mut sink)
        .await
        .unwrap();
    assert_eq!(sink, data);
    assert_eq!(*source.asked.lock().unwrap(), vec![Some(10_000)]);

    let buffered = RecordingSource::new(data.clone());
    fetch_blob(&buffered, &sha(&data), data.len() as u64)
        .await
        .unwrap();
    assert_eq!(*buffered.asked.lock().unwrap(), vec![Some(10_000)]);
}

#[tokio::test]
async fn fetch_into_checks_the_content_address() {
    let source = CorruptingSource { len: 512 };
    let mut sink = Vec::new();
    let err = fetch_blob_into(&source, &sha(&bytes(512)), 512, &mut sink)
        .await
        .expect_err("integrity failure");
    assert!(matches!(err, FetchError::IntegrityFailed { .. }), "{err:?}");
}

/// A sink that refuses bytes — here a decryptor meeting a chunk that does not authenticate —
/// stops the fetch with [`FetchError::Sink`].
#[tokio::test]
async fn fetch_into_surfaces_a_refusing_sink() {
    use capsule_core::crypto::encryption::{
        PLAINTEXT_CHUNK, StreamDecryptor, encrypt_asset_vec_full,
    };

    let key = [0x24; 32];
    let (meta, mut ciphertext) =
        encrypt_asset_vec_full(&key, NO_EPOCH, &bytes(PLAINTEXT_CHUNK * 3));
    ciphertext[7] ^= 1;
    // Addressed as the tampered bytes, so only the AEAD can catch it.
    let source = RecordingSource::new(ciphertext.clone());
    let mut restore = StreamDecryptor::new(&key, &meta.id(), Vec::new());
    let err = RangedFetcher::new(ConnectionClass::Adverse)
        .fetch_into(
            &source,
            &sha(&ciphertext),
            ciphertext.len() as u64,
            &mut restore,
        )
        .await
        .expect_err("the decryptor refuses the chunk");
    let FetchError::Sink(io) = err else {
        panic!("expected a sink error, got {err:?}");
    };
    assert_eq!(io.kind(), std::io::ErrorKind::InvalidData);
}

// ─── Unsized fetch (a blob the feed names without a size) ────────────────────

/// A server that honours each bounded window and answers a range past the end with `end`:
/// `416` as the real blob route does, or an empty `200` (`None`). Records every request.
struct Windowed {
    data: Vec<u8>,
    end: Option<u16>,
    requests: Mutex<Vec<(u64, Option<u64>)>>,
}

impl Windowed {
    fn new(data: Vec<u8>, end: Option<u16>) -> Self {
        Self {
            data,
            end,
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl BlobSource for Windowed {
    async fn get_range(&self, _hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        self.requests.lock().unwrap().push((start, max_len));
        let len = self.data.len() as u64;
        if start >= len {
            return match self.end {
                Some(status) => RangeOutcome::Status { status, code: None },
                None => RangeOutcome::Complete { bytes: Vec::new() },
            };
        }
        let end = max_len.map_or(len, |w| (start + w).min(len));
        RangeOutcome::Complete {
            bytes: self.data[start as usize..end as usize].to_vec(),
        }
    }
}

/// A server that answers every window full, forever.
struct Endless;

impl BlobSource for Endless {
    async fn get_range(&self, _hash: &str, _start: u64, max_len: Option<u64>) -> RangeOutcome {
        RangeOutcome::Complete {
            bytes: vec![7; max_len.unwrap_or(UNSIZED_WINDOW) as usize],
        }
    }
}

/// A server that never sends a byte.
struct Silent;

impl BlobSource for Silent {
    async fn get_range(&self, _hash: &str, _start: u64, _max_len: Option<u64>) -> RangeOutcome {
        RangeOutcome::Complete { bytes: Vec::new() }
    }
}

const NO_LIMIT: u64 = u64::MAX;

/// Bounded windows to the end, whichever way the server marks it: a blob that fills its
/// windows exactly ends at the `416` or the empty window after them; a shorter one ends at its
/// short window, one request in all.
#[tokio::test]
async fn an_unsized_blob_is_read_in_bounded_windows_to_its_end() {
    let fetcher = RangedFetcher::new(ConnectionClass::Unmetered);
    let exact = bytes(2 * UNSIZED_WINDOW as usize);
    for end in [Some(416), None] {
        let source = Windowed::new(exact.clone(), end);
        let fetched = fetcher
            .fetch_unsized(&source, &sha(&exact), NO_LIMIT)
            .await
            .expect("fetched");
        assert_eq!(fetched, exact, "end marked by {end:?}");
        assert_eq!(
            *source.requests.lock().unwrap(),
            [
                (0, Some(UNSIZED_WINDOW)),
                (UNSIZED_WINDOW, Some(UNSIZED_WINDOW)),
                (2 * UNSIZED_WINDOW, Some(UNSIZED_WINDOW)),
            ]
        );
    }

    let short = bytes(1000);
    let source = Windowed::new(short.clone(), Some(416));
    let fetched = fetcher
        .fetch_unsized(&source, &sha(&short), NO_LIMIT)
        .await
        .expect("fetched");
    assert_eq!(fetched, short);
    assert_eq!(
        source.requests.lock().unwrap().len(),
        1,
        "a short window ends it"
    );
}

/// The limit bounds memory: a server that keeps answering full windows is refused once the
/// blob passes it, rather than growing the buffer until the process runs out.
#[tokio::test]
async fn an_unsized_blob_past_its_limit_is_refused() {
    let fetcher = RangedFetcher::new(ConnectionClass::Unmetered);
    let err = fetcher
        .fetch_unsized(&Endless, &sha(b"anything"), 3 * UNSIZED_WINDOW)
        .await
        .expect_err("refused");
    assert!(matches!(err, FetchError::TooLarge { limit } if limit == 3 * UNSIZED_WINDOW));
}

/// The same verification and status classification as a sized fetch.
#[tokio::test]
async fn an_unsized_blob_is_verified_and_classified_like_a_sized_one() {
    let fetcher = RangedFetcher::new(ConnectionClass::Unmetered);
    let source = Windowed::new(bytes(10), Some(416));
    assert!(matches!(
        fetcher
            .fetch_unsized(&source, &sha(b"other"), NO_LIMIT)
            .await,
        Err(FetchError::IntegrityFailed { .. })
    ));
    let gone = AlwaysStatus {
        status: 404,
        code: None,
    };
    assert!(matches!(
        fetcher.fetch_unsized(&gone, "abc", NO_LIMIT).await,
        Err(FetchError::Gone)
    ));
    let pending = AlwaysStatus {
        status: 409,
        code: Some(error_codes::BLOB_PENDING_UPLOAD.to_owned()),
    };
    assert!(matches!(
        fetcher.fetch_unsized(&pending, "abc", NO_LIMIT).await,
        Err(FetchError::PendingUpload)
    ));
}

/// No-progress reads back off through the shared retry engine and give up, never hot-loop.
#[tokio::test]
async fn an_unsized_fetch_that_never_progresses_backs_off_then_gives_up() {
    let slept = Arc::new(Mutex::new(Vec::new()));
    let fetcher = RangedFetcher::from_parts(
        ConnectionClass::Unmetered,
        StallConfig::default(),
        None,
        NoopSleeper(slept.clone()),
        SharedClock(Arc::new(Mutex::new(0))),
    );
    let err = fetcher
        .fetch_unsized(&Silent, "abc", NO_LIMIT)
        .await
        .expect_err("gives up");
    assert!(matches!(err, FetchError::Exhausted(_)), "{err:?}");
    assert!(
        !slept.lock().unwrap().is_empty(),
        "it backed off between attempts"
    );
}

// ─── File-backed resumable download ──────────────────────────────────────────

/// The window the file-backed tests fetch in, so a blob spans several.
const FILE_WINDOW: u64 = 1_000;

/// A source that serves `data` in the windows asked for, answering `503` once `serve` windows
/// have been served (the process "dies" between ranges), and recording every requested start.
struct ServesThenFails {
    data: Vec<u8>,
    serve: Mutex<Option<u32>>,
    starts: Mutex<Vec<u64>>,
}

impl ServesThenFails {
    fn new(data: &[u8], serve: Option<u32>) -> Self {
        Self {
            data: data.to_vec(),
            serve: Mutex::new(serve),
            starts: Mutex::new(Vec::new()),
        }
    }

    fn starts(&self) -> Vec<u64> {
        self.starts.lock().unwrap().clone()
    }
}

impl BlobSource for ServesThenFails {
    async fn get_range(&self, _hash: &str, start: u64, max_len: Option<u64>) -> RangeOutcome {
        self.starts.lock().unwrap().push(start);
        let mut serve = self.serve.lock().unwrap();
        if let Some(left) = serve.as_mut() {
            if *left == 0 {
                return RangeOutcome::Status {
                    status: 503,
                    code: None,
                };
            }
            *left -= 1;
        }
        let start = start as usize;
        let end = max_len.map_or(self.data.len(), |m| {
            (start + m as usize).min(self.data.len())
        });
        RangeOutcome::Complete {
            bytes: self.data[start..end].to_vec(),
        }
    }
}

/// A fresh fetcher with a bounded window: each test's "restart" builds a new one, so nothing
/// carries over between attempts but the files on disk.
fn file_fetcher() -> RangedFetcher<NoopSleeper, SharedClock> {
    RangedFetcher::from_parts(
        ConnectionClass::Unmetered,
        StallConfig::default(),
        Some(FILE_WINDOW),
        NoopSleeper(Arc::new(Mutex::new(Vec::new()))),
        SharedClock(Arc::new(Mutex::new(0))),
    )
}

#[test]
fn the_partial_sits_beside_its_destination() {
    let dest = std::path::Path::new("/library/blobs/abc");
    assert_eq!(
        partial_path(dest),
        std::path::PathBuf::from("/library/blobs/abc.partial")
    );
}

/// A clean download lands under its final name and leaves no partial behind.
#[tokio::test]
async fn a_file_download_lands_by_rename_after_verifying() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let data = bytes(3_500);
    let source = ServesThenFails::new(&data, None);
    file_fetcher()
        .fetch_to_file(&source, &sha(&data), data.len() as u64, &dest)
        .await
        .expect("the blob lands");
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert!(!partial_path(&dest).exists(), "no partial is left behind");
    assert_eq!(source.starts(), vec![0, 1_000, 2_000, 3_000]);
}

/// Killed between ranges, a download is never visible under its final name; the next attempt
/// — a new fetcher, as after a restart — resumes from the partial's length, re-fetching zero
/// bytes it already holds.
#[tokio::test]
async fn a_file_download_resumes_from_the_partial_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let data = bytes(3_500);
    let hash = sha(&data);

    let dying = ServesThenFails::new(&data, Some(2));
    let err = file_fetcher()
        .fetch_to_file(&dying, &hash, data.len() as u64, &dest)
        .await
        .expect_err("the source dies after two windows");
    assert!(matches!(err, FetchError::Transient(_)), "{err:?}");
    assert!(!dest.exists(), "an unfinished download has no final name");
    let partial = std::fs::read(partial_path(&dest)).unwrap();
    assert_eq!(
        partial,
        data[..2_000],
        "the partial holds the windows that landed"
    );

    let restarted = ServesThenFails::new(&data, None);
    file_fetcher()
        .fetch_to_file(&restarted, &hash, data.len() as u64, &dest)
        .await
        .expect("the resumed download lands");
    assert_eq!(restarted.starts(), vec![2_000, 3_000]);
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert!(!partial_path(&dest).exists());
}

/// A partial whose bytes are not the blob's is discarded on verify and never renamed into
/// place; the same call starts over from zero and lands the real blob.
#[tokio::test]
async fn a_corrupt_partial_is_discarded_and_never_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let data = bytes(3_500);
    let hash = sha(&data);
    std::fs::write(partial_path(&dest), vec![0xFF; 1_500]).unwrap();

    // Two windows complete the partial; its bytes do not verify, and the source then dies.
    let source = ServesThenFails::new(&data, Some(2));
    let err = file_fetcher()
        .fetch_to_file(&source, &hash, data.len() as u64, &dest)
        .await
        .expect_err("the source dies on the second attempt");
    assert!(matches!(err, FetchError::Transient(_)), "{err:?}");
    assert_eq!(source.starts(), vec![1_500, 2_500, 0], "resumed, then over");
    assert!(
        !dest.exists(),
        "an unverified file is never renamed into place"
    );
    assert!(!partial_path(&dest).exists(), "the corrupt partial is gone");

    std::fs::write(partial_path(&dest), vec![0xFF; 1_500]).unwrap();
    let source = ServesThenFails::new(&data, None);
    file_fetcher()
        .fetch_to_file(&source, &hash, data.len() as u64, &dest)
        .await
        .expect("the second attempt lands");
    assert_eq!(std::fs::read(&dest).unwrap(), data);
}

/// A flush that refuses the first `refusals` times it is asked, with `kind`.
fn refusing_flush(
    refusals: usize,
    kind: std::io::ErrorKind,
) -> impl FnMut(&std::fs::File) -> std::io::Result<()> + Send {
    let mut left = refusals;
    move |file| {
        if left > 0 {
            left -= 1;
            return Err(kind.into());
        }
        file.sync_data()
    }
}

/// After a failed flush nothing says which bytes of the partial were saved, so the download
/// starts over from the first byte instead of resuming, and lands.
#[tokio::test]
async fn a_failed_flush_starts_the_download_over() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let data = bytes(2_500);
    let source = ServesThenFails::new(&data, None);
    file_fetcher()
        .fetch_to_file_flushing(
            &source,
            &sha(&data),
            data.len() as u64,
            &dest,
            refusing_flush(1, std::io::ErrorKind::Other),
        )
        .await
        .expect("the second attempt lands");
    assert_eq!(source.starts(), vec![0, 0, 1_000, 2_000]);
    assert_eq!(std::fs::read(&dest).unwrap(), data);
}

/// A second failed flush is this device's storage failing, and says so; nothing is left behind
/// for a later attempt to trust.
#[tokio::test]
async fn a_second_failed_flush_is_a_local_storage_fault() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let data = bytes(2_500);
    let source = ServesThenFails::new(&data, None);
    let err = file_fetcher()
        .fetch_to_file_flushing(
            &source,
            &sha(&data),
            data.len() as u64,
            &dest,
            refusing_flush(2, std::io::ErrorKind::Other),
        )
        .await
        .expect_err("the disk refuses twice");
    assert!(matches!(err, FetchError::LocalStorage(_)), "{err:?}");
    assert_eq!(
        source.starts(),
        vec![0, 0],
        "it is not retried a third time"
    );
    assert!(!dest.exists());
    assert!(!partial_path(&dest).exists());
}

/// A full disk keeps the windows that were flushed: the download resumes from them once there
/// is space.
#[tokio::test]
async fn a_full_disk_keeps_the_flushed_part_of_the_partial() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let data = bytes(3_500);
    let source = ServesThenFails::new(&data, None);
    let mut flushes = 0;
    let err = file_fetcher()
        .fetch_to_file_flushing(
            &source,
            &sha(&data),
            data.len() as u64,
            &dest,
            move |file: &std::fs::File| {
                flushes += 1;
                if flushes > 2 {
                    return Err(std::io::ErrorKind::StorageFull.into());
                }
                file.sync_data()
            },
        )
        .await
        .expect_err("the disk is full");
    assert!(matches!(err, FetchError::Sink(_)), "{err:?}");
    assert_eq!(
        std::fs::read(partial_path(&dest)).unwrap(),
        data[..2_000],
        "the unflushed third window is cut off"
    );

    let resumed = ServesThenFails::new(&data, None);
    file_fetcher()
        .fetch_to_file(&resumed, &sha(&data), data.len() as u64, &dest)
        .await
        .expect("it lands once there is space");
    assert_eq!(resumed.starts(), vec![2_000, 3_000]);
    assert_eq!(std::fs::read(&dest).unwrap(), data);
}

/// A partial longer than the blob cannot be a prefix of it: it is truncated and the fetch
/// starts over.
#[tokio::test]
async fn an_oversized_partial_starts_over() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let data = bytes(2_500);
    std::fs::write(partial_path(&dest), bytes(4_000)).unwrap();

    let source = ServesThenFails::new(&data, None);
    fetch_blob_to_file(&source, &sha(&data), data.len() as u64, &dest)
        .await
        .expect("the blob lands");
    assert_eq!(source.starts().first(), Some(&0));
    assert_eq!(std::fs::read(&dest).unwrap(), data);
}

/// A partial already holding the whole blob (killed after the last window, before the rename)
/// is verified and renamed without a request.
#[tokio::test]
async fn a_complete_partial_lands_without_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let data = bytes(2_500);
    std::fs::write(partial_path(&dest), &data).unwrap();

    let source = ServesThenFails::new(&data, Some(0));
    file_fetcher()
        .fetch_to_file(&source, &sha(&data), data.len() as u64, &dest)
        .await
        .expect("the held blob lands");
    assert!(source.starts().is_empty(), "nothing was re-fetched");
    assert_eq!(std::fs::read(&dest).unwrap(), data);
    assert!(!partial_path(&dest).exists());
}

/// A download replaces whatever stood under the final name only once it verifies; a failed
/// one leaves the old file in place.
#[tokio::test]
async fn a_failed_download_leaves_the_existing_destination_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    std::fs::write(&dest, b"previous").unwrap();
    let data = bytes(2_500);

    let source = CorruptingSource { len: 2_500 };
    let err = file_fetcher()
        .fetch_to_file(&source, &sha(&data), data.len() as u64, &dest)
        .await
        .expect_err("the bytes do not verify");
    assert!(matches!(err, FetchError::IntegrityFailed { .. }), "{err:?}");
    assert_eq!(std::fs::read(&dest).unwrap(), b"previous");
    assert!(!partial_path(&dest).exists());
}

/// V1: no whole-blob fetch asks for an open-ended range either, on any link: a blob over the
/// window comes in several requests of at most [`SINK_WINDOW`].
#[tokio::test]
async fn a_whole_fetch_asks_for_bounded_windows_only() {
    let source = RecordingSource::new(bytes(SINK_WINDOW as usize + 10));
    let hash = sha(&source.data);
    let len = source.data.len() as u64;
    let got = fetch_blob(&source, &hash, len).await.unwrap();
    assert_eq!(got.len() as u64, len);
    let asset = AssetBlobs {
        original: Some(RepBlob { hash, size: len }),
        ..AssetBlobs::default()
    };
    let opened = open_representation(
        &source,
        &asset,
        Representation::Original,
        &BTreeSet::new(),
        &no_keys(),
        async || {},
    )
    .await;
    assert!(matches!(opened, FetchResolution::Fetched { .. }));
    assert_eq!(
        *source.asked.lock().unwrap(),
        [Some(SINK_WINDOW), Some(10), Some(SINK_WINDOW), Some(10)]
    );
}

/// V3: a derivative is decrypted as it arrives, and damage on the way is still told apart from a
/// blob that will never open: the first fails its address, whatever it does to the tags.
#[tokio::test]
async fn a_damaged_derivative_is_an_integrity_failure_not_a_corrupt_blob() {
    let plaintext = bytes(200_000);
    let ciphertext = seal(&album_key(), &plaintext);
    let asset = thumbnail_asset(
        &ciphertext,
        vec![manifest(
            DerivativeRole::Thumbnail,
            "image/jxl",
            &ciphertext,
        )],
    );
    let Ok(Some(opening)) = plan_opening(&asset, Representation::Thumbnail, &reader_keys()) else {
        panic!("the thumbnail opens");
    };
    let fetch = async |data: &[u8]| {
        let source = ChunkedSource {
            window: 1000,
            ..serving(data)
        };
        fetch_representation(&source, &asset, Representation::Thumbnail, Some(&opening)).await
    };
    assert_eq!(fetch(&ciphertext).await.unwrap(), plaintext);
    let mut damaged = ciphertext.clone();
    damaged[70_000] ^= 1;
    assert!(matches!(
        fetch(&damaged).await,
        Err(FetchError::IntegrityFailed { .. })
    ));
}

/// Serves the blob whole, with one byte damaged in its first `damaged` answers.
struct DamagedAtFirst {
    data: Vec<u8>,
    damaged: usize,
    requests: Mutex<usize>,
}

impl DamagedAtFirst {
    fn new(data: &[u8], damaged: usize) -> Self {
        Self {
            data: data.to_vec(),
            damaged,
            requests: Mutex::new(0),
        }
    }

    fn requests(&self) -> usize {
        *self.requests.lock().unwrap()
    }
}

impl BlobSource for DamagedAtFirst {
    async fn get_range(&self, _hash: &str, start: u64, _max_len: Option<u64>) -> RangeOutcome {
        let mut requests = self.requests.lock().unwrap();
        *requests += 1;
        let mut bytes = self.data[start as usize..].to_vec();
        if *requests <= self.damaged {
            bytes[0] ^= 1;
        }
        RangeOutcome::Complete { bytes }
    }
}

/// V8: bytes that are not the blob's are dropped and fetched once more from the same server, by
/// every fetch that holds its own buffer or file. A second mismatch stands.
#[tokio::test]
async fn a_mismatch_is_fetched_once_more_and_a_second_one_stands() {
    let plaintext = bytes(30_000);
    let data = seal(&album_key(), &plaintext);
    let (hash, len) = (sha(&data), data.len() as u64);
    let asset = thumbnail_asset(
        &data,
        vec![manifest(DerivativeRole::Thumbnail, "image/jxl", &data)],
    );
    let Ok(Some(opening)) = plan_opening(&asset, Representation::Thumbnail, &reader_keys()) else {
        panic!("the thumbnail opens");
    };
    let dir = tempfile::tempdir().unwrap();
    let fetcher = RangedFetcher::new(ConnectionClass::Unmetered);

    for (damaged, lands) in [(1, true), (2, false)] {
        let check = |what: &str, source: &DamagedAtFirst, got: Result<Vec<u8>, FetchError>| {
            match got {
                Ok(got) => assert!(lands && (got == data || got == plaintext), "{what}"),
                Err(FetchError::IntegrityFailed { .. }) => assert!(!lands, "{what}"),
                Err(error) => panic!("{what}: {error:?}"),
            }
            assert_eq!(source.requests(), 2, "{what}");
        };

        let source = DamagedAtFirst::new(&data, damaged);
        check("sized", &source, fetcher.fetch(&source, &hash, len).await);

        let source = DamagedAtFirst::new(&data, damaged);
        let got = fetcher.fetch_unsized(&source, &hash, NO_LIMIT).await;
        check("unsized", &source, got);

        let source = DamagedAtFirst::new(&data, damaged);
        let got =
            fetch_representation(&source, &asset, Representation::Thumbnail, Some(&opening)).await;
        check("derivative", &source, got);

        let source = DamagedAtFirst::new(&data, damaged);
        let dest = dir.path().join(format!("blob-{damaged}"));
        let got = fetcher.fetch_to_file(&source, &hash, len, &dest).await;
        assert!(!partial_path(&dest).exists());
        assert_eq!(dest.exists(), lands);
        check("file", &source, got.map(|_| std::fs::read(&dest).unwrap()));
    }
}

/// The hashes of a file's chunks come from beside the file, resume like any other bytes, and are
/// believed only when they make the root the manifest signs. With them, a chunk another holder of
/// the key sealed is refused before it is opened.
#[tokio::test]
async fn chunk_hashes_are_believed_only_under_the_signed_root() {
    use capsule_core::crypto::encryption::{
        ChunkHasher, PLAINTEXT_CHUNK, StreamDecryptor, encrypt_asset_vec_full,
    };

    let key = [0x24; 32];
    let plaintext = bytes(PLAINTEXT_CHUNK * 2 + 5);
    let size = plaintext.len() as u64;
    let (meta, file) = encrypt_asset_vec_full(&key, 1, &plaintext);
    let mut hasher = ChunkHasher::default();
    hasher.update(&file);
    let wire: Vec<u8> = hasher.finish().iter().flat_map(|leaf| leaf.0).collect();
    let fetch = async |served: Vec<u8>| {
        RangedFetcher::new(ConnectionClass::Adverse)
            .fetch_chunk_hashes(
                &ChunkedSource {
                    window: 40,
                    ..serving(&served)
                },
                &sha(&file),
                size,
                &meta.chunk_root,
            )
            .await
    };

    let hashes = fetch(wire.clone()).await.unwrap();
    assert_eq!(hashes.count(), 3);
    let mut opened = StreamDecryptor::new(&key, &meta.id(), Vec::new()).with_chunk_hashes(hashes);
    opened.update(&file).unwrap();
    assert_eq!(opened.finish().unwrap(), plaintext);

    let mut forged = wire;
    forged[33] ^= 1;
    assert!(matches!(
        fetch(forged).await,
        Err(FetchError::ChunkHashesRefused { .. })
    ));

    // A list is held whole, so one over the bound is refused before anything is asked for.
    let refused = RangedFetcher::new(ConnectionClass::Adverse)
        .fetch_chunk_hashes(&serving(&[]), &sha(&file), 1 << 40, &meta.chunk_root)
        .await;
    assert!(matches!(refused, Err(FetchError::TooLarge { .. })));
}

#[test]
fn a_failure_says_whose_it_is() {
    use capsule_core::doctor::Class;

    let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
    let locked = FetchError::Unreadable {
        hash: "ab".to_owned(),
        state: Unreadable::KeyNotHeld,
    };
    for (error, code, class) in [
        (FetchError::Gone, Code::BlobGone, Class::Unrecoverable),
        (
            FetchError::Transient("reset".to_owned()),
            Code::TransferStalled,
            Class::SelfHeals,
        ),
        (
            FetchError::ServerFailed {
                status: 500,
                code: None,
            },
            Code::ServerFailed,
            Class::AdminAction,
        ),
        (FetchError::Sink(full), Code::DiskFull, Class::UserAction),
        (locked, Code::KeyPending, Class::SelfHeals),
    ] {
        assert_eq!((error.finding(), error.finding().class()), (code, class));
    }
}
