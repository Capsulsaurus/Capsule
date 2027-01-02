use capsule_library::import::FoundExport;

use super::*;

/// The command is for a shell, so a name with a quote or a space stays one word of it.
#[test]
fn the_command_names_every_part_in_words_that_a_shell_takes() {
    let part = |path: &str| FoundExport {
        path: path.into(),
        records: 1,
        is_archive: false,
    };
    let found = ExportFound {
        exports: vec![part("/mnt/it's"), part("/mnt/b c")],
        loose: Vec::new(),
    };
    assert_eq!(
        command(&found, Path::new("/home/me/My photos")).as_deref(),
        Some(
            r"capsule import '/mnt/it'\''s' '/mnt/b c' --provider takeout --library '/home/me/My photos'"
        )
    );
}

#[test]
fn records_without_a_folder_of_their_own_have_no_command() {
    let found = ExportFound {
        exports: Vec::new(),
        loose: vec!["/mnt/a.jpg.json".into()],
    };
    assert_eq!(command(&found, Path::new("/library")), None);
}
