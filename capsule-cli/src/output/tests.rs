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

/// The code that turns a value into JSON text itself: the file, the text it does it with, and what
/// for. None of it is a command's document: a new one goes through this module, which adds the
/// `schema` and decides the status. The rest of each file is held to the rule. A file kept on disk
/// is written as bytes, which is no text to print.
const WRITES_JSON: &[(&str, &str, &str)] = &[
    (
        "export.rs",
        "serde_json::to_string(event)",
        "`--progress json`, on stderr",
    ),
    (
        "stage_log.rs",
        "serde_json::to_writer(&mut *out, &event)",
        "the file `--stage-log` names",
    ),
    (
        "search.rs",
        "serde_json::to_string_pretty(&report.predicate)",
        "the predicate a person reads",
    ),
    (
        "cli/mod.rs",
        "serde_json::to_string_pretty(&command_tree())",
        "the committed command tree",
    ),
    (
        "bin/gen_tui_screens.rs",
        "serde_json::to_string(&doc)",
        "a build tool",
    ),
    (
        "alerts.rs",
        "serde_json::from_value(serde_json::Value::String(answer.state))",
        "reads a name, and prints no JSON",
    ),
];

/// The files that may do it anywhere: this module, and the failure line on stderr.
const WHOLE_FILES: &[&str] = &["output.rs", "failure.rs"];

/// Text handed to `print!` or `println!` by `text`: each call up to its last parenthesis.
fn printed(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices("print")
        .filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
        .map(|(at, _)| &text[at..])
        .filter(|rest| rest.starts_with("print!(") || rest.starts_with("println!("))
        .map(|rest| {
            let mut open = 0_usize;
            let end = rest.find(|c| {
                match c {
                    '(' => open += 1,
                    ')' => open = open.saturating_sub(1),
                    _ => {}
                }
                c == ')' && open == 0
            });
            statement(&rest[..end.unwrap_or(rest.len())])
        })
}

fn statement(text: &str) -> &str {
    text.split_once(";\n").map_or(text, |(first, _)| first)
}

/// Whether `text` has `word` with no letter, digit or `_` at either side.
fn names(text: &str, word: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .any(|found| found == word)
}

/// The variables that `text` binds to a JSON value made on the spot.
fn json_variables(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices("let ").filter_map(|(at, _)| {
        let (pattern, value) = statement(&text[at + 4..]).split_once('=')?;
        let name = pattern
            .trim_start_matches("mut ")
            .split([':', ' '])
            .next()?;
        let value = value.trim_start();
        ["serde_json::json!(", "json!(", "serde_json::to_value("]
            .iter()
            .any(|made| value.starts_with(made))
            .then_some(name)
    })
}

/// Whether `text`, a source file, prints JSON around this module. It reads names and no types, so
/// what gets past it is a value that another file made or an alias hides, in a file that has a
/// document of its own to print.
fn writes_json(text: &str) -> bool {
    let prints_a_document = text.contains("finish(") || text.contains("print_json");
    let has_a_value = text.contains("json!(") || text.contains("serde_json::Value");
    text.contains("serde_json::to_string")
        || text.contains("serde_json::to_writer")
        || text.contains("stdout()")
        || printed(text).any(|told| told.contains("json!("))
        || json_variables(text).any(|name| printed(text).any(|told| names(told, name)))
        || (!prints_a_document && has_a_value && printed(text).next().is_some())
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
    for (file, allowed, what) in WRITES_JSON {
        let (_, text) = found
            .iter_mut()
            .find(|(name, _)| name == file)
            .unwrap_or_else(|| panic!("{file} is gone, with {what}"));
        assert!(text.contains(allowed), "{file} no longer writes {what}");
        *text = text.replacen(allowed, "", 1);
    }
    let strays: Vec<_> = found
        .iter()
        // The TUI prints no document.
        .filter(|(name, _)| !name.starts_with("tui/"))
        .filter(|(name, _)| !WHOLE_FILES.contains(&name.as_str()))
        .filter(|(_, text)| writes_json(text))
        .map(|(name, _)| name)
        .collect();
    assert!(strays.is_empty(), "print through crate::output: {strays:?}");
}

#[test]
fn the_guard_knows_each_way_around_this_module() {
    for stray in [
        "println!(\"{}\", serde_json::json!({}));\n",
        "let a = serde_json::to_string(&b);\n",
        "let doc = json!({ \"a\": 1 });\nprintln!(\"{doc}\");\n",
        // Also where the file prints a document of its own as it should.
        "print_json(&a)?;\nlet mut doc = serde_json::json!({});\nprintln!(\"{}\", doc);\n",
        "fn tell(doc: &serde_json::Value) {\n    println!(\"{doc}\");\n}\n",
        "fn doc() -> Value {\n    json!({})\n}\nprintln!(\"{}\", doc());\n",
        "writeln!(std::io::stdout(), \"{a}\")?;\n",
    ] {
        assert!(writes_json(stray), "{stray}");
    }
    for fine in [
        "eprintln!(\"{}\", json!({}));\n",
        "println!(\"done\");\nprint_json(&Done(json!({})))?;\n",
        "let doc = json!({});\nprint_json(&Done(doc))?;\nprintln!(\"documented\");\n",
        "None => println!(\"none\"),\nSome(a) => {\nlet doc = json!({});\nfinish(json, &doc);\n",
    ] {
        assert!(!writes_json(fine), "{fine}");
    }
}

/// The files that print around this module still, each with how many of its calls do (issue 2115).
/// A command that is moved here lowers its count, and none may rise.
const STRAYS: &[(&str, usize)] = &[
    ("album.rs", 8),
    ("album/late.rs", 7),
    ("alerts.rs", 5),
    ("backup.rs", 11),
    ("contact.rs", 6),
    ("cull.rs", 14),
    ("device.rs", 10),
    ("diagnostics.rs", 1),
    ("doctor.rs", 1),
    ("drop_inbox.rs", 10),
    ("drop_links.rs", 8),
    ("duplicates.rs", 6),
    ("edit_folder.rs", 3),
    ("lib.rs", 133),
    ("moderation.rs", 10),
    ("peer/discover.rs", 1),
    ("recovery_kit.rs", 12),
    ("reset.rs", 1),
    ("share.rs", 8),
    ("stack.rs", 3),
    ("status.rs", 29),
    ("trash.rs", 13),
    ("two_factor.rs", 3),
];

/// How many calls in `text` print to a stream themselves.
fn prints(text: &str) -> usize {
    let macros = ["print!(", "println!(", "eprint!(", "eprintln!(", "dbg!("];
    let named = |at: usize| text[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
    macros
        .iter()
        .flat_map(|print| text.match_indices(print))
        .filter(|(at, _)| !named(*at))
        .count()
}

/// Only this module knows which stream a line belongs on, so a command prints through it.
#[test]
fn a_command_prints_through_this_module() {
    let mut found = Vec::new();
    sources(
        &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut found,
    );
    let strays: std::collections::BTreeMap<_, _> = found
        .iter()
        // The binaries: what they print is no command's.
        .filter(|(name, _)| name != "main.rs" && !name.starts_with("bin/"))
        .map(|(name, text)| (name.as_str(), prints(text)))
        .filter(|(_, count)| *count > 0)
        .collect();
    let known = STRAYS.iter().copied().collect();
    assert_eq!(
        strays, known,
        "print with say, tell or finish of crate::output, and lower the count of a file that does"
    );
}

#[test]
fn a_print_is_counted_and_a_name_that_ends_in_one_is_not() {
    assert_eq!(
        prints("println!(\"a\"); eprintln!(\"b\"); print!(\"c\");"),
        3
    );
    assert_eq!(prints("my_print!(\"a\"); say(\"b\"); // println of it"), 0);
}

#[test]
fn the_end_of_the_process_waits_for_no_thread_that_is_held_up() {
    let cleared = std::cell::Cell::new(0);
    let clear = || cleared.set(cleared.get() + 1);
    let live = Mutex::new(Some("| Checking".to_owned()));
    let held = live.lock().unwrap();
    take_away(&live, Duration::ZERO, clear);
    assert_eq!(cleared.get(), 0);
    drop(held);

    take_away(&live, Duration::ZERO, clear);
    assert_eq!((cleared.get(), &*live.lock().unwrap()), (1, &None));
    // There is none any more.
    take_away(&live, Duration::ZERO, clear);
    assert_eq!(cleared.get(), 1);
}
