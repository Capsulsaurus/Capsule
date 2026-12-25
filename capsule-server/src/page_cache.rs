//! Reading a file from its device rather than from memory.

use std::path::Path;

/// Drop the kernel's cached pages of the file at `path`, so the next read comes from the device.
///
/// Best effort: only clean pages can be dropped, another process may read them back in, and a
/// target without `posix_fadvise` keeps its cache.
///
/// # Errors
///
/// The file cannot be opened, or the kernel refuses the advice.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) async fn evict(path: &Path) -> std::io::Result<()> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let file = std::fs::File::open(&path)?;
        rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed)?;
        tracing::trace!(path = %path.display(), "dropped a file's cached pages");
        Ok(())
    })
    .await
    .map_err(std::io::Error::other)?
}

/// The stand-in where the kernel takes no such advice.
///
/// # Errors
///
/// Never.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(crate) async fn evict(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
