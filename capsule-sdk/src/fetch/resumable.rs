//! File-backed resumable download (SSoT: [Download & Sync] §Resumption and Verification).
//!
//! [`RangedFetcher::fetch_to_file`] lands a blob at a destination path through a partial file
//! beside it ([`partial_path`]):
//!
//! - **The partial's length is the resume position.** Each window is written and then
//!   `fsync`ed before the next is requested, so the length a later attempt reads never counts a
//!   byte that is not on disk. There is no separate counter that could run ahead of the data.
//! - **Resume across a restart.** A new attempt — in this process or the next — hashes the
//!   bytes the partial already holds and asks the source only for the rest.
//! - **Atomic landing.** The destination name appears only by a `rename` of the partial after
//!   the content address verifies over every byte, so no reader ever sees a partial or
//!   unverified file under the final name.
//! - **A partial that cannot be trusted is discarded.** A content-address mismatch deletes it, a
//!   partial longer than the blob is emptied, and so is one whose flush the disk refused: after
//!   that nothing says which of its bytes were saved. The download then starts over, once.
//!
//! Any other failure — transient, stalled, refused, a full disk — keeps the partial, so the next
//! attempt resumes from it. The partial is keyed by the destination path, so one
//! destination names one content address: a partial left by a different blob fails
//! verification and is discarded, never renamed into place.
//!
//! [Download & Sync]: https://docs/design/transfer/download/

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use tracing::instrument;

use super::{BlobSource, FetchError, HeldPrefix, RangedFetcher};
use crate::net::{ConnectionClass, MonotonicClock, Sleeper, TransferSignal};

/// The suffix [`partial_path`] appends to a destination's file name.
pub const PARTIAL_SUFFIX: &str = ".partial";

/// The read buffer used to re-hash a partial on resume: bounded, whatever the partial's size.
const REHASH_BUFFER: usize = 64 * 1024;

/// The partial file a download to `dest` is written to before it is renamed into place:
/// `dest` with [`PARTIAL_SUFFIX`] appended, in the same directory so the rename stays on one
/// filesystem and is atomic.
#[must_use]
pub fn partial_path(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(PARTIAL_SUFFIX);
    PathBuf::from(name)
}

impl<S: Sleeper, C: MonotonicClock> RangedFetcher<S, C> {
    /// Fetch a whole blob into the file `dest`, resumable across a process restart, and make it
    /// visible under `dest` only once its content address verifies.
    ///
    /// Bytes land in [`partial_path`]`(dest)` as they arrive, one bounded window at a time (as
    /// [`fetch_into`](Self::fetch_into)), each `fsync`ed before the next is requested. An
    /// attempt that finds a partial already there re-hashes it in bounded memory and resumes
    /// from its length. On success the partial is synced and atomically renamed over `dest`;
    /// the directory holding `dest` is then synced, and a failure of that last sync is logged,
    /// not returned, because the verified blob has already landed.
    ///
    /// Two failures start over once, from the first byte, because what the partial holds cannot
    /// be trusted: a flush the disk refused, and a resumed partial whose bytes turn out not to
    /// be the blob's. A second refused flush is [`FetchError::LocalStorage`]. A disk that is
    /// **full** is neither: the partial is cut back to its last flushed window and kept.
    ///
    /// On [`FetchError::IntegrityFailed`] and [`FetchError::LocalStorage`] the partial is
    /// deleted and `dest` is untouched. Every other error leaves the partial for the next
    /// attempt to resume. `dest`'s directory must exist.
    pub async fn fetch_to_file<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
        dest: &Path,
    ) -> Result<Vec<TransferSignal>, FetchError> {
        self.fetch_to_file_flushing(source, hash, expected_len, dest, File::sync_data)
            .await
    }

    /// [`fetch_to_file`](Self::fetch_to_file) with the flush injected, so a test can refuse one.
    #[instrument(
        skip(self, source, dest, flush),
        fields(dest = %dest.display(), class = ?self.class)
    )]
    pub(super) async fn fetch_to_file_flushing<B: BlobSource>(
        &self,
        source: &B,
        hash: &str,
        expected_len: u64,
        dest: &Path,
        mut flush: impl FnMut(&File) -> io::Result<()> + Send,
    ) -> Result<Vec<TransferSignal>, FetchError> {
        let partial = partial_path(dest);
        let mut restarted = false;
        loop {
            let (mut file, held) =
                open_partial(&partial, expected_len).map_err(FetchError::Sink)?;
            let resumed = held.len();
            if resumed > 0 {
                tracing::info!(
                    hash,
                    held = resumed,
                    expected_len,
                    "resuming download from its partial file"
                );
            } else {
                tracing::debug!(hash, expected_len, "starting download into a partial file");
            }
            let mut flushed = resumed;
            let outcome = self
                .run_from(
                    source,
                    hash,
                    expected_len,
                    self.sink_window(),
                    held,
                    &mut file,
                    |file: &mut File| {
                        flush(file)?;
                        flushed = file.stream_position()?;
                        Ok(())
                    },
                )
                .await;
            // Once more over the whole file: a partial an earlier run completed was not flushed here.
            let outcome = outcome.and_then(|signals| {
                flush(&file).map_err(FetchError::LocalStorage)?;
                Ok(signals)
            });
            match outcome {
                Ok(signals) => {
                    drop(file);
                    land(&partial, dest).map_err(FetchError::Sink)?;
                    tracing::info!(
                        hash,
                        expected_len,
                        "download verified and renamed into place"
                    );
                    return Ok(signals);
                }
                Err(FetchError::Sink(error) | FetchError::LocalStorage(error))
                    if disk_full(&error) =>
                {
                    // Nothing past the last flush is known to be on disk.
                    if let Err(cut) = file.set_len(flushed) {
                        tracing::warn!(hash, %cut, "the partial could not be cut back; it is re-hashed on resume");
                    }
                    tracing::warn!(hash, held = flushed, %error, "the disk is full; partial kept for resume");
                    return Err(FetchError::Sink(error));
                }
                Err(FetchError::LocalStorage(error)) => {
                    drop(file);
                    discard(&partial);
                    if restarted {
                        tracing::error!(hash, %error, "the disk refused to flush the download twice");
                        return Err(FetchError::LocalStorage(error));
                    }
                    tracing::warn!(hash, %error, "a flush failed; starting the download over once");
                    restarted = true;
                }
                Err(error @ FetchError::IntegrityFailed { .. }) => {
                    drop(file);
                    discard(&partial);
                    if resumed == 0 || restarted {
                        return Err(error);
                    }
                    tracing::warn!(
                        hash,
                        "the resumed partial was not the blob's; starting over once"
                    );
                    restarted = true;
                }
                Err(error) => {
                    // Nothing to resume: no byte landed, or the blob is never coming.
                    if flushed == 0 || error.is_permanent() {
                        drop(file);
                        discard(&partial);
                        return Err(error);
                    }
                    tracing::debug!(hash, held = flushed, %error, "download interrupted; partial kept for resume");
                    return Err(error);
                }
            }
        }
    }
}

/// Whether a local write failed for lack of space, which a later attempt may well have.
fn disk_full(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    )
}

/// Fetch a whole blob into the file `dest` — the unmetered convenience over
/// [`RangedFetcher::fetch_to_file`], the file-backed counterpart of
/// [`fetch_blob_into`](super::fetch_blob_into).
pub async fn fetch_blob_to_file<S: BlobSource>(
    source: &S,
    hash: &str,
    expected_len: u64,
    dest: &Path,
) -> Result<(), FetchError> {
    RangedFetcher::new(ConnectionClass::Unmetered)
        .fetch_to_file(source, hash, expected_len, dest)
        .await
        .map(drop)
}

/// Open (or create) the partial, positioned at its end, with the hash of what it holds.
///
/// A partial longer than the blob cannot be a prefix of it, so it is truncated and the fetch
/// starts over.
fn open_partial(partial: &Path, expected_len: u64) -> io::Result<(File, HeldPrefix)> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(partial)?;
    let mut held = file.metadata()?.len();
    if held > expected_len {
        tracing::warn!(
            partial = %partial.display(),
            held,
            expected_len,
            "partial is longer than the blob; discarding it"
        );
        file.set_len(0)?;
        file.sync_data()?;
        held = 0;
    }
    let mut prefix = HeldPrefix::default();
    let mut buffer = vec![0u8; REHASH_BUFFER];
    file.seek(SeekFrom::Start(0))?;
    while prefix.len() < held {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        prefix.absorb(&buffer[..read]);
    }
    if prefix.len() != held {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "partial reported {held} bytes but {} could be read",
                prefix.len()
            ),
        ));
    }
    file.seek(SeekFrom::Start(held))?;
    Ok((file, prefix))
}

/// Rename the verified partial over `dest`, then make the rename itself durable.
///
/// Only a failed rename is an error: the partial is then still in place for the next attempt.
/// Once the rename returns, the verified blob is at `dest` and the partial is gone, so a failure
/// to `fsync` the parent directory is logged rather than raised. A crash before the directory
/// reaches disk can at worst revert the rename, which brings back the complete partial; the next
/// attempt re-verifies it and lands it without fetching a byte.
fn land(partial: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(partial, dest)?;
    if let Err(error) = sync_parent(dest) {
        tracing::warn!(
            dest = %dest.display(),
            %error,
            "download landed but its directory could not be synced; the rename may not survive a crash"
        );
    }
    Ok(())
}

/// `fsync` the directory holding `path`, so a rename into it survives a crash. Windows has no
/// directory handle to sync; its rename is already durable once it returns.
#[cfg(unix)]
fn sync_parent(path: &Path) -> io::Result<()> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Delete a partial there is nothing to resume from. A failure to delete is logged, not raised:
/// the error that ended the fetch is the one the caller acts on, and the next attempt re-verifies
/// anyway.
fn discard(partial: &Path) {
    match fs::remove_file(partial) {
        Ok(()) => tracing::debug!(partial = %partial.display(), "partial discarded"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::error!(
            partial = %partial.display(),
            %error,
            "a partial that cannot be resumed could not be deleted"
        ),
    }
}
