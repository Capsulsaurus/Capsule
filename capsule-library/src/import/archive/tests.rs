use std::fs::File;
use std::io::Write;

use proptest::prelude::*;
use tempfile::TempDir;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::*;

fn options(method: CompressionMethod) -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(method)
}

fn archive(dir: &TempDir, entries: &[(&str, &[u8], CompressionMethod)]) -> PathBuf {
    let path = dir.path().join("takeout-001.zip");
    let mut zip = ZipWriter::new(File::create(&path).unwrap());
    for (name, bytes, method) in entries {
        zip.start_file(*name, options(*method)).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
    path
}

fn read(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    SourceFile::open(path)?.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[test]
fn stored_and_deflated_entries_read_like_files() {
    let tmp = TempDir::new().unwrap();
    let long = b"abc".repeat(50_000);
    let zip = archive(
        &tmp,
        &[
            ("Takeout/a.jpg", &long, CompressionMethod::Deflated),
            ("Takeout/b.mp4", &long, CompressionMethod::Stored),
            ("Takeout/empty.bin", b"", CompressionMethod::Stored),
        ],
    );
    let listed = list(&zip).unwrap();
    assert_eq!(
        listed,
        ["a.jpg", "b.mp4", "empty.bin"].map(|n| zip.join("Takeout").join(n))
    );
    assert_eq!(read(&listed[0]).unwrap(), long);
    assert_eq!(read(&listed[1]).unwrap(), long);
    assert_eq!(read(&listed[2]).unwrap(), b"");
    assert_eq!(SourceStat::of(&listed[0]).unwrap().len, long.len() as u64);
    assert_eq!(archive_of(&listed[0]), Some(zip.as_path()));
    assert_eq!(archive_of(&zip), None);
    assert_eq!(
        read(&zip.join("Takeout/absent.jpg")).unwrap_err().kind(),
        std::fs::metadata(zip.join("Takeout/absent.jpg"))
            .unwrap_err()
            .kind()
    );
}

#[test]
fn names_never_leave_the_archive_and_never_merge() {
    let tmp = TempDir::new().unwrap();
    let zip = archive(
        &tmp,
        &[
            ("../../etc/passwd", b"1", CompressionMethod::Stored),
            ("/abs/c:\\x.jpg", b"2", CompressionMethod::Stored),
            ("a//b.jpg", b"3", CompressionMethod::Stored),
            ("a/./b.jpg", b"4", CompressionMethod::Stored),
        ],
    );
    let listed = list(&zip).unwrap();
    assert_eq!(
        listed,
        ["__/__/etc/passwd", "a/b (2).jpg", "a/b.jpg", "abs/c__x.jpg"].map(|n| zip.join(n))
    );
    assert_eq!(read(&listed[1]).unwrap(), b"4");
}

#[test]
fn an_entry_that_is_not_what_it_declares_is_refused() {
    let tmp = TempDir::new().unwrap();
    let zip = archive(
        &tmp,
        &[("photo.jpg", b"the photo's bytes", CompressionMethod::Stored)],
    );
    let clean = std::fs::read(&zip).unwrap();
    let at = |needle: &[u8]| {
        clean
            .windows(needle.len())
            .position(|w| w == needle)
            .unwrap()
    };
    let central = at(b"PK\x01\x02");

    let damage = |offset: usize, value: u8| {
        let mut bytes = clean.clone();
        bytes[offset] = value;
        std::fs::write(&zip, bytes).unwrap();
        forget();
        read(&zip.join("photo.jpg")).unwrap_err().to_string()
    };
    assert!(damage(at(b"the photo"), b'X').contains("checksum"));
    // The declared plain size, one byte short and one byte long.
    assert!(damage(central + 24, 16).contains("longer"));
    assert!(damage(central + 24, 18).contains("shorter"));
    // Encrypted, and an unknown method.
    assert!(damage(central + 8, 1).contains("encrypts"));
    assert!(damage(central + 10, 99).contains("cannot be read"));
}

/// An entry declared empty that holds bytes, or a checksum, would import as an empty file.
#[test]
fn an_entry_declared_empty_is_held_to_it() {
    let tmp = TempDir::new().unwrap();
    let zip = archive(
        &tmp,
        &[("photo.jpg", b"the photo's bytes", CompressionMethod::Stored)],
    );
    let mut bytes = std::fs::read(&zip).unwrap();
    let central = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    bytes[central + 24] = 0;
    std::fs::write(&zip, &bytes).unwrap();
    forget();
    let refused = read(&zip.join("photo.jpg")).unwrap_err().to_string();
    assert!(refused.contains("longer"), "{refused}");
    // Nothing stored either, but the checksum of something.
    bytes[central + 20] = 0;
    std::fs::write(&zip, &bytes).unwrap();
    forget();
    let refused = read(&zip.join("photo.jpg")).unwrap_err().to_string();
    assert!(refused.contains("checksum"), "{refused}");
}

/// An entry has the UTC times of its extended timestamp, or else what a clock without an offset
/// showed. A date that is none gives no time, and the file still reads.
#[test]
fn an_entry_has_the_times_its_archive_gives() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("dated.zip");
    let mut zip = ZipWriter::new(File::create(&path).unwrap());
    let written = zip::DateTime::from_date_and_time(2019, 3, 4, 5, 6, 8).unwrap();
    let plain = options(CompressionMethod::Stored).last_modified_time(written);
    let seconds = |text: &str| {
        let at: Timestamp = text.parse().unwrap();
        i32::try_from(at.as_second()).unwrap().cast_unsigned()
    };
    let extended = plain
        .into_full_options()
        .with_extended_timestamp(
            Some(seconds("1969-07-20T20:17:40Z")),
            None,
            Some(seconds("2019-03-04T04:00:01Z")),
        )
        .unwrap();
    zip.start_file("clock.jpg", plain).unwrap();
    zip.write_all(b"clock").unwrap();
    zip.start_file("utc.jpg", extended).unwrap();
    zip.write_all(b"utc").unwrap();
    zip.finish().unwrap();

    let times = |name: &str| {
        let times = SourceFile::open(&path.join(name)).unwrap().times();
        [times.modified, times.created].map(|time| time.map(|time| time.to_string()))
    };
    let some = |text: &str| Some(text.to_owned());
    assert_eq!(times("clock.jpg"), [some("2019-03-04T05:06:08"), None]);
    assert_eq!(
        times("utc.jpg"),
        [some("1969-07-20T20:17:40Z"), some("2019-03-04T04:00:01Z")]
    );
    assert_eq!(read(&path.join("utc.jpg")).unwrap(), b"utc");

    // A DOS date of month 0 and day 0.
    let mut bytes = std::fs::read(&path).unwrap();
    let central = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    bytes[central + 12..central + 16].fill(0);
    std::fs::write(&path, bytes).unwrap();
    forget();
    assert_eq!(times("clock.jpg"), [None, None]);
    assert_eq!(read(&path.join("clock.jpg")).unwrap(), b"clock");
}

/// Extra fields are hostile like the rest: one that is cut short or lies about its length gives no
/// time.
#[test]
fn extra_fields_that_do_not_read_give_no_time() {
    let at = |extra: &[u8]| FileTimes::of_entry(extra, None).modified;
    let whole = [0x55, 0x54, 5, 0, 1, 0, 0xF1, 0x53, 0x65];
    assert!(at(&whole).is_some());
    let after_another = [&[0x01, 0x00, 2, 0, 9, 9][..], &whole].concat();
    assert_eq!(at(&after_another), at(&whole));
    for cut in 0..whole.len() {
        assert_eq!(at(&whole[..cut]), None, "{cut}");
    }
    assert_eq!(at(&[0x55, 0x54, 0, 0]), None);
}

#[test]
fn a_changed_archive_is_read_again() {
    let tmp = TempDir::new().unwrap();
    archive(&tmp, &[("a.jpg", b"one", CompressionMethod::Stored)]);
    let zip = tmp.path().join("takeout-001.zip");
    assert_eq!(read(&zip.join("a.jpg")).unwrap(), b"one");
    archive(&tmp, &[("a.jpg", b"longer", CompressionMethod::Stored)]);
    assert_eq!(read(&zip.join("a.jpg")).unwrap(), b"longer");
}

#[test]
fn a_file_that_is_no_archive_is_an_error() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("cut-short.zip");
    std::fs::write(&path, b"PK\x03\x04 and nothing else").unwrap();
    assert!(list(&path).is_err());
}

proptest! {
    /// Any order of seeks and reads gives the bytes a plain file would.
    #[test]
    fn seeking_matches_a_plain_file(
        bytes in proptest::collection::vec(any::<u8>(), 1..20_000),
        steps in proptest::collection::vec((0u64..25_000, 1usize..9_000), 1..6),
        deflated in any::<bool>(),
    ) {
        let tmp = TempDir::new().unwrap();
        let method = if deflated { CompressionMethod::Deflated } else { CompressionMethod::Stored };
        let zip = archive(&tmp, &[("x", &bytes, method)]);
        let mut entry = SourceFile::open(&zip.join("x")).unwrap();
        let mut plain = io::Cursor::new(&bytes);
        for (at, len) in steps {
            entry.seek(SeekFrom::Start(at)).unwrap();
            plain.seek(SeekFrom::Start(at)).unwrap();
            let (mut a, mut b) = (Vec::new(), Vec::new());
            Read::by_ref(&mut entry).take(len as u64).read_to_end(&mut a).unwrap();
            Read::by_ref(&mut plain).take(len as u64).read_to_end(&mut b).unwrap();
            prop_assert_eq!(a, b);
        }
    }

    /// Arbitrary bytes never panic the reader.
    #[test]
    fn arbitrary_bytes_never_panic(
        junk in proptest::collection::vec(any::<u8>(), 0..400),
        flips in proptest::collection::vec((any::<proptest::sample::Index>(), any::<u8>()), 0..6),
    ) {
        let tmp = TempDir::new().unwrap();
        let path = archive(&tmp, &[("Takeout/a.jpg", &junk, CompressionMethod::Deflated)]);
        let mut bytes = std::fs::read(&path).unwrap();
        for (at, value) in flips {
            let at = at.index(bytes.len());
            bytes[at] = value;
        }
        std::fs::write(&path, &bytes).unwrap();
        forget();
        if let Ok(files) = list(&path) {
            for file in files {
                let _ = read(&file);
            }
        }
        std::fs::write(&path, &junk).unwrap();
        let _ = list(&path);
    }
}

/// The local header alone has the time of creation, and a time in UTC. An entry whose header could not
/// be read does not pass for one without them (pipeline S10).
#[test]
fn times_that_could_not_be_read_are_not_absent() {
    use crate::import::steady::faults::{Op, fail_from};

    let tmp = TempDir::new().unwrap();
    let zip = archive(&tmp, &[("a.jpg", b"it", CompressionMethod::Stored)]);
    let entry = zip.join("a.jpg");
    let file = SourceFile::open(&entry).unwrap();
    // Right behind the fixed part of the header, for as long as the times are asked for.
    fail_from(&zip, Op::Read, 30, 4);
    let error = SourceFile::open(&entry).unwrap_err();
    assert!(is_unread(&error), "{error}");
    assert_eq!(SourceFile::open(&entry).unwrap().times(), file.times());
}
