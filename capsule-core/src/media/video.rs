//! What the container of a video says about its main video track, for the sidecar's `video` key.
//!
//! Rawshift reads the container: MP4, QuickTime, Matroska, WebM and AVI. This module picks the track
//! and bounds what is read of the file. No frame is decoded.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rawshift_video::{FourCc, VideoFile};

use super::guarded;
use crate::sidecar::VideoInfo;

#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;

/// The most that is read of one video: 256 MiB. The index of a day of video is smaller, and a
/// damaged size can claim the whole file for it, which Rawshift would hold in memory.
pub const READ_LIMIT: u64 = 256 << 20;

/// What `reader`, a video, records of its first video track.
///
/// `None` if it is no container that Rawshift reads, has no video track, or says nothing of it. That
/// is never a reason to refuse the file, so an error of `reader` gives `None` as well.
pub fn read_video_info<R>(reader: R) -> Option<VideoInfo>
where
    R: Read + Seek + Send + Sync + 'static,
{
    read_within(reader, READ_LIMIT)
}

#[tracing::instrument(level = "debug", skip(reader))]
fn read_within<R>(reader: R, limit: u64) -> Option<VideoInfo>
where
    R: Read + Seek + Send + Sync + 'static,
{
    let cut_off = Arc::new(AtomicBool::new(false));
    let source = Limited {
        reader,
        left: limit,
        cut_off: Arc::clone(&cut_off),
    };
    let video = match guarded("video container", || Ok(VideoFile::open(source))) {
        Ok(Ok(video)) => video,
        Ok(Err(error)) => {
            tracing::debug!(%error, "video: the container does not read; no facts recorded");
            return None;
        }
        // `guarded` has logged the panic.
        Err(_) => return None,
    };
    if cut_off.load(Ordering::Relaxed) {
        // Rawshift takes a failed read between two fragments for the end of the file, and what it
        // adds up is then too short.
        tracing::warn!("video: the index is too large to read; no facts recorded");
        return None;
    }
    let Some(track) = video.primary_video_track() else {
        tracing::debug!("video: no video track; no facts recorded");
        return None;
    };
    let fourcc = track.fourcc.map(FourCc::get);
    let codec = track.codec_id.as_deref().map(str::as_bytes);
    // How long the whole plays, where it says so. A track can start late or end early.
    let stated = video.metadata().container.duration;
    let info = VideoInfo::new(
        codec.or(fourcc.as_ref().map(<[u8; 4]>::as_slice)),
        track
            .frame_rate
            .map(|rate| [rate.numerator, rate.denominator]),
        stated.filter(|time| !time.is_zero()).or(track.duration),
    );
    tracing::debug!(container = ?video.container(), ?info, "video: container read");
    info
}

/// A reader that fails after `left` more bytes, wherever they are read, and tells that it did.
struct Limited<R> {
    reader: R,
    left: u64,
    cut_off: Arc<AtomicBool>,
}

impl<R: Read> Read for Limited<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 && !buffer.is_empty() {
            self.cut_off.store(true, Ordering::Relaxed);
            return Err(io::Error::other("the limit on what is read of a video"));
        }
        loop {
            match self.reader.by_ref().take(self.left).read(buffer) {
                // Rawshift's first read, which tells the container, does not try again.
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    tracing::trace!("video: a read was interrupted; trying again");
                }
                read => {
                    let read = read?;
                    self.left -= read as u64;
                    return Ok(read);
                }
            }
        }
    }
}

impl<R: Seek> Seek for Limited<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

#[cfg(test)]
mod tests;
