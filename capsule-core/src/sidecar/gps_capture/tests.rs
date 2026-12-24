use super::*;

fn full() -> GpsCapture {
    GpsCapture {
        alt: Some(Altitude {
            m: -3.5,
            reference: HeightReference::Msl,
            unknown: Default::default(),
        }),
        accuracy: Some(GpsAccuracy {
            m: 4.8,
            kind: AccuracyKind::Bound,
            unknown: Default::default(),
        }),
        gps_time: Some("2024-05-01T03:04:05.25Z".to_owned()),
        direction: Some(Bearing {
            deg: 271.25,
            reference: Some(NorthReference::Magnetic),
            unknown: Default::default(),
        }),
        datum_ambiguity: Some(DatumAmbiguity::PossiblyGcj02),
        unknown: Default::default(),
    }
}

/// The wire keys and closed-set strings are the catalog's (metadata doc, Closed Enum Value
/// Sets); renaming any of them is a format change.
#[test]
fn wire_keys_and_values_are_the_catalog_strings() {
    let json = serde_json::to_value(full()).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "alt": { "m": -3.5, "reference": "msl" },
            "accuracy": { "m": 4.8, "kind": "bound" },
            "gps_time": "2024-05-01T03:04:05.25Z",
            "direction": { "deg": 271.25, "reference": "magnetic" },
            "datum_ambiguity": "possibly-gcj02",
        })
    );
    for (kind, text) in [
        (AccuracyKind::Bound, "bound"),
        (AccuracyKind::OneSigma, "one-sigma"),
        (AccuracyKind::Cep50, "cep50"),
        (AccuracyKind::Unspecified, "unspecified"),
    ] {
        assert_eq!(serde_json::to_value(kind).unwrap(), text);
    }
    assert_eq!(
        serde_json::to_value(HeightReference::Ellipsoid).unwrap(),
        "ellipsoid"
    );
    assert_eq!(serde_json::to_value(NorthReference::True).unwrap(), "true");
}

/// Unknown is wire-absent: no `null`s, and a bearing without a stated north has no
/// `reference` key.
#[test]
fn unset_fields_are_wire_absent() {
    let partial = GpsCapture {
        direction: Some(Bearing {
            deg: 90.0,
            reference: None,
            unknown: Default::default(),
        }),
        ..GpsCapture::default()
    };
    assert_eq!(
        serde_json::to_value(&partial).unwrap(),
        serde_json::json!({ "direction": { "deg": 90.0 } })
    );
    assert_eq!(
        serde_json::to_value(GpsCapture::default()).unwrap(),
        serde_json::json!({})
    );
}

#[test]
fn is_empty_only_when_every_field_is_unset() {
    assert!(GpsCapture::default().is_empty());
    assert!(!full().is_empty());
    let one = GpsCapture {
        datum_ambiguity: Some(DatumAmbiguity::PossiblyGcj02),
        ..GpsCapture::default()
    };
    assert!(!one.is_empty());
}

#[test]
fn round_trips_through_json() {
    let back: GpsCapture = serde_json::from_str(&serde_json::to_string(&full()).unwrap()).unwrap();
    assert_eq!(back, full());
}

/// A value outside a closed set is refused, never silently mapped to another.
#[test]
fn an_unknown_closed_set_value_is_refused() {
    let unknown = serde_json::json!({ "alt": { "m": 1.0, "reference": "geoid" } });
    assert!(serde_json::from_value::<GpsCapture>(unknown).is_err());
}

/// A key a later version adds, at any depth, is kept, so a re-sign writes it back.
#[test]
fn an_unknown_key_at_any_depth_is_kept() {
    for unknown in [
        serde_json::json!({ "heading_error": 3.0 }),
        serde_json::json!({ "alt": { "m": 1.0, "reference": "msl", "geoid": "egm96" } }),
        serde_json::json!({ "accuracy": { "m": 1.0, "kind": "bound", "vertical_m": 2.0 } }),
        serde_json::json!({ "direction": { "deg": 1.0, "source": "compass" } }),
    ] {
        let read: GpsCapture = serde_json::from_value(unknown.clone()).unwrap();
        assert!(!read.is_empty(), "{unknown}");
        assert_eq!(serde_json::to_value(&read).unwrap(), unknown);
    }
}
