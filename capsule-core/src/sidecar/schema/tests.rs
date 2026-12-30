use std::collections::BTreeSet;

use super::*;
use crate::sidecar::capture_facts::MediaSubtype;
use crate::sidecar::{CullFlag, GpsSource, StackRole};

fn described() -> Description {
    describe().expect("every type is describable")
}

fn type_doc<'a>(d: &'a Description, name: &str) -> &'a TypeDoc {
    let found = d.types.iter().find(|t| t.name == name);
    found.unwrap_or_else(|| panic!("{name} is not described"))
}

/// Every listed value is one the enum accepts, so a rename cannot leave a stale name published.
#[test]
fn every_listed_enum_value_is_one_the_type_reads() {
    use crate::domain::{CaptureTzSource, GpsDatum, StackType};
    use crate::sidecar::CaptureSource;
    use crate::sidecar::gps_capture::{
        AccuracyKind, DatumAmbiguity, HeightReference, NorthReference,
    };
    let d = described();
    let mut checked = BTreeSet::new();
    macro_rules! check {
        ($($ty:ty),+) => { $(
            let name = <$ty>::schema_name().into_owned();
            let Shape::Enum { values } = &type_doc(&d, &name).shape else {
                panic!("{name} is not an enum");
            };
            for v in values {
                let read = serde_json::from_value::<$ty>(Value::String(v.value.clone()));
                read.unwrap_or_else(|e| panic!("{name}::{}: {e}", v.value));
            }
            checked.insert(name);
        )+ };
    }
    check!(
        CullFlag,
        GpsSource,
        StackRole,
        CaptureSource,
        CaptureTzSource,
        GpsDatum,
        StackType,
        AccuracyKind,
        DatumAmbiguity,
        HeightReference,
        NorthReference,
        MediaSubtype
    );
    for t in &d.types {
        let is_enum = matches!(t.shape, Shape::Enum { .. });
        assert_eq!(is_enum, checked.contains(&t.name), "{}", t.name);
    }
}

#[test]
fn planned_types_are_marked_and_live_ones_are_not() {
    let d = described();
    for name in ["EditRecipe", "LibrarySettingsV1"] {
        assert_eq!(type_doc(&d, name).status, Status::Planned, "{name}");
    }
    for name in [
        "Gps",
        "VideoInfo",
        "Lww<T>",
        "OrSet<T>",
        "Stamped<T>",
        "HybridSignature",
    ] {
        assert_eq!(type_doc(&d, name).status, Status::Live, "{name}");
    }
}

#[test]
fn a_nullable_external_value_keeps_its_option() {
    let d = described();
    let Shape::Record { fields } = &type_doc(&d, "LibrarySettingsV1").shape else {
        panic!("not a record");
    };
    let albums = fields.iter().find(|f| f.key == "smart_albums").unwrap();
    assert!(
        albums.ty.contains("Lww<Option<[SmartAlbum"),
        "{}",
        albums.ty
    );
}

#[test]
fn a_comment_is_published_up_to_its_first_blank_line() {
    let doc = " One\n two.\n\n Three.";
    assert_eq!(first_paragraph(doc, "x").unwrap(), "One two.");
    assert!(first_paragraph("\n \n", "x").is_err());
}
