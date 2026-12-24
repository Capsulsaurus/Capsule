use super::*;

#[test]
fn test_serde_round_trip() {
    let variants = [
        CaptureTzSource::OffsetExif,
        CaptureTzSource::GpsLookup,
        CaptureTzSource::Floating,
    ];
    for variant in variants {
        let json = serde_json::to_string(&variant).unwrap();
        assert_eq!(json, format!("\"{}\"", variant.as_str()));
        let roundtrip: CaptureTzSource = serde_json::from_str(&json).unwrap();
        assert_eq!(variant, roundtrip);
    }
}

#[test]
fn test_serde_values() {
    assert_eq!(
        serde_json::to_string(&CaptureTzSource::OffsetExif).unwrap(),
        "\"offset_exif\""
    );
    assert_eq!(
        serde_json::to_string(&CaptureTzSource::GpsLookup).unwrap(),
        "\"gps_lookup\""
    );
    assert_eq!(
        serde_json::to_string(&CaptureTzSource::Floating).unwrap(),
        "\"floating\""
    );
}
