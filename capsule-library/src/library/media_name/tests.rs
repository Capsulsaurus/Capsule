use capsule_core::media::DerivativeTier;

use super::*;
use crate::library::paths::tmp_path;

fn id() -> Uuid {
    Uuid::from_u128(0x0190_0000_0000_7000_8000_0000_0000_0001)
}

fn kind(rest: &str) -> String {
    let name = format!("{}.{rest}", id().simple());
    let (asset_id, kind) = classify(&name).expect("it is named for an asset");
    assert_eq!(asset_id, id());
    format!("{kind:?}")
}

#[test]
fn one_dot_is_an_original_whatever_its_ending() {
    let endings = Record::ALL.map(Record::ending);
    let parts = endings.iter().flat_map(|ending| ending.split('.'));
    for ext in parts.chain([
        "jpg",
        "tmp",
        "new",
        "cbor",
        "CBOR",
        "bin",
        "thumbnail",
        "ünï",
        "",
    ]) {
        assert_eq!(kind(ext), format!("Original({ext:?})"));
    }
}

/// The rule that keeps an original from the name of a record, on a file system that ignores case
/// too.
#[test]
fn every_name_capsule_writes_has_two_dots() {
    for record in Record::ALL {
        let name = record.file_name(&id());
        assert_eq!(name.matches('.').count(), 2, "{name}");
        assert_eq!(classify(&name), Some((id(), MediaName::Record(record))));
        assert_eq!(asset_of_record(Path::new(&name), record), Some(id()));
    }
    let unfinished = tmp_path(Path::new(&original_name(&id(), "tmp")));
    assert_eq!(
        classify_path(&unfinished),
        Some((id(), MediaName::Unfinished))
    );
}

#[test]
fn an_unfinished_write_is_named_for_a_file_capsule_writes() {
    for target in [
        "jpg",
        "tmp",
        "sidecar.cbor",
        "create-metadata.bin",
        "preview.avif",
    ] {
        assert_eq!(kind(&format!("{target}.tmp")), "Unfinished", "{target}");
    }
    for other in ["jpg.xmp.tmp", "jpg.tmp.tmp", "notes.cbor.tmp"] {
        assert_eq!(kind(other), "Unknown", "{other}");
    }
}

#[test]
fn the_picture_of_every_tier_is_a_derivative() {
    for tier in [DerivativeTier::Thumbnail, DerivativeTier::Preview] {
        assert_eq!(kind(&format!("{}.jxl", tier.role_name())), "Derivative");
    }
}

#[test]
fn what_another_program_wrote_is_unknown_or_named_for_no_asset() {
    for rest in ["jpg.xmp", "SIDECAR.CBOR", "preview.a.jxl", "."] {
        assert_eq!(kind(rest), "Unknown", "{rest}");
    }
    for name in ["photo.tmp", ".DS_Store", "abc.sidecar.cbor", "abc", ""] {
        assert_eq!(classify(name), None, "{name}");
    }
    let id = Uuid::from_u128(0x0190_abcd_ef00_7000_8000_0000_0000_0001);
    let ways = [
        id.hyphenated().to_string(),
        id.simple().to_string().to_uppercase(),
        id.braced().to_string(),
        id.urn().to_string(),
    ];
    for way in ways {
        let name = format!("{way}.jpg");
        assert_eq!(classify(&name), None, "{name}");
        assert_eq!(asset_named(Path::new(&name)), None, "{name}");
    }
    let bare = id.simple().to_string();
    assert_eq!(classify(&bare), None);
}

#[test]
fn an_ending_is_kept_only_if_every_file_system_takes_it() {
    for (name, ending) in [
        ("a.JPG", "jpg"),
        ("holiday.old.jpg", "jpg"),
        ("archive.tar.gz", "gz"),
        ("a.0123456789abcdef", "0123456789abcdef"),
        ("a.0123456789abcdefg", "bin"),
        ("README", "bin"),
        (".hidden", "bin"),
        ("trailing.", "bin"),
        ("a.jpg:1 ?*", "bin"),
        ("Note 3. A long sentence", "bin"),
        ("a.jpg ", "bin"),
        ("a.j\\pg", "bin"),
        ("a.\u{212A}", "bin"),
        ("a.\u{fc}", "bin"),
    ] {
        assert_eq!(original_ending(Path::new(name)), ending, "{name:?}");
    }
}
