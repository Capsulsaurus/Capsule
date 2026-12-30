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
    assert_eq!(taken.counter("IMG_1"), "");
    assert_eq!(taken.counter("img_1"), " (2)");
    assert_eq!(taken.counter("other/IMG_1"), "");
    assert!(taken.file("IMG_1.jpg") && !taken.file("img_1.JPG"));
    assert!(taken.stem("Caf\u{E9}") && !taken.stem("CAFE\u{301}"));
    taken.release("img_1.jpg");
    assert!(taken.file("IMG_1.jpg"));
    assert_eq!(taken.folder(&["Trip".to_owned()]), "Trip/");
    let spelled = ["TRIP".to_owned(), "Day".to_owned()];
    assert_eq!(taken.folder(&spelled), "Trip/Day/");
    // No folder where the checksums go.
    assert_eq!(taken.folder(&[SUMS.to_owned()]), "SHA256SUMS_/");
}

/// Every name a Unix filesystem has room for is kept there. Anywhere else a name is kept that every
/// system takes, and only the part that is not is changed.
#[test]
fn an_imported_name_is_kept_where_the_target_holds_it() {
    let long = format!("a.{}", "0".repeat(250));
    let cut = format!("a.{}", "0".repeat(LONGEST - 2));
    for (name, portable, unix) in [
        ("holiday.jpg", "holiday.jpg", "holiday.jpg"),
        ("UPPER.Final.PNG", "UPPER.Final.PNG", "UPPER.Final.PNG"),
        ("README", "README", "README"),
        (".hidden", ".hidden", ".hidden"),
        ("Cafe\u{301}.jpg", "Cafe\u{301}.jpg", "Cafe\u{301}.jpg"),
        ("trailing.", "trailing", "trailing."),
        ("a:b.JPG", "a_b.JPG", "a:b.JPG"),
        ("a.jpg:1 ?*", "a.jpg_1 __", "a.jpg:1 ?*"),
        ("nul.txt", "nul_.txt", "nul.txt"),
        ("../../x.jpg", "_._.._x.jpg", "_._.._x.jpg"),
        ("..\\x.jpg", "_._x.jpg", "_._x.jpg"),
        ("..", "", ""),
        ("two\nlines.jpg", "two_lines.jpg", "two_lines.jpg"),
        ("gpj.\u{202E}exe", "gpj._exe", "gpj._exe"),
        (&long, &cut, &cut),
    ] {
        for (target, expected) in [(Target::Portable, portable), (Target::Unix, unix)] {
            let kept = imported(name, target).map(|(stem, ending)| stem + &ending);
            assert_eq!(kept.unwrap_or_default(), expected, "{name:?} {target:?}");
            assert_eq!(target.holds(name), name == expected, "{name:?} {target:?}");
        }
    }
}

#[test]
fn an_archive_and_a_windows_filesystem_take_portable_names() {
    let other = |name: &str| Target::on(&Filesystem::Other(name.to_owned()));
    for name in ["exfat", "vfat", "msdos", "ntfs3", "fuseblk", "fuse.ntfs-3g"] {
        assert_eq!(other(name), Target::Portable, "{name}");
    }
    for name in ["ext4", "xfs", "btrfs", "apfs", "tmpfs", "fuse.mergerfs"] {
        assert_eq!(other(name), Target::Unix, "{name}");
    }
    let share = Filesystem::Network("cifs".to_owned());
    assert_eq!(Target::on(&share), Target::Portable);
    assert_eq!(Target::on(&Filesystem::Unidentified), Target::Unix);
    let zip = Target::of(Container::Zip, Path::new("/nowhere"));
    assert_eq!(zip, Target::Portable);
}
