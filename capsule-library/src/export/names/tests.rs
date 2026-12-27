use proptest::prelude::*;

use super::*;

#[test]
fn a_component_is_a_name_every_file_system_takes() {
    for (text, name) in [
        ("Trip to Kyoto", "Trip to Kyoto"),
        ("a/b\\c:d*e?f\"g<h>i|j", "a_b_c_d_e_f_g_h_i_j"),
        ("../../etc/passwd", "_._.._etc_passwd"),
        ("line\nbreak\u{7}", "line_break_"),
        ("  spaced. . ", "spaced"),
        ("!\u{2000}.", "!"),
        (".hidden", "_hidden"),
        ("CON", "CON_"),
        ("nul.2024", "nul_.2024"),
        ("com1", "com1_"),
        ("LPT\u{B2}", "LPT\u{B2}_"),
        ("COM10", "COM10"),
        ("Cafe\u{301}", "Caf\u{E9}"),
        ("gpj.\u{202E}exe", "gpj._exe"),
    ] {
        assert_eq!(component(text).as_deref(), Some(name), "{text:?}");
    }
    for nothing in ["", "...", " . "] {
        assert_eq!(component(nothing), None, "{nothing:?}");
    }
    let long = component(&"\u{65E5}".repeat(300)).unwrap();
    assert_eq!(long.len(), LONGEST - LONGEST % 3);
}

#[test]
fn a_long_device_name_is_within_the_limit_and_a_name_already() {
    let name = component(&format!("nul.{}", "a".repeat(300))).unwrap();
    assert_eq!(name, format!("nul_.{}", "a".repeat(LONGEST - 5)));
    assert_eq!(component(&name), Some(name));
}

proptest! {
    #[test]
    fn no_text_leaves_its_folder(text in "\\PC{0,40}|[./\\\\: a]{0,12}|(nul|COM1|aux) ?[.a]{0,3}|[. \u{2000}\u{3000}a]{0,6}|(nul|COM1|aux) {0,2}[.][. a\u{E9}]{200,230}|nul {210,220}[.a]{1,4}") {
        if let Some(name) = component(&text) {
            prop_assert!(!name.contains(['/', '\\', ':']));
            prop_assert!(!name.starts_with('.') && !name.ends_with(|c: char| c == '.' || c.is_whitespace()));
            prop_assert!(!is_device(&name));
            prop_assert!(name.len() <= LONGEST);
            // It is a name already.
            prop_assert_eq!(component(&name), Some(name));
        }
    }
}

#[test]
fn names_that_differ_in_case_alone_are_the_same_name() {
    let mut taken = Taken::default();
    assert_eq!(taken.stem("", "IMG_1"), "IMG_1");
    assert_eq!(taken.stem("", "img_1"), "img_1 (2)");
    assert_eq!(taken.stem("", "IMG_1 (3)"), "IMG_1 (3)");
    assert_eq!(taken.stem("", "IMG_1"), "IMG_1 (4)");
    assert_eq!(taken.stem("other/", "IMG_1"), "IMG_1");
    assert_eq!(taken.folder(&["Trip".to_owned()]), "Trip/");
    let spelled = ["TRIP".to_owned(), "Day".to_owned()];
    assert_eq!(taken.folder(&spelled), "Trip/Day/");
    // No folder where the checksums go.
    assert_eq!(taken.folder(&[SUMS.to_owned()]), "SHA256SUMS_/");
}
