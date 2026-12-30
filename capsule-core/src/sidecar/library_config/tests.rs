use super::*;

fn encoded(value: &impl Serialize) -> Vec<u8> {
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(value, &mut bytes).unwrap();
    bytes
}

/// What earlier builds derived, whose bytes this one has to keep.
#[derive(Serialize)]
struct Derived {
    schema_version: u8,
    library_name: String,
    last_opened_at: i64,
    last_scrubbed_at: Option<i64>,
}

#[test]
fn a_config_is_written_as_it_was_before() {
    for last_scrubbed_at in [None, Some(1_719_990_000)] {
        let derived = encoded(&Derived {
            schema_version: 1,
            library_name: "My Photos".to_owned(),
            last_opened_at: 1_720_000_000,
            last_scrubbed_at,
        });
        let config = LibraryConfigCbor {
            last_scrubbed_at,
            ..LibraryConfigCbor::new("My Photos", 1_720_000_000)
        };
        assert_eq!(encoded(&config), derived);
        assert_eq!(LibraryConfigCbor::from_slice(&derived), Ok(config));
    }
}

fn map(entries: &[(&str, Value)]) -> Vec<u8> {
    let entries = entries
        .iter()
        .map(|(key, value)| (Value::from(*key), value.clone()));
    encoded(&Value::Map(entries.collect()))
}

#[test]
fn entries_this_build_does_not_know_are_written_back() {
    let bytes = map(&[
        ("schema_version", 1.into()),
        ("library_name", "Photos".into()),
        ("last_opened_at", 5.into()),
        ("last_scrubbed_at", Value::Null),
        ("colour", "blue".into()),
        ("nested", Value::Map(vec![(1.into(), Value::Array(vec![]))])),
    ]);
    let config = LibraryConfigCbor::from_slice(&bytes).unwrap();
    assert_eq!(config.unknown.len(), 2);
    assert_eq!(encoded(&config), bytes);
}

/// The version comes first: the rest of a newer config may be anything.
#[test]
fn a_newer_config_is_told_from_a_damaged_one() {
    let newer = map(&[("schema_version", 9.into()), ("library_name", 7.into())]);
    assert_eq!(
        LibraryConfigCbor::from_slice(&newer),
        Err(LibraryConfigError::Newer { found: 9 })
    );
    let far = map(&[("schema_version", 70_000.into())]);
    assert_eq!(
        LibraryConfigCbor::from_slice(&far),
        Err(LibraryConfigError::Newer { found: 70_000 })
    );
    for damaged in [
        Vec::new(),
        vec![0; 40],
        map(&[("library_name", "Photos".into())]),
        map(&[("schema_version", 1.into()), ("last_opened_at", 5.into())]),
        encoded(&7),
    ] {
        assert!(matches!(
            LibraryConfigCbor::from_slice(&damaged),
            Err(LibraryConfigError::Unreadable(_))
        ));
    }
}
