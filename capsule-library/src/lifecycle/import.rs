//! The signed import path: EXIF scan, encrypt, sign the create manifest, seal the sidecar,
//! self-verify, and write through to the queryable index.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use capsule_core::cbor;
use capsule_core::crypto::encryption::{
    RekeyStreamError, Spent, blob_ciphertext_hash, blob_commitment, encrypt_asset_rekey_stream,
    seal_metadata_blob,
};
use capsule_core::crypto::hash;
use capsule_core::crypto::hash::{Hash32, Sha256Hasher};
use capsule_core::crypto::keys::{Amk, AmkVersion};
use capsule_core::crypto::primitives::{CRYPTO_SUITE_ID, PROTOCOL_VERSION};
use capsule_core::crypto::provenance::{
    ASSET_MANIFEST_VERSION, Action, KeyMode, ManifestCore, ProvenanceChain, ProvenanceRecord,
    trashed_by,
};
use capsule_core::crypto::receipts::ReceiptExpectations;
use capsule_core::crypto::verify_asset::{
    MetadataBinding, VerifyOutcome, verify_asset_hashed, verify_metadata_binding,
};
use capsule_core::derivative_format::PREVIEW_LONG_EDGE;
use capsule_core::media::video::{self, VideoFacts, read_video};
use capsule_core::media::{
    Decoder as _, StillFormat, capped_dimensions, guarded, jpeg_picture_end,
};
use capsule_core::metadata::crdt::{Lww, LwwLatest, OrSet, Stamp};
use capsule_core::sidecar::sidecar_v1::{
    CullFlag, Gps, GpsSource, SIDECAR_SCHEMA_V1, SidecarV1, StackMembership, StackRole,
};
use capsule_core::sidecar::{
    CaptureSource, MAX_CAPTION_BYTES, Region, Regions, SourceTimes, clean_file_name,
    normalize_label, write_region,
};
use jiff::Timestamp;
use uuid::Uuid;

use super::commit::Rewrite;
use super::derivatives::ahead::Allowance;
use super::derivatives::{
    DecodedStill, DerivedStill, PreparedStill, StillSource, decode_still, existing_derivatives,
    provisional_of,
};
use super::held_assets::stack_of;
use super::search::Records;
use super::upload::FileIdentity;
use super::{
    AssetState, DerivativeStatus, LifecycleError, Previews, Result, SealedMetadata,
    SidecarEnrichment, SignedImport, SignedImportOptions, StackPlacement, StreamedImport,
    Workspace, asset_is_deleted, media_dir, media_file_path, now_rfc3339,
};
use crate::db::rows::CaptureColumns;
use crate::db::{AssetRow, CachedRepresentationRow, LocationRow};
use crate::decoder::SystemDecoder;
use crate::exif::{
    ExifExtract, LeftOut, ResolvedCapture, extract_exif, extract_exif_from_bytes,
    extract_exif_without_text, is_held_for_exif, resolve_timezone,
};
use crate::export::place::move_to_free_name;
use crate::import::archive::{FileTimes, SourceFile};
use crate::import::inspect::{Recognised, recognise};
use crate::import::relocate::HeldOpen;
use crate::import::relocate::steps::{Step, reach};
use crate::import::staging::{Kept, ReadError, StagedSource, Staging};
use crate::import::steady::{is_unread, unless_unread};
use crate::import::{ImportStage, StageEvent, StageObserver};
use crate::library::media_name::original_ending;
#[cfg(test)]
use crate::library::media_name::{MediaName, Record, classify_path};
use crate::library::paths::provisional_dir;
use crate::library::{
    ReleaseDecision, RetainReason, StorageVerifier, provisional_thumbnail_path, release_blobs,
    release_move_source,
};
use crate::utils::paths::{sync_dir, tmp_path};

/// A rename in [`Workspace::write_signed_artifacts`] a test can make fail after its `.tmp`
/// write — the crash the temp-then-rename writes exist to survive (maintenance doc, Atomic
/// Writes).
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WriteFault {
    /// Before the signed sidecar is renamed into place.
    SidecarRename,
    /// Before the provenance chain is renamed into place — the sidecar and blob already are.
    ChainRename,
    /// The process dies at the same point: nothing after it runs, the undo of a rewrite included.
    Crash,
    /// After a purge removed the original, before it removes anything else.
    PurgeSidecar,
}

// The armed fault and how many matching renames to let through before it fires.
// `#[cfg(test)]` and thread-local for the same reasons as `derivatives::SealerFault`: absent
// from a release build, and a test seam that stays out of a production signature.
#[cfg(test)]
thread_local! {
    static WRITE_FAULT: std::cell::Cell<Option<(WriteFault, u32)>> =
        const { std::cell::Cell::new(None) };
}

/// Run `body` with the `skip + 1`-th rename at `point` failing after its `.tmp` write (the
/// earlier ones succeed), disarming after.
#[cfg(test)]
pub(super) fn with_write_fault<T>(point: WriteFault, skip: u32, body: impl FnOnce() -> T) -> T {
    WRITE_FAULT.with(|slot| slot.set(Some((point, skip))));
    let out = body();
    WRITE_FAULT.with(|slot| slot.set(None));
    out
}

/// Whether the armed fault fires at `point` now; counts down the renames it lets through.
#[cfg(test)]
fn write_fault_fires(point: WriteFault) -> bool {
    WRITE_FAULT.with(|slot| match slot.get() {
        Some((armed, 0)) if armed == point => {
            slot.set(None);
            true
        }
        Some((armed, n)) if armed == point => {
            slot.set(Some((armed, n - 1)));
            false
        }
        _ => false,
    })
}

/// Fail with an injected-fault error when the armed fault fires at `point`.
#[cfg(test)]
pub(super) fn inject_write_fault(point: WriteFault) -> Result<()> {
    if write_fault_fires(point) {
        return Err(LifecycleError::Io(format!(
            "injected fault: crashed before the {point:?} rename"
        )));
    }
    Ok(())
}

/// Whether `error` stands for the death of the process, after which nothing can be undone.
#[cfg(test)]
fn is_crash(error: &LifecycleError) -> bool {
    error
        .to_string()
        .contains(&format!("{:?}", WriteFault::Crash))
}

/// What the commit of a staged file may replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Over {
    /// The version of the same file that is there.
    Previous,
    /// Nothing. Another file at the target stays, and the commit fails.
    Nothing,
}

/// A file written to `{target}.tmp`, waiting to be renamed to `target`.
#[must_use = "a staged file lands only when committed"]
pub(super) struct Staged {
    tmp: std::path::PathBuf,
    target: std::path::PathBuf,
    over: Over,
}

impl Staged {
    /// Rename the staged file into place: atomic on one filesystem, so `target` holds either
    /// its previous bytes or the new ones, never a torn mix.
    ///
    /// # Errors
    ///
    /// The rename failed, or there is another file at `target` that this one may not replace. One
    /// with the same bytes, as a write that was cut before its chain leaves, is no other file.
    pub(super) fn commit(self) -> Result<()> {
        let renamed = match self.over {
            Over::Previous => fs::rename(&self.tmp, &self.target),
            Over::Nothing => match move_to_free_name(&self.tmp, &self.target) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if !self.is_at_target() {
                        tracing::error!(target = %self.target.display(), "a file is in the way; it is not replaced");
                        return Err(LifecycleError::Io(format!(
                            "{} exists and is another file; it was not replaced",
                            self.target.display()
                        )));
                    }
                    fs::remove_file(&self.tmp)
                }
                moved => moved,
            },
        };
        renamed.map_err(|e| {
            LifecycleError::Io(format!("rename into {}: {e}", self.target.display()))
        })?;
        #[cfg(test)]
        crate::utils::power_cut::note(crate::utils::power_cut::Step::Rename(self.tmp, self.target));
        Ok(())
    }

    /// Whether the file at the target has the bytes of the staged one.
    fn is_at_target(&self) -> bool {
        let is_file = fs::symlink_metadata(&self.target).is_ok_and(|meta| meta.is_file());
        is_file
            && match (hash_file(&self.tmp), hash_file(&self.target)) {
                (Ok(staged), Ok(there)) => staged == there,
                _ => false,
            }
    }
}

/// Write `bytes` to `{target}.tmp` and fsync it, without touching `target`. The data is on disk
/// before the rename can publish it, so a crash after the rename never exposes an empty file.
pub(super) fn stage(target: &Path, bytes: &[u8]) -> Result<Staged> {
    let tmp = tmp_path(target);
    write_synced(&tmp, bytes)
        .map_err(|e| LifecycleError::Io(format!("stage {}: {e}", tmp.display())))?;
    Ok(Staged {
        tmp,
        target: target.to_path_buf(),
        over: Over::Previous,
    })
}

/// Write `bytes` to `path` and fsync the file before returning.
fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    crate::library::volume::faults::check(path)?;
    reach(Step::Write)?;
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    #[cfg(test)]
    {
        use crate::utils::power_cut::{Step, note};
        note(Step::Write(path.to_owned(), bytes.to_owned()));
        note(Step::Flush(path.to_owned()));
    }
    Ok(())
}

/// Rename every staged file into place, in order.
fn rename_all(staged: impl IntoIterator<Item = Staged>) -> Result<()> {
    for file in staged {
        #[cfg(test)]
        {
            match classify_path(&file.target) {
                Some((_, MediaName::Record(Record::Chain))) => {
                    inject_write_fault(WriteFault::ChainRename)?;
                    inject_write_fault(WriteFault::Crash)?;
                }
                Some((_, MediaName::Record(Record::Sidecar))) => {
                    inject_write_fault(WriteFault::SidecarRename)?;
                }
                _ => {}
            }
        }
        reach(Step::Publish).map_err(|e| LifecycleError::Io(e.to_string()))?;
        file.commit()?;
    }
    Ok(())
}

/// Create `dir` and every missing ancestor, fsyncing each new directory's entry in its parent,
/// so a crash after an import cannot lose the shard directory its files were written into.
pub(super) fn create_dir_durable(dir: &Path) -> Result<()> {
    let missing: Vec<&Path> = dir.ancestors().take_while(|p| !p.is_dir()).collect();
    fs::create_dir_all(dir)
        .map_err(|e| LifecycleError::Io(format!("create {}: {e}", dir.display())))?;
    for created in missing {
        if let Some(parent) = created.parent() {
            sync_dir_entries(parent)?;
        }
    }
    Ok(())
}

/// Fsync `dir`, making the entries just written or renamed into it durable.
pub(super) fn sync_dir_entries(dir: &Path) -> Result<()> {
    sync_dir(dir).map_err(|e| LifecycleError::Io(format!("fsync {}: {e}", dir.display())))
}

/// How much of a source's head is read to identify it: [`StillFormat::detect`] looks at the
/// first 12 bytes, so this is headroom, not a format's requirement.
const SNIFF_LEN: u64 = 64;

/// The largest still an import holds in memory for the decoder: an uncompressed frame of 128
/// megapixels, four 16-bit channels per pixel. A phone's photo of 200 megapixels is far smaller.
/// A file over this that names itself a still by its header is streamed like any other original and
/// gets no derivatives.
pub(crate) const MAX_HELD_STILL_BYTES: u64 = 128_000_000 * 8;

/// How much of a JPEG is held after the end of its picture: more than what belongs to a picture and
/// lies behind it, such as a gain map or a larger preview, and less than a video.
const HELD_AFTER_PICTURE: u64 = 16 << 20;

/// How much of the still `file`, of `size` bytes and starting with `head`, is held for the decoder:
/// all of it, but of a JPEG no more than [`HELD_AFTER_PICTURE`] behind the picture. The picture of a
/// larger one is read through for that. Leaves `file` at its start.
fn held_bytes<R: Read + Seek>(file: &mut R, size: u64, head: &[u8]) -> io::Result<u64> {
    if size <= HELD_AFTER_PICTURE || !head.starts_with(&[0xFF, 0xD8]) {
        return Ok(size);
    }
    let end = jpeg_picture_end(&mut io::BufReader::with_capacity(1 << 16, &mut *file))?;
    file.seek(SeekFrom::Start(0))?;
    Ok(end.map_or(size, |end| size.min(end + HELD_AFTER_PICTURE)))
}

/// The EXIF of the `size`-byte file at `src`, or nothing for a file over
/// [`MAX_HELD_STILL_BYTES`].
///
/// The EXIF reader can buffer a whole file whatever its container: a TIFF always (its IFD
/// offsets may point anywhere), and a HEIF, PNG or WebP whose box or chunk sizes claim more than
/// they hold. So the scan is bounded by the file's size, the same bound the decoder is held to,
/// and every container is treated alike. Nothing real is lost: no camera still is that large, and
/// the reader parses no video container, which is what files that large are ([`scan_facts`]).
///
/// # Errors
///
/// The file could not be read.
pub(crate) fn scan_exif(src: &Path, size: u64) -> io::Result<ExifExtract> {
    if size > MAX_HELD_STILL_BYTES {
        tracing::debug!(
            path = %src.display(),
            size,
            limit = MAX_HELD_STILL_BYTES,
            "import: file too large to scan for EXIF"
        );
        return Ok(ExifExtract::default());
    }
    extract_exif(src)
}

/// What the `size`-byte file at `at` says of itself, `file` being open on it: the EXIF, and where it
/// `is_video` what its container says. The time of the camera's clock is in the EXIF for either.
fn scan_facts<R>(
    at: &Path,
    size: u64,
    file: R,
    is_video: bool,
) -> io::Result<(ExifExtract, VideoFacts)>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let mut exif = scan_exif(at, size)?;
    let video = if is_video {
        unless_unread(file, |file| read_video(file, Timestamp::now()))?
    } else {
        VideoFacts::default()
    };
    video.date(&mut exif);
    Ok((exif, video))
}

/// The EXIF of the source `src`, whose `size` bytes are at `at`, with the time of the camera's clock
/// for a video too, and what the container of a video states.
pub(crate) fn scan_embedded(
    src: &Path,
    at: &Path,
    size: u64,
) -> io::Result<(ExifExtract, Option<ResolvedCapture>)> {
    let ext = original_ending(src);
    if !is_video(&content_type_for(&ext)) {
        return Ok((scan_exif(at, size)?, None));
    }
    let mut file = SourceFile::open(at)?;
    let is_video = is_video_file(&read_head(&mut file)?, &ext);
    let (exif, video) = scan_facts(at, size, file, is_video)?;
    Ok((exif, video.container_time))
}

/// Read the first [`SNIFF_LEN`] bytes of `file` (fewer for a shorter file) and rewind it.
pub(crate) fn read_head<R: Read + Seek>(file: &mut R) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(SNIFF_LEN as usize);
    Read::by_ref(file).take(SNIFF_LEN).read_to_end(&mut head)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(head)
}

/// The plaintext on its way into the encryptor: hashed as it passes and, when the caller stages
/// a copy, copied into the staged library file (reseal stages none, so `copy` is `None`) — so
/// one read of the source yields the signed `hash`, the ciphertext address and any library copy,
/// and holds one STREAM chunk at a time.
pub(super) struct Tee<R> {
    pub(super) inner: R,
    pub(super) hasher: Sha256Hasher,
    pub(super) copy: Option<fs::File>,
}

impl<R: Read> Read for Tee<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let passed = &buf[..n];
        self.hasher.update(passed);
        if let Some(copy) = self.copy.as_mut() {
            copy.write_all(passed)?;
        }
        Ok(n)
    }
}

/// A writer that only hashes what it is given: the sink [`io::copy`] streams a file into to
/// digest it one buffer at a time.
pub(super) struct HashSink<'a>(pub(super) &'a mut Sha256Hasher);

impl Write for HashSink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// SHA-256 of the file at `path`, read one buffer at a time.
pub(super) fn hash_file(path: &Path) -> io::Result<Hash32> {
    let mut hasher = Sha256Hasher::new();
    io::copy(&mut fs::File::open(path)?, &mut HashSink(&mut hasher))?;
    Ok(hasher.finalize())
}

/// The original of an asset whose files are written.
pub(super) enum OriginalToWrite {
    /// It waits under its staged name.
    Staged(StagedOriginal),
    /// The caller put it at the media path for this asset, so it goes again if the write fails.
    Placed,
    /// It was at the media path before, so it stays whatever happens.
    Held,
}

/// An import's library copy of its original, written to `{media}.tmp` while it is encrypted
/// and renamed into place only once the asset has self-verified. Dropped uncommitted — the
/// import failed after the copy began — it removes the `.tmp`, so a failed import leaves no
/// plaintext behind; a crash leaves it to the startup scrub.
#[must_use = "a staged original lands only when committed, and is removed otherwise"]
pub(super) struct StagedOriginal(Option<Staged>);

impl StagedOriginal {
    /// Let the copy take the place of the original that is there. The caller holds that one.
    pub(super) fn replacing(mut self) -> Self {
        if let Some(staged) = &mut self.0 {
            staged.over = Over::Previous;
        }
        self
    }

    /// Rename the copy into place.
    pub(super) fn commit(mut self) -> Result<()> {
        let Some(staged) = self.0.take() else {
            return Ok(());
        };
        let tmp = staged.tmp.clone();
        staged.commit().inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

impl Drop for StagedOriginal {
    fn drop(&mut self) {
        if let Some(staged) = self.0.take() {
            let _ = fs::remove_file(&staged.tmp);
        }
    }
}

/// The sidecar `stack_membership` register an import starts life with.
///
/// A standalone import returns the **never-written** register, which is wire-absent — the
/// absent-key discipline every signed-struct field carries, and what keeps an unstacked
/// asset's sidecar bytes identical to one written before the register existed. A stacked
/// member returns the register with `membership` stamped `(now, device_id)`.
fn stack_membership_register(
    membership: Option<StackMembership>,
    device_id: Uuid,
) -> Lww<Option<StackMembership>> {
    let mut register = Lww::new();
    if membership.is_some() {
        register.set(membership, Stamp::new(1, now_rfc3339(), device_id));
    }
    register
}

/// Capture-time [precedence] at the write site, and what the time was taken from: the file's own
/// embedded time wins, whether or not it records an offset, then the adapter's folded value, then
/// what the `container` of a video states, then the date of the `file`, and the import clock, which
/// reads `now`, is the last resort. A folded value that only stands in for a time comes after the
/// container's.
///
/// [precedence]: https://docs/design/import/pipeline/#third-party-importers
fn folded_capture(
    embedded: Option<ResolvedCapture>,
    folded: Option<(ResolvedCapture, CaptureSource)>,
    container: Option<ResolvedCapture>,
    file: Option<&SourceTimes>,
    now: Timestamp,
) -> (ResolvedCapture, CaptureSource) {
    if let Some(capture) = embedded {
        return (capture, CaptureSource::Embedded);
    }
    let container = container.map(|capture| (capture, CaptureSource::Container));
    let known = folded
        .as_ref()
        .is_some_and(|(_, source)| !source.is_stand_in());
    let stated = if known { folded } else { container.or(folded) };
    if let Some(stated) = stated {
        return stated;
    }
    if let Some(time) = file.and_then(SourceTimes::earliest) {
        let capture = ResolvedCapture { time, tz: None };
        return (capture, CaptureSource::Filesystem);
    }
    let whole = Timestamp::from_second(now.as_second()).unwrap_or(now);
    (ResolvedCapture::outside(whole), CaptureSource::ImportClock)
}

/// What an adapter's folded time was taken from: `stand_in` where that is given, for a record that
/// only has a date standing in for one and for the container of the video this file is an edit of.
/// Else the EXIF of the file this one is an edit of, which says how its offset was found, or the
/// exporter's record.
pub(crate) fn folded_source(
    capture: &ResolvedCapture,
    stand_in: Option<CaptureSource>,
) -> CaptureSource {
    stand_in.unwrap_or(if capture.tz.is_some() {
        CaptureSource::Embedded
    } else {
        CaptureSource::Exporter
    })
}

/// GPS [precedence](folded_capture) at the write site: this file's own EXIF fix wins over the
/// exporter's record, which fills in only where the bytes carried none.
fn folded_gps(embedded: Option<Gps>, folded: Option<&Gps>) -> Option<Gps> {
    embedded.or_else(|| folded.cloned())
}

/// Whether two fixes are one place, to about a decimetre: the text of an export, and the way from
/// one datum to another, move a coordinate by less.
fn same_place(a: &Gps, b: &Gps) -> bool {
    const DEGREES: f64 = 1e-6;
    match (a.normalized(), b.normalized()) {
        (Some(a), Some(b)) => {
            (a.lat() - b.lat()).abs() < DEGREES && (a.lon() - b.lon()).abs() < DEGREES
        }
        _ => false,
    }
}

/// The place of `users` that corrects the `stored` fix. A fix the file itself carries is corrected by
/// the first place that is another one, because the places before it are the file's own. Any other
/// `stored` fix came from the records, whose first place is then the user's: a record does not say
/// whether its place is a correction, so the place of another record cannot be told to be one.
fn corrected_place<'a>(users: &'a [Gps], stored: Option<&Gps>) -> Option<&'a Gps> {
    let from_file = stored.is_some_and(|gps| gps.source == GpsSource::Exif);
    let candidates = if from_file { users.len() } else { 1 };
    users
        .iter()
        .take(candidates)
        .find(|place| !stored.is_some_and(|gps| same_place(gps, place)))
}

/// How many of `users` are kept nowhere: neither as the `stored` fix nor as the user's `chosen` one.
fn places_not_kept(users: &[Gps], stored: Option<&Gps>, chosen: Option<&Gps>) -> usize {
    let kept = |place: &Gps| {
        let mut fixes = stored.into_iter().chain(chosen);
        fixes.any(|gps| same_place(gps, place))
    };
    users.iter().filter(|place| !kept(place)).count()
}

/// The sidecar `content_type` for a file whose bytes named no still image Capsule models.
///
/// The **fallback only**: [`Workspace::prepare_still`] sniffs the header first, so a still's
/// media type comes from [`StillFormat::mime`](capsule_core::media::StillFormat::mime) and a `.jpg`
/// that is really a HEIC is typed `image/heic`. What is left for this table is the non-still
/// suffixes — video above all, which has no detection path.
pub(super) fn content_type_for(ext: &str) -> String {
    let known = TYPES_BY_EXTENSION.iter().find(|(known, _)| *known == ext);
    known
        .map_or("application/octet-stream", |(_, content_type)| content_type)
        .to_string()
}

/// What [`content_type_for`] knows. None of these may be taken for a sidecar.
pub(super) const TYPES_BY_EXTENSION: [(&str, &str); 7] = [
    ("mp4", "video/mp4"),
    ("m4v", "video/mp4"),
    ("mov", "video/quicktime"),
    ("qt", "video/quicktime"),
    ("mkv", "video/x-matroska"),
    ("webm", "video/webm"),
    ("avi", "video/x-msvideo"),
];

/// The media type of a video whose original ends in `ext`, for the endings an import takes for one.
pub(crate) fn video_type_of(ext: &str) -> Option<&'static str> {
    let known = TYPES_BY_EXTENSION.iter().find(|(known, _)| *known == ext);
    known
        .map(|(_, content_type)| *content_type)
        .filter(|it| is_video(it))
}

/// Whether `content_type` is that of a video.
fn is_video(content_type: &str) -> bool {
    content_type.starts_with("video/")
}

/// Whether an import takes the file that starts with `head` for a video: its name says so, and its
/// bytes are no still.
fn is_video_file(head: &[u8], ext: &str) -> bool {
    StillFormat::detect(head, ext).is_none() && is_video(&content_type_for(ext))
}

/// A video's derivatives are **deferred**, not inapplicable: the tier table commits to a
/// first-frame still and an H.264 preview for every video, and no build links the codec for
/// them yet (SSoT: thumbnails § Video Previews). The still path sees a video as
/// [`DerivativeStatus::NotAKnownStill`], so it is reclassified here, where the content type is
/// known, and the import summary counts it with every other deferral. Any other status passes
/// through unchanged.
fn video_derivatives_deferred(status: DerivativeStatus, content_type: &str) -> DerivativeStatus {
    if status == DerivativeStatus::NotAKnownStill && is_video(content_type) {
        DerivativeStatus::DeferredNoCodec
    } else {
        status
    }
}

/// What an import can say of a file before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileOutlook {
    /// Its size in bytes.
    pub(crate) bytes: u64,
    /// Whether the file itself holds a capture time.
    pub(crate) dated: bool,
    /// Whether it is a video whose container states a time.
    pub(crate) container_dated: bool,
    /// The dates of the file.
    pub(crate) times: FileTimes,
    /// Whether it is a picture or a video in a format this build has no codec for.
    pub(crate) previews_deferred: bool,
    /// What it was recognised as.
    pub(crate) recognised: Recognised,
}

/// The largest file of any kind that [`is_held_for_outlook`].
const SMALL: u64 = 64 * 1024;

/// Whether the outlook of a file of `size` bytes, which starts with `head`, is told from all of its
/// bytes: of a still, whose EXIF can be anywhere in it, and of a small file. Of a video it is told
/// from its index, and of anything else from its start.
pub(crate) fn is_held_for_outlook(head: &[u8], ext: &str, size: u64) -> bool {
    let head = &head[..head.len().min(SNIFF_LEN as usize)];
    let is_still = StillFormat::detect(head, ext).is_some() || is_held_for_exif(head);
    size <= MAX_HELD_STILL_BYTES && (is_still || size <= SMALL) && !is_video_file(head, ext)
}

/// The [`outlook`] of the file at `src`, which has `size` bytes and the dates `times`, from its bytes
/// `held` ([`is_held_for_outlook`]).
pub(crate) fn outlook_of(src: &Path, size: u64, times: FileTimes, held: Vec<u8>) -> FileOutlook {
    let head = held[..held.len().min(SNIFF_LEN as usize)].to_vec();
    let exif = extract_exif_without_text(held);
    outlook_from(src, size, times, &head, &exif, false)
}

/// Look at `src` as [`commit_signed_create`](Workspace::commit_signed_create) will, without
/// decoding a pixel. A file of a format this build decodes can still turn out to be damaged, or of
/// a variant it does not decode; only the import finds that.
///
/// A still is read whole, once. Of any other file its start is read, and the index of a video. What
/// that holds in memory is taken from `allowance` and given back. `None` if the run is over.
pub(crate) fn outlook(src: &Path, allowance: &dyn Allowance) -> Option<io::Result<FileOutlook>> {
    let look = || -> io::Result<Option<FileOutlook>> {
        let ext = original_ending(src);
        let mut source = SourceFile::open(src)?;
        let size = source.len()?;
        let times = source.times();
        let head = read_head(&mut source)?;
        let is_held = is_held_for_outlook(&head, &ext, size);
        let is_video = is_video_file(&head, &ext);
        let needed = if is_held {
            size
        } else {
            facts_bytes(size, is_video)
        };
        if !allowance.take(needed) {
            return Ok(None);
        }
        let outlook = if is_held {
            let mut held = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
            match source.take(size).read_to_end(&mut held) {
                Err(error) if is_unread(&error) => return Err(error),
                // Of a damaged entry of an archive, what there is.
                Ok(_) | Err(_) => outlook_of(src, size, times, held),
            }
        } else {
            let (exif, video) = scan_facts(src, size, source, is_video)?;
            let container_dated = video.container_time.is_some();
            outlook_from(src, size, times, &head, &exif, container_dated)
        };
        allowance.give_back(needed);
        Ok(Some(outlook))
    };
    look().transpose()
}

/// The outlook of the file at `src`, which starts with `head` and says `exif` of itself.
fn outlook_from(
    src: &Path,
    bytes: u64,
    times: FileTimes,
    head: &[u8],
    exif: &ExifExtract,
    container_dated: bool,
) -> FileOutlook {
    let ext = original_ending(src);
    let status = match StillFormat::detect(head, &ext) {
        Some(format) if SystemDecoder::reads(format) => DerivativeStatus::Decoded,
        Some(_) => DerivativeStatus::DeferredNoCodec,
        None => {
            video_derivatives_deferred(DerivativeStatus::NotAKnownStill, &content_type_for(&ext))
        }
    };
    FileOutlook {
        bytes,
        dated: resolve_timezone(exif).is_some(),
        container_dated,
        times,
        previews_deferred: status == DerivativeStatus::DeferredNoCodec,
        recognised: recognise(head, &ext),
    }
}

fn asset_type_for(content_type: &str) -> String {
    if is_video(content_type) {
        "video"
    } else {
        "photo"
    }
    .to_string()
}

fn rfc3339_to_secs(s: &str) -> i64 {
    s.parse::<Timestamp>().map_or(0, Timestamp::as_second)
}

/// Map a managed asset's in-memory state to its queryable `assets` index row. Deletion state is
/// derived from the provenance chain's lifecycle actions; media-derived fields (dimensions,
/// duration, chromahash) stay NULL — they are out of scope in this offline core.
fn asset_row_from_state(asset: &AssetState) -> AssetRow {
    let deleted_at = trashed_by(asset.chain.records())
        .map(|delete| rfc3339_to_secs(&delete.manifest.core.timestamp));
    let is_deleted = deleted_at.is_some();
    // Stack columns are a projection of the signed `stack_membership` register — the
    // same projection `library::rebuild::signed_asset_row` applies, so the write path and a
    // rebuild agree on what the views show. A *written* register is authoritative in both arms:
    // `Some(m)` is a placement, a stamped `None` is an explicit departure from a stack. Only a
    // never-written register falls back to `AssetState::stack`, the index-only placement a
    // import from before the register existed left behind. Which member is shown depends on the
    // others too, so [`Workspace::asset_row`] asks them.
    let (stack_id, is_stack_hidden) = match asset.sidecar.stack_membership.get() {
        Some(membership) => membership.as_ref().map_or((None, false), |m| {
            (Some(m.stack_id.to_string()), m.role != StackRole::Primary)
        }),
        None => asset
            .stack
            .as_ref()
            .map_or((None, false), |s| (Some(s.stack_id.clone()), s.hidden)),
    };
    // Capture time is projected from the **signed sidecar**, not from `AssetState::capture_utc`
    // — exactly as `library::rebuild::signed_asset_row` projects it, so the write path and a
    // rebuild agree. The two values are equal at import; they part ways after a capture-time
    // correction (`Workspace::set_capture_timestamp`), which by design re-signs the
    // sidecar and leaves the `media/{YYYY}/{YYYY-MM}` shard — and therefore `capture_utc`,
    // which names it — where the files already are. Reading the shard here would keep the
    // timeline on the wrong date until the next rebuild while the rebuild read the right one.
    // The instant projected is the *effective* one: the user's correction when one was written,
    // else the as-imported value.
    let capture = CaptureColumns::of(&asset.sidecar);
    AssetRow {
        uuid: asset.asset_id.to_string(),
        asset_type: asset_type_for(&asset.sidecar.content_type),
        capture_timestamp: capture.local,
        capture_utc: capture.utc,
        capture_tz_source: capture.tz_source,
        import_timestamp: rfc3339_to_secs(&asset.sidecar.import_timestamp),
        hash_sha256: asset.sidecar.hash.to_hex(),
        width: asset.sidecar.dimensions.as_ref().map(|d| d.width as i64),
        height: asset.sidecar.dimensions.as_ref().map(|d| d.height as i64),
        duration_ms: None,
        stack_id,
        is_stack_hidden,
        chromahash: None,
        dominant_color: None,
        album_id: Some(asset.album_id.to_string()),
        rating: asset.sidecar.rating.get().copied().unwrap_or(0) as i64,
        is_deleted,
        deleted_at,
        // Projection of the sidecar `hidden` LWW register: a never-written register
        // means visible, the wire-absent default.
        is_hidden: asset.sidecar.hidden.get().copied().unwrap_or(false),
        // Projections of the `caption` register and the effective location — the same rule
        // `library::rebuild::signed_asset_row` applies, so a rebuild agrees with this row.
        caption: asset
            .sidecar
            .caption
            .get()
            .filter(|c| !c.is_empty())
            .cloned(),
        latitude: asset.sidecar.effective_gps().map(|g| g.lat),
        longitude: asset.sidecar.effective_gps().map(|g| g.lon),
        attached_to: asset.sidecar.photo().map(|photo| photo.to_string()),
    }
}

/// Whether `a` and `b` resolve to the same existing file.
fn is_same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Why `src` is not imported when it was not read.
pub(crate) fn read_failed(src: &Path, error: ReadError) -> LifecycleError {
    match error {
        ReadError::Changed => LifecycleError::SourceChanged(src.to_path_buf()),
        ReadError::Left(reason) => LifecycleError::LeftInPlace {
            source_path: src.to_path_buf(),
            reason,
        },
        ReadError::Io(error) => LifecycleError::Io(format!("read {}: {error}", src.display())),
        ReadError::Unknown { reason, .. } => {
            LifecycleError::Io(format!("{}: {reason}", src.display()))
        }
    }
}

/// Why a file is not imported when the album it was to go into could not be made.
fn album_not_made(album_id: &Uuid, error: &LifecycleError) -> LifecycleError {
    tracing::error!(%album_id, %error, "import: the album of a folder could not be made");
    LifecycleError::Io(format!(
        "the album of its folder could not be made: {error}"
    ))
}

/// What decoding a pixel and encoding its tiers may allocate, at most: the decoder's 16-bit RGB, the
/// 8-bit RGBA made of it, and what a RAW is developed through. A JPEG takes less. An estimate to share
/// memory by, not a bound on a hostile file, which `MAX_DECODE_PIXELS` is. A photo of 256 megapixels
/// takes nearly the whole of the smallest allowance.
const DECODE_BYTES_PER_PIXEL: u64 = 16;

/// What is left of that once a frame is decoded: its RGBA. Beside it the placeholder takes about a
/// megabyte and the thumbnail little more, whatever the size of the photo, and the preview
/// [`PREVIEW_BYTES_PER_PIXEL`].
const FRAME_BYTES_PER_PIXEL: u64 = 4;

/// What making the preview may hold beside the frame, for each pixel of the preview: the reduced
/// frame, and what the encoder makes of it. 10.5 were measured.
const PREVIEW_BYTES_PER_PIXEL: u64 = 12;

/// What the tiers of a decoded `width` by `height` frame may hold while they are made, the frame
/// included.
fn derive_bytes(width: u32, height: u32, previews: Previews) -> u64 {
    let area = |(width, height)| u64::from(width) * u64::from(height);
    let preview = match previews {
        Previews::Now => area(capped_dimensions(width, height, PREVIEW_LONG_EDGE)),
        Previews::Later => 0,
    };
    area((width, height)) * FRAME_BYTES_PER_PIXEL + preview * PREVIEW_BYTES_PER_PIXEL
}

/// Take memory from `allowance` for decoding `bytes`, and return how much. `None` where the run is
/// over. A still whose header does not read takes nothing, because its decoder stops there too.
pub(crate) fn allow_decode(bytes: &[u8], ext: &str, allowance: &dyn Allowance) -> Option<u64> {
    let probed = guarded("probe", || SystemDecoder.probe(bytes, ext));
    let pixels = probed.map_or(0, |still| {
        let (width, height) = still.stored_dimensions;
        u64::from(width) * u64::from(height)
    });
    let needed = pixels.saturating_mul(DECODE_BYTES_PER_PIXEL);
    allowance.take(needed).then_some(needed)
}

/// What reading the facts of a file of `size` bytes may hold, where the file itself is not held.
///
/// [`scan_exif`] can read a whole still, up to its limit. For a video it is the index and Rawshift's
/// list of the samples, some 50 bytes for each. A sample is larger than that in the file, and
/// [`video::READ_LIMIT`] is enough for 24 hours at 60 frames a second. Like
/// [`DECODE_BYTES_PER_PIXEL`], an estimate to share memory by: a damaged index can list more.
fn facts_bytes(size: u64, is_video: bool) -> u64 {
    if is_video {
        size.min(video::READ_LIMIT)
    } else if size > MAX_HELD_STILL_BYTES {
        0
    } else {
        size
    }
}

/// A source as far as it can be taken without the workspace: staged, scanned and decoded. An import
/// does this for many files at once, ahead of the one it commits.
pub(crate) struct ReadSource {
    /// The file's bytes, which the import signs and keeps.
    copy: Kept,
    hash: Hash32,
    /// What the file is dated, from before its bytes were read. Of identical files, what the one is
    /// that dates the photo.
    pub(crate) times: FileTimes,
    ext: String,
    exif: ExifExtract,
    /// What the container of a video says of it. Nothing for another file.
    video: VideoFacts,
    still: Still,
    /// The picture to show meanwhile, or why there is none.
    provisional: Option<std::result::Result<Vec<u8>, String>>,
    /// When the reading began, on the observer's clock.
    began: Option<Duration>,
}

/// When the reading of a file began, on the clock of an observer that listens. `None` where nobody
/// does.
pub(crate) type Watched = Option<Duration>;

/// [`Watched`], for a file whose reading begins now.
pub(crate) fn watched_from_now(observer: Option<&dyn StageObserver>) -> Watched {
    observer.filter(|o| o.is_observed()).map(StageObserver::now)
}

/// How far a still has come.
enum Still {
    Decoded(DecodedStill),
    Derived(DerivedStill),
}

impl Still {
    fn derived(self, previews: Previews) -> DerivedStill {
        match self {
            Self::Decoded(decoded) => decoded.derive(previews),
            Self::Derived(derived) => derived,
        }
    }
}

impl ReadSource {
    /// Whether the file itself holds a capture time.
    pub(crate) fn says_when_taken(&self) -> bool {
        resolve_timezone(&self.exif).is_some()
    }

    /// [`read`](Self::read) `src` ahead of its turn. `None` where the run is over.
    pub(crate) fn read_ahead(
        staged: StagedSource,
        src: &Path,
        previews: Previews,
        watched: Watched,
        allowance: &dyn Allowance,
    ) -> Option<io::Result<Self>> {
        Self::read(staged, src, watched, Some((allowance, previews))).transpose()
    }

    /// Whether it has a copy in staging, and is not read from where it is.
    pub(crate) fn has_copy(&self) -> bool {
        matches!(self.copy, Kept::Copy(_))
    }

    /// What the camera wrote in the file, the time of a video included.
    pub(crate) fn exif(&self) -> &ExifExtract {
        &self.exif
    }

    /// The time the container of a video states.
    pub(crate) fn container_time(&self) -> Option<&ResolvedCapture> {
        self.video.container_time.as_ref()
    }

    /// Scan and decode the copy `staged` was made of `src`. With `ahead`, the tiers are encoded as
    /// well, and memory is taken from it first; `None` is then a run that is over. An observer that
    /// listens gets a picture to show.
    ///
    /// # Errors
    ///
    /// There is no copy, or it could not be read.
    fn read(
        staged: StagedSource,
        src: &Path,
        watched: Watched,
        ahead: Option<(&dyn Allowance, Previews)>,
    ) -> io::Result<Option<Self>> {
        let StagedSource {
            hash,
            stat,
            times,
            copy,
            ..
        } = staged;
        let copy = copy?;
        let ext = original_ending(src);

        // **Bounded memory, whatever the file's size.** The original is never read whole for
        // its own sake: it was hashed and copied in one streamed pass, and the commit encrypts the
        // copy in another. A still this build can decode is the exception: the decoder takes it as
        // a buffer of at most `MAX_HELD_STILL_BYTES`, let go once it is decoded, and nothing else
        // holds a copy meanwhile. Whether a file is such a still is settled from its head alone,
        // exactly as the decoder's own gate settles it. The facts of another file are read within
        // `facts_bytes`: a still by `scan_exif`, and a video by its index.
        // In a run that relocates this is the source itself, whose reads can fail for a moment.
        let mut file = SourceFile::open(copy.path())?;
        let size = stat.len;
        let head = read_head(&mut file)?;
        let decodable = StillFormat::detect(&head, &ext).is_some_and(SystemDecoder::reads);
        let allowance = ahead.map(|(allowance, _)| allowance);
        let mut taken = 0;
        let mut scanned = None;
        let held = if decodable && size <= MAX_HELD_STILL_BYTES {
            taken = held_bytes(&mut file, size, &head)?;
            if !allowance.is_none_or(|allowance| allowance.take(taken)) {
                return Ok(None);
            }
            if is_held_for_exif(&head) {
                // The EXIF reader holds a copy of its own, which is gone before the decoder's.
                scanned = Some(scan_exif(copy.path(), size)?);
            }
            let mut held = Vec::with_capacity(usize::try_from(taken).unwrap_or(0));
            Read::by_ref(&mut file).take(taken).read_to_end(&mut held)?;
            Some(held)
        } else {
            None
        };
        // What the decoder is given is all it needs, also where the file goes on.
        let decoded_size = if held.is_some() { taken } else { size };
        tracing::debug!(
            decodable,
            size,
            held_bytes = held.as_ref().map_or(0, Vec::len),
            "import: source identified"
        );
        if let (Some(bytes), Some(allowance)) = (&held, allowance) {
            match allow_decode(bytes, &ext, allowance) {
                Some(decoding) => taken += decoding,
                None => return Ok(None),
            }
        }

        let is_video = is_video_file(&head, &ext);
        let facts = match &held {
            Some(_) => 0,
            None => facts_bytes(size, is_video),
        };
        if facts > 0 && !allowance.is_none_or(|allowance| allowance.take(facts)) {
            return Ok(None);
        }
        // Scan & extract: capture time, dimensions, and GPS from the file's EXIF, or the time and
        // the track of a video from its container. Missing values degrade cleanly (capture → what
        // `folded_capture` has next; the rest → absent). All from the copy: the source may be far
        // away.
        let (exif, video) = match &held {
            Some(bytes) => (
                scanned.unwrap_or_else(|| extract_exif_from_bytes(bytes)),
                VideoFacts::default(),
            ),
            None => scan_facts(copy.path(), size, file, is_video)?,
        };
        if let Some(allowance) = allowance.filter(|_| facts > 0) {
            // What was read is gone, and the facts are small.
            allowance.give_back(facts);
        }
        // The one pass over the pixels: it serves the thumbnail to show meanwhile and the signed
        // derivatives.
        let decoded = decode_still(&StillSource {
            // The whole picture for a held still; for anything else the file's head, which is all
            // the decoder's gate reads before it refuses.
            plaintext: held.as_deref().unwrap_or(&head),
            size: decoded_size,
            ext: &ext,
            src,
            exif: &exif,
        });
        drop(held);
        if let (Some((allowance, previews)), Ok(frame)) = (ahead, &decoded.decoded) {
            let left = derive_bytes(frame.width(), frame.height(), previews);
            let freed = taken.saturating_sub(left);
            allowance.give_back(freed);
            taken -= freed;
        }
        // Encoded now when read ahead, because the frame is large and has to go. Where the import
        // waits for this very file, the picture shows first.
        let derived = ahead.map(|(_, previews)| decoded.derive(previews));
        let provisional = watched
            .and(decoded.decoded.as_ref().ok())
            .map(|frame| provisional_of(frame, derived.as_ref()).map_err(|e| e.to_string()));
        let still = derived.map_or(Still::Decoded(decoded), Still::Derived);
        if let Some(allowance) = allowance {
            // The frame is gone, and what is left of the file is on disk.
            allowance.give_back(taken);
        }
        Ok(Some(Self {
            copy,
            hash,
            times,
            ext,
            exif,
            video,
            still,
            provisional,
            began: watched,
        }))
    }
}

/// The plaintext of an import while it is sealed, and how it becomes the library's original.
enum SealedFrom {
    /// A copy in staging, which is renamed into place, or removed where the import fails.
    Copy(StagedOriginal, fs::File),
    /// The source file itself, held open from here until it is in the library. Where the import
    /// fails it is only closed.
    InPlace(HeldOpen),
}

impl SealedFrom {
    /// Open `kept` for the asset whose original is to be at `media_path`.
    fn open(kept: Kept, media_path: &Path) -> Result<Self> {
        let kept_path = kept.path().to_path_buf();
        let failed =
            |e: io::Error| LifecycleError::Io(format!("open {}: {e}", kept_path.display()));
        match kept {
            Kept::Copy(copy) => {
                let tmp = copy.into_path();
                let staged = StagedOriginal(Some(Staged {
                    tmp: tmp.clone(),
                    target: media_path.to_path_buf(),
                    over: Over::Nothing,
                }));
                // Writable, because Windows flushes no other handle.
                let file = fs::File::options().read(true).write(true).open(&tmp);
                Ok(Self::Copy(staged, file.map_err(failed)?))
            }
            // Read only, because the file may be marked so, and nothing here writes to it.
            Kept::InPlace(file) => match file.open().map_err(failed)? {
                Some(held) => Ok(Self::InPlace(held)),
                None => Err(LifecycleError::SourceChanged(kept_path)),
            },
        }
    }

    fn file(&self) -> &fs::File {
        match self {
            Self::Copy(_, file) => file,
            Self::InPlace(held) => &held.file,
        }
    }

    /// Put the bytes on disk.
    fn flush(&self) -> io::Result<()> {
        if matches!(self, Self::InPlace(_)) {
            reach(Step::Flush)?;
        }
        self.file().sync_all()
    }

    /// Why nothing is signed when the bytes that were sealed are not those that were read.
    fn mismatch(&self, asset_id: Uuid) -> LifecycleError {
        match self {
            Self::Copy(..) => LifecycleError::OriginalMismatch(asset_id),
            Self::InPlace(held) => LifecycleError::SourceChanged(held.path().to_path_buf()),
        }
    }
}

/// One signed create, as [`Workspace::commit_signed_create`] takes it: everything a caller
/// decides *before* the sealing order starts.
pub(super) struct CreateRequest<'a> {
    /// The asset id. An import mints `Uuid::now_v7()`.
    pub asset_id: Uuid,
    /// The owning album; must be held with write capability.
    pub album_id: Uuid,
    /// The plaintext to admit. When this already *is* the asset's own media path, the bytes are
    /// left where they are rather than rewritten over themselves.
    pub src: &'a Path,
    /// Move-mode release, stack placement, and exporter enrichment.
    pub opts: &'a SignedImportOptions,
}

/// Whose copy an original in the library is, which decides whether the sweep may take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OriginalOwner {
    /// This device is the source: only the release gate gives it up.
    Device,
    /// Fetched from the server for an asset another device made: it can be fetched again.
    Server,
}

impl Workspace {
    /// Create the empty `{media}.tmp` of the asset filed under `capture_utc`, `asset_id` and
    /// `ext`, for a caller to stream its original into and read back. The caller fsyncs the file
    /// and hands the guard to [`write_staged_asset`](Self::write_staged_asset) once the bytes
    /// have verified; dropping the guard removes them.
    pub(super) fn stage_original(
        &self,
        capture_utc: i64,
        asset_id: Uuid,
        ext: &str,
    ) -> Result<(StagedOriginal, fs::File)> {
        self.ensure_replaceable(&asset_id)?;
        create_dir_durable(&media_dir(&self.root, capture_utc))?;
        let target = media_file_path(&self.root, capture_utc, asset_id, ext);
        let tmp = tmp_path(&target);
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .map_err(|e| LifecycleError::Io(format!("create {}: {e}", tmp.display())))?;
        Ok((
            StagedOriginal(Some(Staged {
                tmp,
                target,
                over: Over::Nothing,
            })),
            file,
        ))
    }

    /// Write the signed artifacts of `asset` and rename its staged original into place among them:
    /// after the sidecar and before the chain, so that a crash at any point leaves no original
    /// without a sidecar that names it. One fsync of the directory makes all of it durable.
    ///
    /// When the write fails before the chain is on disk, nothing anchors the other files, so those
    /// that this run made are removed again: a failed import, restore or adoption leaves nothing
    /// behind. What was there before stays, an original above all.
    pub(super) fn write_staged_asset(
        &self,
        asset: &AssetState,
        original: OriginalToWrite,
    ) -> Result<()> {
        // A path that cannot be looked at may hold a file.
        let is_absent = |path: &Path| matches!(path.try_exists(), Ok(false));
        let chain = self.provenance_path(asset);
        let signed = [self.sidecar_path(asset), self.metadata_blob_path(asset)];
        let staged = signed.iter().chain([&chain]).map(|path| tmp_path(path));
        let mut added: Vec<PathBuf> = staged.collect();
        added.extend(signed.into_iter().filter(|path| is_absent(path)));
        let media = self.media_path(asset);
        let is_ours = match &original {
            OriginalToWrite::Staged(_) => is_absent(&media),
            OriginalToWrite::Placed => true,
            OriginalToWrite::Held => false,
        };
        if is_ours {
            added.push(media);
        }
        let original = match original {
            OriginalToWrite::Staged(staged) => Some(staged),
            OriginalToWrite::Placed | OriginalToWrite::Held => None,
        };
        self.commit_with_original(&[asset], original)
            .inspect_err(|error| {
                #[cfg(test)]
                if is_crash(error) {
                    return;
                }
                if chain.exists() {
                    return;
                }
                added.retain(|path| fs::remove_file(path).is_err() && path.exists());
                tracing::warn!(
                    asset_id = %asset.asset_id,
                    %error,
                    left = ?added,
                    "the asset was not written; what there was of it is removed"
                );
            })
    }

    /// Place the plaintext original at `src` as `asset`'s library original, durably, and only if
    /// it hashes to `expected`. Another file at the media path is not replaced. Returns its length.
    pub(super) fn place_original_from(
        &self,
        asset: &AssetState,
        src: &Path,
        expected: Hash32,
    ) -> Result<u64> {
        self.place_original(asset, src, expected, Over::Nothing)
    }

    /// [`place_original_from`](Self::place_original_from) over the original that is there, which the
    /// caller holds ([`hold_superseded`](Self::hold_superseded)).
    pub(super) fn replace_original_from(
        &self,
        asset: &AssetState,
        src: &Path,
        expected: Hash32,
    ) -> Result<u64> {
        self.place_original(asset, src, expected, Over::Previous)
    }

    /// The file is copied to `{media}.tmp`, the staged copy is hashed, and it is renamed to
    /// the media path only once its SHA-256 is `expected`, then fsynced with its directory.
    /// Hashing the staged copy rather than `src` means the bytes checked are the bytes placed.
    /// The copy is never a hard link: `src` stays where it is for the caller to keep, and a
    /// linked original would share its inode, so a later in-place write to `src` would change
    /// the library original unchecked. `fs::copy` clones the extents where the filesystem can
    /// (`clonefile` on APFS, `copy_file_range` on Btrfs and XFS), which is copy-on-write and
    /// so equally independent of `src`. On a mismatch the staged copy is removed and
    /// [`LifecycleError::OriginalMismatch`] returned; nothing reaches the media path.
    fn place_original(
        &self,
        asset: &AssetState,
        src: &Path,
        expected: Hash32,
        over: Over,
    ) -> Result<u64> {
        self.ensure_in_place(&asset.asset_id)?;
        let dir = self.dir_of(asset);
        create_dir_durable(&dir)?;
        let target = self.media_path(asset);
        let tmp = tmp_path(&target);
        let _ = fs::remove_file(&tmp);
        fs::copy(src, &tmp).map_err(|e| {
            LifecycleError::Io(format!("copy {} to {}: {e}", src.display(), tmp.display()))
        })?;
        let staged = StagedOriginal(Some(Staged {
            tmp: tmp.clone(),
            target: target.clone(),
            over,
        }));
        let mut file = fs::File::open(&tmp)
            .map_err(|e| LifecycleError::Io(format!("open {}: {e}", tmp.display())))?;
        let mut hasher = Sha256Hasher::new();
        let len = io::copy(&mut file, &mut HashSink(&mut hasher))
            .map_err(|e| LifecycleError::Io(format!("read {}: {e}", tmp.display())))?;
        if hasher.finalize() != expected {
            tracing::warn!(
                asset_id = %asset.asset_id,
                src = %src.display(),
                "the original handed over does not hash to its signed digest; not placing it"
            );
            return Err(LifecycleError::OriginalMismatch(asset.asset_id));
        }
        file.sync_all()
            .map_err(|e| LifecycleError::Io(format!("fsync {}: {e}", tmp.display())))?;
        staged.commit()?;
        sync_dir_entries(&dir)?;
        tracing::debug!(
            asset_id = %asset.asset_id,
            bytes = len,
            "verified original copied into the library"
        );
        Ok(len)
    }

    /// The signed half of an asset's files: the sidecar, the
    /// provenance chain, and the sealed metadata blob — everything but the plaintext. The
    /// right call for a writer whose plaintext is already on disk and unchanged (a metadata
    /// edit), which then needs neither to read nor to write the original.
    ///
    /// See [`commit_signed_artifacts`](Self::commit_signed_artifacts), of which this is one
    /// asset.
    pub(super) fn write_signed_artifacts(&self, asset: &AssetState) -> Result<()> {
        self.commit_signed_artifacts(&[asset])
    }

    /// Write the signed files of every asset of `assets`, all or none.
    ///
    /// Every file is staged to `{name}.tmp` before any is renamed, so a crash while writing
    /// leaves the previous files. An asset's renames run sidecar, then sealed metadata blob, then
    /// provenance chain: the chain is what anchors an asset
    /// ([`UnanchoredSidecar`](super::UnanchoredSidecar)), so it lands last, and an
    /// interrupted first write leaves a chainless signed sidecar that `open` reports rather than
    /// a torn chain that counts as anchored and hides the asset.
    ///
    /// When any asset is already on disk the renames are one [`Rewrite`]: what they replace is
    /// recorded first, and a failure or a crash before the last of them puts all of it back. A
    /// stale `.tmp` is the startup scrub's to remove.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NewerVersion`], with nothing written, when a newer version wrote the files
    /// of any of `assets`: every signed file of an asset is written here, so no caller replaces one.
    /// [`LifecycleError::MetadataChanged`], with nothing written either, when the sealed metadata an
    /// asset keeps is not in its file any more.
    pub(super) fn commit_signed_artifacts(&self, assets: &[&AssetState]) -> Result<()> {
        self.commit_with_original(assets, None)
    }

    /// [`commit_signed_artifacts`](Self::commit_signed_artifacts), with the staged `original` of the
    /// last asset renamed right before its chain.
    fn commit_with_original(
        &self,
        assets: &[&AssetState],
        original: Option<StagedOriginal>,
    ) -> Result<()> {
        for asset in assets {
            self.ensure_replaceable(&asset.asset_id)?;
            // An action that mints no blob leaves the file it is in, which must still be the one
            // this library knows. Asked before anything is staged, so a refusal writes nothing.
            if asset.metadata_blob.unwritten().is_none() {
                self.sealed_metadata_of(asset)?;
            }
        }
        let mut staged = Vec::new();
        let mut dirs = std::collections::BTreeSet::new();
        for asset in assets {
            let dir = self.dir_of(asset);
            create_dir_durable(&dir)?;
            dirs.insert(dir);
            let chain = cbor::to_canonical_vec(&asset.chain.records().to_vec())
                .map_err(|e| LifecycleError::Cbor(e.to_string()))?;
            staged.push(stage(
                &self.sidecar_path(asset),
                &asset.sidecar.to_canonical_vec(),
            )?);
            // The sealed metadata blob. Un-regenerable (its nonce is folded into the blob key),
            // AMK ciphertext, and required by `export_backup` and upload — so it is written
            // beside the chain rather than held only in memory. An action that mints no blob
            // (`delete` / `trash-restore`) leaves the previous file in place.
            if let Some(blob) = asset.metadata_blob.unwritten() {
                staged.push(stage(&self.metadata_blob_path(asset), blob)?);
            }
            staged.push(stage(&self.provenance_path(asset), &chain)?);
        }
        let rewrite = if assets
            .iter()
            .any(|asset| self.provenance_path(asset).exists())
        {
            let targets: Vec<std::path::PathBuf> =
                staged.iter().map(|file| file.target.clone()).collect();
            Some(Rewrite::begin(&self.root, &targets)?)
        } else {
            None
        };

        let last = staged.pop();
        let renamed = rename_all(staged)
            .and_then(|()| original.map_or(Ok(()), StagedOriginal::commit))
            .and_then(|()| rename_all(last))
            .and_then(|()| {
                // One fsync of each directory makes its renames durable, and with them that of the
                // original in the same directory.
                dirs.iter().try_for_each(|dir| sync_dir_entries(dir))
            });
        if let Err(error) = renamed {
            #[cfg(test)]
            if error.to_string().contains("Crash") {
                return Err(error);
            }
            if let Some(rewrite) = rewrite {
                rewrite.undo();
            }
            return Err(error);
        }
        if let Some(rewrite) = rewrite {
            rewrite.commit()?;
        }
        let mut copy = self.record_copy();
        for asset in assets {
            copy.changed(self.dir_of(asset), asset.asset_id);
        }
        drop(copy);
        tracing::trace!(
            assets = assets.len(),
            "signed artifacts renamed into place and fsynced: sidecar, blob, chain"
        );
        Ok(())
    }

    /// Durably keep `blob`, the sealed metadata blob `asset`'s `create` binds, at
    /// [`create_metadata_blob_path`](Self::create_metadata_blob_path): staged, renamed and
    /// fsynced before the edit that supersedes it renames anything of its own, so a crash
    /// between the two leaves the create's bytes on disk twice rather than nowhere.
    pub(super) fn write_create_metadata_blob(&self, asset: &AssetState, blob: &[u8]) -> Result<()> {
        self.ensure_replaceable(&asset.asset_id)?;
        let path = self.create_metadata_blob_path_of(asset);
        let dir = path
            .parent()
            .expect("the create-metadata path has a shard directory")
            .to_path_buf();
        create_dir_durable(&dir)?;
        stage(&path, blob)?.commit()?;
        sync_dir_entries(&dir)?;
        tracing::debug!(
            asset_id = %asset.asset_id,
            bytes = blob.len(),
            "the metadata blob the create binds is kept before an edit replaces it"
        );
        Ok(())
    }

    /// Write the queryable index row + user tags for `asset` into `library.sqlite`. Re-syncs on
    /// every change (import, metadata edit, soft-delete/restore), so the index reflects the
    /// asset's current rating, tags, and deletion state. Upsert keeps it conflict-safe even
    /// though the legacy importer shares the same `assets` table.
    ///
    /// Atomic: the row and the tag replace are one
    /// [`with_transaction`](crate::db::DatabaseDriver::with_transaction) scope, so a failure
    /// part-way leaves the previous row and tags rather than a new row with half its tags. Inside
    /// an import batch it nests as a savepoint.
    pub(super) fn index_asset_row(&self, asset: &AssetState) -> Result<()> {
        let db = &self.library.db;
        db.with_transaction(|| self.write_asset_row(asset))
            .map_err(|e| LifecycleError::Db(e.to_string()))?;
        tracing::debug!(asset_id = %asset.asset_id, "index: asset row and tags written");
        Ok(())
    }

    /// [`index_asset_row`](Self::index_asset_row) and
    /// [`index_original_representation`](Self::index_original_representation) as **one**
    /// atomic catalog write: a newly placed asset is either fully indexed or not at all, never a
    /// row without its original's cache entry.
    pub(super) fn index_asset_with_original(
        &self,
        asset: &AssetState,
        original_bytes: usize,
        owner: OriginalOwner,
    ) -> Result<()> {
        let db = &self.library.db;
        let representation = self.original_representation_row(asset, original_bytes, owner);
        db.with_transaction(|| {
            self.write_asset_row(asset)?;
            db.upsert_representation(&representation)
        })
        .map_err(|e| LifecycleError::Db(e.to_string()))?;
        tracing::debug!(
            asset_id = %asset.asset_id,
            original_bytes,
            "index: asset row, tags and original representation written"
        );
        Ok(())
    }

    /// The row of `asset`, hidden behind its stack when another member of that stands for it.
    pub(super) fn asset_row(&self, asset: &AssetState) -> AssetRow {
        let mut row = asset_row_from_state(asset);
        row.is_hidden = self.counts_as_hidden(asset);
        if let Some(stack) = stack_of(asset) {
            let shown = self.assets.stands_for(&stack, Some(asset));
            row.is_stack_hidden = shown != Some(asset.asset_id);
        }
        row
    }

    /// The row, tag, location and search writes [`index_asset_row`](Self::index_asset_row) wraps, unwrapped so a
    /// caller can fold them into a larger scope.
    pub(super) fn write_asset_row(&self, asset: &AssetState) -> rusqlite::Result<()> {
        let db = &self.library.db;
        db.upsert_asset(&self.asset_row(asset))?;
        // What it is now may give another member its place, or take it.
        if let Some(stack) = stack_of(asset)
            && let Some(shown) = self.assets.stands_for(&stack, Some(asset))
        {
            db.show_of_stack(&stack.to_string(), &shown.to_string())?;
        }
        db.set_file_name(
            &asset.asset_id.to_string(),
            asset.sidecar.original_filename.as_deref(),
        )?;
        let tags: Vec<String> = asset.sidecar.tags_user.value().into_iter().collect();
        db.replace_asset_tags(&asset.asset_id.to_string(), &tags)?;
        db.replace_location(
            &asset.asset_id,
            LocationRow::project(
                &asset.sidecar,
                asset_is_deleted(asset) || self.counts_as_hidden(asset),
            )
            .as_ref(),
        )?;
        self.write_search_row(asset, &mut Records::default())
    }

    /// Record the asset's original in the cache index: exempt from the automatic eviction sweep
    /// when this device is its owner, and the sweep's to take when the server is.
    ///
    /// The row also says which folder the asset belongs in, so nothing is written for one whose folder
    /// only its files name ([`folder_is_told`](Self::folder_is_told)): that would make a guess, or the
    /// folder that somebody moved it to, look like knowledge.
    pub(super) fn index_original_representation(
        &self,
        asset: &AssetState,
        bytes: usize,
        owner: OriginalOwner,
    ) -> Result<()> {
        if !self.folder_is_told(asset) {
            tracing::debug!(asset_id = %asset.asset_id, "index: no row for this original; nothing names the folder it is in");
            return Ok(());
        }
        self.write_original_row(asset, bytes, owner)
    }

    /// The write of [`index_original_representation`](Self::index_original_representation), for an asset
    /// whose folder is known to be told.
    pub(super) fn write_original_row(
        &self,
        asset: &AssetState,
        bytes: usize,
        owner: OriginalOwner,
    ) -> Result<()> {
        self.library
            .db
            .upsert_representation(&self.original_representation_row(asset, bytes, owner))
            .map_err(|e| LifecycleError::Db(e.to_string()))
    }

    /// Whether `asset_id`'s original was fetched from the server rather than made here. An
    /// original with no row is taken for this device's own.
    pub(super) fn original_is_fetched(&self, asset_id: &Uuid) -> bool {
        self.recorded_owner(asset_id) == Some(OriginalOwner::Server)
    }

    /// The owner the cache row of `asset_id`'s original names, or `None` without a row.
    pub(super) fn recorded_owner(&self, asset_id: &Uuid) -> Option<OriginalOwner> {
        let rows = self
            .library
            .db
            .representations_for(&asset_id.to_string())
            .ok()?;
        let row = rows.iter().find(|row| row.tier == "original")?;
        Some(if row.is_owned_original {
            OriginalOwner::Device
        } else {
            OriginalOwner::Server
        })
    }

    /// Whose an original of `asset` is when its bytes came from the server: this device's when it
    /// made the asset, whatever receipt it holds, and the server's otherwise.
    pub(super) fn owner_once_fetched(&self, asset: &AssetState) -> OriginalOwner {
        if asset.sidecar.device_id == self.account.device.device_id {
            OriginalOwner::Device
        } else {
            OriginalOwner::Server
        }
    }

    fn original_representation_row(
        &self,
        asset: &AssetState,
        bytes: usize,
        owner: OriginalOwner,
    ) -> CachedRepresentationRow {
        CachedRepresentationRow {
            uuid: asset.asset_id.to_string(),
            tier: "original".to_string(),
            format: Some(asset.ext.clone()),
            bytes: bytes as i64,
            path: self.media_path(asset).to_string_lossy().into_owned(),
            last_accessed_at: Timestamp::now().as_second(),
            pinned: false,
            is_owned_original: owner == OriginalOwner::Device,
        }
    }

    /// Import a file into `album_id`: encrypt, build the signed create manifest + provenance,
    /// write the signed sidecar, and self-verify through `verify_asset` **and** the
    /// metadata↔manifest binding. Follows the [sealing order] so the manifest commits to the
    /// content address of the sidecar it seals, without a cycle. Returns the asset id.
    ///
    /// [sealing order]: https://docs/design/metadata/#provenance-binding-and-sealing-order
    pub fn import_asset(&mut self, album_id: Uuid, src: &Path) -> Result<Uuid> {
        Ok(self
            .import_asset_with(album_id, src, &SignedImportOptions::default())?
            .asset_id)
    }

    /// Import **bytes already in memory** into `album_id` under the file name `file_name`
    /// (its extension types the file, and the sidecar records the name), returning the asset id.
    ///
    /// This is the entry point a platform app needs and the CLI does not: PhotoKit, the Android
    /// MediaStore, and a browser upload all hand over a byte buffer rather than a path the
    /// library may read at leisure. It stages those bytes in the library's own scratch
    /// directory and drives the **one** signed write path —
    /// [`import_asset_with`](Self::import_asset_with) in Move mode, so the staged copy is
    /// released by the same durable-commit rule that releases any other moved source. There is
    /// no second sealing implementation here and none is wanted: the file key derivation, STREAM
    /// encryption, manifest, sidecar, provenance chain, and `verify_asset` self-check are
    /// byte-for-byte the path a file import takes.
    ///
    /// EXIF is read back off the staged file, so a JPEG carrying capture time and GPS is scanned
    /// exactly as it would be on a file import.
    #[tracing::instrument(skip_all, fields(album_id = %album_id, file_name, bytes = bytes.len()))]
    pub fn import_bytes(&mut self, album_id: Uuid, file_name: &str, bytes: &[u8]) -> Result<Uuid> {
        let staged = Staging::of(self.root())
            .keep(bytes)
            .map_err(|e| LifecycleError::Io(format!("stage {file_name}: {e}")))?;
        let opts = SignedImportOptions {
            enrichment: Some(SidecarEnrichment {
                original_filename: Some(file_name.to_owned()),
                ..SidecarEnrichment::default()
            }),
            staged_copy: true,
            ..SignedImportOptions::default()
        };
        let src = Path::new(file_name);
        let asset_id = Uuid::now_v7();
        let watched = watched_from_now(self.stage_observer());
        self.announce(asset_id, watched);
        let read = self.read_staged(staged, src, watched);
        self.import_read_asset(asset_id, album_id, src, &opts, read, true)?;
        tracing::info!(asset_id = %asset_id, "imported in-memory bytes as a signed asset");
        Ok(asset_id)
    }

    /// As [`import_asset`](Self::import_asset) but with executor-supplied [`SignedImportOptions`]
    /// (Move-mode source release + stack placement). This is the single signed write path the
    /// import executor drives: every imported member lands as a signed `SidecarV1` +
    /// manifest + append-only provenance, self-verified through
    /// [`verify_asset`](capsule_core::crypto::verify_asset::verify_asset), and — when the
    /// still decodes — with a chromahash `lqip` in the sidecar and signed thumbnail derivatives
    /// on disk (the private `prepare_still`).
    ///
    /// Returns a [`SignedImport`]: the asset id, the
    /// [`DerivativeStatus`] saying whether derivatives were generated
    /// and, if not, why, and the per-format deferral count. A format this build has no
    /// codec for **still imports** — the original is the backup, the thumbnail is a bonus — so
    /// the status is a report, never a rejection.
    #[tracing::instrument(skip_all, fields(album_id = %album_id, src = %src.display()))]
    pub fn import_asset_with(
        &mut self,
        album_id: Uuid,
        src: &Path,
        opts: &SignedImportOptions,
    ) -> Result<SignedImport> {
        self.import_asset_as(Uuid::now_v7(), album_id, src, opts)
    }

    /// [`import_asset_with`](Self::import_asset_with) under an id that was minted already, and that
    /// nothing has: an import that records the file first needs the id before it starts.
    pub(crate) fn import_asset_as(
        &mut self,
        asset_id: Uuid,
        album_id: Uuid,
        src: &Path,
        opts: &SignedImportOptions,
    ) -> Result<SignedImport> {
        let watched = watched_from_now(self.stage_observer());
        self.announce(asset_id, watched);
        let read = Staging::of(&self.root)
            .read(src, true)
            .map_err(|error| read_failed(src, error))
            .and_then(|staged| self.read_staged(staged, src, watched));
        self.import_read_asset(asset_id, album_id, src, opts, read, true)
    }

    /// Take a `staged` file as far as it goes without the workspace, on this thread.
    pub(crate) fn read_staged(
        &self,
        staged: StagedSource,
        src: &Path,
        watched: Watched,
    ) -> Result<ReadSource> {
        ReadSource::read(staged, src, watched, None)
            .map(|read| read.expect("a read without an allowance is not given up"))
            .map_err(|error| read_failed(src, error.into()))
    }

    /// Say that the file which becomes `asset_id` is taken up, `at` that time or now. For a file read in
    /// its turn this comes before the reading, so that whoever listens hears of it while it lasts.
    pub(crate) fn announce(&self, asset_id: Uuid, at: Watched) {
        // One moment: the file is waited for no longer, and its work begins.
        let at = at.or_else(|| watched_from_now(self.stage_observer()));
        self.stage_at(asset_id, ImportStage::Queued, at);
        self.stage_at(asset_id, ImportStage::Processing, at);
    }

    /// Say that nothing more comes of `asset_id`, which was [announced](Self::announce) and whose import does
    /// not begin.
    pub(crate) fn give_up(&self, asset_id: Uuid) {
        self.stage(asset_id, ImportStage::Failed);
    }

    /// [`import_asset_as`](Self::import_asset_as) of a `src` that was `read` already, and that
    /// `is_announced` if its reading was announced by [`announce`](Self::announce).
    pub(crate) fn import_read_asset(
        &mut self,
        asset_id: Uuid,
        album_id: Uuid,
        src: &Path,
        opts: &SignedImportOptions,
        read: Result<ReadSource>,
        is_announced: bool,
    ) -> Result<SignedImport> {
        if !is_announced {
            // Read ahead. The clock was read where the work was done, a while before its turn.
            self.announce(asset_id, read.as_ref().ok().and_then(|read| read.began));
        }
        let request = CreateRequest {
            asset_id,
            album_id,
            src,
            opts,
        };
        let committed = match opts.new_album.as_deref() {
            Some(name) if !self.has_album(&album_id) => {
                self.commit_into_new_album(&request, name, read)
            }
            _ => self.commit_signed_create(&request, read, &mut false),
        };
        // The signed derivative stands in for the provisional one from here, or nothing does.
        self.drop_provisional(asset_id);
        self.stage(
            asset_id,
            if committed.is_ok() {
                ImportStage::Done
            } else {
                ImportStage::Failed
            },
        );
        committed
    }

    /// [`commit_signed_create`](Self::commit_signed_create) into an album made for it as `name`.
    /// If the file does not get as far as being written, no album is left.
    fn commit_into_new_album(
        &mut self,
        request: &CreateRequest<'_>,
        name: &str,
        read: Result<ReadSource>,
    ) -> Result<SignedImport> {
        let album_id = request.album_id;
        self.stage_album(album_id, name)
            .map_err(|error| album_not_made(&album_id, &error))?;
        let mut staged = true;
        let committed = self.commit_signed_create(request, read, &mut staged);
        if staged {
            tracing::debug!(%album_id, "import: the file was not read; no album is made for it");
            self.drop_staged_album(&album_id);
        }
        committed
    }

    /// Note that `asset`, whose import fails, may be in the library all the same: its chain is there, or
    /// cannot be looked for. One whose chain is there is held from here on, so that its bytes are not
    /// stored a second time.
    fn keep_if_written(&mut self, asset: &AssetState) {
        let written = self.provenance_path(asset).try_exists();
        if matches!(written, Ok(false)) {
            return;
        }
        let asset_id = asset.asset_id;
        tracing::warn!(%asset_id, ?written, "import: it failed after its signed files were written; the next open settles it");
        self.kept_though_failed = Some(asset_id);
        if matches!(written, Ok(true)) {
            self.assets.insert_written(asset.clone());
            self.note_missing_rows();
        }
    }

    /// Whether the import of `asset_id`, which failed, may have left the asset in the library. Its
    /// record is for the next open to settle then.
    pub(crate) fn may_be_kept(&self, asset_id: &Uuid) -> bool {
        self.kept_though_failed.as_ref() == Some(asset_id)
    }

    /// Tell `observer` each stage every later import reaches, replacing whoever was told before.
    /// `None` stops it.
    pub fn observe_import(&mut self, observer: Option<Arc<dyn StageObserver>>) {
        self.stages = observer;
    }

    fn stage_observer(&self) -> Option<&dyn StageObserver> {
        self.stages.as_deref().filter(|o| o.is_observed())
    }

    /// Whoever is told of the stages, for a thread that has no workspace.
    pub(crate) fn shared_observer(&self) -> Option<Arc<dyn StageObserver>> {
        self.stages.clone()
    }

    fn stage(&self, asset_id: Uuid, stage: ImportStage) {
        self.stage_at(asset_id, stage, None);
    }

    /// Report a `stage` reached at `at`, or now.
    fn stage_at(&self, asset_id: Uuid, stage: ImportStage, at: Option<Duration>) {
        if let Some(observer) = self.stage_observer() {
            let at = at.unwrap_or_else(|| observer.now());
            let at_us = u64::try_from(at.as_micros()).unwrap_or(u64::MAX);
            tracing::trace!(%asset_id, at_us, ?stage, "import stage");
            observer.stage(StageEvent {
                asset_id,
                at_us,
                stage,
            });
        }
    }

    /// Put the `thumbnail` of a decoded still where an observer can show it, and say so. A failure
    /// costs the early thumbnail and nothing else, so it is only logged.
    fn offer_provisional(&self, asset_id: Uuid, thumbnail: std::result::Result<Vec<u8>, String>) {
        let written = thumbnail.and_then(|bytes| {
            fs::create_dir_all(provisional_dir(&self.root))
                .and_then(|()| fs::write(provisional_thumbnail_path(&self.root, &asset_id), bytes))
                .map_err(|e| e.to_string())
        });
        match written {
            Ok(()) => self.stage(asset_id, ImportStage::ThumbnailReady),
            Err(error) => {
                tracing::warn!(%asset_id, %error, "import: no provisional thumbnail for this file");
            }
        }
    }

    /// Remove an asset's provisional thumbnail. One that stays is swept at the next open.
    fn drop_provisional(&self, asset_id: Uuid) {
        if self.stages.is_none() {
            return;
        }
        let path = provisional_thumbnail_path(&self.root, &asset_id);
        if let Err(error) = fs::remove_file(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%asset_id, %error, "import: a provisional thumbnail stays until the next open");
        }
    }

    /// The signed create commit every import goes through: EXIF scan, encrypt, derivatives,
    /// author + sign the sidecar, seal it, build + sign the create manifest, self-verify,
    /// write, index. The [`CreateRequest`] carries the few things a caller decides beforehand.
    ///
    /// Where `staged_album` is set, the album exists only in memory. Its keys are stored right
    /// before the first file sealed under them, and `staged_album` is cleared.
    #[tracing::instrument(
        skip_all,
        fields(asset_id = %req.asset_id, album_id = %req.album_id, src = %req.src.display())
    )]
    pub(super) fn commit_signed_create(
        &mut self,
        req: &CreateRequest<'_>,
        read: Result<ReadSource>,
        staged_album: &mut bool,
    ) -> Result<SignedImport> {
        let src = req.src;
        let asset_id = req.asset_id;
        let album_id = req.album_id;
        let opts = req.opts;
        let ReadSource {
            copy,
            hash: read_hash,
            times,
            ext,
            exif,
            video,
            still,
            provisional,
            ..
        } = read?;
        if let Some(thumbnail) = provisional {
            self.offer_provisional(asset_id, thumbnail);
        }
        // A third-party import arrives with the adapter's folded exporter record. Its
        // capture time and GPS are *fallbacks* — the file's own EXIF wins wherever it yields a
        // value, which is the pipeline doc's precedence rule applied at the write site.
        let enrichment = opts.enrichment.as_ref();
        let now = Timestamp::now();
        let source_times = if opts.staged_copy {
            None
        } else {
            SourceTimes::new(times.modified, times.created, now)
        };
        tracing::debug!(
            asset_id = %asset_id,
            read = ?times,
            staged_copy = opts.staged_copy,
            kept = ?source_times,
            "import: source times resolved"
        );
        let (capture, capture_source) = folded_capture(
            resolve_timezone(&exif),
            enrichment.and_then(|e| {
                let capture = e.capture_time.clone()?;
                let source = folded_source(&capture, e.capture_time_stand_in);
                Some((capture, source))
            }),
            video.container_time,
            source_times.as_ref(),
            now,
        );
        // The EXIF fix is stored in the datum the file stated (metadata doc, Geolocation): WGS-84
        // when it stated none, GCJ-02 verbatim, a BD-09 fix folded to GCJ-02. Its capture
        // metadata (altitude, accuracy, GPS time, direction) belongs to that fix alone, so it
        // is kept only when the embedded fix is the one stored.
        let (embedded_gps, gps_capture) = exif
            .gps
            .as_ref()
            .map(|location| {
                let gps = Gps {
                    lat: location.lat,
                    lon: location.lon,
                    source: GpsSource::Exif,
                    datum: location.datum,
                    unknown: Default::default(),
                };
                (gps, location.capture.clone())
            })
            .unzip();
        let gps_capture = gps_capture.flatten();
        let gps = folded_gps(embedded_gps, enrichment.and_then(|e| e.gps.as_ref()));
        tracing::debug!(
            asset_id = %asset_id,
            gps = gps.is_some(),
            datum = ?gps.as_ref().map(|g| g.datum),
            gps_capture = gps_capture.is_some(),
            "import: location resolved"
        );

        // The source's own name, unless whoever handed the file over knows a truer one.
        let original_filename = match enrichment.and_then(|e| e.original_filename.as_deref()) {
            Some(name) => clean_file_name(name),
            None => src
                .file_name()
                .and_then(|name| clean_file_name(&name.to_string_lossy())),
        };

        // The caption, rating and labels: the exporter's where it has one, because the user typed
        // it there, else what another program wrote in the file (metadata doc, Embedded Text).
        // Labels of both are kept. Each register is stamped `(now, device_id)` exactly as the
        // `stack_membership` register is, so a later edit on any device converges under the same
        // LWW rule; each label gets its own `add_id` so it stays individually removable. With
        // none of them every register stays at its default, which is wire-absent.
        let device_id = self.account.device.device_id;
        let stamp = Stamp::new(1, now_rfc3339(), device_id);
        let embedded = &exif.embedded;
        let mut left_out = embedded.left_out.clone();
        let mut caption = Lww::new();
        if let Some(text) = enrichment.and_then(|e| e.caption.as_ref()) {
            left_out.retain(|what| !matches!(what, LeftOut::Caption | LeftOut::CaptionEnd));
            let kept = &text[..text.floor_char_boundary(MAX_CAPTION_BYTES)];
            if kept.len() < text.len() {
                left_out.push(LeftOut::CaptionEnd);
            }
            caption.set(kept.to_owned(), stamp.clone());
        } else if let Some(text) = &embedded.caption {
            caption.set(text.clone(), stamp.clone());
        }
        let mut rating = LwwLatest::new();
        if let Some(stars) = enrichment.and_then(|e| e.rating) {
            left_out.retain(|what| *what != LeftOut::Rating);
            rating.set(stars, stamp.clone());
        } else if let Some(stars) = embedded.rating {
            rating.set(stars, stamp.clone());
        }
        let mut cull = Lww::new();
        if opts.cull != CullFlag::Neutral {
            cull.set(opts.cull, stamp.clone());
        }
        let mut hidden = Lww::new();
        if opts.hidden {
            hidden.set(true, stamp.clone());
        }
        // What the user corrected in the library the photo comes from is a correction here too. The
        // file's own record stays what was imported.
        let mut capture_timestamp_user = Lww::new();
        if let Some(time) = enrichment.and_then(|e| e.capture_time_user)
            && time != capture.time
        {
            capture_timestamp_user.set(time.to_string(), stamp.clone());
        }
        let mut gps_user = Lww::new();
        let users = enrichment.map_or(&[][..], |e| e.gps_users.as_slice());
        let place = corrected_place(users, gps.as_ref());
        if let Some(place) = place {
            gps_user.set(Some(place.clone()), stamp.clone());
        }
        let not_kept = places_not_kept(users, gps.as_ref(), place);
        if not_kept > 0 {
            left_out.push(LeftOut::Place);
            tracing::warn!(
                asset_id = %asset_id,
                src = %src.display(),
                not_kept,
                file_has_fix = gps.as_ref().is_some_and(|gps| gps.source == GpsSource::Exif),
                "import: copies of the photo have other places, which were not taken"
            );
        }
        // Each exporter tag becomes an asset label, so it passes through the one label rule
        // (`normalize_label`: NFC, trimmed, 1–256 bytes) exactly as `tag_add` does. A title the
        // rule refuses is dropped rather than failing the import: the photo itself is the thing
        // being imported, and an unusable album title must not cost the user the asset.
        let mut tags_user = OrSet::new();
        for tag in enrichment.map_or(&[][..], |e| e.tags.as_slice()) {
            match normalize_label(tag) {
                Ok(label) => {
                    let add_id = self.counter.issue();
                    tags_user.add(label, add_id);
                }
                Err(error) => {
                    if !tag.trim().is_empty() && !left_out.contains(&LeftOut::Keyword) {
                        left_out.push(LeftOut::Keyword);
                    }
                    tracing::warn!(
                        asset_id = %asset_id,
                        tag_bytes = tag.len(),
                        %error,
                        "import: exporter tag refused by the label rule; dropped"
                    );
                }
            }
        }
        let mut regions = Regions::new();
        for marked in enrichment.map_or(&[][..], |e| e.regions.as_slice()) {
            let mut region = Region::new(marked.shape);
            for label in marked.labels.iter().filter_map(|l| normalize_label(l).ok()) {
                region.labels.add(label, self.counter.issue());
            }
            let mut register = Lww::new();
            write_region(&mut register, Some(region), stamp.clone());
            regions.insert(Uuid::now_v7(), register);
        }
        let labelled = tags_user.value();
        for keyword in embedded.keywords.iter().filter(|k| !labelled.contains(*k)) {
            tags_user.add(keyword.clone(), self.counter.issue());
        }
        if !left_out.is_empty() {
            tracing::info!(
                asset_id = %asset_id,
                ?left_out,
                "import: not all that the file or its export says was taken; they keep it"
            );
        }
        // Logged for *every* import, enriched or not: which side each contested field came from
        // is what makes a surprising capture time or location explainable after the fact. User
        // content stays out — sizes and counts are what a decision has to be reconstructed from,
        // not the caption text or the album titles.
        tracing::debug!(
            asset_id = %asset_id,
            enriched = enrichment.is_some(),
            capture_source = capture_source.as_str(),
            capture_time = %capture.time,
            capture_tz = capture.tz.as_ref().map(|tz| tz.source.as_str()),
            gps_source = ?gps.as_ref().map(|g| g.source),
            caption_bytes = caption.get().map_or(0, String::len),
            rating = ?rating.get(),
            tags = tags_user.value().len(),
            regions = regions.len(),
            capture_corrected = capture_timestamp_user.get().is_some(),
            gps_corrected = gps_user.get().is_some(),
            "import: sidecar metadata resolved"
        );

        let album = self.album(&album_id)?;
        let epoch = album.current_epoch;
        let amk = Amk::from_bytes(album.amks[&epoch]);
        // The media bucket every file of this asset resolves to: the resolved capture time.
        let bucket = capture.time.order().as_second();
        let media_path = media_file_path(&self.root, bucket, asset_id, &ext);
        // The staged copy becomes the original: it is encrypted from there, and renamed.
        create_dir_durable(&media_dir(&self.root, bucket))?;
        // A file that is relocated is encrypted from where it is, and renamed the same way.
        let original = SealedFrom::open(copy, &media_path)?;
        self.stage(asset_id, ImportStage::Encrypting);
        let mut tee = Tee {
            inner: original.file(),
            hasher: Sha256Hasher::new(),
            copy: None,
        };
        // First write: draw a fresh nonce prefix and derive the folded file key together
        // (nothing to replace on a create).
        //
        // **Before** the derivatives, and that ordering is load-bearing: the `original`
        // sentinel is a signed *reference* to this blob, so it commits to this ciphertext's
        // address and this nonce prefix, neither of which exists until now.
        //
        // The ciphertext goes to a sink: the manifest commits to its address, which the
        // encryptor hashes as the chunks pass, and an upload re-derives it from the library
        // copy and the recorded prefix.
        let mut spent = Spent::new(AmkVersion(epoch));
        let sealed = encrypt_asset_rekey_stream(&amk, &asset_id, &mut tee, io::sink(), &mut spent)
            .map_err(|e| match e {
                RekeyStreamError::Crypto(e) => LifecycleError::Crypto(e),
                RekeyStreamError::Stream(e) => {
                    LifecycleError::Io(format!("encrypt {}: {e}", src.display()))
                }
            })?;
        let plaintext_hash = tee.hasher.finalize();
        // What the sealed bytes open to is what was read, or nothing is signed.
        if sealed.opened != plaintext_hash {
            tracing::error!(%asset_id, "import: the sealed original does not open to its source; refusing");
            return Err(LifecycleError::Crypto(
                capsule_core::crypto::CryptoError::SealedBad,
            ));
        }
        // The duplicate check and the pixels were of the bytes read from the source.
        if plaintext_hash != read_hash {
            tracing::error!(%asset_id, "import: the file to be kept is not what was read; refusing");
            return Err(original.mismatch(asset_id));
        }
        let enc = sealed.encryption;
        // Fsynced before the rename can publish it: the library copy is what a Move source is
        // checked against before it is deleted, so it must be on disk rather than in the page cache.
        original
            .flush()
            .map_err(|e| LifecycleError::Io(format!("fsync the original of {asset_id}: {e}")))?;
        tracing::debug!(
            asset_id = %asset_id,
            plaintext_size = enc.plaintext_size,
            "import: original encrypted"
        );
        self.stage(asset_id, ImportStage::Signing);

        // Still-derived sidecar metadata, from the decode pass above: the
        // header-derived `content_type`, pixel `dimensions`, the chromahash `lqip`, and the
        // signed thumbnail derivatives to persist once the asset's own files are durable. Each
        // generated derivative is encrypted under its own fresh nonce prefix as it is signed —
        // derivative bytes cross the network encrypted exactly like the original.
        //
        // Never fatal. A still this build cannot decode — or cannot decode *these bytes* of —
        // commits exactly as before: EXIF dimensions, no LQIP, no derivatives, and a
        // `DerivativeStatus` recording which reason applied so the gap is reportable rather
        // than silent.
        let PreparedStill {
            format,
            dimensions,
            lqip,
            derivatives,
            deferred_formats,
            status: derivative_status,
            not_decoded,
            preview_to_make,
        } = self.sign_still(
            still.derived(opts.previews),
            asset_id,
            album_id,
            &amk,
            &enc,
            existing_derivatives(&media_dir(&self.root, bucket), asset_id),
        )?;
        // Header-derived wherever the bytes name a still Capsule models; the extension table is
        // the fallback for everything else (video, unknown suffixes).
        let content_type = format.map_or_else(|| content_type_for(&ext), |f| f.mime().to_string());
        let derivative_status = video_derivatives_deferred(derivative_status, &content_type);

        // Sealing order (1) the prior head `H` is `None` on a create; (2) author + sign the
        // sidecar with `provenance_chain_hash = H`.
        let mut sidecar = SidecarV1 {
            sidecar_schema: SIDECAR_SCHEMA_V1,
            crypto_suite_id: CRYPTO_SUITE_ID,
            uuid: asset_id,
            hash: plaintext_hash,
            capture_timestamp: capture.time.to_string(),
            capture_tz: capture.tz,
            capture_source: Some(capture_source),
            capture_timestamp_user,
            import_timestamp: now_rfc3339(),
            content_type,
            dimensions,
            lqip,
            tags_user,
            tags_ai: Default::default(),
            caption,
            rating,
            // An importer-formed stack is written into the signed sidecar exactly as the
            // manual `set_stack_membership` path writes it, stamped with this device id +
            // now so it converges under the same `(ts, device_id)` LWW rule. A standalone
            // import leaves the register at its default, which is wire-absent — a sidecar for
            // an unstacked asset encodes byte-identically to one with no register at all.
            stack_membership: stack_membership_register(
                opts.stack.clone(),
                self.account.device.device_id,
            ),
            attached_to: self.attached_register(opts.attached_to),
            regions,
            cull,
            hidden,
            copied_from: None,
            camera_id: exif.camera_id,
            capture_settings: exif.capture_settings,
            media_subtype: exif.media_subtype,
            video: video.info,
            original_filename,
            source_times,
            device_id: self.account.device.device_id,
            session_id: Uuid::now_v7(),
            gps_capture,
            gps,
            gps_user,
            provenance_chain_hash: None,
            signed_by_user: None,
            signed_by_device: None,
            unknown: BTreeMap::new(),
            signature: None,
        };
        sidecar.sign(self.author(), self.device_signer.as_ref())?;

        // (3) Seal the sidecar into the metadata blob (fresh nonce folded into the blob key;
        // nothing to replace on a create); compute its content hash.
        let (metadata_blob, blob_key) = seal_metadata_blob(
            &amk,
            &asset_id,
            &sidecar.to_canonical_vec(),
            &mut Spent::new(AmkVersion(epoch)),
        )?;
        let metadata_blob_hash = blob_ciphertext_hash(&metadata_blob);

        // (4) Build + sign the manifest with `prior_provenance_hash = H` (None) and the
        // `metadata_blob_hash` from (3); append it as the new chain head.
        let core = ManifestCore {
            version: ASSET_MANIFEST_VERSION.into(),
            crypto_suite_id: CRYPTO_SUITE_ID,
            protocol_version: PROTOCOL_VERSION.into(),
            file_id: asset_id,
            album_id,
            amk_version: AmkVersion(epoch),
            ciphertext_hash: enc.ciphertext_hash,
            plaintext_size: enc.plaintext_size,
            chunk_size: enc.chunk_size,
            nonce_prefix: enc.nonce_prefix,
            key_commitment: enc.key_commitment,
            chunk_root: enc.chunk_root,
            key_mode: KeyMode::Derived,
            wrapped_file_key: None,
            key_epoch: None,
            sealed_epoch: None,
            departed: None,
            metadata_blob_hash: Some(metadata_blob_hash),
            metadata_key_commitment: blob_commitment(&metadata_blob),
            created_by_user: self.account.user_id,
            created_by_device: self.account.device.device_id,
            client_version: self.client_version.clone(),
            timestamp: now_rfc3339(),
            action: Action::Create,
            prior_provenance_hash: None,
            upgraded_from: None,
            checkpoint: None,
            unknown: Default::default(),
            retention_until: None,
        };
        let manifest = core.sign(self.device_signer.as_ref(), album.write_tier_signer()?)?;

        let mut chain = ProvenanceChain::new();
        chain
            .append(ProvenanceRecord::new(asset_id, manifest.clone(), None))
            .map_err(|e| LifecycleError::Cbor(format!("chain: {e}")))?;

        // Self-check: the asset must verify through the one chokepoint, and the sealed metadata
        // blob must round-trip to the signed sidecar and the committed hash, before we accept it.
        let authority = self.authority(&album_id)?;
        // Over the address the encryptor computed from every chunk it produced: the ciphertext
        // itself was never held.
        let outcome = verify_asset_hashed(
            &manifest,
            &enc.ciphertext_hash,
            &self.directory,
            authority,
            None,
        );
        if outcome != VerifyOutcome::Accept {
            return Err(LifecycleError::SelfVerify(outcome));
        }
        let binding = verify_metadata_binding(
            &manifest,
            &metadata_blob,
            &blob_key,
            &sidecar.to_canonical_vec(),
        );
        if binding != MetadataBinding::Bound {
            return Err(LifecycleError::MetadataUnbound(binding));
        }

        let asset = AssetState {
            asset_id,
            album_id,
            ext,
            capture_utc: bucket,
            chain,
            sidecar,
            metadata_blob: SealedMetadata::new(metadata_blob),
            // Kept in step with the register it is projected from; only an asset imported
            // before the register existed reaches `AssetState::stack` by any other route.
            stack: opts.stack.as_ref().map(StackPlacement::from_membership),
        };
        debug_assert_eq!(media_path, self.media_path(&asset));
        if std::mem::take(staged_album) {
            self.keep_staged_album(album_id)
                .map_err(|error| album_not_made(&album_id, &error))?;
            if let Err(error) = self.write_first_album_doc(album_id, None) {
                // Its keys and its name are on disk, and the next edit of it writes the record.
                // Making it again would leave two albums of one name.
                tracing::warn!(%album_id, %error, "import: the album has no label record yet");
            }
            tracing::info!(%album_id, "import: an album made for a folder");
        }
        let mut flushed = true;
        let relocated = matches!(original, SealedFrom::InPlace(_));
        match original {
            SealedFrom::Copy(staged, file) => {
                drop(file);
                if let Err(error) = self.write_staged_asset(&asset, OriginalToWrite::Staged(staged))
                {
                    self.keep_if_written(&asset);
                    return Err(error);
                }
            }
            SealedFrom::InPlace(held) => flushed = self.write_relocated_asset(&asset, &held)?,
        }
        // After the asset's own files, and deliberately: a derivative is regenerable, so a
        // failure to write one must never fail an import whose signed original is already
        // durable. `persist_derivatives` logs and continues rather than returning.
        let unwritten = self.persist_derivatives(&asset, &derivatives);
        let bytes = enc.plaintext_size as usize;
        if relocated {
            // Its chain is on disk, so the file is in the library whatever becomes of its rows. To
            // call it failed would tell the user that it is still where it was.
            let indexed = reach(Step::Index)
                .map_err(|e| LifecycleError::Io(e.to_string()))
                .and_then(|()| {
                    self.index_asset_with_original(&asset, bytes, OriginalOwner::Device)
                });
            if let Err(error) = indexed {
                tracing::error!(%asset_id, %error, "import: a relocated original has no index row; the next import or open writes it");
                self.note_missing_rows();
            }
        } else if let Err(error) = reach(Step::Index)
            .map_err(|e| LifecycleError::Io(e.to_string()))
            .and_then(|()| self.index_asset_with_original(&asset, bytes, OriginalOwner::Device))
        {
            self.keep_if_written(&asset);
            return Err(error);
        }

        // Move mode: release the source only after the durable, self-verified commit — unless
        // the caller defers release to its server-side verify-before-destroy gate,
        // where the source is the only copy until the *server* durably holds it.
        if opts.move_source && !opts.defer_source_release {
            if self.library.db.in_transaction() {
                // The index rows above are not durable until an enclosing batch commits, so the
                // source is not released from inside one: keeping it never loses data, and a
                // batch caller defers release anyway.
                tracing::warn!(
                    asset_id = %asset_id,
                    src = %src.display(),
                    "import: catalog batch still open; Move source kept rather than released \
                     before its index rows commit"
                );
            } else {
                let _ = fs::remove_file(src);
            }
        }

        self.assets.insert_written(asset);
        Ok(SignedImport {
            asset_id,
            derivatives: derivative_status,
            deferred_formats: deferred_formats as u32,
            preview_to_make: preview_to_make || unwritten.as_ref().is_some_and(|it| it.preview),
            pictures_not_written: unwritten.map(|it| it.reason),
            not_decoded,
            left_out,
            flushed,
            capture_source,
        })
    }

    /// Import a file on the signed path for a **streaming** import: identical to
    /// [`import_asset_with`](Self::import_asset_with) but with `defer_source_release` forced on,
    /// and returning the [`StreamedImport`] descriptor the streaming window drives its per-asset
    /// upload → verify → release step from. The local original (and any Move-mode source) is left
    /// in place — the [streaming executor](crate::import::execute_streaming) releases it only
    /// after the server's `durable` verdict + custody receipt clear the release gate.
    ///
    /// `opts` is what [`import_asset_with`](Self::import_asset_with) takes, the folded third-party
    /// exporter metadata included. That enrichment is written *inside the signed sidecar*:
    /// dropping it here would make a streamed Takeout import silently lossier than a bulk one,
    /// and the difference would be unrecoverable without re-importing.
    ///
    /// `asset_id` is a fresh id the caller minted, because it records the file under it first.
    #[tracing::instrument(
        skip_all,
        fields(album_id = %album_id, src = %src.display(), move_source = opts.move_source, enriched = opts.enrichment.is_some())
    )]
    pub fn import_asset_streaming(
        &mut self,
        asset_id: Uuid,
        album_id: Uuid,
        src: &Path,
        opts: SignedImportOptions,
    ) -> Result<StreamedImport> {
        let watched = watched_from_now(self.stage_observer());
        self.announce(asset_id, watched);
        let read = Staging::of(&self.root)
            .read(src, true)
            .map_err(|error| read_failed(src, error))
            .and_then(|staged| self.read_staged(staged, src, watched));
        self.import_read_streaming(asset_id, album_id, src, opts, read, true)
    }

    /// [`import_asset_streaming`](Self::import_asset_streaming) of a `src` that was `read` already.
    pub(crate) fn import_read_streaming(
        &mut self,
        asset_id: Uuid,
        album_id: Uuid,
        src: &Path,
        opts: SignedImportOptions,
        read: Result<ReadSource>,
        is_announced: bool,
    ) -> Result<StreamedImport> {
        let opts = SignedImportOptions {
            defer_source_release: true,
            ..opts
        };
        let move_source = opts.move_source;
        // Listed before the import commits: a process killed right after that has listed what the
        // next run is to release. An entry whose import never commits leaves the list then.
        if let Err(error) = self.list_streamed(&asset_id) {
            if is_announced {
                self.give_up(asset_id);
            }
            return Err(error);
        }
        let imported =
            self.import_read_asset(asset_id, album_id, src, &opts, read, is_announced)?;
        Ok(StreamedImport {
            asset_id,
            left_out: imported.left_out,
            capture_source: imported.capture_source,
            move_source: move_source.then(|| src.to_path_buf()),
        })
    }

    /// The addresses of the blobs a release of `asset_id`'s original waits on ([`release_blobs`]),
    /// as the asset stands now: a create the server refused is re-sealed during its upload, and
    /// its blobs change with it. Empty for an asset the workspace does not hold.
    pub(crate) fn release_blob_hashes(&self, asset_id: &Uuid) -> Vec<Hash32> {
        self.assets.get(asset_id).map_or_default(|asset| {
            release_blobs(asset)
                .iter()
                .map(|blob| blob.ciphertext_hash)
                .collect()
        })
    }

    /// Check that `src` and the library's copy of `asset_id` both still read back as the signed
    /// original: the half of [`release_move_source`](Self::release_move_source) that takes as
    /// long as reading the file twice.
    ///
    /// It runs before the server is asked, so the verdict that is acted on is seconds old
    /// however large the file is. What it checked is recorded as each file's identity, and
    /// [`ReadBackSource::release`] refuses if either has changed since.
    ///
    /// `Err` inside the `Ok` is the reason the source is kept: a library copy that is torn or
    /// missing, a source edited since it was imported, or a `src` that is the library copy
    /// itself. Deleting it could lose bytes nothing else holds, whatever the server says. It is kept
    /// too when the asset is in the trash, with which both copies go.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when the workspace does not hold `asset_id`.
    #[tracing::instrument(skip(self), fields(%asset_id, src = %src.display()))]
    pub fn read_back_move_source(
        &self,
        asset_id: Uuid,
        src: &Path,
    ) -> Result<std::result::Result<ReadBackSource, RetainReason>> {
        let asset = self
            .assets
            .get(&asset_id)
            .ok_or_else(|| LifecycleError::NotFound(format!("asset {asset_id}")))?;
        if self.is_trashed(&asset_id) {
            tracing::warn!("move release: the asset is in the trash; keeping the source");
            return Ok(Err(RetainReason::InTrash));
        }
        let media_path = self.media_path(asset);
        if is_same_file(src, &media_path) {
            tracing::warn!("move release: the source is the library copy itself; keeping it");
            return Ok(Err(RetainReason::ReadBackMismatch));
        }
        let signed = asset.sidecar.hash;
        // The identity is taken before the bytes are read, so a change made during the read
        // differs from it.
        let reads_back = |path: &Path| -> Option<FileIdentity> {
            let identity = FileIdentity::of(path).ok()?;
            let hash = hash::hash_reader(fs::File::open(path).ok()?).ok()?;
            (hash == signed).then_some(identity)
        };
        let Some(media) = reads_back(&media_path) else {
            tracing::warn!(
                media = %media_path.display(),
                "move release: the library copy does not read back as the signed original; keeping the source"
            );
            return Ok(Err(RetainReason::ReadBackMismatch));
        };
        let Some(source) = reads_back(src) else {
            tracing::warn!(
                "move release: the source no longer hashes to the signed original; keeping it"
            );
            return Ok(Err(RetainReason::ReadBackMismatch));
        };
        Ok(Ok(ReadBackSource {
            asset_id,
            copies: [(media_path, media), (src.to_path_buf(), source)],
            blobs: release_blobs(asset),
            verify_asset_accepted: self
                .verify(&asset_id)
                .is_ok_and(|outcome| outcome == VerifyOutcome::Accept)
                && self.chain_is_admitted(asset),
        }))
    }

    /// Delete a Move-mode `src` that the library holds as `asset_id` — only on server custody
    /// (invariant 7), and only when both copies still read back as the signed original.
    ///
    /// [`read_back_move_source`](Self::read_back_move_source), then [`ReadBackSource::release`].
    /// A caller whose verifier answers from facts fetched earlier runs the two itself and
    /// fetches between them.
    ///
    /// # Errors
    ///
    /// [`LifecycleError::NotFound`] when the workspace does not hold `asset_id`.
    pub fn release_move_source<V: StorageVerifier + ?Sized>(
        &self,
        verifier: &V,
        asset_id: Uuid,
        src: &Path,
    ) -> Result<ReleaseDecision> {
        Ok(match self.read_back_move_source(asset_id, src)? {
            Ok(source) => source.release(verifier),
            Err(reason) => ReleaseDecision::Retain(reason),
        })
    }
}

/// A Move source that read back as its asset's signed original, as did the library's copy, and
/// now waits only on the server ([`Workspace::read_back_move_source`]).
#[derive(Debug, Clone)]
pub struct ReadBackSource {
    asset_id: Uuid,
    /// The library's copy, then the source, each as it was when it was read back.
    copies: [(PathBuf, FileIdentity); 2],
    blobs: Vec<ReceiptExpectations>,
    verify_asset_accepted: bool,
}

impl ReadBackSource {
    /// The asset.
    #[must_use]
    pub fn asset_id(&self) -> Uuid {
        self.asset_id
    }

    /// The blobs the server must hold, as [`release_blobs`] declares them.
    #[must_use]
    pub fn blobs(&self) -> &[ReceiptExpectations] {
        &self.blobs
    }

    /// Delete the source if neither copy has changed since it was read back and `verifier`
    /// clears the gate ([`release_move_source`]).
    #[tracing::instrument(skip_all, fields(asset_id = %self.asset_id))]
    pub fn release<V: StorageVerifier + ?Sized>(self, verifier: &V) -> ReleaseDecision {
        for (path, identity) in &self.copies {
            let unchanged =
                FileIdentity::of(path).is_ok_and(|now| identity.difference(&now).is_none());
            if !unchanged {
                tracing::warn!(path = %path.display(), "move release: a copy changed since it was read back; keeping the source");
                return ReleaseDecision::Retain(RetainReason::ReadBackMismatch);
            }
        }
        let hashes: Vec<Hash32> = self.blobs.iter().map(|b| b.ciphertext_hash).collect();
        let decision = release_move_source(
            verifier,
            self.asset_id,
            &self.copies[1].0,
            &hashes,
            self.verify_asset_accepted,
        );
        match &decision {
            ReleaseDecision::Release => {
                tracing::info!("move release: source deleted on server custody");
            }
            ReleaseDecision::Retain(reason) => {
                tracing::info!(?reason, "move release: source kept");
            }
        }
        decision
    }
}

#[cfg(test)]
mod stream_tests;

#[cfg(test)]
mod stage_tests;

#[cfg(test)]
mod tests;
