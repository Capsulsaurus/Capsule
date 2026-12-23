use super::*;

#[test]
fn an_exif_string_is_cleaned_and_bounded() {
    let clean = |raw: &str| clean_exif_text(raw.as_bytes());
    assert_eq!(clean("Canon\0\0\0").as_deref(), Some("Canon"));
    assert_eq!(clean("  RF 50\tmm\u{7} \0junk").as_deref(), Some("RF 50mm"));
    assert_eq!(clean("Cafe\u{301}").as_deref(), Some("Caf\u{e9}"));
    assert_eq!(clean(" \0"), None);
    assert_eq!(clean(""), None);
    let long = clean(&"é".repeat(100)).unwrap();
    assert_eq!(long.len(), MAX_EXIF_TEXT_BYTES);
    let cut_inside = clean(&format!("a{}", "é".repeat(100))).unwrap();
    assert_eq!(cut_inside.len(), MAX_EXIF_TEXT_BYTES - 1);
}

#[test]
fn a_file_name_keeps_its_extension_and_no_separator() {
    let clean = clean_file_name;
    assert_eq!(clean("IMG_0042.JPG").as_deref(), Some("IMG_0042.JPG"));
    assert_eq!(clean("a/b\\c\n.jpg").as_deref(), Some("abc.jpg"));
    assert_eq!(clean("e\u{301}.jpg").as_deref(), Some("\u{e9}.jpg"));
    for nothing in ["", " ", ".", "..", "//", "\0"] {
        assert_eq!(clean(nothing), None, "{nothing:?}");
    }

    let long = clean(&format!("{}.heic", "é".repeat(200))).unwrap();
    assert!(long.len() <= MAX_FILE_NAME_BYTES && long.len() > MAX_FILE_NAME_BYTES - 2);
    assert!(long.ends_with("é.heic"));
    let all_extension = clean(&format!("a.{}", "b".repeat(400))).unwrap();
    assert_eq!(all_extension.len(), MAX_FILE_NAME_BYTES);
}
