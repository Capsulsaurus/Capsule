//! What identical files of a run share, and the metadata a file takes from its exporter's records.
//!
//! One of the copies is imported. It takes what the records of the others add and the earliest date
//! any of them has, and the others are known by the asset it became. Nothing here writes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use capsule_core::crypto::hash::Hash32;
use capsule_core::domain::{CaptureTime, MemberRole};
use capsule_core::sidecar::SourceTimes;
use jiff::Timestamp;
use uuid::Uuid;

use crate::import::archive::FileTimes;
use crate::import::enrichment::{Embedded, SourceMetadataIndex, sidecar_enrichment};
use crate::import::importers::ExtractedMetadata;
use crate::import::planner::{Holder, ImportActionPlan, ImportDecision, identifies_photo};
use crate::lifecycle::{ReadSource, SidecarEnrichment, Workspace};

/// The signed-sidecar enrichment for one member path, with the fold decision logged.
///
/// The single place a [`SourceMetadataIndex`] is turned into a [`SidecarEnrichment`], shared by
/// this executor and the [streaming window](crate::import::streaming) so a *streamed*
/// third-party import writes exactly what a bulk one does. A path the index does not cover, or a record that folds to nothing, yields
/// [`None`] — the untouched write path.
///
/// `primary` is what the primary file of the candidate says of itself, where that goes before the
/// record of `path`, another file of it.
pub(crate) fn member_enrichment(
    copies: &RunCopies<'_>,
    path: &Path,
    primary: Option<&Embedded>,
) -> Option<SidecarEnrichment> {
    copies.folded(path).and_then(|mut folded| {
        if let Some(primary) = primary {
            primary.precede(&mut folded);
        }
        // The fold decision itself, per member, so a surprising capture time or location in
        // a sidecar can be traced back to the side it came from. User content (the
        // description text, the album titles) stays out: sizes and counts are enough.
        tracing::debug!(
            path = %path.display(),
            taken_time = ?folded.taken_time,
            taken_time_source = ?folded.taken_time_source,
            gps_source = ?folded.gps_source,
            description_bytes = folded.description.as_ref().map_or(0, String::len),
            favorite = folded.favorite,
            rating = ?folded.rating,
            albums = folded.albums.len(),
            labels = folded.labels.len(),
            regions = folded.regions.len(),
            "import: exporter metadata folded for member"
        );
        sidecar_enrichment(&folded)
    })
}

/// What a file with these `times` is dated by, where nothing better does.
pub(crate) fn file_date(times: FileTimes) -> Option<CaptureTime> {
    SourceTimes::new(times.modified, times.created, Timestamp::now())?.earliest()
}

/// What identical files of a run share: the asset one of them became, the exporter's records, and the
/// earliest date.
///
/// An export holds a photo once for each album it is in, and only the copy in an album's folder
/// says so. One copy is imported, so it takes what the records of the others add. The bytes of a
/// metadata sidecar do not say which photo it is of, so its record is its own.
pub(crate) struct RunCopies<'a> {
    /// The asset each file became, or the copy imported in its place did.
    assets: HashMap<PathBuf, Uuid>,
    source: &'a SourceMetadataIndex,
    /// The files that share with their copies, with their places in the plan.
    places: HashMap<&'a Path, usize>,
    hashes: HashMap<&'a Path, Hash32>,
    /// What each file was dated when it was read.
    times: HashMap<&'a Path, FileTimes>,
    /// The files with each hash.
    alike: HashMap<Hash32, Vec<&'a Path>>,
}

impl<'a> RunCopies<'a> {
    /// The files of `plan`, none of them read. With `shares`, copies share their records and
    /// dates.
    pub(crate) fn new(
        plan: &'a ImportActionPlan,
        source: &'a SourceMetadataIndex,
        shares: bool,
    ) -> Self {
        let members = plan.actions.iter().flat_map(|(c, _)| &c.members);
        let photos = members.filter(|(_, role)| shares && *role != MemberRole::Sidecar);
        Self {
            assets: HashMap::new(),
            source,
            places: photos.zip(0..).map(|((p, _), at)| (&**p, at)).collect(),
            hashes: HashMap::new(),
            times: HashMap::new(),
            alike: HashMap::new(),
        }
    }

    /// Note that the file at `path` has the bytes of `hash` and was dated `times`.
    pub(crate) fn learn(&mut self, path: &'a Path, hash: Hash32, times: FileTimes) {
        // Empty files are not one photo.
        if self.places.contains_key(path)
            && identifies_photo(MemberRole::Primary, &hash)
            && self.hashes.insert(path, hash).is_none()
        {
            let alike = self.alike.entry(hash).or_default();
            alike.push(path);
            self.times.insert(path, times);
            alike.sort_by_key(|path| self.places[path]);
        }
    }

    /// Note that this run imported the member `path` of a candidate as `asset`. A copy imported in
    /// place of an earlier file stands for that file from here on.
    pub(crate) fn imported(&mut self, decision: &ImportDecision, path: &Path, asset: Uuid) {
        let first = match decision.holder(path) {
            Some(Holder::EarlierFile { path: first, .. }) => first,
            _ => path,
        };
        self.assets.insert(first.to_owned(), asset);
    }

    /// The asset the file `first` became in this run, if its original has the bytes of `hash`.
    pub(super) fn asset_of(
        &self,
        workspace: &Workspace,
        first: &Path,
        hash: &Hash32,
    ) -> Option<Uuid> {
        let id = *self.assets.get(first)?;
        (workspace.asset(&id)?.sidecar.hash == *hash).then_some(id)
    }

    /// Whether the time and place in the primary file of a candidate go before the records of its
    /// other files.
    pub(crate) fn embedded_unread(&self) -> bool {
        self.source.embedded_unread()
    }

    /// Whether the files of the run are copies its source adapter made.
    pub(crate) fn are_staged(&self) -> bool {
        self.source.staged_copies()
    }

    /// The record of `path`, filled in from those of its copies ([`ExtractedMetadata::fill_from`]).
    pub(crate) fn folded(&self, path: &Path) -> Option<ExtractedMetadata> {
        let mut folded = self.source.get(path).cloned();
        for record in self
            .copies_of(path)
            .filter_map(|copy| self.source.get(copy))
        {
            let Some(own) = &mut folded else {
                folded = Some(record.clone());
                continue;
            };
            own.fill_from(record);
        }
        folded
    }

    /// The bytes of the file at `path`, if it was read and is no sidecar.
    pub(super) fn hash_of(&self, path: &Path) -> Option<Hash32> {
        self.hashes.get(path).copied()
    }

    /// The files with the bytes of `path`, itself left out.
    pub(crate) fn copies_of(&self, path: &Path) -> impl Iterator<Item = &'a Path> {
        let copies = self.hashes.get(path).and_then(|hash| self.alike.get(hash));
        copies
            .into_iter()
            .flatten()
            .copied()
            .filter(move |copy| *copy != path)
    }

    /// The dates of the file at `path`, whose own are `own`, or those of the copy of it that is dated
    /// earliest. A copy made without its dates only has later ones.
    fn earliest_times(&self, path: &Path, own: FileTimes) -> FileTimes {
        let dated = |times| file_date(times).map(|time| time.order());
        let mut best = (dated(own), own);
        for copy in self.copies_of(path) {
            let times = self.times[copy];
            let order = dated(times);
            if order.is_some() && (best.0.is_none() || order < best.0) {
                tracing::debug!(path = %path.display(), copy = %copy.display(), ?times, "import: a copy is dated earlier");
                best = (order, times);
            }
        }
        best.1
    }

    /// Give `source`, the file at `path`, the dates of its earliest copy, where the date of the file
    /// is all there is to date it by.
    pub(crate) fn date(
        &self,
        path: &Path,
        source: &mut ReadSource,
        enrichment: Option<&SidecarEnrichment>,
    ) {
        let recorded = enrichment.is_some_and(|e| e.capture_time.is_some());
        let says = source.says_when_taken() || source.container_time().is_some();
        if !recorded && !self.are_staged() && !says {
            source.times = self.earliest_times(path, source.times);
        }
    }
}
