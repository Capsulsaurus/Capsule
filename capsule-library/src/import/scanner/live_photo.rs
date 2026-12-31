//! Which of the scanned files are a Live Photo: a still and a clip that carry one identifier.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use capsule_core::exif::live_photo::{clip_live_photo_id, still_live_photo_id};
use capsule_core::import::scan::SourceRoot;

use crate::import::roots::{SourceGone, unless_gone};
use crate::import::steady::{Noting, SteadyFile, unless_unread, waits_on};
use crate::progress::{Amount, Phase, Progress};

/// The still and the clip of one Live Photo.
pub(super) struct Pair {
    pub(super) identifier: String,
    pub(super) still: PathBuf,
    pub(super) clip: PathBuf,
}

/// What the identifiers of the files say.
#[derive(Default)]
pub(super) struct Found {
    /// The Live Photos, by identifier. Each file is in one at most.
    pub(super) pairs: Vec<Pair>,
    /// The files whose identifier could not be read, and those that may belong to one, with the reason.
    pub(super) unread: BTreeMap<PathBuf, String>,
}

/// The Live Photos among `files`.
///
/// Two copies of a Live Photo are two pairs. An edit has the identifier of its original, so files
/// that could go together in several ways go with those beside them and of their own name first.
///
/// The stills are read only if there may be a clip for them to belong to.
///
/// Where the identifier of one file could not be read, the other of its folder and name waits with it,
/// if that has one and no partner. A name is no proof that they belong together, and the first to be
/// imported would be signed as if it stood alone.
///
/// # Errors
///
/// [`SourceGone`], when a file could not be read and the one of `roots` it is in is no longer there.
pub(super) fn pairs(
    files: &[PathBuf],
    roots: &[SourceRoot],
    progress: &Progress,
) -> Result<Found, SourceGone> {
    pairs_read_by(
        files,
        roots,
        progress,
        clip_live_photo_id,
        still_live_photo_id,
    )
}

/// How the identifier of an open file is read.
type ReadIdentifier = fn(Noting<SteadyFile>) -> io::Result<Option<String>>;

/// [`pairs`], with the readers of a clip and of a still, so that a test can see which files are read.
pub(super) fn pairs_read_by(
    files: &[PathBuf],
    roots: &[SourceRoot],
    progress: &Progress,
    read_clip: ReadIdentifier,
    read_still: ReadIdentifier,
) -> Result<Found, SourceGone> {
    let clips = by_identifier(files, roots, progress, &["mov", "mp4"], read_clip)?;
    if clips.found.is_empty() && clips.unread.is_empty() {
        return Ok(Found::default());
    }
    let still_extensions = ["heic", "heif", "jpg", "jpeg"];
    let stills = by_identifier(files, roots, progress, &still_extensions, read_still)?;
    let mut pairs = Vec::new();
    for (identifier, clips) in &clips.found {
        let Some(stills) = stills.found.get(identifier) else {
            continue;
        };
        tracing::debug!(
            stills = stills.len(),
            clips = clips.len(),
            "import scan: files of one Live Photo"
        );
        pairs.extend(
            matched(stills.clone(), clips.clone())
                .into_iter()
                .map(|(still, clip)| Pair {
                    identifier: identifier.clone(),
                    still,
                    clip,
                }),
        );
    }
    let paired: HashSet<&PathBuf> = pairs
        .iter()
        .flat_map(|pair| [&pair.still, &pair.clip])
        .collect();
    let mut waiting = BTreeMap::new();
    for (unread, known) in [(&clips.unread, &stills), (&stills.unread, &clips)] {
        let places: HashMap<Place, (&PathBuf, &String)> = unread
            .iter()
            .map(|(path, error)| (place(path), (path, error)))
            .collect();
        for path in known.found.values().flatten() {
            if !paired.contains(path)
                && let Some((other, error)) = places.get(&place(path))
            {
                tracing::warn!(path = %path.display(), other = %other.display(), "import scan: the other half of a Live Photo may be a file that could not be read; both wait");
                let reason = format!(
                    "it is half of a Live Photo, and the other half may be a file that did not \
                     read. {}",
                    waits_on(other, error)
                );
                waiting.insert(path.clone(), reason);
            }
        }
    }
    let own = clips.unread.into_iter().chain(stills.unread);
    waiting.extend(own.map(|(path, error)| {
        let reason = format!("whether it is part of a Live Photo could not be read: {error}");
        (path, reason)
    }));
    Ok(Found {
        pairs,
        unread: waiting,
    })
}

/// The folder of a file and its name without the ending, in whichever case it is written.
type Place = (PathBuf, OsString);

fn place(path: &Path) -> Place {
    let stem = path.file_stem().unwrap_or_default().to_ascii_lowercase();
    (path.with_file_name(""), stem)
}

/// Files, by the identifier they carry.
#[derive(Default)]
struct Identified {
    found: BTreeMap<String, Vec<PathBuf>>,
    /// Those that could not be read, with the error.
    unread: BTreeMap<PathBuf, String>,
}

/// The files with one of `extensions` that carry an identifier, under it.
///
/// One that cannot be read is no file without an identifier, and is told of as unread. One that reads
/// and is damaged has none.
fn by_identifier(
    files: &[PathBuf],
    roots: &[SourceRoot],
    progress: &Progress,
    extensions: &[&str],
    read: ReadIdentifier,
) -> Result<Identified, SourceGone> {
    let mut identified = Identified::default();
    let files = || files.iter().filter(|path| has_extension(path, extensions));
    let total = Amount {
        files: files().count() as u64,
        bytes: 0,
    };
    progress.begin(Phase::Pairing, Some(total));
    for path in files() {
        progress.at(path);
        let read = SteadyFile::open(path).and_then(|file| unless_unread(file, read));
        match unless_gone(roots, path, read)? {
            Ok(Ok(Some(identifier))) => {
                tracing::trace!(path = %path.display(), "import scan: Live Photo identifier found");
                let found = &mut identified.found;
                found.entry(identifier).or_default().push(path.clone());
            }
            Ok(Ok(None)) => {
                tracing::trace!(path = %path.display(), "import scan: no Live Photo identifier");
            }
            Ok(Err(error)) => tracing::debug!(
                path = %path.display(),
                %error,
                "import scan: damaged metadata; no Live Photo identifier"
            ),
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "import scan: the Live Photo identifier could not be read; the file is not imported in this run"
                );
                identified.unread.insert(path.clone(), error.to_string());
            }
        }
        progress.done(1, 0);
    }
    Ok(identified)
}

/// Give each of `stills` one of `clips`, which all carry one identifier.
fn matched(mut stills: Vec<PathBuf>, mut clips: Vec<PathBuf>) -> Vec<(PathBuf, PathBuf)> {
    // The HEIC is what the camera wrote, where a JPEG beside it can be converted from it.
    stills.sort_by_cached_key(|path| (!has_extension(path, &["heic", "heif"]), path.clone()));
    clips.sort();
    // A clip beside the still counts for more than one of its name in another folder.
    let closeness = |still: &Path, clip: &Path| {
        let stem = |path: &Path| path.file_stem().map(OsStr::to_ascii_lowercase);
        2 * u8::from(still.parent() == clip.parent()) + u8::from(stem(still) == stem(clip))
    };
    let mut pairs = Vec::new();
    for least in (0..=3).rev() {
        stills.retain(|still| {
            let Some(at) = clips
                .iter()
                .position(|clip| closeness(still, clip) >= least)
            else {
                return true;
            };
            pairs.push((still.clone(), clips.remove(at)));
            false
        });
    }
    pairs
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension().is_some_and(|found| {
        extensions
            .iter()
            .any(|extension| found.eq_ignore_ascii_case(extension))
    })
}
