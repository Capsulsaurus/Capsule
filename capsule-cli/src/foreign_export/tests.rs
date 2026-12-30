use super::*;

fn found(paths: &[&str], loose: &[&str]) -> ExportFound {
    let exports = paths.iter().map(|path| FoundExport {
        path: PathBuf::from(path),
        records: 2,
        is_archive: Path::new(path).extension().is_some(),
    });
    ExportFound {
        exports: exports.collect(),
        loose: loose.iter().map(PathBuf::from).collect(),
    }
}

fn said(found: &ExportFound, sources: &[&str]) -> String {
    let sources: Vec<PathBuf> = sources.iter().map(PathBuf::from).collect();
    let said = ways_on(found, &sources, Path::new("/home/me/My photos"));
    // A shell would take a placeholder for a redirection.
    assert!(!said.contains('<'), "{said}");
    said
}

#[test]
fn an_export_among_other_files_is_imported_first_and_then_left_out() {
    let said = said(&found(&["/mnt/it's/Takeout [old]"], &[]), &["/mnt"]);
    let first = r"  capsule import '/mnt/it'\''s/Takeout [old]' --provider takeout --library '/home/me/My photos'";
    let then = r"--exclude '/mnt/it'\''s/Takeout [[]old[]]/'";
    let (first, then) = (said.find(first).unwrap(), said.find(then).unwrap());
    assert!(first < then, "{said}");
    assert!(said.starts_with("The source holds"), "{said}");
    assert!(
        said.contains("needs room") && said.contains("--as-files"),
        "{said}"
    );
}

#[test]
fn an_export_that_is_the_whole_source_leaves_nothing_to_import_after_it() {
    let folders = ["/mnt/a/Takeout", "/mnt/b/Takeout"];
    let said = said(&found(&folders, &[]), &folders);
    assert!(
        said.contains("'/mnt/a/Takeout' '/mnt/b/Takeout' --provider"),
        "{said}"
    );
    assert!(
        said.contains("in one command") && !said.contains("--exclude"),
        "{said}"
    );
}

#[test]
fn every_folder_is_in_both_commands_however_many_there_are() {
    let folders: Vec<String> = (10..25).map(|n| format!("/mnt/{n}")).collect();
    let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
    let said = said(&found(&folders, &[]), &["/mnt"]);
    assert!(said.contains("and 5 more"), "{said}");
    assert!(said.contains(" '/mnt/24' --provider"), "{said}");
    assert!(said.contains("--exclude '/mnt/24/'"), "{said}");
}

#[test]
fn an_export_beside_a_source_of_other_files_is_left_out_of_the_second_run() {
    let archive = "/mnt/takeout-20260101T000000Z-001.zip";
    let said = said(
        &found(&["/mnt/Takeout", archive], &[]),
        &["/mnt/Takeout", "/mnt/photos"],
    );
    let left_out = format!("--exclude '/mnt/Takeout/' --exclude '{archive}'");
    assert!(said.contains(&left_out), "{said}");
}

/// No command is given for them, because it would take the ordinary files for the export's.
#[test]
fn records_among_ordinary_files_are_named_and_to_be_moved() {
    let said = said(&found(&[], &["/mnt/a.jpg.json"]), &["/mnt"]);
    assert!(said.contains("\n  /mnt/a.jpg.json\nMove each"), "{said}");
    assert!(
        !said.contains("--provider") && !said.contains("--exclude"),
        "{said}"
    );
}
