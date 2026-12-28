//! File and folder names (rules N1 to N6). A name comes from metadata, which another device or
//! another person may have written, so it is generated and never used as it is.

use std::collections::{HashMap, HashSet};

use capsule_core::domain::CaptureTime;
use capsule_core::sidecar::SidecarV1;
use jiff::civil::DateTime;
use jiff::tz::Offset;
use unicode_normalization::UnicodeNormalization as _;

use super::options::{Folders, NameScheme};

/// The longest stem or folder name, in bytes. What it leaves of the 255 a file system takes holds
/// a counter and the extensions.
const LONGEST: usize = 220;
/// The names of the files every export ends with.
pub(crate) const SUMS: &str = "SHA256SUMS";
pub(crate) const MANIFEST: &str = "capsule-export.json";

/// `text` as a name every common file system takes, or `None` when nothing of it is left.
pub(super) fn component(text: &str) -> Option<String> {
    let mut name: String = text
        .trim()
        .nfc()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            // Turning text around would show one extension and have another.
            | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => '_',
            c if c.is_control() => '_',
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
) -> String {
    let imported = || {
        let name = sidecar.original_filename.as_deref()?;
        component(name.rsplit_once('.').map_or(name, |(stem, _)| stem))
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
    /// The next counter to try for a stem, so that ten thousand photos of one name take ten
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

    /// A stem no other photo in `folder` has, whatever its files are, so that two files of one
    /// stem are always one photo. The first of a name keeps it, the next is `name (2)`.
    pub(super) fn stem(&mut self, folder: &str, wanted: &str) -> String {
        let path = key(&format!("{folder}{wanted}"));
        let counter = self.next.entry(path).or_insert(1);
        loop {
            let stem = if *counter == 1 {
                wanted.to_owned()
            } else {
                format!("{wanted} ({counter})")
            };
            *counter += 1;
            if self.stems.insert(key(&format!("{folder}{stem}"))) {
                return stem;
            }
        }
    }
}

fn key(path: &str) -> String {
    path.to_lowercase()
}

#[cfg(test)]
mod tests;
