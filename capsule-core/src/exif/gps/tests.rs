//! Table tests for the EXIF GPS adapter.
//!
//! The device cases are GPS IFD values transcribed from real device files by geocoordinates
//! (`src/exif/device_tests.rs` at commit `ce22467856f92b553f88bf3241250d76027f96c0`). Their
//! provenance is the public corpus `drewnoakes/metadata-extractor-images`, commit
//! `7b56b649039c57903bcd5cbe9846ab81eb518ec4`, directory `jpg/`, plus one Xiaomi file from
//! Wikimedia Commons (`Exit A of WULUKOU Station, Xi'an Metro (Dec 21, 2023).jpg`, Bob Wehn,
//! CC BY-SA 4.0). Each case names its file. They pin what Capsule stores from each, not
//! geocoordinates' own arithmetic, which its suite covers.

use geocoordinates::exif::{ExifGps, ExifRational};

use super::*;
use crate::exif::extract_exif_from_bytes;

fn tags(set: impl FnOnce(&mut ExifGps)) -> ExifGps {
    let mut gps = ExifGps::default();
    set(&mut gps);
    gps
}

fn dms(values: [(u32, u32); 3]) -> Option<[ExifRational; 3]> {
    Some(values.map(ExifRational::from))
}

fn rational(numerator: u32, denominator: u32) -> Option<ExifRational> {
    Some(ExifRational::Unsigned(numerator, denominator))
}

fn text(value: &str) -> Option<String> {
    Some(value.to_owned())
}

/// A valid position with nothing else: 10°N, 20°E.
fn position(gps: &mut ExifGps) {
    gps.latitude = dms([(10, 1), (0, 1), (0, 1)]);
    gps.latitude_ref = text("N");
    gps.longitude = dms([(20, 1), (0, 1), (0, 1)]);
    gps.longitude_ref = text("E");
}

fn close(actual: f64, expected: f64) {
    assert!((actual - expected).abs() < 1e-9, "{actual} vs {expected}");
}

fn capture_of(location: &ExifLocation) -> &GpsCapture {
    location.capture.as_ref().expect("capture metadata")
}

fn msl(m: f64) -> Option<Altitude> {
    Some(Altitude {
        m,
        reference: HeightReference::Msl,
        unknown: Default::default(),
    })
}

/// `jpg/Apple iPhone 6.jpg`: altitude and a true-north direction are kept. Its stored date
/// `2014:09:259` is not a date, so no GPS time is stored rather than a guessed one.
#[test]
fn iphone_6_keeps_altitude_and_direction_and_no_guessed_time() {
    let location = location_from_tags(&tags(|g| {
        g.latitude_ref = text("N");
        g.latitude = dms([(51, 1), (45, 1), (4467, 100)]);
        g.longitude_ref = text("W");
        g.longitude = dms([(0, 1), (19, 1), (441, 100)]);
        g.altitude_ref = Some(0);
        g.altitude = rational(27704, 249);
        g.time_stamp = dms([(13, 1), (5, 1), (1205, 100)]);
        g.speed_ref = text("K");
        g.speed = rational(87, 100);
        g.img_direction_ref = text("T");
        g.img_direction = rational(40183, 1728);
        g.date_stamp = text("2014:09:259");
    }))
    .unwrap();
    close(location.lat, 51.0 + 45.0 / 60.0 + 44.67 / 3600.0);
    close(location.lon, -(19.0 / 60.0 + 4.41 / 3600.0));
    assert_eq!(location.datum, GpsDatum::Wgs84);
    let capture = capture_of(&location);
    assert_eq!(capture.alt, msl(27704.0 / 249.0));
    assert_eq!(
        capture.direction,
        Some(Bearing {
            deg: 40183.0 / 1728.0,
            reference: Some(NorthReference::True),
            unknown: Default::default(),
        })
    );
    assert_eq!(capture.gps_time, None);
    assert_eq!(capture.accuracy, None);
    assert_eq!(capture.datum_ambiguity, None);
}

/// `jpg/Apple iPhone 6 plus.jpg`: below sea level is a negative MSL altitude; a full stamp is
/// the GPS time.
#[test]
fn iphone_6_plus_below_sea_level_with_a_gps_time() {
    let location = location_from_tags(&tags(|g| {
        g.latitude_ref = text("N");
        g.latitude = dms([(51, 1), (289_797, 10_000), (0, 1)]);
        g.longitude_ref = text("W");
        g.longitude = dms([(3, 1), (111_202, 10_000), (0, 1)]);
        g.altitude_ref = Some(1);
        g.altitude = rational(38750, 233);
        g.time_stamp = dms([(13, 1), (32, 1), (37, 1)]);
        g.speed_ref = text("K");
        g.speed = rational(0, 1);
        g.date_stamp = text("2014:10:31");
    }))
    .unwrap();
    let capture = capture_of(&location);
    assert_eq!(capture.alt, msl(-38750.0 / 233.0));
    assert_eq!(capture.gps_time.as_deref(), Some("2014-10-31T13:32:37Z"));
}

/// `jpg/DJI Phantom 4 (1).jpg`: position and altitude only.
#[test]
fn dji_phantom_4_keeps_only_its_altitude() {
    let location = location_from_tags(&tags(|g| {
        g.latitude_ref = text("N");
        g.latitude = dms([(32, 1), (28, 1), (429_577, 10_000)]);
        g.longitude_ref = text("W");
        g.longitude = dms([(90, 1), (15, 1), (360_022, 10_000)]);
        g.altitude_ref = Some(0);
        g.altitude = rational(109_686, 1000);
    }))
    .unwrap();
    close(location.lon, -(90.0 + 15.0 / 60.0 + 36.0022 / 3600.0));
    assert_eq!(
        capture_of(&location),
        &GpsCapture {
            alt: msl(109.686),
            ..GpsCapture::default()
        }
    );
}

/// `jpg/Google Pixel 2.jpg`: a DOP alone invents no accuracy in metres.
#[test]
fn pixel_2_dop_stores_no_accuracy() {
    let location = location_from_tags(&tags(|g| {
        g.latitude_ref = text("N");
        g.latitude = dms([(43, 1), (4, 1), (2450, 100)]);
        g.longitude_ref = text("W");
        g.longitude = dms([(89, 1), (23, 1), (161, 100)]);
        g.altitude_ref = Some(1);
        g.altitude = rational(0, 1000);
        g.time_stamp = dms([(19, 1), (12, 1), (51, 1)]);
        g.dop = rational(13054, 1000);
        g.date_stamp = text("2019:01:19");
    }))
    .unwrap();
    let capture = capture_of(&location);
    assert_eq!(capture.accuracy, None);
    assert_eq!(capture.gps_time.as_deref(), Some("2019-01-19T19:12:51Z"));
    let altitude = capture.alt.as_ref().unwrap();
    assert!(altitude.m == 0.0 && altitude.m.is_sign_positive());
}

/// `jpg/Oppo R7 Plus.jpg`: a Chinese-market maker outside China is not flagged.
#[test]
fn oppo_r7_plus_outside_china_is_not_flagged() {
    let location = location_from_tags(&tags(|g| {
        g.latitude_ref = text("N");
        g.latitude = dms([(60, 1), (16, 1), (28692, 10_000)]);
        g.longitude_ref = text("E");
        g.longitude = dms([(8, 1), (46, 1), (160_768, 10_000)]);
        g.altitude_ref = Some(0);
        g.altitude = rational(0, 1000);
        g.time_stamp = dms([(15, 1), (52, 1), (22, 1)]);
        g.date_stamp = text("2018:07:16");
    }))
    .unwrap();
    assert_eq!(location.datum, GpsDatum::Wgs84);
    assert_eq!(capture_of(&location).datum_ambiguity, None);
}

/// The Xiaomi `M2104K10AC` file at Wulukou Station, Xi'an, with no `GPSMapDatum`: stored as
/// WGS-84, verbatim, and flagged possibly GCJ-02 so a client can mark the pin approximate.
#[test]
fn xiaomi_inside_china_without_a_datum_is_flagged() {
    let location = location_from_tags(&tags(|g| {
        g.latitude_ref = text("N");
        g.latitude = dms([(34, 1), (16, 1), (177_832, 10_000)]);
        g.longitude_ref = text("E");
        g.longitude = dms([(108, 1), (57, 1), (263_836, 10_000)]);
        g.altitude_ref = Some(0);
        g.altitude = rational(379, 1);
        g.time_stamp = dms([(8, 1), (47, 1), (29, 1)]);
        g.date_stamp = text("2023:12:21");
    }))
    .unwrap();
    close(location.lat, 34.0 + 16.0 / 60.0 + 17.7832 / 3600.0);
    close(location.lon, 108.0 + 57.0 / 60.0 + 26.3836 / 3600.0);
    assert_eq!(location.datum, GpsDatum::Wgs84);
    let capture = capture_of(&location);
    assert_eq!(capture.datum_ambiguity, Some(DatumAmbiguity::PossiblyGcj02));
    assert_eq!(capture.gps_time.as_deref(), Some("2023-12-21T08:47:29Z"));
    assert_eq!(capture.alt, msl(379.0));
}

/// `jpg/OnePlus8.jpg`: a GPS block of NUL refs and `0/0` placeholders is no location.
#[test]
fn oneplus_8_placeholder_block_is_no_location() {
    let placeholder = tags(|g| {
        g.latitude_ref = text("\0");
        g.latitude = dms([(0, 0), (0, 0), (0, 0)]);
        g.longitude_ref = text("\0");
        g.longitude = dms([(0, 0), (0, 0), (0, 0)]);
        g.altitude_ref = Some(0);
        g.altitude = rational(0, 0);
        g.time_stamp = dms([(0, 0), (0, 0), (0, 0)]);
        g.date_stamp = text("\0\0\0\0\0\0\0\0\0\0");
    });
    assert_eq!(location_from_tags(&placeholder), None);
}

/// A position geocoordinates rejects is no location: never a guessed sign, a clamped value,
/// or a NaN reaching the sidecar.
#[test]
fn an_invalid_position_is_no_location() {
    let cases: [(&str, ExifGps); 6] = [
        ("no GPS block", ExifGps::default()),
        (
            "latitude only",
            tags(|g| {
                position(g);
                g.longitude = None;
            }),
        ),
        (
            "zero denominator",
            tags(|g| {
                position(g);
                g.latitude = dms([(10, 0), (0, 1), (0, 1)]);
            }),
        ),
        (
            "bad Ref",
            tags(|g| {
                position(g);
                g.latitude_ref = text("Q");
            }),
        ),
        (
            "absent Ref",
            tags(|g| {
                position(g);
                g.longitude_ref = None;
            }),
        ),
        (
            "out of range",
            tags(|g| {
                position(g);
                g.latitude = dms([(91, 1), (0, 1), (0, 1)]);
            }),
        ),
    ];
    for (name, gps) in cases {
        assert_eq!(location_from_tags(&gps), None, "{name}");
    }
}

/// The adapter's reason to exist on `Drop`: a malformed auxiliary tag costs only that tag. A
/// valid position with `GPSAltitude = 0/0`, an `altitude_ref` of 4, a direction of 360° or a
/// 24:00 time stamp still imports its location (justin13888/geocoordinates-rs#274).
#[test]
fn a_bad_auxiliary_tag_drops_only_itself() {
    let cases: [(&str, ExifGps); 4] = [
        (
            "altitude 0/0",
            tags(|g| {
                position(g);
                g.altitude = rational(0, 0);
            }),
        ),
        (
            "altitude_ref 4",
            tags(|g| {
                position(g);
                g.altitude = rational(5, 1);
                g.altitude_ref = Some(4);
            }),
        ),
        (
            "direction 360",
            tags(|g| {
                position(g);
                g.img_direction = rational(360, 1);
            }),
        ),
        (
            "time 24:00",
            tags(|g| {
                position(g);
                g.date_stamp = text("2020:01:02");
                g.time_stamp = dms([(24, 1), (0, 1), (0, 1)]);
            }),
        ),
    ];
    for (name, gps) in cases {
        let location = location_from_tags(&gps).unwrap_or_else(|| panic!("{name}: lost"));
        close(location.lat, 10.0);
        close(location.lon, 20.0);
        assert_eq!(location.capture, None, "{name}: the bad tag is dropped");
    }
}

/// A valid tag beside a bad one survives.
#[test]
fn a_bad_auxiliary_tag_keeps_its_good_neighbours() {
    let location = location_from_tags(&tags(|g| {
        position(g);
        g.altitude = rational(0, 0);
        g.h_positioning_error = rational(48, 10);
    }))
    .unwrap();
    assert_eq!(
        capture_of(&location),
        &GpsCapture {
            accuracy: Some(GpsAccuracy {
                m: 4.8,
                kind: AccuracyKind::Bound,
                unknown: Default::default(),
            }),
            ..GpsCapture::default()
        }
    );
}

/// A position with no other tag stores no capture metadata, so its sidecar carries no
/// `gps_capture` key.
#[test]
fn a_bare_position_has_no_capture() {
    assert_eq!(location_from_tags(&tags(position)).unwrap().capture, None);
}

/// A fractional-seconds time stamp keeps its fraction; a magnetic direction keeps its north.
#[test]
fn fractional_gps_time_and_magnetic_direction() {
    let location = location_from_tags(&tags(|g| {
        position(g);
        g.date_stamp = text("2020:01:02");
        g.time_stamp = dms([(12, 1), (0, 1), (525, 100)]);
        g.img_direction = rational(9025, 100);
        g.img_direction_ref = text("M");
    }))
    .unwrap();
    let capture = capture_of(&location);
    assert_eq!(capture.gps_time.as_deref(), Some("2020-01-02T12:00:05.25Z"));
    assert_eq!(
        capture.direction,
        Some(Bearing {
            deg: 90.25,
            reference: Some(NorthReference::Magnetic),
            unknown: Default::default(),
        })
    );
}

/// An ellipsoidal altitude (Exif 3.0 `GPSAltitudeRef` 2) keeps its reference surface.
#[test]
fn an_ellipsoidal_altitude_keeps_its_reference() {
    let location = location_from_tags(&tags(|g| {
        position(g);
        g.altitude = rational(120, 1);
        g.altitude_ref = Some(2);
    }))
    .unwrap();
    assert_eq!(
        capture_of(&location).alt,
        Some(Altitude {
            m: 120.0,
            reference: HeightReference::Ellipsoid,
            unknown: Default::default(),
        })
    );
}

/// `GPSMapDatum` decides the stored datum: GCJ-02 is stored verbatim, BD-09 is folded to
/// GCJ-02, and Tokyo is shifted to WGS-84; none is stored under a datum it is not in, and a
/// stated datum is never flagged ambiguous.
#[test]
fn the_map_datum_decides_the_stored_datum() {
    let in_beijing = |datum: &str| {
        tags(|g| {
            g.latitude = dms([(39, 1), (54, 1), (0, 1)]);
            g.latitude_ref = text("N");
            g.longitude = dms([(116, 1), (24, 1), (0, 1)]);
            g.longitude_ref = text("E");
            g.map_datum = text(datum);
        })
    };
    let (lat, lon) = (39.9, 116.4);

    let gcj = location_from_tags(&in_beijing("GCJ-02")).unwrap();
    assert_eq!(gcj.datum, GpsDatum::Gcj02);
    close(gcj.lat, lat);
    close(gcj.lon, lon);
    assert_eq!(gcj.capture, None, "a stated datum is not ambiguous");

    let bd = location_from_tags(&in_beijing("BD-09")).unwrap();
    assert_eq!(bd.datum, GpsDatum::Gcj02);
    // BD-09 sits north-east of GCJ-02, so folding moves the point south-west.
    assert!(
        (1e-4..0.01).contains(&(lat - bd.lat)) && (1e-4..0.02).contains(&(lon - bd.lon)),
        "BD-09 is folded towards GCJ-02, not stored verbatim: {}, {}",
        bd.lat,
        bd.lon
    );

    let wgs = location_from_tags(&in_beijing("WGS-84\0")).unwrap();
    assert_eq!(wgs.datum, GpsDatum::Wgs84);
    close(wgs.lat, lat);
    assert_eq!(wgs.capture, None);

    let unknown = location_from_tags(&in_beijing("ED50")).unwrap();
    assert_eq!(unknown.datum, GpsDatum::Wgs84);
    assert_eq!(
        capture_of(&unknown).datum_ambiguity,
        Some(DatumAmbiguity::PossiblyGcj02),
        "an unrecognised datum inside China is as ambiguous as none"
    );
}

/// An old Japanese handset's `GPSMapDatum = "TOKYO"` with an above-sea-level altitude: the
/// position is shifted to WGS-84 (~450 m in Tokyo) and the altitude kept, rather than the fix
/// being lost to the height (justin13888/geocoordinates-rs#381).
#[test]
fn a_tokyo_fix_with_altitude_is_shifted_and_keeps_its_altitude() {
    let location = location_from_tags(&tags(|g| {
        g.latitude = dms([(35, 1), (39, 1), (0, 1)]);
        g.latitude_ref = text("N");
        g.longitude = dms([(139, 1), (44, 1), (0, 1)]);
        g.longitude_ref = text("E");
        g.map_datum = text("TOKYO");
        g.altitude = rational(40, 1);
        g.altitude_ref = Some(0);
    }))
    .unwrap();
    assert_eq!(location.datum, GpsDatum::Wgs84);
    let (tokyo_lat, tokyo_lon) = (35.0 + 39.0 / 60.0, 139.0 + 44.0 / 60.0);
    // In Japan, WGS-84 lies about 0.003° north and 0.003° west of the Tokyo coordinate.
    assert!(
        (0.002..0.005).contains(&(location.lat - tokyo_lat))
            && (0.002..0.005).contains(&(tokyo_lon - location.lon)),
        "a Tokyo fix is shifted to WGS-84, not stored as if it were one: {}, {}",
        location.lat,
        location.lon
    );
    assert_eq!(capture_of(&location).alt, msl(40.0));
}

/// An ellipsoidal altitude over a Tokyo fix is a height over the Bessel ellipsoid, not the
/// stored WGS-84 one, so it is dropped rather than mislabelled; the position is kept.
#[test]
fn an_ellipsoidal_height_over_a_classic_datum_is_dropped() {
    let location = location_from_tags(&tags(|g| {
        g.latitude = dms([(35, 1), (39, 1), (0, 1)]);
        g.latitude_ref = text("N");
        g.longitude = dms([(139, 1), (44, 1), (0, 1)]);
        g.longitude_ref = text("E");
        g.map_datum = text("TOKYO");
        g.altitude = rational(80, 1);
        g.altitude_ref = Some(2);
    }))
    .unwrap();
    assert_eq!(location.datum, GpsDatum::Wgs84);
    assert_eq!(location.capture, None);
}

// ── Through kamadak-exif: real bytes in, the same location out ──────────────────────────

/// One GPS IFD entry: tag, TIFF type, count and its big-endian value bytes.
struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    bytes: Vec<u8>,
}

const ASCII: u16 = 2;
const BYTE: u16 = 1;
const RATIONAL: u16 = 5;
const SRATIONAL: u16 = 10;

fn ascii(tag: u16, value: &str) -> Entry {
    let mut bytes = value.as_bytes().to_vec();
    bytes.push(0);
    Entry {
        tag,
        kind: ASCII,
        count: u32::try_from(bytes.len()).unwrap(),
        bytes,
    }
}

fn byte_entry(tag: u16, value: u8) -> Entry {
    Entry {
        tag,
        kind: BYTE,
        count: 1,
        bytes: vec![value],
    }
}

fn rationals_entry(tag: u16, values: &[(u32, u32)]) -> Entry {
    Entry {
        tag,
        kind: RATIONAL,
        count: u32::try_from(values.len()).unwrap(),
        bytes: values
            .iter()
            .flat_map(|(n, d)| n.to_be_bytes().into_iter().chain(d.to_be_bytes()))
            .collect(),
    }
}

fn srationals_entry(tag: u16, values: &[(i32, i32)]) -> Entry {
    Entry {
        tag,
        kind: SRATIONAL,
        count: u32::try_from(values.len()).unwrap(),
        bytes: values
            .iter()
            .flat_map(|(n, d)| n.to_be_bytes().into_iter().chain(d.to_be_bytes()))
            .collect(),
    }
}

/// A JPEG holding only an APP1 whose IFD0 points at a GPS IFD of `entries` (sorted by tag, as
/// TIFF requires). Values over four bytes go in a data area after the IFD.
fn jpeg_with_gps(mut entries: Vec<Entry>) -> Vec<u8> {
    entries.sort_by_key(|entry| entry.tag);
    const IFD0: u32 = 8;
    const GPS_IFD: u32 = IFD0 + 2 + 12 + 4;
    let count = u16::try_from(entries.len()).unwrap();
    let mut data_offset = GPS_IFD + 2 + 12 * u32::from(count) + 4;

    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"MM");
    tiff.extend_from_slice(&0x002Au16.to_be_bytes());
    tiff.extend_from_slice(&IFD0.to_be_bytes());
    tiff.extend_from_slice(&1u16.to_be_bytes());
    tiff.extend_from_slice(&0x8825u16.to_be_bytes()); // GPSInfo IFD pointer
    tiff.extend_from_slice(&4u16.to_be_bytes()); // LONG
    tiff.extend_from_slice(&1u32.to_be_bytes());
    tiff.extend_from_slice(&GPS_IFD.to_be_bytes());
    tiff.extend_from_slice(&0u32.to_be_bytes());

    let mut data = Vec::new();
    tiff.extend_from_slice(&count.to_be_bytes());
    for entry in &entries {
        tiff.extend_from_slice(&entry.tag.to_be_bytes());
        tiff.extend_from_slice(&entry.kind.to_be_bytes());
        tiff.extend_from_slice(&entry.count.to_be_bytes());
        if entry.bytes.len() <= 4 {
            let mut inline = entry.bytes.clone();
            inline.resize(4, 0);
            tiff.extend_from_slice(&inline);
        } else {
            tiff.extend_from_slice(&data_offset.to_be_bytes());
            data.extend_from_slice(&entry.bytes);
            data_offset += u32::try_from(entry.bytes.len()).unwrap();
        }
    }
    tiff.extend_from_slice(&0u32.to_be_bytes());
    tiff.extend_from_slice(&data);

    let mut app1 = Vec::from(*b"Exif\0\0");
    app1.extend_from_slice(&tiff);
    let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
    let len = u16::try_from(app1.len() + 2).unwrap();
    jpeg.extend_from_slice(&len.to_be_bytes());
    jpeg.extend_from_slice(&app1);
    jpeg.extend_from_slice(&[0xFF, 0xD9]);
    jpeg
}

/// Every tag the adapter reads, written as real IFD bytes, reaches the stored location: the
/// southern/western hemisphere from the Refs, the altitude Ref byte, the accuracy, the stamp,
/// the direction, and NUL-padded ASCII.
#[test]
fn a_real_gps_ifd_reaches_the_stored_location() {
    let jpeg = jpeg_with_gps(vec![
        ascii(0x0001, "S"),
        rationals_entry(0x0002, &[(33, 1), (51, 1), (3540, 100)]),
        ascii(0x0003, "W"),
        rationals_entry(0x0004, &[(70, 1), (39, 1), (0, 1)]),
        byte_entry(0x0005, 1),
        rationals_entry(0x0006, &[(25, 2)]),
        rationals_entry(0x0007, &[(14, 1), (3, 1), (9, 1)]),
        ascii(0x0010, "T"),
        rationals_entry(0x0011, &[(180, 1)]),
        ascii(0x0012, "WGS-84"),
        ascii(0x001D, "2021:06:07"),
        rationals_entry(0x001F, &[(65, 10)]),
    ]);
    let location = extract_exif_from_bytes(&jpeg).gps.expect("a location");
    close(location.lat, -(33.0 + 51.0 / 60.0 + 35.4 / 3600.0));
    close(location.lon, -(70.0 + 39.0 / 60.0));
    assert_eq!(location.datum, GpsDatum::Wgs84);
    assert_eq!(
        location.capture,
        Some(GpsCapture {
            alt: msl(-12.5),
            accuracy: Some(GpsAccuracy {
                m: 6.5,
                kind: AccuracyKind::Bound,
                unknown: Default::default(),
            }),
            gps_time: Some("2021-06-07T14:03:09Z".to_owned()),
            direction: Some(Bearing {
                deg: 180.0,
                reference: Some(NorthReference::True),
                unknown: Default::default(),
            }),
            datum_ambiguity: None,
            unknown: Default::default(),
        })
    );
}

/// A writer that stores the position as `SRATIONAL` is read as stored, not as absent.
#[test]
fn a_signed_rational_position_is_read() {
    let jpeg = jpeg_with_gps(vec![
        ascii(0x0001, "N"),
        srationals_entry(0x0002, &[(10, 1), (30, 1), (0, 1)]),
        ascii(0x0003, "E"),
        srationals_entry(0x0004, &[(20, 1), (0, 1), (0, 1)]),
    ]);
    let location = extract_exif_from_bytes(&jpeg).gps.expect("a location");
    close(location.lat, 10.5);
    close(location.lon, 20.0);
}

/// A position tag of the wrong TIFF type reads as absent, so the file has no location.
#[test]
fn a_mistyped_position_tag_is_no_location() {
    let jpeg = jpeg_with_gps(vec![
        ascii(0x0001, "N"),
        ascii(0x0002, "10 30 0"),
        ascii(0x0003, "E"),
        rationals_entry(0x0004, &[(20, 1), (0, 1), (0, 1)]),
    ]);
    assert_eq!(extract_exif_from_bytes(&jpeg).gps, None);
}

/// Bytes the hand-rolled extractor mis-signed: a Ref containing an `S` that is not `S`
/// ("NS") was read as south. geocoordinates rejects it, so the file has no location rather
/// than a mirrored one.
#[test]
fn an_ambiguous_ref_is_not_guessed() {
    let jpeg = jpeg_with_gps(vec![
        ascii(0x0001, "NS"),
        rationals_entry(0x0002, &[(10, 1), (0, 1), (0, 1)]),
        ascii(0x0003, "E"),
        rationals_entry(0x0004, &[(20, 1), (0, 1), (0, 1)]),
    ]);
    assert_eq!(extract_exif_from_bytes(&jpeg).gps, None);
}
