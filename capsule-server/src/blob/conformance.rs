//! The one suite every blob-store adapter must pass.
//!
//! # Why this lives in `src/`
//!
//! For the same reason [`crate::store::conformance`] does: it is part of the contract, not a
//! test of one implementation. Everything here is generic over [`Harness`], so it costs nothing
//! in a binary that never instantiates it, and an adapter written in another crate — a future
//! object-storage backend, a network filesystem worth its own smoke tier — runs the whole thing
//! with one [`run_all`] call. "The in-memory double behaves like the filesystem store" is an
//! assertion here rather than an assumption anywhere.
//!
//! # What is asserted, and what cannot be
//!
//! Two properties are **type-level** and have no runtime case, by design — a test for them would
//! be a test that the code compiles:
//!
//! - **A malformed content address cannot reach a store.** [`ContentAddress`] has one
//!   constructor and no public field, so there is no value to pass. What that constructor
//!   rejects is asserted where it lives, in [`super::address`].
//! - **No operation takes an arbitrary serializable payload.** There is no `T: Serialize` in
//!   [`super`]; a violation is a compile error in the port.
//!
//! The invariant that *is* asserted here from every direction is the one the layout decision
//! rests on: **enumeration is complete, ordered by content address, and resumable** — see
//! [`enumeration_yields_every_blob_in_content_address_order`],
//! [`enumeration_resumes_from_its_cursor_without_gaps_or_repeats`] and
//! [`a_partially_populated_shard_tree_enumerates_completely`]. Those three are why the shard is
//! affordable, and they are the cases a new adapter is most likely to fail.
//!
//! # Faults
//!
//! Every durable step of an adapter - an `fsync`, a rename - can be made to fail once, through
//! [`Harness::faults`]. The fault cases walk the steps of an operation one at a time and stop at
//! the first run no fault reached, so an adapter that gains a step gains its case. What they
//! assert is what holds whichever step failed: an operation that could not make bytes durable
//! never reports success, and the bytes are still whole somewhere the store can name.
//!
//! # Reusing a harness
//!
//! Every case scopes its addresses and upload identifiers to itself, so cases may share one
//! harness and [`run_all`] does.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use jiff::Timestamp;

use super::address::ContentAddress;
use super::{
    BlobError, BlobFuture, BlobStat, BlobStore, CORRUPT, Placement, QuarantineReason,
    QuarantinedBlob, Recheck,
};
use crate::store::UploadId;

/// Fails one chosen durable step - an `fsync` or a rename - as a disk that answers `EIO` does.
///
/// An adapter calls [`Self::step`] where it is about to make something durable; unarmed, that
/// answers `Ok` and changes nothing.
#[derive(Debug, Default)]
pub struct DurabilityFaults {
    /// How many steps may still pass before one fails, while armed.
    countdown: Mutex<Option<usize>>,
}

impl DurabilityFaults {
    /// Fail the step after the next `passing` ones, once.
    pub fn arm(&self, passing: usize) {
        *self
            .countdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(passing);
    }

    /// Stop injecting, and say whether the fault was met.
    pub fn disarm(&self) -> bool {
        self.countdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .is_none()
    }

    /// One durable step.
    ///
    /// # Errors
    ///
    /// An I/O error where this is the step [`Self::arm`] chose.
    pub fn step(&self) -> std::io::Result<()> {
        let mut countdown = self
            .countdown
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match *countdown {
            None => Ok(()),
            Some(0) => {
                *countdown = None;
                Err(std::io::Error::other("injected: input/output error"))
            }
            Some(left) => {
                *countdown = Some(left - 1);
                Ok(())
            }
        }
    }
}

/// The store under test, plus the two things a suite cannot do through the port: plant something
/// that is not a blob, and make the disk under it fail.
///
/// `plant_debris` is the seam that keeps the suite backend-agnostic, exactly as `advance` is for
/// the state-store suite. A filesystem harness writes a file into the shard tree; the in-memory
/// double records the name. Either way [`enumeration_reports_what_is_not_a_blob_as_debris`] is
/// the same case, and neither adapter gets to decide that debris is invisible.
pub trait Harness: Send + Sync {
    /// The blob store under test.
    fn store(&self) -> &dyn BlobStore;

    /// Plant an entry that is not a blob, named relative to the finalized store's root.
    fn plant_debris(&self, relative: &str) -> BlobFuture<'_, ()>;

    /// The faults the store under test consults at each durable step.
    fn faults(&self) -> &DurabilityFaults;

    /// Put the store in the state a restarted process opens it in.
    ///
    /// An adapter may refuse every write once a flush has failed, until its process restarts, so
    /// the fault cases restart it before they try again.
    fn restart(&self) {}
}

/// Unwrap a store result, failing with the operation that was expected to work.
fn ok<T>(result: Result<T, BlobError>, operation: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("a conforming adapter must succeed at {operation}: {error}"),
    }
}

/// Unwrap an expected-present value.
fn present<T>(value: Option<T>, what: &str) -> T {
    match value {
        Some(value) => value,
        None => panic!("{what} must be present"),
    }
}

/// A deterministic 64-hex address for `case`, distinct per `tag`.
///
/// Derived rather than written out so a case can ask for a hundred blobs across a hundred shards
/// without a hundred literals, and derived *deterministically* so a failure is reproducible.
fn hex(case: &str, tag: u16) -> String {
    let mut state: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in case.bytes().chain(tag.to_be_bytes()) {
        state ^= u64::from(byte);
        state = state.wrapping_mul(0x0000_0100_0000_01b3);
    }

    let mut words = [0_u64; 4];
    for word in &mut words {
        *word = state;
        state = state.wrapping_mul(0x0000_0100_0000_01b3).rotate_left(17) ^ 0x9e37_79b9_7f4a_7c15;
    }
    format!(
        "{:016x}{:016x}{:016x}{:016x}",
        words[0], words[1], words[2], words[3]
    )
}

/// The address `case`/`tag` names.
fn address(case: &str, tag: u16) -> ContentAddress {
    parse(&hex(case, tag))
}

/// The address `case`/`tag` names, forced under the shard `prefix` names.
///
/// The shard is a prefix of the address, so choosing the prefix chooses the directories — which
/// is how a case builds a deliberately lopsided tree.
fn shard_address(prefix: &str, case: &str, tag: u16) -> ContentAddress {
    let mut hex = hex(case, tag);
    hex.replace_range(..prefix.len(), prefix);
    parse(&hex)
}

/// Parse a hex string the suite itself produced.
fn parse(hex: &str) -> ContentAddress {
    match ContentAddress::parse(hex) {
        Ok(address) => address,
        Err(error) => panic!("the suite's own fixture must be an address: {error}"),
    }
}

/// The upload identifier `case`/`tag` names.
fn upload(case: &str, tag: &str) -> UploadId {
    UploadId::new(format!("{case}-{tag}"))
}

/// A rejection record, for the quarantine cases.
fn reason(detail: &str) -> QuarantineReason {
    QuarantineReason {
        code: "error.upload.envelope_malformed".to_owned(),
        detail: detail.to_owned(),
        at: Timestamp::UNIX_EPOCH,
    }
}

/// Walk the whole store `limit` entries at a time, collecting entries and debris.
///
/// The loop is bounded: an adapter whose cursor does not advance fails here rather than hanging
/// a test run.
async fn walk(harness: &dyn Harness, limit: usize) -> (Vec<BlobStat>, BTreeSet<String>) {
    let store = harness.store();
    let mut entries = Vec::new();
    let mut debris = BTreeSet::new();
    let mut cursor: Option<ContentAddress> = None;

    for _ in 0..1_000 {
        let page = ok(store.enumerate(cursor.as_ref(), limit).await, "enumerate");
        assert!(
            page.entries.len() <= limit,
            "a page must respect the limit it was asked for"
        );
        entries.extend(page.entries);
        debris.extend(page.debris);
        match page.next {
            Some(next) => cursor = Some(next),
            None => return (entries, debris),
        }
    }

    panic!("enumeration did not terminate: the cursor is not advancing");
}

/// Store `bytes` at `address` through the streaming path, as a real upload does.
async fn stage_and_commit(
    harness: &dyn Harness,
    upload: &UploadId,
    address: &ContentAddress,
    bytes: &[u8],
) -> Placement {
    let store = harness.store();
    ok(store.begin(upload).await, "begin");
    ok(store.write_staged(upload, 0, bytes).await, "write_staged");
    ok(store.commit(upload, address).await, "commit")
}

// ===========================================================================================
// Staging
// ===========================================================================================

/// A staged file takes writes at their offsets, and its length is readable at every step.
pub async fn staging_writes_positionally_and_tracks_its_length(h: &dyn Harness) {
    let store = h.store();
    let upload = upload("staging-writes", "a");

    assert_eq!(
        ok(store.staged_len(&upload).await, "staged_len"),
        None,
        "nothing is staged before the stage is opened"
    );

    ok(store.begin(&upload).await, "begin");
    assert_eq!(
        ok(store.staged_len(&upload).await, "staged_len"),
        Some(0),
        "an opened stage is empty, not absent"
    );

    assert_eq!(
        ok(
            store.write_staged(&upload, 0, b"hello ").await,
            "write_staged"
        ),
        6
    );
    assert_eq!(
        ok(
            store.write_staged(&upload, 6, b"world").await,
            "write_staged"
        ),
        11
    );
    assert_eq!(
        ok(store.staged_len(&upload).await, "staged_len"),
        Some(11),
        "the stage is as long as the furthest byte written"
    );

    ok(store.begin(&upload).await, "begin");
    assert_eq!(
        ok(store.staged_len(&upload).await, "staged_len"),
        Some(0),
        "re-opening a stage starts it over rather than keeping the last attempt"
    );
}

/// Ranges written in any order land at their offsets, and a range past the end leaves a hole
/// a later write fills.
pub async fn ranges_written_out_of_order_read_back_in_place(h: &dyn Harness) {
    let store = h.store();
    let upload = upload("out-of-order", "a");
    ok(store.begin(&upload).await, "begin");

    assert_eq!(
        ok(store.write_staged(&upload, 8, b"89").await, "write_staged"),
        10,
        "a write past the end grows the stage to its own end"
    );
    ok(
        store.write_staged(&upload, 4, b"4567").await,
        "write_staged",
    );
    assert_eq!(
        ok(
            store.write_staged(&upload, 0, b"0123").await,
            "write_staged"
        ),
        10,
        "a write inside the stage does not grow it"
    );
    assert_eq!(
        ok(store.read_staged_at(&upload, 0, 64).await, "read_staged_at"),
        Some(b"0123456789".to_vec()),
        "every range reads back where it was written"
    );
}

/// A range written again replaces what an earlier write of it left — the retry after a failed
/// write, or a write the session never recorded.
pub async fn a_rewritten_range_overwrites_what_a_failed_write_left(h: &dyn Harness) {
    let store = h.store();
    let upload = upload("rewrite-range", "a");
    ok(store.begin(&upload).await, "begin");
    ok(
        store.write_staged(&upload, 0, b"0123xxxxxx").await,
        "write_staged",
    );

    assert_eq!(
        ok(
            store.write_staged(&upload, 4, b"456789").await,
            "write_staged"
        ),
        10
    );
    assert_eq!(
        ok(store.read_staged_at(&upload, 0, 64).await, "read_staged_at"),
        Some(b"0123456789".to_vec()),
        "the rewrite replaces the earlier bytes of its range and nothing else"
    );
}

/// Writing to an upload nothing opened is absence, named as such, and opens nothing.
pub async fn writing_to_an_upload_that_was_never_begun_is_not_staged(h: &dyn Harness) {
    let store = h.store();
    let upload = upload("never-begun", "a");

    match store.write_staged(&upload, 0, b"bytes").await {
        Err(BlobError::NotStaged { upload: named }) => assert_eq!(named, upload),
        Err(other) => panic!("an unopened stage is NotStaged, not {other}"),
        Ok(_) => panic!("there is nothing to write to"),
    }
    assert_eq!(
        ok(store.staged_len(&upload).await, "staged_len"),
        None,
        "a refused write never creates the stage"
    );

    ok(store.begin(&upload).await, "begin");
    ok(store.abandon(&upload).await, "abandon");
    assert!(
        matches!(
            store.write_staged(&upload, 0, b"late").await,
            Err(BlobError::NotStaged { .. })
        ),
        "a write that arrives after its stage was abandoned does not resurrect it"
    );
    assert_eq!(ok(store.staged_len(&upload).await, "staged_len"), None);
}

/// Abandoning clears the stage and reports whether there was anything to clear.
pub async fn abandoning_removes_the_staged_bytes_and_says_whether_there_were_any(h: &dyn Harness) {
    let store = h.store();
    let upload = upload("abandoning", "a");

    assert!(
        !ok(store.abandon(&upload).await, "abandon"),
        "abandoning nothing removes nothing"
    );

    ok(store.begin(&upload).await, "begin");
    ok(
        store.write_staged(&upload, 0, b"partial upload").await,
        "write_staged",
    );
    assert!(ok(store.abandon(&upload).await, "abandon"));

    assert_eq!(ok(store.staged_len(&upload).await, "staged_len"), None);
    assert!(
        !ok(store.abandon(&upload).await, "abandon"),
        "abandoning is idempotent, which is what a startup scrub needs"
    );
}

/// The staged listing is ordered, holds every open upload, and drops one the moment it commits.
pub async fn the_staged_listing_is_ordered_and_holds_only_open_uploads(h: &dyn Harness) {
    let store = h.store();
    let case = "staged-listing";
    let later = upload(case, "b-later");
    let earlier = upload(case, "a-earlier");
    let committed = upload(case, "c-committed");

    ok(store.begin(&later).await, "begin");
    ok(store.begin(&earlier).await, "begin");

    let listed = ok(store.staged().await, "staged");
    let ours: Vec<&UploadId> = listed
        .iter()
        .filter(|id| id.as_str().starts_with(case))
        .collect();
    assert_eq!(
        ours,
        vec![&earlier, &later],
        "the listing is ordered by identifier, so a scrub's progress is resumable"
    );

    let address = address(case, 1);
    stage_and_commit(h, &committed, &address, b"finalized").await;

    let listed = ok(store.staged().await, "staged");
    assert!(
        !listed.contains(&committed),
        "a committed upload's bytes are in the store, not on the stage"
    );

    ok(store.abandon(&earlier).await, "abandon");
    ok(store.abandon(&later).await, "abandon");
}

/// An identifier no adapter can name a staged file with is refused by every staging operation.
pub async fn an_upload_id_that_cannot_name_a_file_is_refused_by_every_operation(h: &dyn Harness) {
    let store = h.store();
    let address = address("malformed-upload", 1);

    for hostile in ["", "..", "../../etc/passwd", "a/b", "with space", "dot.bin"] {
        let upload = UploadId::new(hostile);
        for (operation, result) in [
            ("begin", store.begin(&upload).await),
            (
                "write_staged",
                store.write_staged(&upload, 0, b"x").await.map(|_| ()),
            ),
            ("staged_len", store.staged_len(&upload).await.map(|_| ())),
            (
                "read_staged_at",
                store.read_staged_at(&upload, 0, 1).await.map(|_| ()),
            ),
            ("abandon", store.abandon(&upload).await.map(|_| ())),
            ("commit", store.commit(&upload, &address).await.map(|_| ())),
        ] {
            match result {
                Err(BlobError::MalformedUpload { .. }) => {}
                Err(other) => panic!(
                    "`{hostile}` must be refused as malformed by {operation}, not as {other}"
                ),
                Ok(()) => panic!("`{hostile}` must not reach {operation}"),
            }
        }
    }
}

// ===========================================================================================
// Commit
// ===========================================================================================

/// Committing places the staged bytes at their address, byte for byte, and clears the stage.
pub async fn committing_places_the_staged_bytes_at_their_content_address(h: &dyn Harness) {
    let store = h.store();
    let case = "commit-places";
    let upload = upload(case, "a");
    let address = address(case, 1);
    let bytes = b"ciphertext the server cannot read".to_vec();

    ok(store.begin(&upload).await, "begin");
    ok(
        store.write_staged(&upload, 0, &bytes[..10]).await,
        "write_staged",
    );
    ok(
        store.write_staged(&upload, 10, &bytes[10..]).await,
        "write_staged",
    );

    assert_eq!(
        ok(store.commit(&upload, &address).await, "commit"),
        Placement::Stored
    );

    let stat = present(ok(store.stat(&address).await, "stat"), "a committed blob");
    assert_eq!(stat.address, address);
    assert_eq!(stat.size, bytes.len() as u64);
    assert_eq!(
        present(
            ok(store.read_at(&address, 0, bytes.len()).await, "read_at"),
            "a committed blob's bytes"
        ),
        bytes,
        "the bytes read back are the bytes staged"
    );
    assert_eq!(
        ok(store.staged_len(&upload).await, "staged_len"),
        None,
        "the stage is cleared by the commit that consumed it"
    );
}

/// A commit onto an occupied address leaves the bytes just verified, so a file a failed flush
/// left behind is repaired by the next upload of the same blob.
pub async fn committing_onto_an_occupied_address_replaces_the_bytes_there(h: &dyn Harness) {
    let store = h.store();
    let case = "commit-dedup";
    let address = address(case, 1);
    let first = upload(case, "first");
    let second = upload(case, "second");

    assert_eq!(
        stage_and_commit(h, &first, &address, b"damaged").await,
        Placement::Stored
    );
    assert_eq!(
        stage_and_commit(h, &second, &address, b"the verified bytes").await,
        Placement::AlreadyPresent,
        "the address was occupied"
    );

    assert_eq!(
        present(
            ok(store.read_at(&address, 0, 64).await, "read_at"),
            "the first blob"
        ),
        b"the verified bytes".to_vec(),
        "the bytes the caller just hashed are the ones the address serves"
    );
    assert_eq!(
        ok(store.staged_len(&second).await, "staged_len"),
        None,
        "the losing stage is cleared too, or it becomes an orphan the scrub must chase"
    );
}

/// Committing an upload nothing staged is absence, named as such.
pub async fn committing_an_upload_that_was_never_staged_is_not_staged(h: &dyn Harness) {
    let store = h.store();
    let case = "commit-unstaged";
    let upload = upload(case, "a");
    let address = address(case, 1);

    match store.commit(&upload, &address).await {
        Err(BlobError::NotStaged { upload: named }) => assert_eq!(named, upload),
        Err(other) => panic!("an unstaged commit is NotStaged, not {other}"),
        Ok(_) => panic!("there were no bytes to commit"),
    }
    assert_eq!(ok(store.stat(&address).await, "stat"), None);
}

/// Bytes on the stage are not in the store, however far the upload has got.
pub async fn staged_bytes_are_not_a_blob_until_they_are_committed(h: &dyn Harness) {
    let store = h.store();
    let case = "stage-invisible";
    let upload = upload(case, "a");
    let address = address(case, 1);

    ok(store.begin(&upload).await, "begin");
    ok(
        store.write_staged(&upload, 0, b"most of a blob").await,
        "write_staged",
    );

    assert_eq!(
        ok(store.stat(&address).await, "stat"),
        None,
        "an in-flight upload has no content address yet"
    );
    let (entries, _) = walk(h, 128).await;
    assert!(
        !entries.iter().any(|entry| entry.address == address),
        "an in-flight upload must not appear to a scrub, a GC sweep or a rebuild"
    );

    ok(store.abandon(&upload).await, "abandon");
}

// ===========================================================================================
// Put and read
// ===========================================================================================

/// A whole-blob write stores its bytes and, like a commit, replaces what the address held.
pub async fn put_stores_bytes_at_its_address_and_replaces_what_was_there(h: &dyn Harness) {
    let store = h.store();
    let case = "put";
    let envelope = address(case, 1);
    let empty = address(case, 2);

    assert_eq!(
        ok(
            store.put(&envelope, b"a signed manifest envelope").await,
            "put"
        ),
        Placement::Stored
    );
    assert_eq!(
        ok(
            store
                .put(&envelope, b"the verified manifest envelope")
                .await,
            "put"
        ),
        Placement::AlreadyPresent
    );
    assert_eq!(
        present(
            ok(store.read_at(&envelope, 0, 128).await, "read_at"),
            "the blob"
        ),
        b"the verified manifest envelope".to_vec()
    );

    assert_eq!(ok(store.put(&empty, b"").await, "put"), Placement::Stored);
    let stat = present(ok(store.stat(&empty).await, "stat"), "an empty blob");
    assert_eq!(stat.size, 0, "an empty blob is a blob, not an absence");
}

/// An address nothing was ever stored under reads as absent, not as a failure.
pub async fn an_absent_address_stats_and_reads_as_none(h: &dyn Harness) {
    let store = h.store();
    let missing = address("absent", 1);

    assert_eq!(ok(store.stat(&missing).await, "stat"), None);
    assert_eq!(ok(store.read_at(&missing, 0, 16).await, "read_at"), None);
    assert!(
        !ok(store.remove(&missing).await, "remove"),
        "removing what is not there removes nothing"
    );
}

/// A ranged read returns exactly its window, and clamps rather than refusing at the end.
pub async fn a_ranged_read_returns_exactly_its_window_and_clamps_at_the_end(h: &dyn Harness) {
    let store = h.store();
    let case = "ranged-read";
    let address = address(case, 1);
    let bytes: Vec<u8> = (0..=255_u8).collect();
    ok(store.put(&address, &bytes).await, "put");

    let read = |offset: u64, len: usize| store.read_at(&address, offset, len);

    assert_eq!(
        present(ok(read(0, 16).await, "read_at"), "a window"),
        bytes[..16].to_vec()
    );
    assert_eq!(
        present(ok(read(64, 32).await, "read_at"), "a window"),
        bytes[64..96].to_vec(),
        "a window in the middle is the bytes at that offset"
    );
    assert_eq!(
        present(ok(read(250, 32).await, "read_at"), "a clamped window"),
        bytes[250..].to_vec(),
        "a window running past the end stops there"
    );
    assert_eq!(
        present(ok(read(256, 8).await, "read_at"), "an empty window"),
        Vec::<u8>::new(),
        "a window starting at the end is empty, not absent"
    );
    assert_eq!(
        present(ok(read(0, 0).await, "read_at"), "a zero-length window"),
        Vec::<u8>::new()
    );
}

/// A staged upload reads back in windows, so finalization can verify it without the filesystem.
///
/// This is the case upload finalization depends on: [`BlobStore::commit`] requires its caller
/// to have verified that the staged bytes hash to the address they are about to occupy, and a
/// committed blob is immutable and shared by every asset that names it. An adapter that could
/// not hand the staged bytes back would leave that verification impossible through the port.
pub async fn a_staged_upload_reads_back_in_windows(h: &dyn Harness) {
    let store = h.store();
    let case = "staged-read";
    let id = upload(case, "windowed");
    let bytes: Vec<u8> = (0..=255_u8).collect();

    assert_eq!(
        ok(store.read_staged_at(&id, 0, 16).await, "read_staged_at"),
        None,
        "nothing staged is absent, not empty"
    );

    ok(store.begin(&id).await, "begin");
    ok(store.write_staged(&id, 0, &bytes).await, "write_staged");

    let read = |offset: u64, len: usize| store.read_staged_at(&id, offset, len);
    assert_eq!(
        present(ok(read(0, 16).await, "read_staged_at"), "a window"),
        bytes[..16].to_vec()
    );
    assert_eq!(
        present(ok(read(64, 32).await, "read_staged_at"), "a window"),
        bytes[64..96].to_vec()
    );
    assert_eq!(
        present(
            ok(read(250, 32).await, "read_staged_at"),
            "a clamped window"
        ),
        bytes[250..].to_vec(),
        "a window running past the end stops there"
    );
    assert_eq!(
        present(ok(read(256, 8).await, "read_staged_at"), "an empty window"),
        Vec::<u8>::new(),
        "a window starting at the end is empty, not absent"
    );

    // Reading the whole stage window by window reproduces it exactly — the property
    // finalization's hash recomputation rests on.
    let mut streamed = Vec::new();
    let mut offset = 0;
    while let Some(window) = ok(read(offset, 32).await, "read_staged_at") {
        if window.is_empty() {
            break;
        }
        offset += window.len() as u64;
        streamed.extend_from_slice(&window);
    }
    assert_eq!(streamed, bytes, "the stage streams back byte for byte");

    // Committing clears the stage, so the staged read stops answering for it.
    ok(store.commit(&id, &address(case, 1)).await, "commit");
    assert_eq!(
        ok(store.read_staged_at(&id, 0, 16).await, "read_staged_at"),
        None,
        "a committed upload is no longer staged"
    );
}

// ===========================================================================================
// Enumeration — the operation the shard exists for
// ===========================================================================================

/// A full walk yields every blob exactly once, in ascending content-address order.
pub async fn enumeration_yields_every_blob_in_content_address_order(h: &dyn Harness) {
    let store = h.store();
    let case = "enumerate-order";

    let mut expected = BTreeMap::new();
    for tag in 0..24_u16 {
        let address = address(case, tag);
        let bytes = vec![b'x'; usize::from(tag) + 1];
        ok(store.put(&address, &bytes).await, "put");
        expected.insert(address, bytes.len() as u64);
    }

    let (entries, _) = walk(h, 128).await;
    let ours: Vec<&BlobStat> = entries
        .iter()
        .filter(|entry| expected.contains_key(&entry.address))
        .collect();

    assert_eq!(
        ours.len(),
        expected.len(),
        "a walk must find every blob in the store, whichever shard it landed in"
    );
    for (entry, (address, size)) in ours.iter().zip(expected.iter()) {
        assert_eq!(
            &entry.address, address,
            "entries are ordered by content address"
        );
        assert_eq!(
            entry.size, *size,
            "an entry carries the size a scrub compares"
        );
    }

    let addresses: Vec<&ContentAddress> = entries.iter().map(|entry| &entry.address).collect();
    let mut sorted = addresses.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(
        addresses, sorted,
        "the whole listing is ordered and free of repeats, which is what makes the cursor work"
    );
}

/// Paging the walk yields the same sequence as taking it whole, at any page size.
pub async fn enumeration_resumes_from_its_cursor_without_gaps_or_repeats(h: &dyn Harness) {
    let store = h.store();
    let case = "enumerate-cursor";
    for tag in 0..17_u16 {
        ok(store.put(&address(case, tag), b"page me").await, "put");
    }

    let (whole, _) = walk(h, 4_096).await;
    for limit in [1_usize, 2, 3, 5, 16] {
        let (paged, _) = walk(h, limit).await;
        assert_eq!(
            paged, whole,
            "a walk paged {limit} at a time must be the walk taken whole — no gaps, no repeats"
        );
    }
}

/// A store with nothing in it enumerates to nothing.
pub async fn an_empty_store_enumerates_to_nothing_rather_than_failing(h: &dyn Harness) {
    let store = h.store();
    let case = "enumerate-empty";

    // Whatever else the shared harness holds, a cursor past the last address is the empty tail.
    let past_the_end = parse(&"f".repeat(64));
    let page = ok(store.enumerate(Some(&past_the_end), 16).await, "enumerate");
    assert!(
        page.entries.is_empty(),
        "a cursor past the last address is the end of the walk"
    );
    assert_eq!(page.next, None);

    // And a store emptied of one case's blobs still walks.
    let address = address(case, 1);
    ok(store.put(&address, b"transient").await, "put");
    assert!(ok(store.remove(&address).await, "remove"));
    let (entries, _) = walk(h, 8).await;
    assert!(!entries.iter().any(|entry| entry.address == address));
}

/// A lopsided tree — most shards absent, some holding one blob — walks completely.
///
/// This is design/filesystem/server.md's "partially-populated shard tree enumerates without
/// error": the layout creates shard directories on demand, so the overwhelming majority of the
/// 65,536 possible ones never exist, and a walk that assumed otherwise would fail on every real
/// store.
pub async fn a_partially_populated_shard_tree_enumerates_completely(h: &dyn Harness) {
    let store = h.store();
    let case = "lopsided";

    let mut expected = BTreeSet::new();
    // Several blobs sharing one first-level shard but split across second-level ones.
    for (index, prefix) in ["aa00", "aa01", "aaff", "aa02"].iter().enumerate() {
        let address = shard_address(prefix, case, index as u16);
        ok(store.put(&address, b"crowded shard").await, "put");
        expected.insert(address);
    }
    // A first-level shard holding exactly one blob, far from the others.
    for (index, prefix) in ["00ab", "ffee", "7f7f"].iter().enumerate() {
        let address = shard_address(prefix, case, 100 + index as u16);
        ok(store.put(&address, b"lonely shard").await, "put");
        expected.insert(address);
    }

    let (entries, _) = walk(h, 3).await;
    let found: BTreeSet<ContentAddress> = entries
        .into_iter()
        .map(|entry| entry.address)
        .filter(|address| expected.contains(address))
        .collect();

    assert_eq!(
        found, expected,
        "every blob is found whether its shard holds one or many, and absent shards are not \
         entries"
    );
}

/// What is not a blob is reported as debris, never silently skipped and never mistaken for one.
///
/// The integrity scrub's debris inventory is one of enumeration's three consumers; a walk that
/// dropped an unrecognised entry is how a crashed temp file becomes permanent.
pub async fn enumeration_reports_what_is_not_a_blob_as_debris(h: &dyn Harness) {
    let store = h.store();
    let case = "debris";
    let address = shard_address("ab", case, 1);
    ok(store.put(&address, b"a real blob").await, "put");

    let planted = [
        // A stray file inside a real shard, a temp file a crash left behind mid-`put`, a file
        // loose in a first-level shard, and one loose at the top of the store. Each is named
        // exactly as a walk of the finalized store would name it, so the two adapters report
        // one string rather than two spellings of one idea.
        "ab/cd/not-a-blob.txt".to_owned(),
        format!("ab/cd/.{}.0000.tmp", "a".repeat(64)),
        "ab/loose-file".to_owned(),
        "stray-file".to_owned(),
    ];
    for name in &planted {
        ok(h.plant_debris(name).await, "plant_debris");
    }

    let (entries, debris) = walk(h, 64).await;
    for name in &planted {
        assert!(
            debris.contains(name),
            "`{name}` is not a blob and must be inventoried as debris; the walk reported {debris:?}"
        );
    }
    assert!(
        entries.iter().any(|entry| entry.address == address),
        "debris beside a blob must not hide the blob"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.address == address)
            .count(),
        1,
        "and must not be counted as one"
    );
}

// ===========================================================================================
// Removal and hold
// ===========================================================================================

/// Removing a blob drops it from lookup and from the walk together.
pub async fn removing_a_blob_drops_it_from_lookup_and_from_enumeration(h: &dyn Harness) {
    let store = h.store();
    let case = "remove";
    let kept = shard_address("cc11", case, 1);
    let swept = shard_address("cc11", case, 2);

    ok(store.put(&kept, b"referenced").await, "put");
    ok(store.put(&swept, b"orphaned").await, "put");

    assert!(ok(store.remove(&swept).await, "remove"));
    assert_eq!(ok(store.stat(&swept).await, "stat"), None);
    assert!(
        !ok(store.remove(&swept).await, "remove"),
        "a second sweep of the same blob removes nothing"
    );

    let (entries, _) = walk(h, 8).await;
    assert!(!entries.iter().any(|entry| entry.address == swept));
    assert!(
        entries.iter().any(|entry| entry.address == kept),
        "removing a blob must not disturb its shard-mates"
    );
    assert!(ok(store.remove(&kept).await, "remove"));

    let (entries, _) = walk(h, 8).await;
    assert!(
        !entries.iter().any(|entry| entry.address == kept),
        "emptying a shard entirely still leaves a walkable tree"
    );
}

/// Quarantine pulls a blob out of the store and preserves it with the reason it was pulled.
pub async fn quarantining_pulls_a_blob_out_of_the_store_and_records_why(h: &dyn Harness) {
    let store = h.store();
    let case = "quarantine";
    let address = address(case, 1);
    ok(
        store
            .put(&address, b"an envelope that failed validation")
            .await,
        "put",
    );

    let reason = reason("prior_provenance_hash is not a 64-character hex string");
    assert!(ok(
        store.quarantine(&address, reason.clone()).await,
        "quarantine"
    ));

    assert_eq!(
        ok(store.stat(&address).await, "stat"),
        None,
        "a held blob is out of the store"
    );
    let (entries, _) = walk(h, 64).await;
    assert!(
        !entries.iter().any(|entry| entry.address == address),
        "and out of the walk, so a rebuild does not keep re-reading it"
    );

    let held = ok(store.quarantined().await, "quarantined");
    assert!(
        held.contains(&QuarantinedBlob {
            address: address.clone(),
            reason,
            size: 34,
        }),
        "the bytes are preserved for forensic inspection, with the check that rejected them"
    );

    let addresses: Vec<&ContentAddress> = held.iter().map(|blob| &blob.address).collect();
    let mut sorted = addresses.clone();
    sorted.sort();
    assert_eq!(
        addresses, sorted,
        "the hold is ordered like the store it came from"
    );
}

/// Holding an address with nothing behind it holds nothing.
pub async fn quarantining_an_absent_address_holds_nothing(h: &dyn Harness) {
    let store = h.store();
    let address = address("quarantine-absent", 1);

    assert!(!ok(
        store.quarantine(&address, reason("nothing to hold")).await,
        "quarantine"
    ));
    assert!(
        !ok(store.quarantined().await, "quarantined")
            .iter()
            .any(|blob| blob.address == address),
        "a dangling reference is surfaced by the caller, not invented by the store"
    );
}

// ===========================================================================================
// Faults
// ===========================================================================================

/// More durable steps than any one operation takes; past it, the fault is not being consulted.
const MOST_STEPS: u16 = 32;

/// The address a fault case uses for step `nth`, in directories no other step has made.
///
/// Making a shard is itself a durable step, so attempts that shared one would each take fewer
/// steps than the last and the walk would end before it reached the final ones.
fn fault_address(first_shard: u16, case: &str, nth: u16) -> ContentAddress {
    shard_address(&format!("{:02x}{nth:02x}", first_shard + nth), case, nth)
}

/// The whole of `address`, if the store holds it.
async fn stored(h: &dyn Harness, address: &ContentAddress) -> Option<Vec<u8>> {
    ok(h.store().read_at(address, 0, 1024).await, "read_at")
}

/// Whether the operation a fault was armed for got past every step it takes. Restarts the store
/// when it did not, so that the case can go on writing to it.
///
/// `nth` is the step that was to fail. At least one step must have been reachable, or the
/// adapter never consults the faults and the case would prove nothing.
fn past_the_last_step(h: &dyn Harness, nth: u16) -> bool {
    if h.faults().disarm() {
        assert!(
            nth < MOST_STEPS,
            "an operation cannot take this many durable steps"
        );
        h.restart();
        return false;
    }
    assert!(nth > 0, "the operation consulted no durable step at all");
    true
}

/// A staged range whose flush fails is not reported written, and the retry of the same range
/// leaves the bytes the caller sent.
pub async fn a_staged_write_that_cannot_be_flushed_fails_and_can_be_retried(h: &dyn Harness) {
    let store = h.store();
    for nth in 0.. {
        let upload = upload("fault-write", &nth.to_string());
        ok(store.begin(&upload).await, "begin");
        ok(store.write_staged(&upload, 0, b"0123").await, "write");

        h.faults().arm(nth.into());
        let outcome = store.write_staged(&upload, 4, b"456789").await;
        let done = past_the_last_step(h, nth);
        assert_eq!(
            outcome.is_ok(),
            done,
            "a write reports what the disk did: {outcome:?}"
        );

        ok(store.write_staged(&upload, 4, b"456789").await, "the retry");
        assert_eq!(
            ok(store.read_staged_at(&upload, 0, 64).await, "read"),
            Some(b"0123456789".to_vec())
        );
        if done {
            break;
        }
    }
}

/// A commit that could not be made durable is never reported placed, and wherever it stopped the
/// bytes are whole: still staged, or at their address.
pub async fn a_commit_that_cannot_be_made_durable_fails_and_loses_nothing(h: &dyn Harness) {
    let store = h.store();
    let bytes = b"bytes a failing disk must not lose".to_vec();
    for nth in 0.. {
        let upload = upload("fault-commit", &nth.to_string());
        let address = fault_address(0x40, "fault-commit", nth);
        ok(store.begin(&upload).await, "begin");
        ok(store.write_staged(&upload, 0, &bytes).await, "write");

        h.faults().arm(nth.into());
        let outcome = store.commit(&upload, &address).await;
        let done = past_the_last_step(h, nth);
        assert_eq!(
            outcome.is_ok(),
            done,
            "a commit reports what the disk did: {outcome:?}"
        );

        let staged = ok(store.read_staged_at(&upload, 0, 1024).await, "read");
        let placed = stored(h, &address).await;
        assert!(
            staged.is_some() != placed.is_some(),
            "the bytes are in exactly one place after a failure at step {nth}"
        );
        assert_eq!(staged.or(placed), Some(bytes.clone()));
        if done {
            break;
        }
    }
}

/// A direct write that could not be made durable is never reported stored, never shows part of a
/// blob, and succeeds when it is sent again.
pub async fn a_put_that_cannot_be_made_durable_fails_and_can_be_retried(h: &dyn Harness) {
    let store = h.store();
    let bytes = b"a manifest envelope".to_vec();
    for nth in 0.. {
        let address = fault_address(0x80, "fault-put", nth);
        h.faults().arm(nth.into());
        let outcome = store.put(&address, &bytes).await;
        let done = past_the_last_step(h, nth);
        assert_eq!(
            outcome.is_ok(),
            done,
            "a put reports what the disk did: {outcome:?}"
        );
        if let Some(found) = stored(h, &address).await {
            assert_eq!(found, bytes, "an address never answers with part of a blob");
        }

        ok(store.put(&address, &bytes).await, "the retry");
        assert_eq!(stored(h, &address).await, Some(bytes.clone()));
        if done {
            break;
        }
    }
}

/// A quarantine interrupted by a failing disk leaves the blob either in the store or held with
/// its reason, and the hold stays readable.
pub async fn a_quarantine_that_fails_keeps_the_blob_or_its_reason(h: &dyn Harness) {
    let store = h.store();
    let bytes = b"an envelope that failed validation".to_vec();
    for nth in 0.. {
        let address = fault_address(0xc0, "fault-quarantine", nth);
        ok(store.put(&address, &bytes).await, "put");

        h.faults().arm(nth.into());
        // The outcome is not asserted: tidying an emptied shard may fail without harm.
        let _ = store.quarantine(&address, reason("a failing disk")).await;
        let done = past_the_last_step(h, nth);

        let held = ok(store.quarantined().await, "quarantined")
            .into_iter()
            .find(|blob| blob.address == address);
        match stored(h, &address).await {
            Some(found) => {
                assert_eq!(found, bytes);
                assert_eq!(held, None, "a blob is not both served and held");
            }
            None => assert_eq!(
                held.map(|blob| blob.reason),
                Some(reason("a failing disk")),
                "a blob out of the store is held with the reason"
            ),
        }
        if done {
            break;
        }
    }
}

/// A removal interrupted by a failing disk can be repeated until the blob is gone, and never
/// disturbs a neighbour in the same shard.
pub async fn a_removal_that_fails_can_be_repeated(h: &dyn Harness) {
    let store = h.store();
    let neighbour = shard_address("fa17", "fault-remove-neighbour", 0);
    ok(store.put(&neighbour, b"kept").await, "put");
    for nth in 0.. {
        let address = shard_address("fa17", "fault-remove", nth);
        ok(store.put(&address, b"removed").await, "put");

        h.faults().arm(nth.into());
        let _ = store.remove(&address).await;
        let done = past_the_last_step(h, nth);

        ok(store.remove(&address).await, "the repeat");
        assert_eq!(stored(h, &address).await, None);
        assert_eq!(stored(h, &neighbour).await, Some(b"kept".to_vec()));
        if done {
            break;
        }
    }
}

// ===========================================================================================
// The whole suite
// ===========================================================================================

/// Bytes that hash to their address stay; others are held with what they hash to, and are gone
/// from the hold once discarded (#1370).
pub async fn a_recheck_holds_only_bytes_that_are_not_their_addresses(h: &dyn Harness) {
    let store = h.store();
    let at = jiff::Timestamp::from_second(1_000).expect("an instant");
    let good = ContentAddress::parse(&capsule_core::crypto::hash::hash_bytes(b"good").to_hex())
        .expect("an address");
    ok(store.put(&good, b"good").await, "put");
    assert_eq!(
        ok(store.recheck(&good, at).await, "recheck"),
        Recheck::Intact { size: 4 }
    );
    assert!(ok(store.stat(&good).await, "stat").is_some());

    ok(store.put(&good, b"rot").await, "damage");
    let found = capsule_core::crypto::hash::hash_bytes(b"rot").to_hex();
    assert_eq!(
        ok(store.recheck(&good, at).await, "recheck"),
        Recheck::Corrupt { found, size: 3 }
    );
    assert_eq!(ok(store.stat(&good).await, "stat"), None);
    assert_eq!(
        ok(store.recheck(&good, at).await, "recheck"),
        Recheck::Absent
    );
    let held = ok(store.quarantined().await, "quarantined");
    let entry = held
        .iter()
        .find(|blob| blob.address == good)
        .expect("it is held");
    assert_eq!((entry.reason.code.as_str(), entry.size), (CORRUPT, 3));

    assert!(ok(store.discard_quarantined(&good).await, "discard"));
    assert!(!ok(store.discard_quarantined(&good).await, "discard again"));
    assert!(
        !ok(store.quarantined().await, "quarantined")
            .iter()
            .any(|blob| blob.address == good)
    );
}

/// Run every case above against one harness, in order.
///
/// For a backend where standing up a harness is expensive this is the entry point. A unit-tier
/// adapter should prefer calling the cases individually, one test each, so a failure names the
/// property that broke rather than the suite.
pub async fn run_all(h: &dyn Harness) {
    staging_writes_positionally_and_tracks_its_length(h).await;
    ranges_written_out_of_order_read_back_in_place(h).await;
    a_rewritten_range_overwrites_what_a_failed_write_left(h).await;
    writing_to_an_upload_that_was_never_begun_is_not_staged(h).await;
    abandoning_removes_the_staged_bytes_and_says_whether_there_were_any(h).await;
    the_staged_listing_is_ordered_and_holds_only_open_uploads(h).await;
    an_upload_id_that_cannot_name_a_file_is_refused_by_every_operation(h).await;

    committing_places_the_staged_bytes_at_their_content_address(h).await;
    committing_onto_an_occupied_address_replaces_the_bytes_there(h).await;
    committing_an_upload_that_was_never_staged_is_not_staged(h).await;
    staged_bytes_are_not_a_blob_until_they_are_committed(h).await;

    put_stores_bytes_at_its_address_and_replaces_what_was_there(h).await;
    an_absent_address_stats_and_reads_as_none(h).await;
    a_ranged_read_returns_exactly_its_window_and_clamps_at_the_end(h).await;
    a_staged_upload_reads_back_in_windows(h).await;

    enumeration_yields_every_blob_in_content_address_order(h).await;
    enumeration_resumes_from_its_cursor_without_gaps_or_repeats(h).await;
    an_empty_store_enumerates_to_nothing_rather_than_failing(h).await;
    a_partially_populated_shard_tree_enumerates_completely(h).await;
    enumeration_reports_what_is_not_a_blob_as_debris(h).await;

    removing_a_blob_drops_it_from_lookup_and_from_enumeration(h).await;
    quarantining_pulls_a_blob_out_of_the_store_and_records_why(h).await;
    quarantining_an_absent_address_holds_nothing(h).await;
    a_recheck_holds_only_bytes_that_are_not_their_addresses(h).await;

    a_staged_write_that_cannot_be_flushed_fails_and_can_be_retried(h).await;
    a_commit_that_cannot_be_made_durable_fails_and_loses_nothing(h).await;
    a_put_that_cannot_be_made_durable_fails_and_can_be_retried(h).await;
    a_quarantine_that_fails_keeps_the_blob_or_its_reason(h).await;
    a_removal_that_fails_can_be_repeated(h).await;
}
