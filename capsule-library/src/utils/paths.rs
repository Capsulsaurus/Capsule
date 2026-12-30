//! Path helpers with no knowledge of the library layout.
//!
//! [`tmp_path`] lives here rather than beside the library's own path helpers because it encodes
//! no layout at all — it appends `.tmp` to whatever it is given. Keeping it here lets
//! [`capsule_core::sidecar`] do atomic writes without importing `library`, which was the one real
//! `sidecar -> library` edge (the rest of that pair is rustdoc links).

use std::path::{Path, PathBuf};

#[cfg(test)]
use super::power_cut::{Step, note};
use crate::import::relocate::steps::{Step as Cuts, reach};

/// Make a directory entry durable: `fsync` the directory so a `rename`, `mkdir`, or newly
/// created file inside it survives a crash that happens after the call returned. The partner
/// of [`tmp_path`]'s write-then-rename.
///
/// A Unix primitive: on other platforms this is a documented no-op rather than a failure (a
/// directory cannot be opened as a file there), mirroring `capsule-server`'s blob store.
#[cfg(unix)]
pub(crate) fn sync_dir(path: &Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()?;
    #[cfg(test)]
    note(Step::FlushFolder(path.to_owned()));
    Ok(())
}

/// No-op: fsyncing a directory is a Unix primitive. See the Unix variant.
#[cfg(not(unix))]
pub(crate) fn sync_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Flush a file that was written without it, such as by [`write_replaceable`]. Its name is flushed
/// with the directory ([`sync_dir`]).
pub(crate) fn sync_file(path: &Path) -> std::io::Result<()> {
    // Windows flushes only through a handle that may write.
    std::fs::OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(path)?
        .sync_all()?;
    #[cfg(test)]
    {
        FLUSHED.with_borrow_mut(|flushed| flushed.push(path.to_owned()));
        note(Step::Flush(path.to_owned()));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// What [`sync_file`] flushed on this thread. A test cannot cut the power to see it.
    pub(crate) static FLUSHED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Appends `.tmp` to any path.
///
/// The write-then-rename partner for atomic file replacement: write to `tmp_path(p)`, fsync,
/// then rename onto `p` so a reader never observes a half-written file.
#[must_use]
pub fn tmp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Replace `path` with `bytes` through [`tmp_path`] and without a flush, for a file that can be made
/// again. A process that is killed leaves the previous file or the new one, whole. A power cut can
/// leave a short or an empty one, so whoever reads it has to notice that.
pub(crate) fn write_replaceable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = tmp_path(path);
    reach(Cuts::Picture)
        .and_then(|()| std::fs::write(&tmp, bytes))
        .and_then(|()| reach(Cuts::ShowPicture))
        .and_then(|()| std::fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
}

/// Replace `path` with `bytes`, durably: write [`tmp_path`], flush it, rename it into place and
/// flush the directory. A crash at any point leaves the previous file or the new one, whole.
///
/// The parent directory must exist. Every library file that is replaced as a whole and cannot
/// be rebuilt from another goes through here; a bare `fs::write` truncates the old bytes first,
/// and a rename without the flush can publish an empty file after a power cut.
pub(crate) fn write_durable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    crate::library::volume::faults::check(path)?;
    let tmp = tmp_path(path);
    let mut file = std::fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    #[cfg(test)]
    {
        note(Step::Write(tmp.clone(), bytes.to_owned()));
        note(Step::Flush(tmp.clone()));
        note(Step::Rename(tmp, path.to_owned()));
    }
    path.parent().map_or(Ok(()), sync_dir)
}

#[cfg(test)]
mod tests;
