//! What a file system keeps beside a source file and a copy of it does not have: its extended
//! attributes, where file managers put tags and ratings.

use std::path::Path;

/// Names that systems and downloads leave on a file by themselves. Nobody misses them.
#[cfg(target_vendor = "apple")]
const OF_THE_SYSTEM: [&str; 4] = [
    "com.apple.lastuseddate#PS",
    "com.apple.macl",
    "com.apple.provenance",
    "com.apple.quarantine",
];

/// The names of the extended attributes a person or a program put on the file at `path`, sorted.
/// None where the file system has none, for a file in an archive, and where they cannot be listed,
/// which is logged: the import of the file does not depend on it.
pub(crate) fn names_at(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = match listed(path) {
        Ok(list) => list
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .filter(|name| is_kept_by_somebody(name))
            .collect(),
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "import: extended attributes not listed");
            Vec::new()
        }
    };
    names.sort_unstable();
    names
}

/// On Linux only the `user` names are anybody's own: the others are the system's labels and access
/// lists.
#[cfg(not(target_vendor = "apple"))]
fn is_kept_by_somebody(name: &str) -> bool {
    name.starts_with("user.")
}

#[cfg(target_vendor = "apple")]
fn is_kept_by_somebody(name: &str) -> bool {
    !OF_THE_SYSTEM.contains(&name)
}

/// The names at `path`, each with a zero byte after it.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn listed(path: &Path) -> std::io::Result<Vec<u8>> {
    // The most that Linux gives. An Apple system has no bound, and a longer list is an error.
    let mut list = vec![0; 64 * 1024];
    let length = rustix::fs::listxattr(path, &mut list[..])?;
    list.truncate(length);
    Ok(list)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
#[expect(clippy::unnecessary_wraps, reason = "it can fail on the other systems")]
fn listed(_path: &Path) -> std::io::Result<Vec<u8>> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests;
