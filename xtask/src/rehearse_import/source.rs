//! The folder a rehearsal imports: generated files of the kinds a real collection holds, and what
//! is known of each before `capsule` sees it.
//!
//! Every file follows from its number alone, so two runs import the same bytes. Files stand in
//! groups, as the importer sees them: a photo and the RAW or the sidecar beside it are one group.
//! Every [`CYCLE`] groups hold one round of all kinds.

use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::Path;
use std::time::SystemTime;

use eyre::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{ExtendedColorType, ImageEncoder as _, RgbImage};
use jiff::civil::{DateTime, date};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, ToSpan as _};
use sha2::{Digest as _, Sha256};

use crate::screenshot::capture_exif::capture_date_block;

/// How many groups hold one round of all kinds.
const CYCLE: usize = 20;
/// How many files those groups are.
const FILES_PER_CYCLE: usize = 25;
/// The top folder of the copies, and how each ends.
const BACKUP: &str = "Backup of an old disk";
const COPY: &str = "_copy.jpg";
/// How many groups one folder holds. Names start again in each, so they repeat across the folders.
const FOLDER: usize = 60;

/// What a file is, which decides what is expected of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    /// A JPEG with a capture date.
    Photo,
    /// A RAW, beside a [`Kind::Photo`] of the same name or by itself.
    Raw,
    /// An editor's file beside a photo.
    Sidecar,
    /// A JPEG or PNG without a capture date.
    Undated,
    /// A JPEG that ends too early to decode.
    Damaged,
    /// A HEIC whose picture is noise, which no decoder reads.
    Heic,
    /// A video.
    Video,
    /// Not a photo, with a name that the library could take for one of its own or cannot keep the
    /// ending of.
    Odd,
    /// The bytes of another file again, in another folder and with an earlier modification time.
    Copy,
}

/// One generated file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SourceFile {
    /// Its path below the source, with `/` between folders.
    pub path: String,
    pub kind: Kind,
    /// The SHA-256 of its bytes, in hex.
    pub sha256: String,
    pub bytes: u64,
    /// The date and time it says itself: a still in its EXIF block, on a clock without a zone, and a
    /// video in its container, in UTC.
    pub taken: Option<DateTime>,
    /// Its modification time.
    pub modified: DateTime,
}

impl SourceFile {
    /// The top folder it stands in, which `--folders-as-albums` makes an album of.
    pub(super) fn folder(&self) -> Option<&str> {
        self.path.split_once('/').map(|(folder, _)| folder)
    }

    /// The stem of its name, up to the first dot: what the files of one group share.
    pub(super) fn group(&self) -> &str {
        let name = self.path.rfind('/').map_or(0, |at| at + 1);
        let end = self.path[name..]
            .find('.')
            .map_or(self.path.len(), |at| name + at);
        &self.path[..end]
    }
}

/// How many groups make at least `files` files.
const fn groups_for(files: usize) -> usize {
    files.div_ceil(FILES_PER_CYCLE) * CYCLE
}

/// Write at least `files` files below `root`, on all cores, and say what they are.
pub(super) fn generate(root: &Path, files: usize) -> Result<Vec<SourceFile>> {
    let groups = groups_for(files);
    let workers = std::thread::available_parallelism().map_or(1, usize::from);
    let each = groups.div_ceil(workers);
    let mut written = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..workers)
            .map(|worker| {
                scope.spawn(move || {
                    let from = (worker * each).min(groups);
                    let to = (from + each).min(groups);
                    let mut written = Vec::new();
                    for index in from..to {
                        written.extend(write_group(root, index)?);
                    }
                    Ok(written)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().expect("a generating thread does not panic"))
            .collect::<Result<Vec<_>>>()
    })?
    .concat();
    written.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(written)
}

/// The names of the odd files: endings and whole names like those of the library's records, endings
/// that no original keeps, and characters that a shell or a log could trip over.
const ODD: [&str; 11] = [
    "readings.cbor",
    "notes.tmp",
    "README",
    "draft.new",
    "SCAN.CBOR",
    "a.sidecar.cbor",
    "b.provenance.cbor",
    "c.jpg.tmp",
    "Señor №7 {q} 'r' \"s\" & $HOME; *?.j#g",
    "Note 3. A long sentence that someone typed as the name of the file and never cut short, which \
     has no ending at all but a dot in its middle",
    ".profile",
];

/// Write the odd files beside the `files` others below `root`. By their time they come after about
/// three quarters of these in an import, the first of them first.
pub(super) fn odd(root: &Path, files: usize) -> Result<Vec<SourceFile>> {
    let newest = date(2024, 2, 1).at(8, 0, 0, 0) + (groups_for(files) as i64 / 4 * 37).seconds();
    ODD.iter()
        .enumerate()
        .map(|(index, name)| {
            let mut bytes = format!("the odd file {index}\n").into_bytes();
            bytes.resize(4096, 0);
            Noise(u64::MAX - index as u64).fill(&mut bytes[64..]);
            let modified = newest - (index as i64).seconds();
            let path = format!("Odd names/{name}");
            write(root, path, Kind::Odd, &bytes, None, modified)
        })
        .collect()
}

/// The files of the group numbered `index`.
fn write_group(root: &Path, index: usize) -> Result<Vec<SourceFile>> {
    let seed = index as u64;
    let folder = index / FOLDER;
    // The files of the first folder lie right in the source, so that they go to no folder's album.
    let folder = match folder {
        0 => String::new(),
        _ if folder.is_multiple_of(3) => format!("Kyōto {folder:04} – été/"),
        _ => format!("{:04} Trip {folder:04}/", 2008 + folder % 18),
    };
    let stem = format!("{folder}IMG_{:04}", index % FOLDER);
    let taken = taken(index);
    // Long after the capture, so a date that comes from the file system is told from one that does
    // not. Each differs, and none is of the day of the import.
    let modified = date(2024, 2, 1).at(8, 0, 0, 0) + (index as i64 * 37).seconds();
    let dated = |seed| jpeg(160, 120, seed, 85, Some(taken));

    let photo = |bytes| (".jpg", Kind::Photo, bytes, Some(taken));
    let parts = match index % CYCLE {
        9 => vec![(".ARW", Kind::Raw, raw(seed, taken), Some(taken))],
        10 => vec![
            photo(dated(seed)?),
            (".ARW", Kind::Raw, raw(seed, taken), Some(taken)),
        ],
        11 => vec![
            photo(dated(seed)?),
            (".jpg.dop", Kind::Sidecar, sidecar("dop", index), None),
        ],
        12 => vec![
            photo(dated(seed)?),
            (".xmp", Kind::Sidecar, sidecar("xmp", index), None),
        ],
        13 => vec![(".png", Kind::Undated, png(seed)?, None)],
        14 => {
            let bytes = jpeg(160, 120, seed, 85, None)?;
            vec![
                (".jpg", Kind::Undated, bytes.clone(), None),
                (COPY, Kind::Copy, bytes, None),
            ]
        }
        15 => vec![(
            ".MOV",
            Kind::Video,
            video(seed, &apple_time(taken)),
            Some(taken),
        )],
        // Every second one of these does not say when it was made.
        16 if index / CYCLE % 2 == 1 => vec![(".mp4", Kind::Video, video(seed, &[]), None)],
        16 => vec![(
            ".mp4",
            Kind::Video,
            video(seed, &header_time(taken)),
            Some(taken),
        )],
        17 => vec![(".HEIC", Kind::Heic, heic(seed), None)],
        18 => {
            let mut bytes = dated(seed)?;
            bytes.truncate(bytes.len() / 2);
            vec![(".jpg", Kind::Damaged, bytes, Some(taken))]
        }
        // One picture in two folders, of which the library takes one.
        19 => vec![
            photo(dated(seed)?),
            (COPY, Kind::Copy, dated(seed)?, Some(taken)),
        ],
        _ => vec![photo(dated(seed)?)],
    };
    parts
        .into_iter()
        .map(|(ending, kind, bytes, taken)| {
            if kind == Kind::Copy {
                let path = format!("{BACKUP}/IMG_{index:06}{ending}");
                let modified = modified - 400.days();
                return write(root, path, kind, &bytes, taken, modified);
            }
            write(
                root,
                format!("{stem}{ending}"),
                kind,
                &bytes,
                taken,
                modified,
            )
        })
        .collect()
}

/// The capture time of a group: the years from 2008, each its own second.
fn taken(index: usize) -> DateTime {
    // A step of about five months and an odd number of seconds spreads any number of groups over
    // the same 18 years.
    let step = index as i64 * 13_000_027 % (18 * 365 * 24 * 3600);
    date(2008, 1, 1).at(0, 0, 0, 0) + step.seconds()
}

fn write(
    root: &Path,
    path: String,
    kind: Kind,
    bytes: &[u8],
    taken: Option<DateTime>,
    modified: DateTime,
) -> Result<SourceFile> {
    let at = root.join(&path);
    if let Some(parent) = at.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let written = || -> std::io::Result<()> {
        let mut file = File::create_new(&at)?;
        file.write_all(bytes)?;
        file.set_modified(system_time(modified))
    };
    written().with_context(|| format!("writing {}", at.display()))?;
    Ok(SourceFile {
        path,
        kind,
        sha256: hex::encode(Sha256::digest(bytes)),
        bytes: bytes.len() as u64,
        taken,
        modified,
    })
}

/// `at`, a time in UTC.
fn system_time(at: DateTime) -> SystemTime {
    let since = TimeZone::UTC
        .to_timestamp(at)
        .map_or(SignedDuration::ZERO, jiff::Timestamp::as_duration);
    SystemTime::UNIX_EPOCH + since.unsigned_abs()
}

/// SplitMix64: enough to make bytes that differ and do not compress.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn fill(&mut self, bytes: &mut [u8]) {
        for chunk in bytes.chunks_mut(8) {
            let word = self.next().to_le_bytes();
            chunk.copy_from_slice(&word[..chunk.len()]);
        }
    }
}

/// A gradient with noise over it, as a sensor gives.
fn picture(width: u32, height: u32, seed: u64) -> RgbImage {
    let mut pixels = vec![0; width as usize * height as usize * 3];
    Noise(seed).fill(&mut pixels);
    let row = width as usize * 3;
    for (at, value) in pixels.iter_mut().enumerate() {
        let slope = (at / row * 96 / height as usize) + (at % row * 96 / row);
        *value = (*value >> 3) + 16 + slope as u8;
    }
    RgbImage::from_raw(width, height, pixels).expect("the buffer has the size of the picture")
}

fn jpeg(
    width: u32,
    height: u32,
    seed: u64,
    quality: u8,
    taken: Option<DateTime>,
) -> Result<Vec<u8>> {
    let picture = picture(width, height, seed);
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, quality);
    if let Some(taken) = taken {
        encoder
            .set_exif_metadata(capture_date_block(taken))
            .context("adding the capture date")?;
    }
    encoder
        .write_image(picture.as_raw(), width, height, ExtendedColorType::Rgb8)
        .context("encoding a JPEG")?;
    Ok(bytes)
}

fn png(seed: u64) -> Result<Vec<u8>> {
    let mut bytes = std::io::Cursor::new(Vec::new());
    picture(64, 48, seed)
        .write_to(&mut bytes, image::ImageFormat::Png)
        .context("encoding a PNG")?;
    Ok(bytes.into_inner())
}

/// A TIFF header with a capture date and noise after it: named as a RAW, but none that decodes.
fn raw(seed: u64, taken: DateTime) -> Vec<u8> {
    let mut bytes = capture_date_block(taken);
    let header = bytes.len();
    bytes.resize(header + 8192, 0);
    Noise(seed).fill(&mut bytes[header..]);
    bytes
}

fn sidecar(format: &str, index: usize) -> Vec<u8> {
    match format {
        "xmp" => format!(
            "<?xpacket begin=\"\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n<x:xmpmeta \
             xmlns:x=\"adobe:ns:meta/\"><rdf:RDF \
             xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description \
             rdf:about=\"\" xmlns:r=\"urn:rehearsal\" \
             r:edit=\"{index}\"/></rdf:RDF></x:xmpmeta>\n<?xpacket end=\"w\"?>\n"
        ),
        _ => format!("Sidecar = {{\nSource = {{ Edit = {index} }}\n}}\n"),
    }
    .into_bytes()
}

/// A box of an MP4 or QuickTime file.
fn boxed(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(body.len() + 8).expect("a generated box is small");
    [&size.to_be_bytes(), &kind, body].concat()
}

/// A HEIC by its first box, and noise.
fn heic(seed: u64) -> Vec<u8> {
    let mut bytes = boxed(*b"ftyp", b"heic\0\0\0\0mif1heic");
    let mut body = [0; 4096];
    Noise(seed).fill(&mut body);
    bytes.extend(boxed(*b"mdat", &body));
    bytes
}

/// A video of noise, and `movie`, the box that describes it, or nothing. It has no track, so it
/// plays nowhere.
fn video(seed: u64, movie: &[u8]) -> Vec<u8> {
    let mut bytes = boxed(*b"ftyp", b"qt  \0\0\0\0qt  ");
    let mut body = [0; 4096];
    Noise(seed).fill(&mut body);
    bytes.extend(boxed(*b"mdat", &body));
    bytes.extend(movie);
    bytes
}

/// The header of a movie that was made `seconds` after the start of 1904.
fn movie_header(seconds: u32) -> Vec<u8> {
    let fields = [0, seconds, 0, 1000, 1000, 0x1_0000, 0x0100_0000, 0, 0];
    let upright = [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000];
    let rest = [0, 0, 0, 0, 0, 0, 2];
    let numbers = fields.into_iter().chain(upright).chain(rest);
    boxed(
        *b"mvhd",
        &numbers.flat_map(u32::to_be_bytes).collect::<Vec<_>>(),
    )
}

/// A description that says in its header that the video was made at `taken`, in UTC.
fn header_time(taken: DateTime) -> Vec<u8> {
    let since = taken.duration_since(date(1904, 1, 1).at(0, 0, 0, 0));
    let seconds = u32::try_from(since.as_secs()).expect("a capture time is before 2040");
    boxed(*b"moov", &movie_header(seconds))
}

/// One that says it as Apple devices do: what a clock two hours ahead of UTC showed at `taken`. Its
/// header says nothing.
fn apple_time(taken: DateTime) -> Vec<u8> {
    let clock = (taken + 2.hours())
        .strftime("%Y-%m-%dT%H:%M:%S+0200")
        .to_string();
    let key = b"com.apple.quicktime.creationdate";
    let numbers = |numbers: &[u32]| -> Vec<u8> {
        numbers
            .iter()
            .flat_map(|number| number.to_be_bytes())
            .collect()
    };
    let entry = 8 + u32::try_from(key.len()).expect("the key is short");
    let keys = [&numbers(&[0, 1, entry])[..], b"mdta", key].concat();
    let value = boxed(
        *b"data",
        &[&numbers(&[1, 0])[..], clock.as_bytes()].concat(),
    );
    let handler = [&[0; 8][..], b"mdta", &[0; 13]].concat();
    let metadata = [
        boxed(*b"hdlr", &handler),
        boxed(*b"keys", &keys),
        // An item is named by the number of its key.
        boxed(*b"ilst", &boxed([0, 0, 0, 1], &value)),
    ];
    let movie = [movie_header(0), boxed(*b"meta", &metadata.concat())];
    boxed(*b"moov", &movie.concat())
}

/// Write the files the rate is measured with: `stills` JPEGs of 24 megapixels into `root/stills`,
/// and `videos` of `video_mib` MiB each into `root/videos`.
///
/// Returns the bytes of the stills and of the videos.
pub(super) fn generate_large(
    root: &Path,
    stills: usize,
    videos: usize,
    video_mib: usize,
) -> Result<(u64, u64)> {
    let modified = date(2024, 2, 1).at(8, 0, 0, 0);
    let mut still_bytes = 0;
    for index in 0..stills {
        let taken = taken(index);
        let bytes = jpeg(6000, 4000, index as u64, 90, Some(taken))?;
        let path = format!("stills/DSC_{index:04}.jpg");
        still_bytes += write(root, path, Kind::Photo, &bytes, Some(taken), modified)?.bytes;
    }
    let folder = root.join("videos");
    fs::create_dir_all(&folder).with_context(|| format!("creating {}", folder.display()))?;
    let mut video_bytes = 0;
    for index in 0..videos {
        let path = folder.join(format!("CLIP_{index:04}.mov"));
        video_bytes += write_large_video(&path, index as u64, video_mib)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok((still_bytes, video_bytes))
}

/// [`video`], a MiB at a time. Each MiB is a box of its own, so no size needs more than 32 bits.
fn write_large_video(path: &Path, seed: u64, mib: usize) -> std::io::Result<u64> {
    let mut out = BufWriter::new(File::create_new(path)?);
    let head = boxed(*b"ftyp", b"qt  \0\0\0\0qt  ");
    out.write_all(&head)?;
    let mut noise = Noise(seed);
    let mut body = vec![0; (1 << 20) - 8];
    for _ in 0..mib {
        noise.fill(&mut body);
        out.write_all(&boxed(*b"mdat", &body))?;
    }
    out.flush()?;
    Ok((head.len() + (mib << 20)) as u64)
}

#[cfg(test)]
mod tests;
