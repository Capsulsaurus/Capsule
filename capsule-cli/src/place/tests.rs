use super::*;

#[test]
fn a_distance_is_metres_unless_it_says_otherwise() {
    let five_km = GeoDisc::new(-33.86, 151.21, 5_000.0).unwrap();
    for text in [
        "-33.86,151.21,5000",
        "-33.86, 151.21, 5000m",
        "-33.86,151.21,5km",
        "-33.86,151.21,5.0 km",
    ] {
        assert_eq!(parse_near(text), Ok(five_km), "{text}");
    }
}

#[test]
fn a_box_reads_south_west_north_east() {
    assert_eq!(
        parse_bbox("-20,170,-10,-170"),
        Ok(GeoBox::new(-20.0, 170.0, -10.0, -170.0).unwrap())
    );
}

#[test]
fn malformed_places_are_refused() {
    for text in [
        "",
        "1,2",
        "1,2,3,4",
        "91,0,5km",
        "0,0,0",
        "0,0,20001km",
        "0,0,5mi",
        "0,0,km",
        "x,0,5",
    ] {
        assert!(parse_near(text).is_err(), "{text}");
    }
    for text in ["", "1,2,3", "10,0,5,1", "0,0,1,181", "0,0,nan,1"] {
        assert!(parse_bbox(text).is_err(), "{text}");
    }
}
