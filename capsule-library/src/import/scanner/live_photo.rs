//! Which of the scanned files are a Live Photo: a still and a clip that carry one identifier.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use capsule_core::exif::live_photo::{clip_live_photo_id, still_live_photo_id};
use capsule_core::import::scan::SourceRoot;

use crate::import::roots::{SourceGone, unless_gone};
use crate::import::steady::SteadyFile;

/// The still and the clip of one Live Photo.
pub(super) struct Pair {
    pub(super) identifier: String,
    pub(super) still: PathBuf,
    pub(super) clip: PathBuf,
}

/// The Live Photos among `files`, by identifier. Each file is in one pair at most.
///
/// Two copies of a Live Photo are two pairs. An edit has the identifier of its original, so files
/// that could go together in several ways go with those beside them and of their own name first.
///
/// The stills are read only if there is a clip for them to belong to.
///
/// # Errors
///
/// [`SourceGone`], when a file could not be read and the one of `roots` it is in is no longer there.
pub(super) fn pairs(files: &[PathBuf], roots: &[SourceRoot]) -> Result<Vec<Pair>, SourceGone> {
    pairs_read_by(files, roots, clip_live_photo_id, still_live_photo_id)
}

/// How the identifier of an open file is read.
type ReadIdentifier = fn(SteadyFile) -> io::Result<Option<String>>;

/// [`pairs`], with the readers of a clip and of a still, so that a test can see which files are read.
pub(super) fn pairs_read_by(
    files: &[PathBuf],
    roots: &[SourceRoot],
    read_clip: ReadIdentifier,
    read_still: ReadIdentifier,
) -> Result<Vec<Pair>, SourceGone> {
    let clips = by_identifier(files, roots, &["mov", "mp4"], read_clip)?;
    if clips.is_empty() {
        return Ok(Vec::new());
    }
    let still_extensions = ["heic", "heif", "jpg", "jpeg"];
    let mut stills = by_identifier(files, roots, &still_extensions, read_still)?;
    let mut pairs = Vec::new();
    for (identifier, clips) in clips {
        let Some(stills) = stills.remove(&identifier) else {
            continue;
        };
        tracing::debug!(
            stills = stills.len(),
            clips = clips.len(),
            "import scan: files of one Live Photo"
        );
        pairs.extend(
            matched(stills, clips)
                .into_iter()
                .map(|(still, clip)| Pair {
                    identifier: identifier.clone(),
                    still,
                    clip,
                }),
        );
    }
    Ok(pairs)
}

/// The files with one of `extensions` that carry an identifier, under it.
///
/// A file that cannot be read is a candidate all the same, so a failed read costs the pairing alone
/// and is logged, as long as the source is there.
fn by_identifier(
    files: &[PathBuf],
    roots: &[SourceRoot],
    extensions: &[&str],
    read: ReadIdentifier,
) -> Result<BTreeMap<String, Vec<PathBuf>>, SourceGone> {
    let mut found: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for path in files.iter().filter(|path| has_extension(path, extensions)) {
        match unless_gone(roots, path, SteadyFile::open(path).and_then(read))? {
            Ok(Some(identifier)) => {
                tracing::trace!(path = %path.display(), "import scan: Live Photo identifier found");
                found.entry(identifier).or_default().push(path.clone());
            }
            Ok(None) => {
                tracing::trace!(path = %path.display(), "import scan: no Live Photo identifier");
            }
            Err(error) => tracing::warn!(
                path = %path.display(),
                %error,
                "import scan: metadata could not be read; not paired as a Live Photo"
            ),
        }
    }
    Ok(found)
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
