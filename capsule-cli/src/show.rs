//! `capsule show` — what an imported asset's signed sidecar actually records.
//!
//! The importer folds a third-party export's caption, favourite, album membership, capture
//! time and GPS into each asset's **signed** sidecar, and every one of those mappings
//! is lossy by design: a favourite becomes five stars, an album becomes a tag. Nothing in the
//! CLI printed the result back, so a user could not check a mapping they might disagree with
//! until correcting it cost a signed `metadata-update` per asset — and the migration guide had
//! to say so instead of instructing the check. This verb is that check.
//!
//! It reads the sidecar and the provenance chain off [`Workspace::asset`], the place name off the
//! catalog's cache, and writes nothing of
//! its own; the only write on its path is the default-album resolution every library verb
//! shares when it opens the workspace. No other index is queried. The shape mirrors `cull.rs` — a
//! selector → [`resolve`] → [`collect`] into a plain [`AssetView`] → [`crate::info::render`] — so the
//! projection and the rendering are unit-testable without a `clap` round trip or a spawned
//! binary.
//!
//! ## Naming an asset
//!
//! Nothing `capsule import` prints is an asset id, but a user following the migration guide
//! already holds the **source hashes** from its spot-hash step, and Capsule imports bytes
//! unchanged — so the sidecar's `hash` is the source file's SHA-256. The positional therefore
//! accepts either an asset id or a hex prefix of that hash (at least [`MIN_HASH_PREFIX`]
//! characters); a prefix matching several assets is refused with the count rather than
//! guessed at. There is no source-filename arm because the sidecar stores no filename.
//!
//! Every absent field is printed, as *not set* or *not recorded*, rather than omitted: an absent
//! caption is a fact the user came to verify, not a row to hide. A fix is printed with its datum, because a
//! GCJ-02 coordinate is stored verbatim and would otherwise read as WGS-84.
//!
//! The capture time and fix printed are the **effective** ones — a user's correction when one
//! is recorded. A corrected asset also prints the as-imported value on the row after it, so
//! what the original said stays visible beside what the user chose.
//!
//! With `--json` the same view prints as one [`ShowReport`] document, an absent value as
//! `null`, together with the provenance chain record by record ([`history`]) where the text
//! rows print only its length. The library browser's history pane lists the same entries.

use capsule_core::crypto::provenance::Action as ProvenanceAction;
use capsule_core::domain::{CaptureTzSource, GpsDatum};
use capsule_core::sidecar::gps_capture::{
    AccuracyKind, DatumAmbiguity, HeightReference, NorthReference,
};
use capsule_core::sidecar::info::AssetInfo;
use capsule_core::sidecar::{
    CameraId, CaptureSettings, CaptureSource, CaptureTz, CullFlag, Gps, GpsCapture, GpsSource,
    MediaSubtype, SourceTimes, StackRole, VideoInfo,
};
use capsule_library::lifecycle::{AssetState, AttachedFile, Workspace};
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

use crate::edit::FixReport;
use crate::places::PlaceReport;

/// The shortest hash prefix the selector accepts. Eight hex digits is 32 bits — ample against
/// a personal library, and short enough to type from a `shasum` listing.
pub const MIN_HASH_PREFIX: usize = 8;

/// What is said beside an asset a newer version wrote. It is not damaged, and no text says so.
pub const MADE_BY_NEWER: &str = "made by a newer version of Capsule";

/// What follows [`MADE_BY_NEWER`]: what this version does with the asset, and the way out.
pub const NEWER_VERSION_ADVICE: &str =
    "It is kept as it is, and this version cannot edit it. Update Capsule to edit it.";

/// Why a selector did not resolve to exactly one asset.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ShowError {
    /// Neither an asset id nor a hash prefix matched anything in the library.
    ///
    /// The `Display` strings on this enum are developer-facing (the selector and the count,
    /// nothing else); the user sees [`describe_error`]'s sentence.
    #[error("unknown: {0}")]
    UnknownAsset(String),
    /// A hash prefix matched more than one asset. Refused rather than guessed: printing the
    /// wrong asset's metadata under a selector the user believes is unique would defeat the
    /// verification this command exists for.
    #[error("ambiguous: {selector} ({count})")]
    Ambiguous {
        /// The prefix as given.
        selector: String,
        /// How many assets share it.
        count: usize,
    },
    /// A newer version of Capsule wrote the asset, and this one cannot read it.
    #[error("newer version: {0}")]
    NewerVersion(Uuid),
    /// The selector is neither a UUID nor a long-enough hex prefix.
    #[error("invalid: {0}")]
    InvalidSelector(String),
}

/// A location fix as the sidecar stores it: coordinates in their own datum, plus where the
/// fix came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fix {
    /// Latitude, in `datum`.
    pub lat: f64,
    /// Longitude, in `datum`.
    pub lon: f64,
    /// Provenance of the fix.
    pub source: GpsSource,
    /// The datum the coordinates are expressed in — stored verbatim, never converted.
    pub datum: GpsDatum,
}

impl From<&Gps> for Fix {
    fn from(gps: &Gps) -> Self {
        Self {
            lat: gps.lat,
            lon: gps.lon,
            source: gps.source,
            datum: gps.datum,
        }
    }
}

/// The sidecar projection `capsule show` prints — a plain value so the rendering can be
/// tested against a hand-built one and the collection against a real [`AssetState`].
#[derive(Debug, Clone, PartialEq)]
pub struct AssetView {
    /// The asset id.
    pub asset_id: Uuid,
    /// The owning album.
    pub album_id: Uuid,
    /// The closed content-type string the importer derived from the extension.
    pub content_type: String,
    /// The plaintext SHA-256, lowercase hex — the same digest `shasum -a 256` prints for the
    /// source file.
    pub hash: String,
    /// Pixel dimensions, when EXIF carried them.
    pub dimensions: Option<(u32, u32)>,
    /// The name the original had when it entered the library.
    pub original_filename: Option<String>,
    /// The dates the file had when it entered the library.
    pub source_times: Option<SourceTimes>,
    /// The kind of capture, when it is not an ordinary one.
    pub media_subtype: Option<MediaSubtype>,
    /// What the container of a video says of it.
    pub video: Option<VideoInfo>,
    /// The camera body.
    pub camera: Option<CameraId>,
    /// The lens and the exposure.
    pub capture_settings: Option<CaptureSettings>,
    /// The capture time the asset is dated by, RFC 3339: the user's correction when one is
    /// recorded, else the as-imported value.
    pub capture_timestamp: String,
    /// The as-imported capture time, present only when a user correction overrides it.
    pub capture_timestamp_imported: Option<String>,
    /// How the as-imported capture time got its offset.
    pub capture_tz: Option<CaptureTz>,
    /// What the as-imported capture time was taken from.
    pub capture_source: Option<CaptureSource>,
    /// The signed import instant, RFC 3339.
    pub import_timestamp: String,
    /// The caption register's current value.
    pub caption: Option<String>,
    /// The rating register's current value (0–5).
    pub rating: Option<u8>,
    /// User tags, sorted.
    pub tags_user: Vec<String>,
    /// AI tag texts, sorted and deduplicated across model versions.
    pub tags_ai: Vec<String>,
    /// The effective fix, when any: the user's location edit when one is recorded (which may
    /// be "no location"), else the as-imported fix.
    pub gps: Option<Fix>,
    /// Whether a user location edit is recorded, so [`gps_imported`](Self::gps_imported) is
    /// shown beside it.
    pub location_edited: bool,
    /// The as-imported fix, when any.
    pub gps_imported: Option<Fix>,
    /// What the camera recorded about the as-imported fix (altitude, accuracy, GPS time,
    /// direction, datum ambiguity), when it recorded any.
    pub gps_capture: Option<GpsCapture>,
    /// The cached name of where it was taken, in the languages the caller of [`collect`] chose.
    pub place: Option<PlaceReport>,
    /// The culling flag (a never-written register reads as `Neutral`).
    pub cull: CullFlag,
    /// Whether the asset is hidden from default views.
    pub hidden: bool,
    /// Whether the asset is currently in trash — [`Workspace::is_trashed`], the chain replay
    /// the workspace itself applies.
    pub in_trash: bool,
    /// Whether the original is on this device ([`Workspace::has_original`]).
    pub original_here: bool,
    /// Stack placement, when the asset is a stack member: `(stack_id, role)`.
    pub stack: Option<(Uuid, StackRole)>,
    /// The photo it is attached to, when it is another program's file beside one.
    pub attached_to: Option<Uuid>,
    /// The files attached to it, the older versions of each included.
    pub attached_files: Vec<AttachedFile>,
    /// Whether a display placeholder (LQIP) is stored.
    pub lqip: bool,
    /// The facts of the info page, in its order: what the text of `capsule show` and the
    /// library browser word.
    pub info: AssetInfo,
}

/// Resolve `selector` — an asset id, or a hex prefix of an asset's content hash — to exactly
/// one asset of `ws`.
#[tracing::instrument(skip(ws))]
pub fn resolve(ws: &Workspace, selector: &str) -> Result<Uuid, ShowError> {
    if let Ok(id) = Uuid::parse_str(selector.trim())
        && ws.asset(&id).is_none()
        && ws.newer_assets().contains(&id)
    {
        return Err(ShowError::NewerVersion(id));
    }
    let candidates = ws
        .asset_ids()
        .into_iter()
        .filter_map(|id| ws.asset(&id).map(|asset| (id, asset.sidecar.hash.to_hex())));
    resolve_among(candidates, selector)
}

/// [`resolve`] over an explicit `(asset id, content hash hex)` listing, so the arms are
/// testable against hand-built candidates.
///
/// A UUID is tried first; if no candidate carries that id and the text also qualifies as a
/// hash prefix (a 32-hex-digit hash prefix parses as a bare UUID), the prefix arm runs before
/// the id is reported unknown.
pub fn resolve_among(
    candidates: impl IntoIterator<Item = (Uuid, String)>,
    selector: &str,
) -> Result<Uuid, ShowError> {
    let selector = selector.trim();
    let as_id = Uuid::parse_str(selector).ok();
    let prefix = selector.to_ascii_lowercase();
    let as_prefix =
        prefix.len() >= MIN_HASH_PREFIX && prefix.bytes().all(|b| b.is_ascii_hexdigit());

    let mut by_prefix: Vec<Uuid> = Vec::new();
    for (id, hash) in candidates {
        if as_id == Some(id) {
            tracing::debug!(asset_id = %id, "show: selector resolved as an asset id");
            return Ok(id);
        }
        if as_prefix && hash.starts_with(&prefix) {
            by_prefix.push(id);
        }
    }

    if !as_prefix {
        return Err(if as_id.is_some() {
            ShowError::UnknownAsset(selector.to_owned())
        } else {
            ShowError::InvalidSelector(selector.to_owned())
        });
    }
    tracing::debug!(
        prefix = %prefix,
        matches = by_prefix.len(),
        "show: selector matched as a hash prefix"
    );
    match by_prefix.as_slice() {
        [] => Err(ShowError::UnknownAsset(selector.to_owned())),
        [id] => Ok(*id),
        many => Err(ShowError::Ambiguous {
            selector: selector.to_owned(),
            count: many.len(),
        }),
    }
}

/// Project a managed asset's in-memory state onto the view. Reads the signed sidecar and the
/// provenance chain only; `place` is the cached name of its location, in the languages the caller
/// chose. `None` for an id the workspace does not manage.
#[must_use]
pub fn collect(ws: &Workspace, asset_id: &Uuid, place: Option<PlaceReport>) -> Option<AssetView> {
    let mut view = collect_alone(ws, asset_id, place)?;
    view.attached_files = ws.attached_files(asset_id);
    Some(view)
}

/// [`collect`] without the attached files. Finding those goes through the whole library, which a
/// caller that does this for every photo cannot afford.
pub(crate) fn collect_alone(
    ws: &Workspace,
    asset_id: &Uuid,
    place: Option<PlaceReport>,
) -> Option<AssetView> {
    let asset: &AssetState = ws.asset(asset_id)?;
    let info = ws.asset_info(asset_id, place.as_ref().map(|place| place.label.clone()))?;
    let sidecar = &asset.sidecar;
    let mut tags_user: Vec<String> = sidecar.tags_user.value().into_iter().collect();
    tags_user.sort();
    let mut tags_ai: Vec<String> = sidecar
        .tags_ai
        .value()
        .into_iter()
        .map(|tag| tag.tag)
        .collect();
    tags_ai.sort();
    tags_ai.dedup();

    Some(AssetView {
        asset_id: asset.asset_id,
        album_id: asset.album_id,
        content_type: sidecar.content_type.clone(),
        hash: sidecar.hash.to_hex(),
        dimensions: sidecar.dimensions.as_ref().map(|d| (d.width, d.height)),
        original_filename: sidecar.original_filename.clone(),
        source_times: sidecar.source_times.clone(),
        media_subtype: sidecar.media_subtype,
        video: sidecar.video.clone(),
        camera: sidecar.camera_id.clone(),
        capture_settings: sidecar.capture_settings.clone(),
        capture_timestamp: sidecar.effective_capture_timestamp().to_owned(),
        capture_timestamp_imported: sidecar
            .capture_timestamp_user
            .get()
            .map(|_| sidecar.capture_timestamp.clone()),
        capture_tz: sidecar.capture_tz.clone(),
        capture_source: sidecar.capture_source,
        import_timestamp: sidecar.import_timestamp.clone(),
        caption: sidecar.caption.get().cloned(),
        rating: sidecar.rating.get().copied(),
        tags_user,
        tags_ai,
        gps: sidecar.effective_gps().map(Fix::from),
        location_edited: sidecar.gps_user.get().is_some(),
        gps_imported: sidecar.gps.as_ref().map(Fix::from),
        gps_capture: sidecar.gps_capture.clone(),
        place,
        cull: sidecar.cull.get().copied().unwrap_or_default(),
        hidden: sidecar.hidden.get().copied().unwrap_or(false),
        in_trash: ws.is_trashed(asset_id),
        original_here: ws.has_original(asset_id),
        stack: sidecar
            .stack_membership
            .get()
            .and_then(Option::as_ref)
            .map(|m| (m.stack_id, m.role)),
        attached_to: ws.photo_of(asset_id),
        attached_files: Vec::new(),
        lqip: sidecar.lqip.is_some(),
        info,
    })
}

/// One signed record of an asset's provenance chain, as `capsule show --json` and the library
/// browser's history pane list it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryEntry {
    /// The record's self-asserted write time, RFC 3339 as signed.
    pub timestamp: String,
    /// The lifecycle action, as the manifest spells it (`create`, `metadata-update`, …).
    pub action: &'static str,
    /// The device that signed the record.
    pub device: Uuid,
    /// The client that wrote it.
    pub client_version: String,
    /// The trash deadline a `delete` record sets.
    pub retention_until: Option<String>,
}

/// The manifest's spelling of a provenance action.
#[must_use]
pub const fn action_name(action: ProvenanceAction) -> &'static str {
    match action {
        ProvenanceAction::Create => "create",
        ProvenanceAction::Replace => "replace",
        ProvenanceAction::Delete => "delete",
        ProvenanceAction::MetadataUpdate => "metadata-update",
        ProvenanceAction::DerivativeAdd => "derivative-add",
        ProvenanceAction::DerivativeReplace => "derivative-replace",
        ProvenanceAction::TrashRestore => "trash-restore",
    }
}

/// An asset's provenance chain, oldest record first.
#[must_use]
pub fn history(asset: &AssetState) -> Vec<HistoryEntry> {
    asset
        .chain
        .records()
        .iter()
        .map(|record| {
            let core = &record.manifest.core;
            HistoryEntry {
                timestamp: core.timestamp.clone(),
                action: action_name(core.action),
                device: core.created_by_device,
                client_version: core.client_version.clone(),
                retention_until: core.retention_until.clone(),
            }
        })
        .collect()
}

/// Pixel dimensions as `--json` prints them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DimensionsReport {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

/// Where the offset of the as-imported capture time came from, as `--json` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CaptureTzReport {
    /// `offset_exif`, `gps_lookup` or `floating`.
    pub source: CaptureTzSource,
    /// The IANA time zone at the original's fix, when it was looked up.
    pub zone: Option<String>,
}

impl From<&CaptureTz> for CaptureTzReport {
    fn from(tz: &CaptureTz) -> Self {
        Self {
            source: tz.source,
            zone: tz.zone.clone(),
        }
    }
}

/// The dates of the source file as `--json` prints them: RFC 3339, without an offset where an
/// archive gave none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceTimesReport {
    /// When it was last modified.
    pub modified: Option<String>,
    /// When it was created where it was imported from.
    pub created: Option<String>,
}

impl From<&SourceTimes> for SourceTimesReport {
    fn from(times: &SourceTimes) -> Self {
        Self {
            modified: times.modified.clone(),
            created: times.created.clone(),
        }
    }
}

/// What a video's container says as `--json` prints it; a value it does not state is `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VideoReport {
    /// The codec, as the container names it: `hvc1`, `V_VP9` or `MJPG`.
    pub codec: Option<String>,
    /// Frames per second, a numerator and a denominator.
    pub frame_rate: Option<[u32; 2]>,
    /// How long it plays, in milliseconds.
    pub duration_ms: Option<u64>,
}

impl From<&VideoInfo> for VideoReport {
    fn from(video: &VideoInfo) -> Self {
        Self {
            codec: video.codec.clone(),
            frame_rate: video.frame_rate,
            duration_ms: video.duration_ms,
        }
    }
}

/// The camera body as `--json` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CameraReport {
    /// The model.
    pub model: String,
    /// The serial number; `null` when the original records none.
    pub serial: Option<String>,
}

impl From<&CameraId> for CameraReport {
    fn from(camera: &CameraId) -> Self {
        Self {
            model: camera.model.clone(),
            serial: Some(camera.serial.clone()).filter(|serial| !serial.is_empty()),
        }
    }
}

/// The lens and the exposure as `--json` prints them. A pair is a numerator and a denominator,
/// as the original stores it; a value it does not record is `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CaptureSettingsReport {
    /// The camera's maker.
    pub camera_make: Option<String>,
    /// The lens's maker.
    pub lens_make: Option<String>,
    /// The lens model.
    pub lens_model: Option<String>,
    /// The focal length in millimetres.
    pub focal_length: Option<[u32; 2]>,
    /// The focal length on a 35 mm frame, in millimetres.
    pub focal_length_35mm: Option<u32>,
    /// The f-number.
    pub f_number: Option<[u32; 2]>,
    /// The exposure time in seconds.
    pub exposure_time: Option<[u32; 2]>,
    /// The sensitivity.
    pub iso: Option<u32>,
    /// The exposure bias in EV.
    pub exposure_bias: Option<[i32; 2]>,
    /// Whether the flash fired.
    pub flash_fired: Option<bool>,
}

impl From<&CaptureSettings> for CaptureSettingsReport {
    fn from(settings: &CaptureSettings) -> Self {
        Self {
            camera_make: settings.camera_make.clone(),
            lens_make: settings.lens_make.clone(),
            lens_model: settings.lens_model.clone(),
            focal_length: settings.focal_length,
            focal_length_35mm: settings.focal_length_35mm,
            f_number: settings.f_number,
            exposure_time: settings.exposure_time,
            iso: settings.iso,
            exposure_bias: settings.exposure_bias,
            flash_fired: settings.flash_fired,
        }
    }
}

/// The as-imported fix's capture metadata as `--json` prints it; a value the camera did not
/// record is `null`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GpsCaptureReport {
    /// Altitude in metres, above (positive) or below its reference surface.
    pub altitude_m: Option<f64>,
    /// `MSL` (mean sea level) or `ellipsoid`.
    pub altitude_ref: Option<&'static str>,
    /// Horizontal accuracy radius in metres.
    pub accuracy_m: Option<f64>,
    /// What the radius means: `bound`, `one-sigma`, `cep50` or `unspecified`.
    pub accuracy_kind: Option<&'static str>,
    /// The GPS receiver's UTC time of the fix, RFC 3339.
    pub gps_time: Option<String>,
    /// The direction the camera faced, degrees clockwise from north.
    pub direction_deg: Option<f64>,
    /// `true` or `magnetic` north; `null` when the camera did not say.
    pub direction_ref: Option<&'static str>,
    /// The file named no datum and the fix lies inside China, so the pin may be offset (it
    /// may be GCJ-02 stored as WGS-84).
    pub datum_approximate: bool,
}

impl From<&GpsCapture> for GpsCaptureReport {
    fn from(capture: &GpsCapture) -> Self {
        Self {
            altitude_m: capture.alt.as_ref().map(|a| a.m),
            altitude_ref: capture.alt.as_ref().map(|a| match a.reference {
                HeightReference::Msl => "MSL",
                HeightReference::Ellipsoid => "ellipsoid",
            }),
            accuracy_m: capture.accuracy.as_ref().map(|a| a.m),
            accuracy_kind: capture.accuracy.as_ref().map(|a| match a.kind {
                AccuracyKind::Bound => "bound",
                AccuracyKind::OneSigma => "one-sigma",
                AccuracyKind::Cep50 => "cep50",
                AccuracyKind::Unspecified => "unspecified",
            }),
            gps_time: capture.gps_time.clone(),
            direction_deg: capture.direction.as_ref().map(|d| d.deg),
            direction_ref: capture
                .direction
                .as_ref()
                .and_then(|d| d.reference)
                .map(|north| match north {
                    NorthReference::True => "true",
                    NorthReference::Magnetic => "magnetic",
                }),
            datum_approximate: matches!(
                capture.datum_ambiguity,
                Some(DatumAmbiguity::PossiblyGcj02)
            ),
        }
    }
}

/// A stack placement as `--json` prints it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StackReport {
    /// The stack id.
    pub stack_id: Uuid,
    /// `primary`, `member` or `proxy`.
    pub role: &'static str,
}

impl From<(Uuid, StackRole)> for StackReport {
    fn from((stack_id, role): (Uuid, StackRole)) -> Self {
        Self {
            stack_id,
            role: stack_role_name(role),
        }
    }
}

/// A file attached to a photo as `--json` prints it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttachedFileReport {
    /// The asset id.
    pub asset_id: Uuid,
    /// The name it had when it entered the library.
    pub original_filename: Option<String>,
    /// Whether it is the newest version of the files of its name.
    pub current: bool,
}

impl From<&AttachedFile> for AttachedFileReport {
    fn from(file: &AttachedFile) -> Self {
        Self {
            asset_id: file.asset_id,
            original_filename: file.name.clone(),
            current: file.current,
        }
    }
}

/// What `capsule show --json` prints: every [`AssetView`] field, with an absent value as `null`
/// rather than left out, and the provenance chain
/// record by record.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShowReport {
    /// The asset id.
    pub asset_id: Uuid,
    /// The owning album.
    pub album_id: Uuid,
    /// The content-type string.
    pub content_type: String,
    /// The plaintext SHA-256, lowercase hex.
    pub hash: String,
    /// Pixel dimensions, when EXIF carried them.
    pub dimensions: Option<DimensionsReport>,
    /// The name the original had when it entered the library.
    pub original_filename: Option<String>,
    /// The dates the file had when it entered the library, which are not when it was taken;
    /// `null` when it had none.
    pub source_times: Option<SourceTimesReport>,
    /// `screenshot` or `screen_recording`; `null` for an ordinary capture.
    pub media_subtype: Option<MediaSubtype>,
    /// The codec, frame rate and duration a video's container states; `null` for a still.
    pub video: Option<VideoReport>,
    /// The camera body, as the original's EXIF names it.
    pub camera: Option<CameraReport>,
    /// The lens and the exposure, as the original's EXIF records them.
    pub capture_settings: Option<CaptureSettingsReport>,
    /// The effective capture time, RFC 3339, without an offset when nobody recorded one.
    pub capture_timestamp: String,
    /// The as-imported capture time, beside a user correction only.
    pub capture_timestamp_imported: Option<String>,
    /// How the as-imported capture time got its offset; `null` when it is not the original's own.
    pub capture_tz: Option<CaptureTzReport>,
    /// What the as-imported capture time was taken from: `embedded`, `exporter`, `container`,
    /// `filesystem` or `import_clock`. The last two only stand in for a time nobody knows.
    pub capture_source: Option<CaptureSource>,
    /// The signed import instant, RFC 3339.
    pub import_timestamp: String,
    /// The caption.
    pub caption: Option<String>,
    /// The rating (0–5).
    pub rating: Option<u8>,
    /// User tags, sorted.
    pub tags_user: Vec<String>,
    /// AI tag texts, sorted and deduplicated.
    pub tags_ai: Vec<String>,
    /// The effective location.
    pub location: Option<FixReport>,
    /// Whether a user location edit is recorded.
    pub location_edited: bool,
    /// The as-imported location, which an edit never overwrites.
    pub location_imported: Option<FixReport>,
    /// What the camera recorded about `location_imported` beyond its position. It qualifies the
    /// as-imported fix only: `location` too while no user edit is recorded, never a pin the user
    /// set or cleared.
    pub location_imported_capture: Option<GpsCaptureReport>,
    /// The name of the effective location, from this device's place-name cache; `null` until
    /// `capsule places names` has run, and for a hidden or trashed asset.
    pub place: Option<PlaceReport>,
    /// `pick`, `neutral` or `reject`.
    pub cull: &'static str,
    /// Hidden from default views.
    pub hidden: bool,
    /// Currently in trash.
    pub in_trash: bool,
    /// Whether the original is on this device; `false` when only a server holds it.
    pub original_here: bool,
    /// The stack placement, when the asset is a stack member.
    pub stack: Option<StackReport>,
    /// The photo it is attached to, when it is another program's file beside one.
    pub attached_to: Option<Uuid>,
    /// The files attached to it by their names, the newest version of each first. Those in the
    /// trash are left out.
    pub attached_files: Vec<AttachedFileReport>,
    /// Whether a display placeholder is stored.
    pub lqip: bool,
    /// Whether a newer version of Capsule wrote it, so this one shows it and refuses to edit it.
    pub newer_version: bool,
    /// The provenance chain, oldest record first: one entry per signed record.
    pub history: Vec<HistoryEntry>,
    /// The info page every client shows: the facts above in its sections and order, in metric
    /// units, with *not set* told apart from *not recorded*.
    pub info: AssetInfo,
}

impl ShowReport {
    /// The report for `view`, with `history` as its provenance chain.
    #[must_use]
    pub fn new(view: &AssetView, history: Vec<HistoryEntry>) -> Self {
        Self {
            asset_id: view.asset_id,
            album_id: view.album_id,
            content_type: view.content_type.clone(),
            hash: view.hash.clone(),
            dimensions: view
                .dimensions
                .map(|(width, height)| DimensionsReport { width, height }),
            original_filename: view.original_filename.clone(),
            source_times: view.source_times.as_ref().map(SourceTimesReport::from),
            media_subtype: view.media_subtype,
            video: view.video.as_ref().map(VideoReport::from),
            camera: view.camera.as_ref().map(CameraReport::from),
            capture_settings: view
                .capture_settings
                .as_ref()
                .map(CaptureSettingsReport::from),
            capture_timestamp: view.capture_timestamp.clone(),
            capture_timestamp_imported: view.capture_timestamp_imported.clone(),
            capture_tz: view.capture_tz.as_ref().map(CaptureTzReport::from),
            capture_source: view.capture_source,
            import_timestamp: view.import_timestamp.clone(),
            caption: view.caption.clone(),
            rating: view.rating,
            tags_user: view.tags_user.clone(),
            tags_ai: view.tags_ai.clone(),
            location: view.gps.map(FixReport::from),
            location_edited: view.location_edited,
            location_imported: view.gps_imported.map(FixReport::from),
            location_imported_capture: view.gps_capture.as_ref().map(GpsCaptureReport::from),
            place: view.place.clone(),
            cull: cull_name(view.cull),
            hidden: view.hidden,
            in_trash: view.in_trash,
            original_here: view.original_here,
            stack: view.stack.map(StackReport::from),
            attached_to: view.attached_to,
            attached_files: view.attached_files.iter().map(Into::into).collect(),
            lqip: view.lqip,
            newer_version: false,
            history,
            info: view.info.clone(),
        }
    }
}

/// The `--json` report for `view`, of an asset in `ws`, with its provenance chain. `None` for an
/// asset the workspace does not manage.
#[must_use]
pub fn report(ws: &Workspace, view: &AssetView) -> Option<ShowReport> {
    let history = history(ws.asset(&view.asset_id)?);
    tracing::debug!(
        asset_id = %view.asset_id,
        records = history.len(),
        "show: report collected"
    );
    Some(ShowReport {
        newer_version: ws.newer_assets().contains(&view.asset_id),
        ..ShowReport::new(view, history)
    })
}

/// A human-readable reason for a [`ShowError`], for the failure line.
pub fn describe_error(error: &ShowError) -> String {
    match error {
        ShowError::UnknownAsset(selector) => {
            format!("No asset in this library matches {selector}.")
        }
        ShowError::Ambiguous { selector, count } => format!(
            "{selector} matches {count} assets; give more of the hash, or the full asset id."
        ),
        ShowError::NewerVersion(id) => {
            format!("Asset {id} was {MADE_BY_NEWER}. {NEWER_VERSION_ADVICE}")
        }
        ShowError::InvalidSelector(selector) => format!(
            "{selector} is neither an asset id nor a hex prefix of at least {MIN_HASH_PREFIX} \
             characters of a content hash."
        ),
    }
}

pub(crate) const fn gps_source_name(source: GpsSource) -> &'static str {
    match source {
        GpsSource::Exif => "EXIF",
        GpsSource::Manual => "manual",
        GpsSource::Derived => "derived",
    }
}

pub(crate) const fn gps_datum_name(datum: GpsDatum) -> &'static str {
    match datum {
        GpsDatum::Wgs84 => "WGS-84",
        GpsDatum::Gcj02 => "GCJ-02",
    }
}

pub(crate) const fn stack_role_name(role: StackRole) -> &'static str {
    match role {
        StackRole::Primary => "primary",
        StackRole::Member => "member",
        StackRole::Proxy => "proxy",
    }
}

const fn cull_name(flag: CullFlag) -> &'static str {
    match flag {
        CullFlag::Pick => "pick",
        CullFlag::Neutral => "neutral",
        CullFlag::Reject => "reject",
    }
}

#[cfg(test)]
mod tests;
