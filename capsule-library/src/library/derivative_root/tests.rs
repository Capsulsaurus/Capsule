use super::*;
use crate::library::paths::tmp_path;

const ID: &str = "01900000000070008000000000000001";

#[test]
fn the_tree_is_beside_media_and_has_its_months() {
    let library = Path::new("/photos");
    let root = DerivativeRoot::of_library(library);
    assert_eq!(root.path(), Path::new("/photos/derivatives"));
    // 2024-07-15T00:00:00Z.
    let month = root.month(1_721_001_600);
    assert_eq!(month, Path::new("/photos/derivatives/2024/2024-07"));
    assert!(!month.starts_with(library.join("media")));
}

/// A tier, a format and a size that a later version adds are known for derivatives by this one.
#[test]
fn a_derivative_of_any_tier_and_format_is_told_by_its_name() {
    let id = Uuid::parse_str(ID).unwrap();
    let later = [
        "thumbnail.jxl",
        "preview.avif",
        "preview-4k.heif",
        "poster.webm",
    ];
    for name in later.map(|rest| format!("{ID}.{rest}")) {
        assert_eq!(
            classify_derivative(&name),
            Some((id, DerivativeName::Whole)),
            "{name}"
        );
        let unfinished = tmp_path(Path::new(&name));
        assert_eq!(
            classify_derivative(unfinished.to_str().unwrap()),
            Some((id, DerivativeName::Unfinished)),
            "{name}"
        );
    }
}

#[test]
fn a_file_of_the_user_is_no_derivative() {
    for name in [
        format!("{ID}.jpg"),
        format!("{ID}.jpg.tmp"),
        format!("{ID}.thumbnail.old.jxl"),
        format!("{ID}.Thumbnail.JXL"),
        format!("{ID}..jxl"),
        format!("{ID}.thumbnail.jxl.tmp.tmp"),
        "holiday.thumbnail.jxl".to_owned(),
        ".DS_Store".to_owned(),
    ] {
        assert_eq!(classify_derivative(&name), None, "{name}");
    }
}
