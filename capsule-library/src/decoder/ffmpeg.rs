//! An FFmpeg library that is there and of a version Capsule cannot use. The loader says only that the
//! versions it was asked for are missing, which reads as if there were no FFmpeg at all.

use std::fs;
use std::path::PathBuf;

use super::UnfitFfmpeg;

/// How far the version of `libavcodec` is ahead of FFmpeg's own: 61 is of FFmpeg 7. It held for
/// every version from 4 to 9.
const AHEAD: u32 = 54;

/// The folders the loader looks for a library in, as far as files tell.
pub(super) fn folders() -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = std::env::var_os("LD_LIBRARY_PATH")
        .map_or_else(Vec::new, |paths| std::env::split_paths(&paths).collect());
    let listed = fs::read_dir("/etc/ld.so.conf.d").into_iter().flatten();
    for file in listed.flatten() {
        let text = fs::read_to_string(file.path()).unwrap_or_default();
        let paths = text.lines().map(str::trim);
        folders.extend(paths.filter(|line| line.starts_with('/')).map(Into::into));
    }
    folders.extend(["/usr/local/lib", "/usr/lib64", "/lib64", "/usr/lib", "/lib"].map(Into::into));
    folders
}

/// The newest FFmpeg library in `folders`. Asked only where none could be used.
pub(super) fn unfit(folders: &[PathBuf]) -> Option<UnfitFfmpeg> {
    let files = folders
        .iter()
        .filter_map(|folder| fs::read_dir(folder).ok());
    let files = files.flatten().flatten();
    let found = files.filter_map(|file| {
        let name = file.file_name();
        // `libavcodec.so.60`, and not `libavcodec.so.60.31.102` beside it.
        let version = name.to_str()?.strip_prefix("libavcodec.so.")?;
        let version = version.parse::<u32>().ok()?.checked_sub(AHEAD)?;
        Some(UnfitFfmpeg {
            library: file.path(),
            version,
        })
    });
    found.max_by_key(|found| found.version)
}

#[cfg(test)]
mod tests;
