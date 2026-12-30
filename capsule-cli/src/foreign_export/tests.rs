use capsule_library::import::FoundExport;

use super::*;

fn found(folders: &[&str]) -> ExportFound {
    let exports = folders.iter().map(|folder| FoundExport {
        folder: PathBuf::from(folder),
        records: 2,
        archives: 0,
    });
    ExportFound {
        exports: exports.collect(),
    }
}

#[test]
fn an_export_among_other_files_is_imported_first_and_then_left_out() {
    let said = ways_on(&found(&["/mnt/it's/Takeout [old]"]), &["/mnt".into()]);
    let first =
        r"capsule import '/mnt/it'\''s/Takeout [old]' --provider takeout --library <LIBRARY>";
    let then = r"--exclude '/mnt/it'\''s/Takeout [[]old[]]/'";
    let (first, then) = (said.find(first).unwrap(), said.find(then).unwrap());
    assert!(first < then, "{said}");
    assert!(said.starts_with("The source holds"), "{said}");
    assert!(said.contains("--as-files"), "{said}");
}

#[test]
fn an_export_that_is_the_whole_source_leaves_nothing_to_import_after_it() {
    let folders = ["/mnt/a/Takeout", "/mnt/b/Takeout"];
    let said = ways_on(&found(&folders), &folders.map(PathBuf::from));
    assert!(
        said.contains("'/mnt/a/Takeout' '/mnt/b/Takeout' --provider"),
        "{said}"
    );
    assert!(said.contains("in one command"), "{said}");
    assert!(!said.contains("--exclude"), "{said}");
}

#[test]
fn folders_that_are_not_named_have_a_placeholder_in_both_commands() {
    let folders: Vec<String> = (10..25).map(|n| format!("/mnt/{n}")).collect();
    let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
    let said = ways_on(&found(&folders), &["/mnt".into()]);
    assert!(
        said.contains("'/mnt/19' <EACH OTHER FOLDER> --provider"),
        "{said}"
    );
    assert!(
        said.contains("'/mnt/19/' --exclude <EACH OTHER FOLDER>"),
        "{said}"
    );
    assert!(!said.contains("/mnt/20"), "{said}");
}

#[test]
fn an_export_beside_a_source_of_other_files_is_left_out_of_the_second_run() {
    let sources = ["/mnt/Takeout", "/mnt/photos"].map(PathBuf::from);
    let said = ways_on(&found(&["/mnt/Takeout"]), &sources);
    assert!(said.contains("--exclude '/mnt/Takeout/'"), "{said}");
}
