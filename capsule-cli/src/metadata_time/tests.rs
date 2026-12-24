use capsule_core::crypto::primitives::Argon2Params;

use super::*;

const FAST_KDF: Argon2Params = Argon2Params {
    mem_kib: 64,
    t_cost: 1,
    p_cost: 1,
};

#[test]
fn a_shift_is_a_signed_duration_of_fixed_length() {
    for (text, seconds) in [
        ("-2h", -7200),
        ("1h 30m", 5400),
        ("-1d", -86_400),
        ("PT45M", 2700),
    ] {
        assert_eq!(
            parse_shift(text).unwrap(),
            SignedDuration::from_secs(seconds),
            "{text}"
        );
    }
    assert!(parse_shift("1 month").is_err());
    assert!(parse_shift("soon").is_err());
}

#[test]
fn a_zone_is_an_offset_or_a_name() {
    let offset = |text: &str| {
        parse_zone(text)
            .unwrap()
            .to_offset(jiff::Timestamp::UNIX_EPOCH)
            .seconds()
    };
    assert_eq!(offset("+09:00"), 32_400);
    assert_eq!(offset("-07:30"), -27_000);
    assert_eq!(offset("-7"), -25_200);
    assert_eq!(offset("Asia/Tokyo"), 32_400);
    for wrong in ["+25:00", "+09:60", "+9:0:0", "+", "Mars/Olympus"] {
        assert!(parse_zone(wrong).is_err(), "{wrong}");
    }
}

/// A selection reads the clock as it was shown, so a day's photos are one day's wherever they were
/// taken; a preview writes nothing, and the report names the batch that undoes it.
#[test]
fn a_stretch_of_wall_clock_time_is_corrected_and_undone() {
    let dir = tempfile::TempDir::new().unwrap();
    let mut ws = Workspace::create_with_params(dir.path(), b"pw", FAST_KDF).unwrap();
    let album = ws.create_album("Trip").unwrap();
    let ids: Vec<Uuid> = (0..3)
        .map(|n| ws.import_bytes(album, "p.jpg", &[n; 9]).unwrap())
        .collect();
    let dates = [
        // Still 3 July in UTC.
        "2021-07-04T01:00:00+09:00",
        "2021-07-04T23:00:00",
        "2021-07-05T00:00:00Z",
    ];
    let changes = ids
        .iter()
        .zip(dates)
        .map(|(id, after)| TimeChange {
            asset_id: *id,
            before: ws
                .asset(id)
                .unwrap()
                .sidecar
                .effective_capture_timestamp()
                .to_owned(),
            after: after.to_owned(),
        })
        .collect();
    ws.apply_time_changes(changes).unwrap();

    let fourth = Selection::Matching {
        album: Some(album),
        from: Some("2021-07-04".parse().unwrap()),
        to: Some("2021-07-05".parse().unwrap()),
    };
    assert_eq!(select(&ws, &fourth).unwrap(), ids[..2]);

    let hour = TimeCorrection::Shift(SignedDuration::from_hours(-1));
    let preview = correct(&mut ws, &fourth, &hour, true).unwrap();
    assert_eq!(preview.batch_id, None);
    assert!(render(&preview).contains("Nothing was written"));
    let done = correct(&mut ws, &fourth, &hour, false).unwrap();
    assert_eq!(done.changes, preview.changes);
    assert_eq!(done.changes[0].after, "2021-07-04T00:00:00+09:00");

    let undone = undo(&mut ws, done.batch_id, false).unwrap();
    assert_eq!(undone.undoes, done.batch_id);
    assert_eq!(undone.changes[0].after, dates[0]);
    assert!(matches!(
        select(
            &ws,
            &Selection::Matching {
                album: Some(Uuid::nil()),
                from: None,
                to: None
            }
        ),
        Err(TimeBatchError::UnknownAlbum(_))
    ));
}
