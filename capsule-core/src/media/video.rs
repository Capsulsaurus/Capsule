//! What the container of a video says about its main video track, for the sidecar's `video` key, and
//! about when it was recorded.
//!
//! Rawshift reads the container: MP4, QuickTime, Matroska, WebM and AVI. This module picks the track
//! and bounds what is read of the file. No frame is decoded.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::Timestamp;
use jiff::civil::DateTime;
use rawshift_video::{FourCc, VideoFile, VideoMetadata};

use super::guarded;
use crate::domain::{CaptureTime, CaptureTzSource};
use crate::exif::{ExifExtract, ResolvedCapture, resolve_timezone};
use crate::sidecar::capture_facts::is_possible;
use crate::sidecar::{CaptureTz, VideoInfo};

#[cfg(any(test, feature = "test-support"))]
pub mod fixtures;

/// The most that is read of one video: 256 MiB. The index of a day of video is smaller, and a
/// damaged size can claim the whole file for it, which Rawshift would hold in memory.
pub const READ_LIMIT: u64 = 256 << 20;

/// What the container of a video says.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoFacts {
    /// Its first video track.
    pub info: Option<VideoInfo>,
    /// What the camera's clock showed, as Apple devices write it beside the header, and the offset
    /// of that clock (`+02:00`) where it is there too. The same facts as EXIF has of a still.
    pub local_time: Option<(DateTime, Option<String>)>,
    /// When the file was made, as its header says. MP4 and QuickTime state it in UTC, and AVI on a
    /// clock whose offset it does not know.
    pub container_time: Option<ResolvedCapture>,
}

impl VideoFacts {
    /// Give `exif`, which was read from the same file, the time the camera's clock showed.
    pub fn date(&self, exif: &mut ExifExtract) {
        if let Some((clock, offset)) = &self.local_time
            && exif.date_time_original.is_none()
        {
            exif.date_time_original = Some(*clock);
            exif.offset_time_original.clone_from(offset);
        }
    }
}

/// What `reader`, a video, records of its first video track and of its time, for a clock that shows
/// `now`. A time that cannot be true is none.
///
/// Nothing if it is no container that Rawshift reads. That is never a reason to refuse the file. An
/// error of `reader` gives nothing as well, and whoever signs what this says has to watch for one.
pub fn read_video<R>(reader: R, now: Timestamp) -> VideoFacts
where
    R: Read + Seek + Send + Sync + 'static,
{
    let Some(video) = open_within(reader, READ_LIMIT) else {
        return VideoFacts::default();
    };
    let facts = VideoFacts {
        info: track_info(&video),
        local_time: local_time(video.metadata(), now),
        container_time: container_time(video.metadata(), now),
    };
    tracing::debug!(
        stated = ?video.metadata().container.creation_time,
        local = ?facts.local_time,
        container = ?facts.container_time,
        "video: recording time read"
    );
    facts
}

/// What `reader`, a video, records of its first video track.
///
/// `None` if it is no container that Rawshift reads, has no video track, or says nothing of it. That
/// is never a reason to refuse the file, so an error of `reader` gives `None` as well.
pub fn read_video_info<R>(reader: R) -> Option<VideoInfo>
where
    R: Read + Seek + Send + Sync + 'static,
{
    track_info(&open_within(reader, READ_LIMIT)?)
}

#[tracing::instrument(level = "debug", skip(reader))]
fn open_within<R>(reader: R, limit: u64) -> Option<VideoFile>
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
    Some(video)
}

/// The local time of recording that Apple writes, where it can be true.
fn local_time(metadata: &VideoMetadata, now: Timestamp) -> Option<(DateTime, Option<String>)> {
    let stated = &metadata.common.datetime;
    // Rawshift writes it as EXIF does.
    let clock = stated.datetime_original.as_deref()?;
    let clock = DateTime::strptime("%Y:%m:%d %H:%M:%S", clock).ok()?;
    let offset = stated.offset_time.clone();
    let resolved = resolve_timezone(&ExifExtract {
        date_time_original: Some(clock),
        offset_time_original: offset.clone(),
        ..ExifExtract::default()
    })?;
    is_possible(&resolved.time, now).then_some((clock, offset))
}

/// The creation time of the container, where it can be true. A clock at zero is none.
fn container_time(metadata: &VideoMetadata, now: Timestamp) -> Option<ResolvedCapture> {
    let stated = metadata.container.creation_time.as_deref()?;
    let time = parse_container_time(stated)?.whole_second();
    if !is_possible(&time, now) {
        tracing::debug!(
            stated,
            "video: the container's time cannot be true; not taken"
        );
        return None;
    }
    let tz = match time {
        CaptureTime::Floating(_) => Some(CaptureTzSource::Floating),
        CaptureTime::Instant { offset, .. } => offset.map(|_| CaptureTzSource::OffsetExif),
    };
    Some(ResolvedCapture {
        time,
        tz: tz.map(CaptureTz::new),
    })
}

/// A time as containers write it: RFC 3339, which Rawshift makes of a header's number, or one of the
/// texts that cameras put in an AVI. Those have no offset, so they stay floating. A date without a
/// time is none.
fn parse_container_time(text: &str) -> Option<CaptureTime> {
    let mut words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || c == '\0')
        .filter(|word| !word.is_empty())
        .collect();
    // `Fri Mar  4 05:06:07 2022`: the date says the weekday already.
    if words.len() == 5 {
        words.remove(0);
    }
    let text = words.join(" ");
    text.parse().ok().or_else(|| {
        [
            "%b %d %H:%M:%S %Y",
            "%Y:%m:%d %H:%M:%S",
            "%Y-%m-%d %H:%M:%S",
            "%Y/%m/%d %H:%M:%S",
        ]
        .iter()
        .find_map(|format| DateTime::strptime(format, &text).ok())
        .map(CaptureTime::Floating)
    })
}

fn track_info(video: &VideoFile) -> Option<VideoInfo> {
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
