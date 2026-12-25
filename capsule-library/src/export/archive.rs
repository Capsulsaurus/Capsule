//! What an export is written into: a folder, a ZIP or a tar archive, always front to back
//! (rules Z1 to Z3 and N7).

use std::io::{self, Read, Write};

use flate2::Compression;
use flate2::write::GzEncoder;
use jiff::Timestamp;
use jiff::civil::DateTime;
use sha2::{Digest as _, Sha256};
use zip::write::{FileOptions, StreamWriter};
use zip::{CompressionMethod, ZipWriter};

/// The most an entry adds to an archive beside its bytes and its name: a tar header, its extended
/// header and the padding of both.
pub(super) const ENTRY_OVERHEAD: u64 = 2_560;

/// What is written about a file beside its bytes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Meta<'a> {
    pub path: &'a str,
    pub size: u64,
    /// The moment the photo was taken.
    pub modified: Option<Timestamp>,
    /// What the clock showed there, which is what a ZIP's own time field holds.
    pub local: Option<DateTime>,
    /// Whether compressing it gains anything.
    pub is_text: bool,
}

/// A writer that keeps the digest and the length of what went through it.
pub(super) struct Digesting<W> {
    inner: W,
    digest: Sha256,
    length: u64,
}

impl<W: Write> Digesting<W> {
    pub(super) fn new(inner: W) -> Self {
        Self {
            inner,
            digest: Sha256::new(),
            length: 0,
        }
    }

    /// The writer, its length and its SHA-256.
    pub(super) fn finish(self) -> (W, u64, [u8; 32]) {
        (self.inner, self.length, self.digest.finalize().into())
    }
}

impl<W: Write> Write for Digesting<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.digest.update(&bytes[..written]);
        self.length += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// An open archive.
pub(super) enum Archive<W: Write> {
    Zip(Box<ZipWriter<StreamWriter<W>>>),
    Tar(W),
    Tgz(Box<GzEncoder<W>>),
}

impl<W: Write> Archive<W> {
    pub(super) fn zip(to: W) -> Self {
        Self::Zip(Box::new(ZipWriter::new_stream(to)))
    }

    pub(super) fn tar(to: W) -> Self {
        Self::Tar(to)
    }

    pub(super) fn tgz(to: W) -> Self {
        // Media does not shrink, so no time is spent on trying.
        Self::Tgz(Box::new(GzEncoder::new(to, Compression::fast())))
    }

    /// Add one regular file, whose bytes `from` gives.
    pub(super) fn append(&mut self, meta: Meta<'_>, from: &mut dyn Read) -> io::Result<()> {
        match self {
            Self::Zip(zip) => append_zip(zip, meta, from),
            Self::Tar(to) => append_tar(to, meta, from),
            Self::Tgz(to) => append_tar(to, meta, from),
        }
    }

    /// Write what ends the archive and give the writer back.
    pub(super) fn finish(self) -> io::Result<W> {
        /// Two empty blocks end a tar archive.
        const END: [u8; 1024] = [0; 1024];
        match self {
            Self::Zip(zip) => Ok(zip.finish().map_err(io::Error::from)?.into_inner()),
            Self::Tar(mut to) => {
                to.write_all(&END)?;
                Ok(to)
            }
            Self::Tgz(mut to) => {
                to.write_all(&END)?;
                to.finish()
            }
        }
    }
}

fn append_zip<W: Write>(
    zip: &mut ZipWriter<StreamWriter<W>>,
    meta: Meta<'_>,
    from: &mut dyn Read,
) -> io::Result<()> {
    let method = if meta.is_text {
        CompressionMethod::Deflated
    } else {
        CompressionMethod::Stored
    };
    let mut options: FileOptions<'_, '_, zip::write::ExtendedFileOptions> = FileOptions::default()
        .compression_method(method)
        .unix_permissions(0o644)
        // A size that is all ones means "see the ZIP64 field", so that very size needs one too.
        .large_file(meta.size >= u64::from(u32::MAX));
    if let Some(local) = meta.local.and_then(dos_time) {
        options = options.last_modified_time(local);
    }
    let seconds = meta.modified.map(Timestamp::as_second);
    if let Some(seconds) = seconds.and_then(|at| i32::try_from(at).ok()) {
        // The field is a signed number; the crate takes its bits.
        options = options.with_extended_timestamp(Some(seconds.cast_unsigned()), None, None)?;
    }
    zip.start_file(meta.path, options)?;
    io::copy(from, zip)?;
    Ok(())
}

/// The time as a ZIP has always held it: from 1980 to 2107, in steps of two seconds.
fn dos_time(local: DateTime) -> Option<zip::DateTime> {
    let part = |value: i8| u8::try_from(value).ok();
    zip::DateTime::from_date_and_time(
        u16::try_from(local.year()).ok()?,
        part(local.month())?,
        part(local.day())?,
        part(local.hour())?,
        part(local.minute())?,
        part(local.second())?,
    )
    .ok()
}

/// The most the size field of a plain header holds.
const TAR_LARGEST: u64 = 0o777_7777_7777;

fn append_tar(to: &mut dyn Write, meta: Meta<'_>, from: &mut dyn Read) -> io::Result<()> {
    let modified = meta.modified.map_or(0, Timestamp::as_second);
    let mut extended = Vec::new();
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o644);
    if header.set_path(meta.path).is_err() || !meta.path.is_ascii() {
        extended.extend(record("path", meta.path));
        // What a reader that knows no extended header would see.
        header.set_path("file")?;
    }
    if meta.size > TAR_LARGEST {
        extended.extend(record("size", &meta.size.to_string()));
        header.set_size(0);
    } else {
        header.set_size(meta.size);
    }
    match u64::try_from(modified) {
        Ok(modified) => header.set_mtime(modified),
        // Before 1970.
        Err(_) => extended.extend(record("mtime", &modified.to_string())),
    }
    if !extended.is_empty() {
        let mut extension = tar::Header::new_ustar();
        extension.set_entry_type(tar::EntryType::XHeader);
        extension.set_path("PaxHeader")?;
        extension.set_mode(0o644);
        extension.set_size(extended.len() as u64);
        extension.set_cksum();
        to.write_all(extension.as_bytes())?;
        to.write_all(&extended)?;
        pad(to, extended.len() as u64)?;
    }
    header.set_cksum();
    to.write_all(header.as_bytes())?;
    let written = io::copy(from, to)?;
    if written != meta.size {
        // Its header is out already.
        return Err(io::Error::other("a file changed size while it was read"));
    }
    pad(to, written)
}

fn pad(to: &mut dyn Write, length: u64) -> io::Result<()> {
    let over = (length % 512) as usize;
    to.write_all(&[0; 512][..(512 - over) % 512])
}

/// One extended header record: its own length in decimal, a space, `key=value` and a newline.
fn record(key: &str, value: &str) -> Vec<u8> {
    let rest = key.len() + value.len() + 3;
    let mut length = rest + 1;
    while length != rest + length.to_string().len() {
        length = rest + length.to_string().len();
    }
    format!("{length} {key}={value}\n").into_bytes()
}

#[cfg(test)]
mod tests;
