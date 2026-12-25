//! The case index in the crate's docs against the files in `tests/`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// The "E2E Test Surface" section of the crate's docs, without its comment marks.
fn surface(source: &str) -> String {
    source
        .lines()
        .map_while(|line| line.strip_prefix("//!"))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .skip_while(|line| *line != "# E2E Test Surface")
        .collect::<Vec<_>>()
        .join("\n")
}

/// Each numbered entry's text, in order, and what stands outside the list.
fn entries(surface: &str) -> (Vec<(u32, String)>, String) {
    let mut entries: Vec<(u32, String)> = Vec::new();
    let mut outside = String::new();
    let mut inside = false;
    for line in surface.lines() {
        let number = line
            .split_once(". **")
            .and_then(|(number, _)| number.parse().ok());
        if let Some(number) = number {
            entries.push((number, String::new()));
            inside = true;
        } else if !line.starts_with(' ') {
            inside = false;
        }
        let text = match entries.last_mut() {
            Some((_, text)) if inside => text,
            _ => &mut outside,
        };
        text.push_str(line.trim_start());
        text.push('\n');
    }
    (entries, outside)
}

/// The files of this crate's `tests/` that `text` names, as `` `tests/name.rs` ``.
fn named(text: &str) -> BTreeSet<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .filter_map(|code| code.strip_prefix("tests/"))
        .filter(|name| Path::new(name).extension().is_some_and(|e| e == "rs"))
        .map(str::to_owned)
        .collect()
}

/// The number in `case_NN_title.rs`.
fn case_number(file: &str) -> Option<u32> {
    file.strip_prefix("case_")?.split_once('_')?.0.parse().ok()
}

/// Everything that keeps the index in `source` from describing exactly `files`.
fn disagreements(source: &str, files: &BTreeSet<String>) -> Vec<String> {
    let (entries, outside) = entries(&surface(source));
    let mut wrong = Vec::new();
    if entries.is_empty() {
        wrong.push("the index has no entry".to_owned());
    }
    let mut listed = named(&outside);
    let mut own: BTreeMap<u32, BTreeSet<&String>> = BTreeMap::new();
    for file in files {
        if let Some(number) = case_number(file) {
            own.entry(number).or_default().insert(file);
        } else if file.starts_with("case_") {
            wrong.push(format!("{file} has no case number"));
        }
    }
    for (expected, (number, text)) in (1..).zip(&entries) {
        if *number != expected {
            wrong.push(format!("entry {number} stands where {expected} belongs"));
        }
        let names = named(text);
        let of_number = own.remove(number).unwrap_or_default();
        if of_number.len() > 1 {
            wrong.push(format!("case {number} has several files: {of_number:?}"));
        }
        for file in of_number {
            if !names.contains(file) {
                wrong.push(format!("entry {number} does not name {file}"));
            }
        }
        for file in &names {
            if case_number(file).is_some_and(|other| other != *number) {
                wrong.push(format!("entry {number} names another case's {file}"));
            }
        }
        let has_own = names.iter().any(|file| case_number(file).is_some());
        if !has_own && !text.contains("No file") {
            wrong.push(format!(
                "entry {number} names no file of its own and does not say so (\"No file …\")"
            ));
        }
        listed.extend(names);
    }
    for (number, files) in own {
        wrong.push(format!("case {number} has no entry: {files:?}"));
    }
    for file in files.difference(&listed) {
        if case_number(file).is_none() {
            wrong.push(format!("{file} is named nowhere in the index"));
        }
    }
    for file in listed.difference(files) {
        wrong.push(format!(
            "the index names tests/{file}, which does not exist"
        ));
    }
    wrong
}

#[test]
fn the_case_index_and_the_test_files_agree() {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let files: BTreeSet<String> = std::fs::read_dir(tests)
        .expect("this crate has a tests directory")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "rs"))
        .filter_map(|path| Some(path.file_name()?.to_str()?.to_owned()))
        .collect();
    let wrong = disagreements(include_str!("lib.rs"), &files);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const INDEX: &str = "//! # E2E Test Surface
//!
//! 1. **One.** A first case.
//!    `tests/case_01_one.rs`.
//! 2. **Two.** No file here: `other/tests/two.rs`.
//!
//! A drill: `tests/drill.rs`.
";

fn files(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[test]
fn an_index_that_names_every_file_agrees() {
    let wrong = disagreements(INDEX, &files(&["case_01_one.rs", "drill.rs"]));
    assert!(wrong.is_empty(), "{wrong:?}");
}

#[test]
fn a_file_or_an_entry_without_the_other_is_reported() {
    let held = ["case_01_one.rs", "drill.rs"];
    for (index, files, expected) in [
        (
            INDEX.to_owned(),
            files(&["case_01_one.rs", "case_03_three.rs", "drill.rs"]),
            "case 3 has no entry",
        ),
        (
            INDEX.to_owned(),
            files(&["case_01_one.rs", "case_01_uno.rs", "drill.rs"]),
            "case 1 has several files",
        ),
        (
            INDEX.to_owned(),
            files(&["case_01_one.rs", "case_02_two.rs", "drill.rs"]),
            "entry 2 does not name case_02_two.rs",
        ),
        (
            INDEX.to_owned(),
            files(&["case_01_one.rs", "drill.rs", "stray.rs"]),
            "stray.rs is named nowhere",
        ),
        (
            INDEX.to_owned(),
            files(&["drill.rs"]),
            "the index names tests/case_01_one.rs, which does not exist",
        ),
        (
            INDEX.replace("No file here: ", ""),
            files(&held),
            "entry 2 names no file of its own",
        ),
        (
            INDEX.replace("//! 2.", "//! 3."),
            files(&held),
            "entry 3 stands where 2 belongs",
        ),
        (String::new(), files(&[]), "the index has no entry"),
    ] {
        let wrong = disagreements(&index, &files);
        assert!(
            wrong.iter().any(|line| line.contains(expected)),
            "{expected}: {wrong:?}"
        );
    }
}
