use std::io::Cursor;

use super::fixtures::{avi, avi_recorded, mkv, mov, mov_recorded};
use super::*;

/// What each container says, in the words and the numbers it uses.
#[test]
fn each_container_gives_the_facts_of_its_video_track() {
    let cases = [
        // 30000/1001 over 90 frames. The movie says how long it plays, and not the track.
        (
            mov(*b"hvc1", 30_000, 1001, 3_004),
            "hvc1",
            [30_000, 1001],
            3_004,
        ),
        // A codec that Rawshift has no name for is still named by the file.
        (mov(*b"rle ", 600, 25, 3_750), "rle ", [24, 1], 3_750),
        (
            mkv("V_VP9", Some(33_366_667), 3_003.0),
            "V_VP9",
            [30_000, 1001],
            3_003,
        ),
        (
            mkv("V_MPEG4/ISO/ASP", Some(40_000_000), 3_600.0),
            "V_MPEG4/ISO/ASP",
            [25, 1],
            3_600,
        ),
        (avi(*b"MJPG", 15, 1), "MJPG", [15, 1], 6_000),
    ];
    for (file, codec, frame_rate, duration_ms) in cases {
        let expected = VideoInfo {
            codec: Some(codec.into()),
            frame_rate: Some(frame_rate),
            duration_ms: Some(duration_ms),
            unknown: Default::default(),
        };
        assert_eq!(read_video_info(Cursor::new(file)), Some(expected));
    }
}

/// A file with a variable rate may state none. A movie that states no duration has its track's.
#[test]
fn what_the_container_does_not_say_is_absent() {
    let variable = read_video_info(Cursor::new(mkv("V_AV1", None, 1_500.0))).unwrap();
    assert_eq!(variable.frame_rate, None);
    assert_eq!(variable.duration_ms, Some(1_500));

    let unstated = read_video_info(Cursor::new(mov(*b"avc1", 1_000, 40, 0))).unwrap();
    assert_eq!(unstated.duration_ms, Some(3_600));
}

/// Cut off or with a byte changed anywhere, a file has facts or none, and never ends the import.
#[test]
fn a_damaged_file_is_read_without_a_panic() {
    assert_eq!(read_video_info(Cursor::new(Vec::new())), None);
    assert_eq!(read_video_info(Cursor::new(b"not a video".to_vec())), None);
    for file in [
        mov(*b"hvc1", 30_000, 1001, 3_003),
        mkv("V_VP9", Some(40_000_000), 3_600.0),
        avi(*b"MJPG", 25, 1),
    ] {
        for at in 0..file.len() {
            read_video_info(Cursor::new(file[..at].to_vec()));
            let mut changed = file.clone();
            changed[at] ^= 0xff;
            read_video_info(Cursor::new(changed));
        }
    }
}

/// An index over the limit gives nothing, because half of one gives a wrong duration.
#[test]
fn no_facts_come_from_an_index_that_was_cut_off() {
    let file = mov(*b"hvc1", 30_000, 1001, 3_003);
    let len = file.len() as u64;
    assert!(open_within(Cursor::new(file.clone()), 2 * len).is_some());
    for limit in [0, 10, len / 2] {
        assert!(open_within(Cursor::new(file.clone()), limit).is_none());
    }
}

/// An interrupted read is tried again and not taken for a file that says nothing, wherever it is.
#[test]
fn an_interruption_of_every_read_loses_no_facts() {
    struct Interrupted(Cursor<Vec<u8>>, bool);
    impl Read for Interrupted {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.0.read(buffer)
        }
    }
    impl Seek for Interrupted {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.0.seek(position)
        }
    }

    for file in [
        mov(*b"hvc1", 30_000, 1001, 3_003),
        mkv("V_VP9", Some(40_000_000), 3_600.0),
        avi(*b"MJPG", 25, 1),
    ] {
        let whole = read_video_info(Cursor::new(file.clone()));
        assert!(whole.is_some());
        let interrupted = Interrupted(Cursor::new(file), false);
        assert_eq!(read_video_info(interrupted), whole);
    }
}

/// 2022-03-04T05:06:07Z, on the clock of a QuickTime header.
const MADE: u32 = 3_729_215_167;

/// What `file` says of its time: that of the camera's clock as an import resolves it, and that of
/// the container. Each is with where its offset is from.
fn times(file: Vec<u8>) -> [Option<(String, Option<CaptureTzSource>)>; 2] {
    let now = "2026-05-31T10:00:00Z".parse().unwrap();
    let facts = read_video(Cursor::new(file), now);
    let mut exif = ExifExtract::default();
    facts.date(&mut exif);
    [resolve_timezone(&exif), facts.container_time]
        .map(|time| time.map(|it| (it.time.to_string(), it.tz.map(|tz| tz.source))))
}

fn said(time: &str, source: Option<CaptureTzSource>) -> Option<(String, Option<CaptureTzSource>)> {
    Some((time.to_owned(), source))
}

/// Apple's time keeps the offset of its clock, or stays floating without one. A header's is in UTC,
/// and says nothing of the clock.
#[test]
fn a_movie_gives_the_time_of_its_clock_and_that_of_its_header() {
    use CaptureTzSource::{Floating, OffsetExif};

    let header = said("2022-03-04T05:06:07Z", None);
    assert_eq!(times(mov_recorded(MADE, None)), [None, header.clone()]);
    for (local, resolved) in [
        (
            "2022-03-03T21:06:05-0800",
            said("2022-03-03T21:06:05-08:00", Some(OffsetExif)),
        ),
        (
            "2022-03-03T21:06:05",
            said("2022-03-03T21:06:05", Some(Floating)),
        ),
    ] {
        let found = times(mov_recorded(MADE, Some(local)));
        assert_eq!(found, [resolved, header.clone()], "{local}");
    }
}

/// The zero of a clock, a time still to come and one before there were cameras are no times, and
/// the other one of the file still counts.
#[test]
fn a_time_of_a_video_that_cannot_be_true_is_none() {
    let header = said("2022-03-04T05:06:07Z", None);
    for local in [
        "1970-01-01T00:00:00Z",
        "1904-01-01T00:00:00Z",
        "2098-01-01T00:00:00+0100",
        "1066-10-14T09:00:00Z",
        "yesterday",
    ] {
        let found = times(mov_recorded(MADE, Some(local)));
        assert_eq!(found, [None, header.clone()], "{local}");
    }
    // 1904, 1970, and 2040.
    for made in [0, 1, 2_082_844_800, u32::MAX] {
        assert_eq!(times(mov_recorded(made, None)), [None, None], "{made}");
    }
}

/// An AVI has the text its camera wrote, without an offset, so the time stays floating.
#[test]
fn the_time_of_an_avi_is_what_its_clock_showed() {
    let clock = said("2022-03-04T05:06:07", Some(CaptureTzSource::Floating));
    for text in [
        "Fri Mar 04 05:06:07 2022\n",
        "FRI MAR  4 05:06:07 2022",
        "2022:03:04 05:06:07",
        "2022-03-04 05:06:07",
        "2022/03/04 05:06:07",
        "2022-03-04T05:06:07",
    ] {
        assert_eq!(times(avi_recorded(text)), [None, clock.clone()], "{text}");
    }
    assert_eq!(
        times(avi_recorded("2022-03-04T05:06:07.250+01:00"))[1],
        said(
            "2022-03-04T05:06:07+01:00",
            Some(CaptureTzSource::OffsetExif)
        )
    );
    for text in [
        "",
        "2022-03-04",
        "0000:00:00 00:00:00",
        "1980-01-01 00:00:00",
        "a b c d e",
    ] {
        assert_eq!(times(avi_recorded(text)), [None, None], "{text}");
    }
    assert_eq!(times(avi(*b"MJPG", 25, 1)), [None, None]);
    assert_eq!(times(mkv("V_VP9", None, 1_500.0)), [None, None]);
}
