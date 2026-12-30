//! File and folder names (rules N1 to N6). A name comes from metadata, which another device or
//! another person may have written, so none is used before it is known to be one plain name.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use capsule_core::domain::CaptureTime;
use capsule_core::sidecar::SidecarV1;
use jiff::civil::DateTime;
use jiff::tz::Offset;
use unicode_normalization::UnicodeNormalization as _;

use super::options::{Container, Folders, NameScheme};
use crate::library::filesystem::Filesystem;

/// The longest stem or folder name, in bytes. What it leaves of the 255 a file system takes holds
/// a counter and the extensions.
const LONGEST: usize = 220;
/// The names of the files every export ends with.
pub(crate) const SUMS: &str = "SHA256SUMS";
pub(crate) const MANIFEST: &str = "capsule-export.json";

/// The filesystems that take only the names Windows does, as Linux and Apple platforms name them.
const WINDOWS_TYPES: [&str; 8] = [
    "exfat", "fuseblk", "msdos", "ntfs", "ntfs3", "ntfs-3g", "umsdos", "vfat",
];

/// Characters that turn text around, so that a name would show one ending and have another.
fn turns_text(c: char) -> bool {
    matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// The names the place of an export takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Target {
    /// Those every common system takes: an archive is unpacked anywhere.
    Portable,
    /// Every name of a Unix filesystem.
    Unix,
}

impl Target {
    /// What `container` in `destination` takes.
    pub(super) fn of(container: Container, destination: &Path) -> Self {
        if container == Container::Folder && cfg!(unix) {
            Self::on(&Filesystem::of(destination))
        } else {
            Self::Portable
        }
    }

    /// One that is not identified is a Unix one, since those of Windows are.
    fn on(filesystem: &Filesystem) -> Self {
        match filesystem {
            Filesystem::Network(_) => Self::Portable,
            Filesystem::Other(name) => {
                let bare = name.strip_prefix("fuse.").unwrap_or(name);
                if WINDOWS_TYPES.contains(&bare) {
                    Self::Portable
                } else {
                    Self::Unix
                }
            }
            Filesystem::Unidentified => Self::Unix,
        }
    }

    /// Whether `name` can be a file's here as it is, with room for a counter and the endings of
    /// its sidecars.
    pub(super) fn holds(self, name: &str) -> bool {
        let is_one = !name.is_empty() && name.len() <= LONGEST && name != "." && name != "..";
        let is_plain = |c: char| !c.is_control() && !turns_text(c) && c != '/' && c != '\\';
        is_one
            && name.chars().all(is_plain)
            && match self {
                Self::Unix => true,
                Self::Portable => {
                    let composed: String = name.nfc().collect();
                    // A first dot is no trouble anywhere.
                    let visible = composed.strip_prefix('.').unwrap_or(&composed);
                    component(visible).as_deref() == Some(visible)
                }
            }
    }
}

/// `name` before its ending, and the ending with its dot. A first dot begins none.
fn split(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    }
}

/// The imported `name` as `target` can hold it, before its ending and the ending: `name` itself
/// where it can.
pub(super) fn imported(name: &str, target: Target) -> Option<(String, String)> {
    let owned = |(stem, ending): (&str, &str)| (stem.to_owned(), ending.to_owned());
    if target.holds(name) {
        return Some(owned(split(name)));
    }
    let (stem, ending) = split(name);
    let is_kept = (2..=17).contains(&ending.len())
        && ending.bytes().skip(1).all(|b| b.is_ascii_alphanumeric());
    if is_kept {
        Some((component(stem)?, ending.to_owned()))
    } else {
        Some(owned(split(&component(name)?)))
    }
}

/// `text` as a name every common file system takes, or `None` when nothing of it is left.
pub(super) fn component(text: &str) -> Option<String> {
    let mut name: String = text
        .trim()
        .nfc()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() || turns_text(c) => '_',
            c => c,
        })
        .collect();
    shorten(&mut name);
    if name.starts_with('.') {
        // Neither hidden, nor `..`.
        name.replace_range(..1, "_");
    }
    if is_device(&name) {
        // Before the first dot, since a device keeps its meaning whatever follows one.
        name.insert(name.find('.').unwrap_or(name.len()), '_');
        // The limit counts the `_`. What is cut comes after it, so the name stays no device.
        shorten(&mut name);
    }
    (!name.is_empty()).then_some(name)
}

/// Cut `name` to [`LONGEST`] bytes at a character boundary, and to an end no file system drops.
fn shorten(name: &mut String) {
    let mut cut = name.len().min(LONGEST);
    while !name.is_char_boundary(cut) {
        cut -= 1;
    }
    name.truncate(cut);
    name.truncate(
        name.trim_end_matches(|c: char| c == '.' || c.is_whitespace())
            .len(),
    );
}

/// Whether Windows takes `name` for a device, whatever follows its first dot.
fn is_device(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    port.is_some_and(|n| {
        let mut digits = n.chars();
        matches!(
            digits.next(),
            Some('1'..='9' | '\u{B9}' | '\u{B2}' | '\u{B3}')
        ) && digits.next().is_none()
    })
}

/// The wall clock where and when the photo was taken.
pub(super) fn local_time(sidecar: &SidecarV1) -> Option<DateTime> {
    Some(match sidecar.effective_capture_time()? {
        CaptureTime::Instant { at, offset } => offset.unwrap_or(Offset::UTC).to_datetime(at),
        CaptureTime::Floating(local) => local,
    })
}

/// The name of the photo `sidecar` describes, without an extension. `counter` is its place in the
/// export and `width` the digits every counter has.
pub(super) fn stem(
    sidecar: &SidecarV1,
    scheme: &NameScheme,
    counter: usize,
    width: usize,
    target: Target,
) -> String {
    let imported = || {
        let name = sidecar.original_filename.as_deref()?;
        imported(name, target).map(|(stem, _)| stem)
    };
    let named = match scheme {
        NameScheme::Original => imported(),
        NameScheme::Title => sidecar
            .caption
            .get()
            .and_then(|caption| component(caption.trim().lines().next()?))
            .or_else(imported),
        NameScheme::Sequential(prefix) => {
            let name = component(&format!("{prefix}{counter:0width$}"));
            name.or_else(imported)
        }
        NameScheme::Id => None,
    };
    if let Some(name) = named {
        return name;
    }
    match (scheme, local_time(sidecar)) {
        (NameScheme::Id, _) | (_, None) => sidecar.uuid.to_string(),
        (_, Some(taken)) => taken.strftime("%Y-%m-%d_%H%M%S").to_string(),
    }
}

/// The folder of the photo, as path components.
pub(super) fn folder(sidecar: &SidecarV1, album: Option<&str>, folders: Folders) -> Vec<String> {
    let taken = local_time(sidecar);
    let dated = |format: &str| match taken {
        Some(taken) => taken
            .strftime(format)
            .to_string()
            .split('/')
            .map(str::to_owned)
            .collect(),
        None => vec!["Undated".to_owned()],
    };
    let album = || vec![album.and_then(component).unwrap_or("Album".to_owned())];
    match folders {
        Folders::None => Vec::new(),
        Folders::Album => album(),
        Folders::Month => dated("%Y/%m"),
        Folders::Day => dated("%Y-%m-%d"),
        Folders::AlbumMonth => [album(), dated("%Y/%m")].concat(),
        Folders::AlbumDay => [album(), dated("%Y-%m-%d")].concat(),
    }
}

/// The names already given, compared without case, since many file systems do.
#[derive(Debug, Default)]
pub(super) struct Taken {
    /// Every file, since a photo's sidecar may have the name another photo's file would get.
    files: HashSet<String>,
    stems: HashSet<String>,
    /// Folders by their caseless name, with the spelling the first one had.
    folders: HashMap<String, String>,
    /// The next counter to try for a name, so that ten thousand photos of one name take ten
    /// thousand steps.
    next: HashMap<String, usize>,
}

impl Taken {
    /// The path prefix of `folder`, as the first photo in it spelled it.
    pub(super) fn folder(&mut self, folder: &[String]) -> String {
        let mut path = String::new();
        for name in folder {
            path.push_str(name);
            if [SUMS, MANIFEST].map(key).contains(&key(&path)) {
                path.push('_');
            }
            let spelled = self.folders.entry(key(&path)).or_insert(path);
            path = format!("{spelled}/");
        }
        path
    }

    /// Take the path of every file of one photo, unless one is taken. Then nothing is.
    pub(super) fn files<'a>(&mut self, paths: impl Iterator<Item = &'a str> + Clone) -> bool {
        let reserved = [SUMS, MANIFEST].map(key);
        let mut paths = paths.map(key);
        let free = paths
            .clone()
            .all(|path| !reserved.contains(&path) && !self.files.contains(&path));
        if free {
            self.files.extend(&mut paths);
        }
        free
    }

    /// What to add to `wanted` before its ending: nothing the first time, then ` (2)`.
    pub(super) fn counter(&mut self, wanted: &str) -> String {
        let counter = self.next.entry(key(wanted)).or_insert(0);
        *counter += 1;
        if *counter == 1 {
            String::new()
        } else {
            format!(" ({counter})")
        }
    }

    /// Take `stem`, and say whether it was free.
    pub(super) fn stem(&mut self, stem: &str) -> bool {
        self.stems.insert(key(stem))
    }

    /// Whether `stem` is free.
    pub(super) fn is_free_stem(&self, stem: &str) -> bool {
        !self.stems.contains(&key(stem))
    }

    /// Take `path`, unless it is taken.
    pub(super) fn file(&mut self, path: &str) -> bool {
        self.files([path].into_iter())
    }

    /// Give back `path`, which was kept for a file that has another name.
    pub(super) fn release(&mut self, path: &str) {
        self.files.remove(&key(path));
    }
}

/// What two names have in common that some file system takes for one: neither case nor the way an
/// accent is written tells names apart.
pub(super) fn key(path: &str) -> String {
    path.nfc().collect::<String>().to_lowercase()
}

#[cfg(test)]
mod tests;
