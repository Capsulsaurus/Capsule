use std::io::Cursor;

use super::fixtures::{avi, mkv, mov};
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
    assert!(read_within(Cursor::new(file.clone()), 2 * len).is_some());
    for limit in [0, 10, len / 2] {
        assert_eq!(read_within(Cursor::new(file.clone()), limit), None);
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
