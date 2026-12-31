//! The other process is a shell script here, so it can crash, hang and lie. What a real one makes of
//! a real photo is `capsule-cli/tests/heic.rs`.

use std::time::Duration;

use tempfile::TempDir;

use super::*;

const PHONE: &[u8] =
    include_bytes!("../../../../capsule-core/src/media/decode/heic/fixtures/phone.heic");

fn found(hardware: bool, ffmpeg: Result<&str, &str>) -> Reply {
    Reply::Found(Found {
        hardware,
        ffmpeg: ffmpeg.map(str::to_owned).map_err(str::to_owned),
        library: None,
        unfit: None,
    })
}

fn pixels(width: u32, height: u32) -> (Reply, usize) {
    let count = width as usize * height as usize * 4;
    (Reply::Pixels { width, height }, count)
}

/// A helper whose process answers `look` to the first question and runs `read` for a photo. `$dir`
/// there holds the file `ok`, a whole answer.
struct Fake {
    helper: Helper,
    dir: TempDir,
}

impl Fake {
    fn new(look: &Reply, read: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fake = Self {
            helper: Helper::new(
                "/bin/sh".into(),
                [
                    "-c",
                    &format!(
                        "dir={}; if [ \"$1\" = look ]; then cat $dir/look; exit; fi; {read}",
                        dir.path().display()
                    ),
                    "sh",
                ]
                .map(OsString::from)
                .to_vec(),
                Duration::from_secs(20),
            ),
            dir,
        };
        fake.put("look", look, 0);
        let (reply, count) = pixels(80, 120);
        fake.put("ok", &reply, count);
        fake
    }

    fn with_ffmpeg(read: &str) -> Self {
        Self::new(&found(false, Ok("libavcodec 62.0.0")), read)
    }

    fn put(&self, name: &str, reply: &Reply, pixels: usize) {
        let mut bytes = Vec::new();
        ciborium::into_writer(reply, &mut bytes).unwrap();
        bytes.resize(bytes.len() + pixels, 200);
        std::fs::write(self.dir.path().join(name), bytes).unwrap();
    }

    fn decode(&self) -> Result<(u32, u32), MediaError> {
        let still = self.helper.decode(PHONE)?;
        Ok((still.width(), still.height()))
    }
}

fn detail(answer: Result<(u32, u32), MediaError>) -> String {
    match answer {
        Err(MediaError::NoAnswer { detail, .. }) => detail,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_photo_comes_back_as_a_still() {
    let fake = Fake::with_ffmpeg("cat >/dev/null; cat $dir/ok");
    assert_eq!(fake.decode(), Ok((80, 120)));
    assert!(!fake.helper.turned_away.load(Ordering::Relaxed));
}

/// The answer counts, and not how the process ends: a driver can crash while it cleans up.
#[test]
fn a_crash_after_the_answer_costs_nothing() {
    let fake = Fake::with_ffmpeg("cat $dir/ok; kill -SEGV $$");
    assert_eq!(fake.decode(), Ok((80, 120)));
}

#[test]
fn a_crash_costs_the_one_photo() {
    let fake = Fake::with_ffmpeg(
        "if [ -e $dir/again ]; then cat $dir/ok; else touch $dir/again; kill -SEGV $$; fi",
    );
    let said = detail(fake.decode());
    assert!(said.contains("signal: 11"), "{said}");
    assert_eq!(fake.decode(), Ok((80, 120)));
    assert_eq!(fake.helper.unanswered.load(Ordering::Relaxed), 0);
}

/// Also when it does not take the file, which is larger than a pipe holds.
#[test]
fn a_photo_that_is_never_finished_is_given_up() {
    let mut fake = Fake::with_ffmpeg("echo $$ > $dir/pid; exec sleep 600");
    assert!(fake.helper.reads());
    fake.helper.limit = Duration::from_millis(500);
    let mut large = PHONE.to_vec();
    large.resize(4 << 20, 0);
    let answer = fake.helper.decode(&large).map(|_| (0, 0));
    let said = detail(answer);
    assert!(said.contains("no answer in 0.5 seconds"), "{said}");
    let pid = std::fs::read_to_string(fake.dir.path().join("pid")).unwrap();
    assert!(!std::fs::exists(format!("/proc/{}", pid.trim())).unwrap());
}

/// A large photo has more time than a usual one.
#[test]
fn the_time_for_a_photo_grows_with_its_pixels() {
    let fake = Fake::with_ffmpeg("cat $dir/ok");
    assert_eq!(fake.helper.limit_for(PHONE), fake.helper.limit);
    let mut large = PHONE.to_vec();
    let sizes: Vec<usize> = (0..large.len() - 16)
        .filter(|at| large[*at..].starts_with(b"ispe"))
        .collect();
    for at in sizes {
        large[at + 8..at + 12].copy_from_slice(&16_320_u32.to_be_bytes());
        large[at + 12..at + 16].copy_from_slice(&12_240_u32.to_be_bytes());
    }
    assert_eq!(fake.helper.limit_for(&large), fake.helper.limit * 4);
}

/// A driver that crashes is not the photo's fault. FFmpeg reads it, and what comes after it.
#[test]
fn a_photo_the_graphics_card_crashes_at_is_read_without_it() {
    let fake = Fake::new(
        &found(true, Ok("libavcodec 62.0.0")),
        "echo x >> $dir/runs; if [ \"$LIBVA_DRIVER_NAME\" = none ]; then cat $dir/ok; else kill -SEGV $$; fi",
    );
    for _ in 0..3 {
        assert_eq!(fake.decode(), Ok((80, 120)));
    }
    let runs = std::fs::read_to_string(fake.dir.path().join("runs")).unwrap();
    assert_eq!(runs.lines().count(), 4, "one crash and three photos");
}

/// Without the card there is nothing here to read a photo with, which says nothing about the card.
#[test]
fn a_crash_of_the_only_decoder_costs_the_one_photo() {
    let fake = Fake::new(
        &found(true, Err("no libavcodec")),
        "if [ \"$LIBVA_DRIVER_NAME\" = none ]; then cat $dir/refused; \
         elif [ -e $dir/again ]; then cat $dir/ok; else touch $dir/again; kill -SEGV $$; fi",
    );
    let refused = Reply::Refused {
        unsupported: true,
        reason: "no decoder".to_owned(),
    };
    fake.put("refused", &refused, 0);
    let said = detail(fake.decode());
    assert!(said.contains("signal: 11"), "{said}");
    assert_eq!(fake.helper.unanswered.load(Ordering::Relaxed), 1);
    for _ in 0..3 {
        assert_eq!(fake.decode(), Ok((80, 120)));
    }
    assert!(!fake.helper.turned_away.load(Ordering::Relaxed));
}

#[test]
fn what_the_decoders_refuse_is_no_crash() {
    for (unsupported, expected) in [
        (true, UNSUPPORTED),
        (
            false,
            MediaError::Decode {
                format: StillFormat::Heic,
                detail: "torn".to_owned(),
            },
        ),
    ] {
        let fake = Fake::with_ffmpeg("cat $dir/refused");
        let reason = "torn".to_owned();
        fake.put(
            "refused",
            &Reply::Refused {
                unsupported,
                reason,
            },
            0,
        );
        assert_eq!(fake.decode(), Err(expected));
        assert_eq!(fake.helper.unanswered.load(Ordering::Relaxed), 0);
    }
}

/// A hostile file may have taken the process over.
#[test]
fn an_answer_that_lies_is_refused() {
    let (whole, count) = pixels(80, 120);
    let (vast, _) = pixels(60_000, 60_000);
    let (none, _) = pixels(80, 0);
    for (reply, sent) in [
        (whole, count - 1),
        (vast, 100),
        (none, 0),
        (found(true, Ok("")), 0),
    ] {
        let fake = Fake::with_ffmpeg("cat $dir/lie");
        fake.put("lie", &reply, sent);
        assert!(fake.decode().is_err(), "{reply:?}");
    }
    let noise = Fake::with_ffmpeg("head -c 200000 /dev/zero | tr '\\0' '\\177'");
    assert!(noise.decode().is_err());
}

/// Where every photo ends without an answer it is not the photos, and a large import does not wait
/// for each.
#[test]
fn a_decoder_that_never_answers_is_asked_no_more() {
    let fake = Fake::with_ffmpeg("echo x >> $dir/runs; exit 1");
    for _ in 0..GIVE_UP_AFTER {
        detail(fake.decode());
    }
    assert_eq!(fake.decode(), Err(UNSUPPORTED));
    let runs = std::fs::read_to_string(fake.dir.path().join("runs")).unwrap();
    assert_eq!(runs.lines().count(), GIVE_UP_AFTER as usize);
    let report = fake.helper.report();
    assert!(report.given_up && !report.is_readable());
    assert!(fake.helper.turned_away.load(Ordering::Relaxed));
}

#[test]
fn without_a_decoder_no_photo_is_given_to_one() {
    for look in [found(false, Err("no libavcodec")), pixels(1, 1).0] {
        let fake = Fake::new(&look, "touch $dir/ran; cat $dir/ok");
        assert!(!fake.helper.reads());
        // Asking leaves no photo without a picture.
        assert!(!fake.helper.turned_away.load(Ordering::Relaxed));
        assert_eq!(fake.decode(), Err(UNSUPPORTED));
        assert!(!fake.dir.path().join("ran").exists());
        assert!(fake.helper.turned_away.load(Ordering::Relaxed));
        assert!(!fake.helper.report().is_readable());
    }
    let gone = Helper::new("/nowhere/capsule".into(), Vec::new(), LIMIT);
    assert!(!gone.reads());
    let why = gone.report().ffmpeg_missing.unwrap();
    assert!(why.contains("did not start"), "{why}");
}

/// A program that started nothing has no HEIC decoder, though the build could have one.
#[test]
fn a_program_that_is_not_ready_reads_no_heic() {
    use capsule_core::media::Decoder as _;

    use crate::decoder::{SystemDecoder, heic_report, heic_turned_away};

    assert!(!SystemDecoder::reads(StillFormat::Heic));
    assert_eq!(SystemDecoder.probe(PHONE, "heic"), Err(UNSUPPORTED));
    assert_eq!(SystemDecoder.decode(PHONE, "heic"), Err(UNSUPPORTED));
    assert_eq!((heic_report(), heic_turned_away()), (None, None));
}
