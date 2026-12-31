use std::collections::HashMap;
use std::path::{Path, PathBuf};

type StemKey = (Option<PathBuf>, String);
type StemFiles = Vec<(PathBuf, String)>;

use crate::domain::{DetectionMethod, MemberRole, StackType};
use crate::import::scan::ImportCandidate;
use crate::metadata::AssetType;

// ── Extension sets ──────────────────────────────────────────────────────────

pub const RAW_EXTS: &[&str] = &[
    "arw", "cr2", "cr3", "nef", "nrw", "rw2", "orf", "pef", "raf", "srw", "3fr", "dcr", "dng",
    "erf", "mef", "mos", "mrw", "ptx", "rwl", "x3f",
];

/// The stills that stand for a RAW beside them, the one to be shown first. A HEIC is last, because most
/// builds of Capsule decode none.
pub const PRIMARY_EXTS: &[&str] = &["jpg", "jpeg", "png", "tif", "tiff", "avif", "heic", "heif"];

pub const VIDEO_EXTS: &[&str] = &["mp4", "mov", "m4v", "avi", "mkv", "mts", "m2ts"];

/// Pictures and videos that the lists above do not group. A picture the build does not know must
/// not be taken for a sidecar and leave the timeline, so this list is wider than what is decoded.
const OTHER_MEDIA_EXTS: &[&str] = &[
    "gif", "webp", "jxl", "bmp", "psd", "psb", "jp2", "j2k", "jxr", "svg", "tga", "exr", "hdr",
    "jpe", "jfif", "hif", "avifs", "ppm", "pgm", "pnm", "pfm", "xcf", "ico", "crw", "iiq", "sr2",
    "srf", "kdc", "gpr", "fff", "cap", "bay", "webm", "3gp", "3g2", "wmv", "flv", "mpg", "mpeg",
    "m2v", "mxf", "insv", "insp", "vob", "ogv", "mod", "tod", "ts", "qt", "mpo", "lrv", "lrf",
    "360", "m2t", "m1v", "mpe", "f4v", "asf", "rm", "rmvb", "divx", "dv", "ogm", "y4m", "ivf",
    "h264", "h265", "264", "265", "hevc", "mjpg", "mjpeg", "r3d", "braw", "ari", "heics", "heifs",
    "avci", "jpf", "jpx", "jpm", "j2c", "jpc", "jxs", "wdp", "hdp", "dib", "apng", "pbm", "pam",
    "pcx", "raw", "rwz", "dcs", "drf", "k25", "mdc", "eip",
];

pub(crate) fn is_raw(ext: &str) -> bool {
    RAW_EXTS.contains(&ext.to_lowercase().as_str())
}
pub(crate) fn is_primary(ext: &str) -> bool {
    PRIMARY_EXTS.contains(&ext.to_lowercase().as_str())
}
pub fn is_video(ext: &str) -> bool {
    VIDEO_EXTS.contains(&ext.to_lowercase().as_str())
}

/// Where the file called `path` comes among the files of one photograph, of which the first stands
/// for the others. Only the name counts, so the answer is the same in every run.
#[must_use]
pub fn stands_at(path: &Path) -> usize {
    let ext = path.extension().unwrap_or_default().to_string_lossy();
    let ext = ext.to_lowercase();
    let place = PRIMARY_EXTS.iter().position(|known| *known == ext);
    place.unwrap_or(PRIMARY_EXTS.len())
}

/// Leave one [`MemberRole::Primary`] among `members`, the first by [`stands_at`] and then by path, and
/// put it before the others.
pub fn keep_one_primary(members: &mut [(PathBuf, MemberRole)]) {
    let best = members
        .iter()
        .enumerate()
        .filter(|(_, (_, role))| *role == MemberRole::Primary)
        .min_by_key(|(_, (path, _))| (stands_at(path), path))
        .map(|(at, _)| at);
    let Some(best) = best else {
        return;
    };
    for (at, (_, role)) in members.iter_mut().enumerate() {
        if at != best && *role == MemberRole::Primary {
            *role = MemberRole::Alternate;
        }
    }
    members[..=best].rotate_right(1);
}

/// Whether the name of `path` is one of a picture or a video.
#[must_use]
pub fn is_media(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        let ext = ext.to_string_lossy().to_lowercase();
        let ext = ext.as_str();
        is_raw(ext) || is_primary(ext) || is_video(ext) || OTHER_MEDIA_EXTS.contains(&ext)
    })
}

/// Whether the name of `path` is one a sidecar can have: it has an extension, and that is not one
/// of a picture or a video. Whether it is a sidecar depends on the photos beside it
/// ([`attach_sidecars`]).
#[must_use]
pub fn may_be_sidecar(path: &Path) -> bool {
    path.extension().is_some() && !is_media(path)
}

/// `name.ext` of `name.ext.N`, where `N` is a number.
fn without_number(named: &str) -> Option<&str> {
    let (name, number) = named.rsplit_once('.')?;
    let is_number = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    is_number.then_some(name)
}

/// How the file `sidecar` names the photo `photo`, the best way first; `None` when it does not.
///
/// 1. `name.ext.suffix` names `name.ext` and no other file.
/// 2. `name.suffix` names a photo of that stem: the RAW, since that is what an editor writes such a
///    file for, else a still, else a video.
/// 3. `name.ext.N.suffix`, with a number `N`, names `name.ext`. An export writes it where the names
///    above are those of another file.
///
/// Within each, a name in the same case goes before one that differs in case only.
fn names(sidecar: &Path, photo: &Path) -> Option<(u8, bool)> {
    if sidecar.parent() != photo.parent() {
        return None;
    }
    let text = |part: Option<&std::ffi::OsStr>| part.map(|p| p.to_string_lossy().into_owned());
    let named = text(sidecar.file_stem())?;
    let same = |rank: u8, name: &str, named: &str| {
        (name.to_lowercase() == named.to_lowercase()).then_some((rank, name != named))
    };
    let ext = text(photo.extension()).unwrap_or_default();
    let by_stem = match () {
        () if is_raw(&ext) => 1,
        () if is_video(&ext) => 3,
        () => 2,
    };
    let whole = text(photo.file_name())?;
    same(0, &whole, &named)
        .or_else(|| same(by_stem, &text(photo.file_stem())?, &named))
        .or_else(|| same(4, &whole, without_number(&named)?))
}

/// The one of `photos` that the file `sidecar` is a sidecar of, by its name (see `names`). Of
/// several it names equally well, the first in path order.
pub fn photo_of_sidecar<'a>(
    sidecar: &Path,
    photos: impl IntoIterator<Item = &'a PathBuf>,
) -> Option<&'a PathBuf> {
    photos
        .into_iter()
        .filter(|photo| photo.extension().is_some() && !may_be_sidecar(photo))
        .filter_map(|photo| Some((names(sidecar, photo)?, photo)))
        .min()
        .map(|(_, photo)| photo)
}

/// Put each of `files` into the candidate of the photo it is a sidecar of, as a
/// [`MemberRole::Sidecar`]. One that is beside no photo becomes a candidate of its own, so every
/// file is in exactly one.
pub fn attach_sidecars(candidates: &mut Vec<ImportCandidate>, mut files: Vec<PathBuf>) {
    files.sort();
    // The photos by the names a sidecar can call them, so that a large folder is not searched for
    // every file in it.
    let mut by_name: HashMap<StemKey, Vec<(PathBuf, usize)>> = HashMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        for (path, _) in &candidate.members {
            let mut called: Vec<String> = [path.file_name(), path.file_stem()]
                .into_iter()
                .flatten()
                .map(|name| name.to_string_lossy().to_lowercase())
                .collect();
            called.dedup();
            for name in called {
                let key = (path.parent().map(PathBuf::from), name);
                by_name.entry(key).or_default().push((path.clone(), index));
            }
        }
    }
    for file in files {
        let called = file.file_stem().unwrap_or_default().to_string_lossy();
        let beside: Vec<&(PathBuf, usize)> = [Some(&*called), without_number(&called)]
            .into_iter()
            .flatten()
            .filter_map(|name| {
                by_name.get(&(file.parent().map(PathBuf::from), name.to_lowercase()))
            })
            .flatten()
            .collect();
        let photo = photo_of_sidecar(&file, beside.iter().map(|(path, _)| path));
        let index = photo.and_then(|photo| {
            let found = beside.iter().find(|(path, _)| path == photo);
            found.map(|(_, index)| *index)
        });
        if let Some(index) = index {
            let candidate = &mut candidates[index];
            candidate.source_paths.push(file.clone());
            candidate.members.push((file, MemberRole::Sidecar));
        } else {
            candidates.push(alone(file, AssetType::Sidecar, MemberRole::Sidecar));
        }
    }
}

/// The candidate of one file that nothing goes with.
fn alone(path: PathBuf, detected_type: AssetType, role: MemberRole) -> ImportCandidate {
    ImportCandidate {
        source_paths: vec![path.clone()],
        detected_type,
        stack_type: None,
        detection_method: None,
        detection_key: None,
        members: vec![(path, role)],
    }
}

// ── Grouping ─────────────────────────────────────────────────────────────────

/// Group a flat list of files by directory+stem, assigning member roles.
///
/// RAW+primary pairs → `RawJpeg` stack.
/// RAW-only (no primary) → standalone (no stack_hint).
/// Primary-only → standalone.
/// Video → always standalone, even beside a same-stem still.
/// Any other file → a sidecar of the photo it is named after ([`attach_sidecars`]), else standalone.
///
/// Every input file lands in exactly one candidate.
///
/// Files in different parent directories are never grouped together.
pub fn group_by_stem(files: &[PathBuf]) -> Vec<ImportCandidate> {
    let (sidecars, media): (Vec<PathBuf>, Vec<PathBuf>) =
        files.iter().cloned().partition(|path| may_be_sidecar(path));
    let mut candidates = group_media(&media);
    attach_sidecars(&mut candidates, sidecars);
    candidates
}

/// Group files none of which can be a sidecar.
fn group_media(files: &[PathBuf]) -> Vec<ImportCandidate> {
    // Map: (parent, lowercase_stem) → Vec<(path, lowercase_ext)>
    let mut by_stem: HashMap<StemKey, StemFiles> = HashMap::new();

    for path in files {
        let parent = path.parent().map(PathBuf::from);
        let stem = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        let ext = path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        by_stem
            .entry((parent, stem))
            .or_default()
            .push((path.clone(), ext));
    }

    let mut candidates = Vec::new();

    for ((_, stem), paths_exts) in by_stem {
        let mut raws: Vec<PathBuf> = paths_exts
            .iter()
            .filter(|(_, e)| is_raw(e))
            .map(|(p, _)| p.clone())
            .collect();
        let mut primaries: Vec<PathBuf> = paths_exts
            .iter()
            .filter(|(_, e)| is_primary(e))
            .map(|(p, _)| p.clone())
            .collect();
        let videos: Vec<PathBuf> = paths_exts
            .iter()
            .filter(|(_, e)| is_video(e))
            .map(|(p, _)| p.clone())
            .collect();
        let others: Vec<PathBuf> = paths_exts
            .iter()
            .filter(|(_, e)| !is_raw(e) && !is_primary(e) && !is_video(e))
            .map(|(p, _)| p.clone())
            .collect();

        if !raws.is_empty() && !primaries.is_empty() {
            // RAW+primary pair → RawJpeg stack, which one still stands for.
            primaries.sort();
            raws.sort();
            let mut members: Vec<(PathBuf, MemberRole)> = Vec::new();
            for p in &primaries {
                members.push((p.clone(), MemberRole::Primary));
            }
            for p in &raws {
                members.push((p.clone(), MemberRole::Raw));
            }
            keep_one_primary(&mut members);
            let source_paths: Vec<PathBuf> = members.iter().map(|(p, _)| p.clone()).collect();
            candidates.push(ImportCandidate {
                source_paths,
                detected_type: AssetType::Photo,
                stack_type: Some(StackType::RawJpeg),
                detection_method: Some(DetectionMethod::FilenameStem),
                detection_key: Some(stem.clone()),
                members,
            });
        } else if !raws.is_empty() || !primaries.is_empty() {
            // RAW-only or primary-only: each still is its own standalone candidate.
            let mut stills = if raws.is_empty() {
                primaries.clone()
            } else {
                raws.clone()
            };
            stills.sort();
            for still in stills {
                candidates.push(alone(still, AssetType::Photo, MemberRole::Primary));
            }
        }

        // Every video is its own standalone candidate, whether or not a still shares its stem:
        // an unpaired `IMG_0001.JPG` + `IMG_0001.MOV` is two originals, and neither may be
        // dropped (issue #695). Live Photo pairs were matched by content identifier before
        // this grouping ran.
        for video in videos {
            candidates.push(alone(video, AssetType::Video, MemberRole::Primary));
        }

        // Unrecognised extensions → each is kept as its own standalone candidate. The
        // extension lists above decide grouping only, never whether a file is backed up.
        for other in others {
            let (kind, role) = if other.extension().is_some() {
                (AssetType::Photo, MemberRole::Primary)
            } else {
                (AssetType::Sidecar, MemberRole::Sidecar)
            };
            candidates.push(alone(other, kind, role));
        }
    }

    candidates
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests;
