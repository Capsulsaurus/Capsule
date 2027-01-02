//! Capsule's own export, read back from a plain folder (SSoT: design/export § Reading an Export
//! Back).
//!
//! An export writes a `capsule-export-sidecar/v1` document beside each photo, an XMP twin of it,
//! and a manifest and checksums for the whole. A plain scan takes every file for an original, so
//! [`take`] removes these from what it found, and keeps what the documents say of the photos.
//!
//! Each file is recognised by what it holds and never by its name alone, because a folder of the
//! user's can hold a file of the same name:
//!
//! | File | Recognised by |
//! | --- | --- |
//! | JSON sidecar, manifest | `format`, its first key |
//! | XMP twin | [`XMP_HEAD`], which no other program writes, and its role in the manifest |
//! | Record of an edit folder | `format`, its first key |
//! | Checksums | their last line, which is of the manifest |
//!
//! A user can attach an XMP that an export once wrote to a photo, and it has that beginning too. The
//! manifest tells the two apart. Where none lists the JSON sidecar, as in a folder copied out of an
//! export, a file that a manifest calls an original stays, and the name beside the sidecar decides
//! for the others: of two such files both stay, unless one has the name that only Capsule gives
//! (`twins_among`).
//!
//! The JSON sidecar of `IMG.jpg` is `IMG.jpg.json`, or `IMG.jpg.capsule.json` where a file of the user
//! has the first name.
//!
//! Anything else stays a file to import. So does a file of these kinds that has a sidecar of its
//! own, because it was an original in the library that wrote the export.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::{self, BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use capsule_core::domain::{CaptureTime, DetectionMethod, MemberRole, StackType};
use capsule_core::import::group::{RAW_EXTS, is_video, may_be_sidecar, stands_at};
use capsule_core::import::scan::{ImportCandidate, ScanNote, SourceRoot};
use capsule_core::sidecar::{CaptureSource, Gps, GpsSource, StackRole};
use serde::Deserialize;
use uuid::Uuid;

use crate::exif::ResolvedCapture;
use crate::export::document::{
    JSON_ASIDE, JsonSidecar, MANIFEST_FORMAT, SIDECAR_FORMAT, Stack, XMP_ASIDE, XMP_HEAD,
};
use crate::export::names::{MANIFEST, SUMS};
use crate::export::{Role, edit};
use crate::import::archive::{SourceFile, read_bounded};
use crate::import::importers::{ExtractedMetadata, ExtractedRegion, FoldSource, GeoPoint};
use crate::import::roots::{SourceGone, unless_gone};
use crate::import::steady::{is_unread, waits_on};
use crate::lifecycle::MAX_RATING;

/// The largest sidecar that is read. A real one is a few kilobytes.
const MAX_SIDECAR_BYTES: u64 = 16 * 1024 * 1024;
/// How much of a JSON file is read to find its format.
const HEAD_BYTES: u64 = 256;
/// What the format of every version of a sidecar starts with.
const SIDECAR_FAMILY: &str = "capsule-export-sidecar/";
/// What the format of every version of a manifest starts with.
const MANIFEST_FAMILY: &str = "capsule-export/";

/// What the sidecars of an export say of the files beside them.
#[derive(Debug, Default)]
pub(crate) struct Export {
    /// By the file described.
    pub(crate) records: BTreeMap<PathBuf, ExtractedMetadata>,
    /// The stack a file was in, and the asset it was, by the file.
    stacks: BTreeMap<PathBuf, (Stack, Uuid)>,
    /// The files that are not to be imported in this run, with the reason: a failing read kept what
    /// the export says of them from being known.
    pub(crate) unread: BTreeMap<PathBuf, String>,
}

/// A file only an export writes.
enum Own {
    /// Beside one photo. An error says why it could not be read.
    Sidecar(Result<Box<JsonSidecar<'static>>, String>),
    Manifest,
    Checksums,
    /// The record of an edit folder.
    EditRecord,
    /// Perhaps one of these. A failing read, which this names, kept it from being known.
    Unread(String),
}

/// What an import reads of a manifest.
#[derive(Deserialize)]
struct Manifest {
    entries: Vec<Listed>,
}

#[derive(Deserialize)]
struct Listed {
    path: String,
    role: Role,
}

/// Remove the files that Capsule's own export wrote beside the photos from `files`, and return what
/// they say. One that describes no file, or that is damaged, is named in `notes`. One that a failing read
/// kept from being known stays in `files`, and is named with the photo beside it in
/// [`Export::unread`]. So is one of `known_unread`, the files that an earlier look could not read, unless it
/// is known now.
///
/// # Errors
///
/// [`SourceGone`], when a file could not be read and the one of `roots` it is in is no longer there.
pub(crate) fn take(
    files: &mut Vec<PathBuf>,
    notes: &mut BTreeMap<PathBuf, ScanNote>,
    roots: &[SourceRoot],
    known_unread: &BTreeMap<PathBuf, String>,
) -> Result<Export, SourceGone> {
    let mut own: BTreeMap<PathBuf, Own> = BTreeMap::new();
    for path in files.iter() {
        // Its first bytes can tell what a file is that does not read to its end.
        let recognised = recognise(path, roots)?.or_else(|| {
            let reason = known_unread.get(path)?;
            Some(Own::Unread(reason.clone()))
        });
        if let Some(recognised) = recognised {
            own.insert(path.clone(), recognised);
        }
    }
    if own.is_empty() {
        return Ok(Export::default());
    }
    let present: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    // One that the user left out is known by its note.
    let photo_of = |json: &Path| {
        photo_of(json, |file| {
            present.contains(file) || notes.contains_key(file)
        })
    };
    let originals = originals_among(&own, photo_of);
    own.retain(|path, _| !originals.contains(path));

    // What is left out in silence, and what is left out and said.
    let mut used: HashSet<PathBuf> = HashSet::new();
    let mut said: Vec<(PathBuf, ScanNote)> = Vec::new();
    let manifests = own.iter().filter_map(|(path, own)| match own {
        Own::Manifest => Some(path.as_path()),
        _ => None,
    });
    let roles = roles_in(manifests, roots, &mut said)?;
    let unread: HashSet<PathBuf> = said.iter().map(|(path, _)| path.clone()).collect();
    let mut export = Export::default();
    // The XMP files whose JSON sidecar no manifest lists, but for those that one calls an original.
    let (mut by_name, mut in_doubt) = (0_usize, 0_usize);
    for (path, own) in own {
        let document = match own {
            Own::Manifest if unread.contains(&path) => continue,
            Own::Manifest | Own::Checksums | Own::EditRecord => {
                tracing::debug!(path = %path.display(), "import scan: left out a file of the export itself");
                used.insert(path);
                continue;
            }
            Own::Sidecar(document) => Ok(document),
            Own::Unread(reason) => Err(reason),
        };
        let photo = photo_of(&path);
        let document = match document {
            Ok(document) => document,
            Err(reason) => {
                tracing::warn!(path = %path.display(), reason, "import scan: a file beside a photo could not be read; neither is imported in this run");
                let its_twins = twins_of(&photo).into_iter().filter(|twin| {
                    !originals.contains(twin)
                        && !matches!(roles.get(twin), Some(Role::Original | Role::Rendition))
                });
                for file in its_twins.chain([photo]) {
                    if present.contains(file.as_path()) {
                        export.unread.insert(file, waits_on(&path, &reason));
                    }
                }
                export.unread.insert(path, reason);
                continue;
            }
        };
        let mut exported: Vec<PathBuf> = Vec::new();
        for twin in twins_of(&photo) {
            if !present.contains(twin.as_path())
                || originals.contains(&twin)
                || matches!(roles.get(&twin), Some(Role::Original | Role::Rendition))
            {
                continue;
            }
            match unless_gone(roots, &twin, is_exported_xmp(&twin))? {
                Ok(true) => exported.push(twin),
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(path = %twin.display(), %error, "import scan: whether an XMP file is the export's own could not be read");
                    export.unread.insert(twin, error.to_string());
                }
            }
        }
        if !roles.contains_key(&path) {
            // An export writes one, and no other program gives a file this name. So the others are
            // the user's, also where this one was changed or does not read.
            let aside = with_end(&photo, XMP_ASIDE);
            let is_original = originals.contains(&aside)
                || matches!(roles.get(&aside), Some(Role::Original | Role::Rendition));
            if present.contains(aside.as_path()) && !is_original {
                exported.retain(|twin| *twin == aside);
            }
        }
        let found = exported.len();
        if found > 1
            && !roles.contains_key(&path)
            && let Some(manifest) = unread.iter().find(|manifest| {
                let folder = manifest.parent().unwrap_or(Path::new(""));
                path.starts_with(folder)
            })
        {
            let reason = waits_on(
                manifest,
                "it would say which XMP files are the export's own",
            );
            let in_doubt = exported.iter().cloned();
            export
                .unread
                .extend(in_doubt.map(|twin| (twin, reason.clone())));
        }
        let mut its_files = twins_among(exported, &path, &roles);
        if !roles.contains_key(&path) {
            by_name += its_files.len();
            in_doubt += found - its_files.len();
        }
        its_files.push(path.clone());
        let document = match document {
            Ok(document) => document,
            Err(reason) => {
                tracing::warn!(path = %path.display(), files = its_files.len(), reason, "import scan: a sidecar of an export could not be read");
                let note = ScanNote::UnreadableSidecar(reason);
                said.extend(its_files.into_iter().map(|file| (file, note.clone())));
                continue;
            }
        };
        if present.contains(photo.as_path()) {
            tracing::debug!(photo = %photo.display(), files = its_files.len(), "import scan: a photo has the sidecar of an export");
            used.extend(its_files);
            export.add(photo, *document);
        } else {
            let note = if notes.get(&photo) == Some(&ScanNote::Excluded) {
                ScanNote::Excluded
            } else {
                tracing::warn!(photo = %photo.display(), "import scan: the sidecar of an export describes a file that is not there");
                ScanNote::SidecarWithoutPair
            };
            said.extend(its_files.into_iter().map(|file| (file, note.clone())));
        }
    }
    if by_name + in_doubt > 0 {
        tracing::warn!(
            left_out = by_name,
            kept = in_doubt,
            "import scan: no manifest lists the JSON sidecars of these XMP files, so their names decided"
        );
    }
    said.retain(|(path, _)| !used.contains(path));
    used.extend(said.iter().map(|(path, _)| path.clone()));
    files.retain(|path| !used.contains(path));
    tracing::info!(
        photos = export.records.len(),
        left_out = used.len(),
        reported = said.len(),
        "import scan: a Capsule export was read"
    );
    notes.extend(said);
    Ok(export)
}

/// The photo that the JSON sidecar at `json` describes: `IMG.jpg` for `IMG.jpg.json` and for
/// `IMG.jpg.capsule.json`. Where a file is called `IMG.jpg.capsule`, the second is the usual sidecar
/// of that one.
fn photo_of(json: &Path, is_known: impl Fn(&Path) -> bool) -> PathBuf {
    let whole = json.with_extension("");
    let is_aside = json
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_suffix(JSON_ASIDE))
        .is_some_and(|photo| !photo.is_empty());
    if is_aside && !is_known(&whole) {
        whole.with_extension("")
    } else {
        whole
    }
}

/// The files of `own` that are the user's. One is so if it has a sidecar itself. `a.json.json` makes
/// `a.json` one, and is then itself a sidecar only when there is no `a.json.json.json`, so the longest
/// name is judged first. So is `a.jpg.json` beside `a.jpg.capsule.json`, a name that only Capsule
/// gives, and only where the user's file has the first.
fn originals_among(
    own: &BTreeMap<PathBuf, Own>,
    photo_of: impl Fn(&Path) -> PathBuf,
) -> HashSet<PathBuf> {
    let mut sidecars: Vec<&PathBuf> = own
        .iter()
        .filter(|(_, own)| matches!(own, Own::Sidecar(_) | Own::Unread(_)))
        .map(|(path, _)| path)
        .collect();
    sidecars.sort_by_key(|path| std::cmp::Reverse(path.as_os_str().len()));
    let mut originals = HashSet::new();
    let mut gave_way: HashSet<PathBuf> = HashSet::new();
    for path in &sidecars {
        if !originals.contains(*path) {
            let photo = photo_of(path);
            if **path == with_end(&photo, JSON_ASIDE) {
                gave_way.insert(photo.clone());
            }
            originals.insert(photo);
        }
    }
    // The user's can end in `.JSON`.
    let has_first_name = |path: &&PathBuf| gave_way.contains(&path.with_extension(""));
    originals.extend(sidecars.into_iter().filter(has_first_name).cloned());
    originals
}

/// The names an export gives the XMP of `photo`: the shorter one when no other file shares its stem,
/// and the last where neither is left for it.
fn twins_of(photo: &Path) -> BTreeSet<PathBuf> {
    BTreeSet::from([
        with_end(photo, ".xmp"),
        photo.with_extension("xmp"),
        with_end(photo, XMP_ASIDE),
    ])
}

/// `path` with `end` after its whole name.
fn with_end(path: &Path, end: &str) -> PathBuf {
    let mut whole = path.as_os_str().to_owned();
    whole.push(end);
    whole.into()
}

/// The files of `exported` that are the twin of the JSON sidecar at `json`. Each is beside its photo
/// under a name a twin can have, starts as one does, and is no original to any manifest.
///
/// A manifest that lists the sidecar lists its twin too, if one was written. Without it a lone file
/// is taken for the twin. An export writes one at most, so of two files one is the user's, and both
/// are kept because nothing says which.
fn twins_among(
    mut exported: Vec<PathBuf>,
    json: &Path,
    roles: &HashMap<PathBuf, Role>,
) -> Vec<PathBuf> {
    if roles.contains_key(json) {
        exported.retain(|path| roles.get(path) == Some(&Role::Xmp));
    } else if exported.len() > 1 {
        tracing::debug!(sidecar = %json.display(), "import scan: more than one XMP could be the export's own; all are kept");
        exported.clear();
    }
    exported
}

/// What the manifests at `manifests` say the files beside and below them are, but for the photos,
/// which need no telling. The paths are only compared. A file that two of them list is the user's
/// if one says so. One that a failed read keeps from being known is named in `said`.
fn roles_in<'a>(
    manifests: impl Iterator<Item = &'a Path>,
    roots: &[SourceRoot],
    said: &mut Vec<(PathBuf, ScanNote)>,
) -> Result<HashMap<PathBuf, Role>, SourceGone> {
    let mut roles = HashMap::new();
    for path in manifests {
        let entries = match unless_gone(roots, path, entries_of(path))? {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "import scan: the manifest of an export could not be read");
                // Not one that was read and is damaged or of a later format.
                if is_unread(&error) {
                    let note = ScanNote::UnreadableManifest(error.to_string());
                    said.push((path.to_path_buf(), note));
                }
                continue;
            }
        };
        tracing::debug!(path = %path.display(), entries = entries.len(), "import scan: the manifest of an export was read");
        let folder = path.parent().unwrap_or(Path::new(""));
        for Listed { path, role } in entries {
            let photo = matches!(role, Role::Original | Role::Rendition);
            if photo && !path.to_lowercase().ends_with(".xmp") {
                continue;
            }
            let known = roles.entry(folder.join(path)).or_insert(role);
            if photo {
                *known = role;
            }
        }
    }
    Ok(roles)
}

/// The entries of the manifest at `path`. It has several for each photo of the export, so it is read
/// as a stream and has no largest size. The format is judged first, because the entries of a later one
/// need not parse.
fn entries_of(path: &Path) -> io::Result<Vec<Listed>> {
    let mut file = SourceFile::open(path)?;
    let head = head_of(&mut file, HEAD_BYTES)?;
    let format = format_of(&head).unwrap_or_default();
    if format != MANIFEST_FORMAT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("its format is {format}"),
        ));
    }
    let manifest: Manifest = serde_json::from_reader(BufReader::new(head.as_slice().chain(file)))?;
    Ok(manifest.entries)
}

fn recognise(path: &Path, roots: &[SourceRoot]) -> Result<Option<Own>, SourceGone> {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return Ok(None);
    };
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        if !name.starts_with(SUMS) {
            return Ok(None);
        }
        return Ok(match unless_gone(roots, path, ends_with_manifest(path))? {
            Ok(is_it) => is_it.then_some(Own::Checksums),
            Err(error) => Some(Own::Unread(error.to_string())),
        });
    }
    let head = match unless_gone(roots, path, head(path, HEAD_BYTES))? {
        Ok(head) => head,
        Err(error) => return Ok(Some(Own::Unread(error.to_string()))),
    };
    let Some(format) = format_of(&head) else {
        return Ok(None);
    };
    if format.starts_with(edit::FORMAT_FAMILY) {
        return Ok(Some(Own::EditRecord));
    }
    if format.starts_with(MANIFEST_FAMILY) {
        return Ok(Some(Own::Manifest));
    }
    if format == SIDECAR_FORMAT {
        let read = unless_gone(roots, path, read_bounded(path, MAX_SIDECAR_BYTES))?;
        return Ok(Some(match read {
            Err(error) if is_unread(&error) => Own::Unread(error.to_string()),
            Err(error) => Own::Sidecar(Err(error.to_string())),
            Ok(bytes) => {
                Own::Sidecar(serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
            }
        }));
    }
    Ok(format.starts_with(SIDECAR_FAMILY).then(|| {
        Own::Sidecar(Err(format!(
            "its format is {format}, which this version does not know"
        )))
    }))
}

/// The value of `format` where it is the first key of the JSON object that starts with `head`.
fn format_of(head: &[u8]) -> Option<&str> {
    let mut rest = head;
    for token in [&b"{"[..], b"\"format\"", b":", b"\""] {
        rest = rest.trim_ascii_start().strip_prefix(token)?;
    }
    let end = rest.iter().position(|byte| *byte == b'"')?;
    std::str::from_utf8(&rest[..end]).ok()
}

fn head(path: &Path, bytes: u64) -> io::Result<Vec<u8>> {
    head_of(&mut SourceFile::open(path)?, bytes)
}

fn head_of(file: &mut SourceFile, bytes: u64) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    file.take(bytes).read_to_end(&mut head)?;
    Ok(head)
}

/// Whether the last checksum in the file at `path` is the manifest's.
fn ends_with_manifest(path: &Path) -> io::Result<bool> {
    let line = format!("  {MANIFEST}\n");
    let mut file = SourceFile::open(path)?;
    let Some(start) = file.len()?.checked_sub(line.len() as u64) else {
        return Ok(false);
    };
    file.seek(SeekFrom::Start(start))?;
    let mut end = Vec::new();
    file.take(line.len() as u64).read_to_end(&mut end)?;
    Ok(end == line.as_bytes())
}

fn is_exported_xmp(path: &Path) -> io::Result<bool> {
    Ok(head(path, XMP_HEAD.len() as u64)? == XMP_HEAD.as_bytes())
}

impl Export {
    fn add(&mut self, photo: PathBuf, mut document: JsonSidecar<'static>) {
        if let Some(stack) = document.stack.take() {
            let was = (stack, document.asset_id);
            self.stacks.insert(photo.clone(), was);
        }
        self.records.insert(photo, record(document));
    }

    /// Put the files that were one stack into one candidate, whatever their names say, with the
    /// representative they had. The other files of the candidates they were in come along.
    ///
    /// An export that lies in the sources twice has each asset twice. The first copies are one stack
    /// and the second ones another, so that no stack holds a photo twice.
    pub(crate) fn restack(&self, candidates: &mut Vec<ImportCandidate>) {
        let mut copies: HashMap<(Uuid, Uuid), usize> = HashMap::new();
        let mut groups: BTreeMap<(Uuid, usize), Vec<&Path>> = BTreeMap::new();
        for (path, (stack, asset)) in &self.stacks {
            let copy = copies.entry((stack.id, *asset)).or_default();
            groups.entry((stack.id, *copy)).or_default().push(path);
            *copy += 1;
        }
        groups.retain(|_, members| members.len() > 1);
        if groups.is_empty() {
            return;
        }
        let mut at: HashMap<PathBuf, usize> = HashMap::new();
        for (index, candidate) in candidates.iter().enumerate() {
            at.extend(candidate.members.iter().map(|(p, _)| (p.clone(), index)));
        }
        let mut slots: Vec<Option<ImportCandidate>> = candidates.drain(..).map(Some).collect();
        let mut stacked = Vec::new();
        for ((id, _), paths) in groups {
            // A candidate that another stack took is gone, and its files stay where they are.
            let parts: BTreeSet<usize> = paths
                .iter()
                .filter_map(|path| at.get(*path).copied())
                .filter(|index| slots[*index].is_some())
                .collect();
            let parts: Vec<ImportCandidate> = parts
                .into_iter()
                .filter_map(|index| slots[index].take())
                .collect();
            let members = parts.iter().map(|part| part.members.len()).sum::<usize>();
            let kind = self.stacks[paths[0]].0.kind;
            if members < 2 {
                stacked.extend(parts);
                continue;
            }
            tracing::debug!(stack = %id, ?kind, members, "import scan: a stack of the export is one again");
            stacked.push(self.one_candidate(parts, kind));
        }
        candidates.extend(slots.into_iter().flatten().chain(stacked));
    }

    fn one_candidate(&self, parts: Vec<ImportCandidate>, kind: StackType) -> ImportCandidate {
        let detected_type = parts[0].detected_type;
        let mut members: Vec<(PathBuf, MemberRole)> = parts
            .into_iter()
            .flat_map(|part| part.members)
            .map(|(path, role)| {
                let role = self
                    .stacks
                    .get(&path)
                    .map_or(role, |(stack, _)| match stack.role {
                        StackRole::Primary => MemberRole::Primary,
                        StackRole::Proxy => MemberRole::Proxy,
                        StackRole::Member => member_role(&path),
                    });
                (path, role)
            })
            .collect();
        // An export of a stack that two files stood for has both as the primary.
        let place = |path: &Path, role: &MemberRole| match role {
            MemberRole::Primary => stands_at(path),
            _ => 0,
        };
        // The representative comes first, and the rest in the order of their names, the sidecars
        // after the photos they are attached to.
        members.sort_by(|(a, a_role), (b, b_role)| {
            let last = |role: &MemberRole| match role {
                MemberRole::Primary => 0,
                MemberRole::Sidecar => 2,
                _ => 1,
            };
            let a = (last(a_role), place(a, a_role), a);
            a.cmp(&(last(b_role), place(b, b_role), b))
        });
        let mut primaries = members
            .iter_mut()
            .filter(|(_, role)| *role == MemberRole::Primary);
        primaries.next();
        for (path, role) in primaries {
            *role = member_role(path);
        }
        ImportCandidate {
            source_paths: members.iter().map(|(path, _)| path.clone()).collect(),
            detected_type,
            stack_type: Some(kind),
            detection_method: Some(DetectionMethod::Manual),
            detection_key: None,
            members,
        }
    }
}

/// What a file that does not represent its stack is in it. A sidecar stays one, whose bytes do not
/// say which photo it is of: two photos with equal ones are not one photo.
fn member_role(path: &Path) -> MemberRole {
    let extension = path.extension().unwrap_or_default().to_string_lossy();
    let extension = extension.to_lowercase();
    if is_video(&extension) {
        MemberRole::Video
    } else if RAW_EXTS.contains(&extension.as_str()) {
        MemberRole::Raw
    } else if may_be_sidecar(path) {
        MemberRole::Sidecar
    } else {
        MemberRole::Alternate
    }
}

/// What `document` says, as an import takes it. A value no library can hold is dropped, since the
/// document is a file anybody can write.
fn record(document: JsonSidecar<'static>) -> ExtractedMetadata {
    let time = |text: &str| -> Option<CaptureTime> {
        text.parse()
            .inspect_err(|_| tracing::warn!("import scan: an exported capture time is none"))
            .ok()
    };
    let current = time(&document.capture_time);
    let imported = document.capture_time_imported.as_deref().and_then(time);
    let taken = imported.or(current);
    // A date that only stood in for a time still only does.
    let stand_in = [CaptureSource::Filesystem, CaptureSource::ImportClock]
        .into_iter()
        .find(|source| {
            imported.is_some() && document.capture_source.as_deref() == Some(source.as_str())
        });
    // A place no map has is neither stored nor shown.
    let location = document.location.filter(|place| {
        let fix = Gps {
            lat: place.latitude,
            lon: place.longitude,
            source: GpsSource::Manual,
            datum: capsule_core::domain::GpsDatum::Wgs84,
            unknown: Default::default(),
        };
        fix.normalized().is_some()
    });
    let from = |found: bool| {
        if found {
            FoldSource::Exporter
        } else {
            FoldSource::Absent
        }
    };
    if !document.albums.is_empty() {
        tracing::trace!(
            albums = document.albums.len(),
            "import scan: an import makes no album of an exported one"
        );
    }
    let gps = location.as_ref().map(|place| GeoPoint {
        lat: place.latitude,
        lon: place.longitude,
    });
    // A place made coarse for the export corrects nothing.
    let exact = location.is_some_and(|place| place.precision_metres.is_none());
    ExtractedMetadata {
        taken_time: taken.map(|time| ResolvedCapture { time, tz: None }),
        taken_time_source: from(taken.is_some()),
        taken_time_stand_in: stand_in,
        taken_time_correction: current.filter(|current| Some(*current) != taken),
        gps_source: from(gps.is_some()),
        gps_users: gps.filter(|_| exact).into_iter().collect(),
        gps,
        description: document
            .caption
            .map(String::from)
            .filter(|caption| !caption.is_empty()),
        rating: document.rating.filter(|stars| *stars <= MAX_RATING),
        labels: document.labels.into_iter().collect(),
        regions: document
            .regions
            .into_iter()
            .filter(|region| region.shape.validate().is_ok())
            .map(|region| ExtractedRegion {
                shape: region.shape,
                labels: region.labels.into_iter().collect(),
            })
            .collect(),
        ..ExtractedMetadata::default()
    }
}

#[cfg(test)]
mod tests;
