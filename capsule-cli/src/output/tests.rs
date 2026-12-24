use serde_json::json;

use super::*;

#[test]
fn every_document_carries_the_schema() {
    let printed = document(&json!({ "a": 1 })).unwrap();
    assert_eq!(printed, json!({ "a": 1, "schema": SCHEMA }));
}

#[test]
fn a_document_that_is_not_an_object_is_refused() {
    assert!(document(&json!([1, 2])).is_err());
    assert!(document(&json!("text")).is_err());
}

/// Prints as one part of two that failed.
#[derive(Serialize)]
struct Halved {
    failed: usize,
}

impl Report for Halved {
    fn shortfall(&self) -> Option<Failure> {
        (self.failed > 0).then(|| Failure::partial("half of it failed"))
    }
}

/// The same report ends the same way as a document and as sentences.
#[test]
fn a_report_that_falls_short_is_a_failure_in_both_forms() {
    for json in [true, false] {
        let error = finish(json, &Halved { failed: 1 }, |_| ()).unwrap_err();
        assert_eq!(Failure::of(&error).kind.exit_status(), 8);
        finish(json, &Halved { failed: 0 }, |_| ()).unwrap();
    }
}

/// Every source file of the program, tests left out, with its text.
fn sources(folder: &std::path::Path, found: &mut Vec<(String, String)>) {
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "rs") && !name.ends_with("tests.rs") {
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            found.push((
                name.replace('\\', "/"),
                std::fs::read_to_string(&path).unwrap(),
            ));
        }
    }
}

/// The files that turn a value into JSON text themselves, and what for. None of it is a command's
/// document: a new one goes through this module, which adds the `schema` and decides the status.
/// A file kept on disk is written as bytes, which is no text to print.
const WRITES_JSON: &[(&str, &str)] = &[
    ("output.rs", "the documents"),
    ("failure.rs", "the failure line, on stderr"),
    ("export.rs", "`--progress json`, on stderr"),
    ("stage_log.rs", "the file `--stage-log` names"),
    ("search.rs", "the predicate a person reads"),
    ("cli/mod.rs", "the committed command tree"),
    ("bin/gen_tui_screens.rs", "a build tool"),
];

/// Text handed to `print!` or `println!` by `text`, up to the end of each statement.
fn printed(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices("print")
        .filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
        .map(|(at, _)| &text[at..])
        .filter(|rest| rest.starts_with("print!(") || rest.starts_with("println!("))
        .map(|rest| {
            rest.split_once(";\n")
                .map_or(rest, |(statement, _)| statement)
        })
}

fn writes_json(text: &str) -> bool {
    text.contains("serde_json::to_string")
        || text.contains("serde_json::to_writer")
        || printed(text).any(|told| told.contains("json!("))
}

/// Text printed around this module has no `schema`, and its report decides no exit status.
#[test]
fn only_this_module_prints_a_document() {
    let mut found = Vec::new();
    sources(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    assert!(found.len() > 50, "the sources are read");
    let strays: Vec<_> = found
        .iter()
        // The TUI prints no document.
        .filter(|(name, _)| !name.starts_with("tui/"))
        .filter(|(name, _)| !WRITES_JSON.iter().any(|(allowed, _)| allowed == name))
        .filter(|(_, text)| writes_json(text) || text.contains("stdout()"))
        .map(|(name, _)| name)
        .collect();
    assert!(strays.is_empty(), "print through crate::output: {strays:?}");

    assert!(writes_json("println!(\"{}\", serde_json::json!({}));\n"));
    assert!(writes_json("let a = serde_json::to_string(&b);\n"));
    assert!(!writes_json("eprintln!(\"{}\", json!({}));\n"));
}
