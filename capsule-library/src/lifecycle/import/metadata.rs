//! What an import records of a photo: its date, place, name, caption, rating, labels and regions.
//!
//! Every part has one order of precedence, decided here and nowhere else. What is left out is told, in
//! [`Recorded::left_out`] and the log. The log keeps out the text of captions, labels and album titles,
//! of which it has sizes and counts at most. It can name the source by its path, and so the user's
//! folders and files. Nothing here has a key or writes.

use std::path::Path;

use capsule_core::metadata::crdt::{Counter, Lww, LwwLatest, OrSet, Stamp};
use capsule_core::sidecar::sidecar_v1::{CullFlag, Gps, GpsSource, StackMembership};
use capsule_core::sidecar::{
    CaptureSource, GpsCapture, MAX_CAPTION_BYTES, Region, Regions, SourceTimes, clean_file_name,
    normalize_label, write_region,
};
use jiff::Timestamp;
use uuid::Uuid;

use super::super::{SidecarEnrichment, now_rfc3339};
use super::CreateRequest;
use crate::exif::{ExifExtract, LeftOut, ResolvedCapture, resolve_timezone};
use crate::import::archive::FileTimes;

/// The sidecar `stack_membership` register an import starts life with.
///
/// A standalone import returns the **never-written** register, which is wire-absent — the
/// absent-key discipline every signed-struct field carries, and what keeps an unstacked
/// asset's sidecar bytes identical to one written before the register existed. A stacked
/// member returns the register with `membership` stamped `(now, device_id)`.
pub(super) fn stack_membership_register(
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
pub(super) fn folded_capture(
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
pub(super) fn folded_gps(embedded: Option<Gps>, folded: Option<&Gps>) -> Option<Gps> {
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

/// What an import records of a photo, each part taken from the place that goes first.
pub(super) struct Recorded {
    pub(super) capture: ResolvedCapture,
    pub(super) capture_source: CaptureSource,
    /// The user's correction of the capture time, in the library the photo comes from.
    pub(super) capture_timestamp_user: Lww<String>,
    pub(super) source_times: Option<SourceTimes>,
    pub(super) original_filename: Option<String>,
    pub(super) caption: Lww<String>,
    pub(super) rating: LwwLatest<u8>,
    pub(super) tags_user: OrSet<String>,
    pub(super) regions: Regions,
    pub(super) cull: Lww<CullFlag>,
    pub(super) hidden: Lww<bool>,
    pub(super) gps: Option<Gps>,
    pub(super) gps_capture: Option<GpsCapture>,
    /// The user's correction of the place, in the library the photo comes from.
    pub(super) gps_user: Lww<Option<Gps>>,
    /// What the file or its export says and the sidecar does not.
    pub(super) left_out: Vec<LeftOut>,
}

/// Resolve what is recorded of the photo that `req` imports: its file is dated `times`, says `exif` of
/// itself, and states `container_time` where it is a video. Each label gets its id from `counter`.
pub(super) fn resolve(
    req: &CreateRequest<'_>,
    times: FileTimes,
    exif: &ExifExtract,
    container_time: Option<ResolvedCapture>,
    device_id: Uuid,
    counter: &mut Counter,
) -> Recorded {
    let src = req.src;
    let asset_id = req.asset_id;
    let opts = req.opts;
    // A third-party import arrives with the adapter's folded exporter record. Its
    // capture time and GPS are *fallbacks* — the file's own EXIF wins wherever it yields a
    // value, which is the pipeline doc's precedence rule applied at the write site.
    let enrichment = opts.enrichment.as_ref();

    let (capture, capture_source, source_times) = when_taken(req, times, exif, container_time);
    let (gps, gps_capture) = where_taken(asset_id, exif, enrichment);
    let original_filename = own_name(src, enrichment);

    // The caption, rating and labels: the exporter's where it has one, because the user typed
    // it there, else what another program wrote in the file (metadata doc, Embedded Text).
    // Labels of both are kept. Each register is stamped `(now, device_id)` exactly as the
    // `stack_membership` register is, so a later edit on any device converges under the same
    // LWW rule; each label gets its own `add_id` so it stays individually removable. With
    // none of them every register stays at its default, which is wire-absent.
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
                let add_id = counter.issue();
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
            region.labels.add(label, counter.issue());
        }
        let mut register = Lww::new();
        write_region(&mut register, Some(region), stamp.clone());
        regions.insert(Uuid::now_v7(), register);
    }
    let labelled = tags_user.value();
    for keyword in embedded.keywords.iter().filter(|k| !labelled.contains(*k)) {
        tags_user.add(keyword.clone(), counter.issue());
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
    Recorded {
        capture,
        capture_source,
        capture_timestamp_user,
        source_times,
        original_filename,
        caption,
        rating,
        tags_user,
        regions,
        cull,
        hidden,
        gps,
        gps_capture,
        gps_user,
        left_out,
    }
}

/// When the photo was taken, what says so, and the dates of its file where those are the user's.
fn when_taken(
    req: &CreateRequest<'_>,
    times: FileTimes,
    exif: &ExifExtract,
    container_time: Option<ResolvedCapture>,
) -> (ResolvedCapture, CaptureSource, Option<SourceTimes>) {
    let asset_id = req.asset_id;
    let opts = req.opts;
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
        resolve_timezone(exif),
        enrichment.and_then(|e| {
            let capture = e.capture_time.clone()?;
            let source = folded_source(&capture, e.capture_time_stand_in);
            Some((capture, source))
        }),
        container_time,
        source_times.as_ref(),
        now,
    );
    (capture, capture_source, source_times)
}

/// Where the photo was taken, and what its camera noted of that fix.
fn where_taken(
    asset_id: Uuid,
    exif: &ExifExtract,
    enrichment: Option<&SidecarEnrichment>,
) -> (Option<Gps>, Option<GpsCapture>) {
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
    (gps, gps_capture)
}

/// The name the original is recorded under.
fn own_name(src: &Path, enrichment: Option<&SidecarEnrichment>) -> Option<String> {
    // The source's own name, unless whoever handed the file over knows a truer one.
    match enrichment.and_then(|e| e.original_filename.as_deref()) {
        Some(name) => clean_file_name(name),
        None => src
            .file_name()
            .and_then(|name| clean_file_name(&name.to_string_lossy())),
    }
}
