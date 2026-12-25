use capsule_core::domain::GpsDatum;

use super::*;

fn languages(tags: &[&str]) -> Languages {
    Languages::new(tags).unwrap()
}

#[test]
fn a_language_has_one_spelling() {
    assert_eq!(languages(&[]).to_string(), "en");
    assert_eq!(
        languages(&["zh-hant-hk", " EN ", "local", "en"]).to_string(),
        "zh-Hant-HK,en,local"
    );
    for bad in ["", "e", "english language", "zh,en", "zh_Hans", "12", "en-"] {
        assert_eq!(
            Languages::new([bad]),
            Err(PlaceError::Language(bad.to_owned())),
            "{bad:?}"
        );
    }
}

#[test]
fn the_bundled_pack_names_countries_and_regions() {
    let geocoder = OfflineGeocoder::bundled().unwrap();
    assert_eq!(geocoder.dataset().tier, Tier::Bundled);
    let toronto = geocoder
        .point(43.6426, -79.3871, &languages(&["en"]))
        .unwrap()
        .unwrap();
    assert_eq!(toronto.label, "Ontario, Canada");
    assert_eq!(toronto.country.as_deref(), Some("Canada"));
    assert_eq!(toronto.admin1.as_deref(), Some("Ontario"));
    assert_eq!(toronto.city, None);
    // The middle of the Pacific has no name in it, rather than the word "Offshore".
    let sea = geocoder.point(30.0, -150.0, &languages(&["en"])).unwrap();
    assert!(sea.is_none());
}

/// The dataset gives Scarborough Shoal no country and an empty label: no name, not a blank one.
#[test]
fn a_place_without_a_country_is_never_a_blank_name() {
    let geocoder = OfflineGeocoder::bundled().unwrap();
    let shoal = geocoder.point(15.15, 117.76, &languages(&["en"])).unwrap();
    assert!(shoal.is_none());
}

/// A name on the water is the water's, not a phrase about it or the nearest town on land.
#[test]
fn water_is_named_by_its_own_name() {
    let answer: Answer = serde_json::from_value(serde_json::json!({
        "lat": 43.5, "lon": -78.0, "label": "On Lake Ontario",
        "country": {"id": "c", "name": "United States", "kind": "country"},
        "city": {"id": "t", "name": "Hamlin", "kind": "locality"},
        "water": {
            "place": {"id": "w", "name": "Lake Ontario", "kind": "water"},
            "relation": "on", "distance_km": 14.5
        }
    }))
    .unwrap();
    let name = name_of(answer).unwrap();
    assert_eq!(name.label, "Lake Ontario");
    assert_eq!(name.country.as_deref(), Some("United States"));
    assert_eq!(name.city, None);
}

#[test]
fn without_a_world_pack_the_bundled_one_answers() {
    let none: [&Path; 0] = [];
    let geocoder = OfflineGeocoder::open(none).unwrap();
    assert_eq!(
        geocoder.dataset(),
        OfflineGeocoder::bundled().unwrap().dataset()
    );
}

#[test]
fn a_file_that_is_no_pack_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in [
        ("empty", &b""[..]),
        ("short", b"pw"),
        ("text", &[b'x'; 4096]),
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        assert!(
            matches!(OfflineGeocoder::open([&path]), Err(PlaceError::Dataset(_))),
            "{name}"
        );
    }
    let missing = OfflineGeocoder::open([dir.path().join("missing")]);
    assert!(matches!(missing, Err(PlaceError::Dataset(_))));
}

#[test]
fn a_name_never_prints_where_it_is() {
    let name = PlaceName {
        label: "Ontario, Canada".into(),
        country: Some("Canada".into()),
        admin1: Some("Ontario".into()),
        city: None,
    };
    assert_eq!(format!("{name:?}"), "PlaceName(redacted)");
}

#[test]
fn the_bundled_pack_finds_no_place_by_name() {
    let geocoder = OfflineGeocoder::bundled().unwrap();
    let found = geocoder.find("France", None, &Languages::new(["en"]).unwrap());
    assert_eq!(found, Ok(None));
}

/// Needs the world, world-towns and world-water packs, which are too large for the repository:
/// `CAPSULE_TEST_PLACES=<directory of .pw files>`.
#[test]
#[ignore = "needs fetched place-name packs"]
fn a_fetched_pack_finds_places_by_name() {
    let directory = std::env::var("CAPSULE_TEST_PLACES").unwrap();
    let packs = ["world", "world-towns", "world-water"];
    let geocoder =
        OfflineGeocoder::open(packs.map(|p| format!("{directory}/{p}-2026.12.pw"))).unwrap();
    let find = |name: &str, around: Option<(f64, f64)>| {
        let around =
            around.map(|(lat, lon)| Wgs84Location::normalize(lat, lon, GpsDatum::Wgs84).unwrap());
        match geocoder
            .find(name, around, &Languages::new(["en"]).unwrap())
            .unwrap()
        {
            Some(GpsTerm::Near(disc)) => Some(disc),
            other => {
                assert_eq!(other, None);
                None
            }
        }
    };
    let contains = |disc: GeoDisc, lat, lon| {
        disc.contains(Wgs84Location::normalize(lat, lon, GpsDatum::Wgs84).unwrap())
    };
    assert!(contains(find("paris", None).unwrap(), 48.8584, 2.2945));
    let texas = (33.66, -95.55);
    assert!(contains(
        find("Paris", Some(texas)).unwrap(),
        texas.0,
        texas.1
    ));
    assert!(contains(find("Kyoto", None).unwrap(), 35.01, 135.77));
    assert_eq!(find("Canada", None).unwrap().parts()[2], 500_000.0);
    assert_eq!(find("Canada", Some((43.65, -79.38))), None);
    // It answers this with "Rue de France".
    assert_eq!(find("Nowhere-de-France", None), None);
}
