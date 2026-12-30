use super::*;

#[test]
fn an_exif_string_is_cleaned_and_bounded() {
    let clean = |raw: &str| clean_exif_text(raw.as_bytes());
    assert_eq!(clean("Canon\0\0\0").as_deref(), Some("Canon"));
    assert_eq!(clean("  RF 50\tmm\u{7} \0junk").as_deref(), Some("RF 50mm"));
    assert_eq!(clean("Cafe\u{301}").as_deref(), Some("Caf\u{e9}"));
    assert_eq!(clean(" \0"), None);
    assert_eq!(clean(""), None);
    let long = clean(&"é".repeat(100)).unwrap();
    assert_eq!(long.len(), MAX_EXIF_TEXT_BYTES);
    let cut_inside = clean(&format!("a{}", "é".repeat(100))).unwrap();
    assert_eq!(cut_inside.len(), MAX_EXIF_TEXT_BYTES - 1);
}

#[test]
fn a_source_time_is_kept_as_it_was_read() {
    let now: Timestamp = "2026-05-31T10:00:00Z".parse().unwrap();
    let time = |text: &str| Some(text.parse::<CaptureTime>().unwrap());
    let times = SourceTimes::new(
        time("2019-03-04T05:06:07.123456789Z"),
        time("2019-03-04T05:06:07"),
        now,
    )
    .unwrap();
    assert_eq!(
        times.modified.as_deref(),
        Some("2019-03-04T05:06:07.123456789Z")
    );
    assert_eq!(
        times.created.as_deref(),
        Some("2019-03-04T05:06:07"),
        "a time without an offset gets none"
    );
    let one = SourceTimes::new(None, time("2019-03-04T05:06:07Z"), now).unwrap();
    assert_eq!(one.modified, None);
    assert_eq!(SourceTimes::new(None, None, now), None);
}

#[test]
fn a_source_time_that_cannot_be_true_is_none() {
    let now: Timestamp = "2026-05-31T10:00:00Z".parse().unwrap();
    let kept = |text: &str| SourceTimes::new(Some(text.parse().unwrap()), None, now).is_some();
    for absurd in [
        "-009999-01-02T01:59:59Z",
        "1601-01-01T00:00:00Z",
        "1825-12-31T23:59:59Z",
        "1904-01-01T00:00:00Z",
        "1969-12-31T23:59:59Z",
        "1970-01-01T00:00:00Z",
        "1980-01-01T00:00:00",
        "1979-12-31T10:00:00Z",
        "2026-06-01T10:00:01Z",
        "9999-12-30T22:00:00Z",
    ] {
        assert!(!kept(absurd), "{absurd}");
    }
    for possible in [
        "1826-01-01T00:00:00Z",
        "1969-07-20T20:17:40Z",
        "1970-01-02T00:00:01Z",
        "1980-01-02T00:00:01",
        "2026-06-01T10:00:00Z",
    ] {
        assert!(kept(possible), "{possible}");
    }
}

/// The earlier date stands in for a capture time, to the second, whichever of the two it is.
#[test]
fn the_date_of_a_file_is_the_earlier_of_its_two() {
    let now: Timestamp = "2026-05-31T10:00:00Z".parse().unwrap();
    let earliest = |modified: Option<&str>, created: Option<&str>| {
        let read = |time: Option<&str>| time.map(|time| time.parse().unwrap());
        let times = SourceTimes::new(read(modified), read(created), now)?;
        times.earliest().map(|time| time.to_string())
    };
    let (early, late) = ("2019-03-04T05:06:07.9Z", "2024-01-02T03:04:05Z");
    let whole = Some("2019-03-04T05:06:07Z".to_owned());
    assert_eq!(earliest(Some(early), Some(late)), whole);
    assert_eq!(earliest(Some(late), Some(early)), whole);
    assert_eq!(earliest(Some(early), None), whole);
    // A time that cannot be true is not the earlier one, and one without an offset gets none.
    let clock = "2019-03-04T05:06:08";
    let zero = Some("1970-01-01T00:00:00Z");
    assert_eq!(earliest(Some(clock), zero), Some(clock.to_owned()));
    assert_eq!(earliest(zero, None), None);
}

#[test]
fn a_file_name_keeps_its_extension_and_no_separator() {
    let clean = clean_file_name;
    assert_eq!(clean("IMG_0042.JPG").as_deref(), Some("IMG_0042.JPG"));
    assert_eq!(clean("a/b\\c\n.jpg").as_deref(), Some("abc.jpg"));
    assert_eq!(clean("e\u{301}.jpg").as_deref(), Some("\u{e9}.jpg"));
    for nothing in ["", " ", ".", "..", "//", "\0"] {
        assert_eq!(clean(nothing), None, "{nothing:?}");
    }

    let long = clean(&format!("{}.heic", "é".repeat(200))).unwrap();
    assert!(long.len() <= MAX_FILE_NAME_BYTES && long.len() > MAX_FILE_NAME_BYTES - 2);
    assert!(long.ends_with("é.heic"));
    let all_extension = clean(&format!("a.{}", "b".repeat(400))).unwrap();
    assert_eq!(all_extension.len(), MAX_FILE_NAME_BYTES);
}

/// The codec is kept as the file has it, but for what no reader could show, and is bounded (I4).
#[test]
fn a_codec_is_verbatim_bounded_and_never_empty() {
    let codec = |raw: &[u8]| VideoInfo::new(Some(raw), None, None).and_then(|info| info.codec);
    assert_eq!(codec(b"raw ").as_deref(), Some("raw "));
    assert_eq!(codec(b"V_VP9\0\n").as_deref(), Some("V_VP9"));
    assert_eq!(codec(&[0; 4]), None);
    assert_eq!(codec(b""), None);
    // The bound falls inside the last character, which then goes whole.
    let long = format!("{}é", "x".repeat(MAX_CODEC_BYTES - 1));
    assert_eq!(codec(long.as_bytes()), Some("x".repeat(31)));
}

/// What a container cannot mean is absent (I3), and with nothing left the key is.
#[test]
fn a_rate_with_a_zero_and_no_duration_are_absent() {
    for rate in [[0, 1], [25, 0], [0, 0]] {
        assert_eq!(VideoInfo::new(None, Some(rate), None), None);
    }
    assert_eq!(VideoInfo::new(None, None, Some(Duration::ZERO)), None);
    let info = VideoInfo::new(None, Some([25, 1]), Some(Duration::from_micros(1_999))).unwrap();
    assert_eq!(info.frame_rate, Some([25, 1]));
    assert_eq!(info.duration_ms, Some(1), "rounded down");
}
