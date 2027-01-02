//! No client source states a protocol date (versioning doc, One source for the protocol date).
//!
//! The date a build speaks is `capsule-core`'s `PROTOCOL_VERSION`, and Swift, Kotlin and the web
//! client read it over UniFFI and wasm. A date typed in a client is right on the day it is typed
//! and wrong after the next bump, so a quoted `YYYY-MM-DD` in client source is a violation. No
//! client needs one for anything else. Tests and the mock world pin historical dates, and are not
//! read.

use std::fs;
use std::path::Path;

use eyre::{Context, Result};
use regex::Regex;

use super::walk_files;

/// The client sources: each root, and the extensions read under it.
const CLIENTS: &[(&str, &[&str])] = &[
    ("capsule-web/src", &["ts", "tsx"]),
    ("capsule-swift/App", &["swift"]),
    ("capsule-swift/Modules", &["swift"]),
    ("capsule-android/src/main", &["kt"]),
];

/// Directories that hold no client source: fixtures, tests and generated code.
const FIXTURES: &[&str] = &["CapsuleMock", "Tests", "generated"];

/// Push a violation for each quoted date in the client sources under `root`.
pub(super) fn check(root: &Path, violations: &mut Vec<String>) -> Result<()> {
    for (client, extensions) in CLIENTS {
        let mut read = 0_usize;
        walk_files(&root.join(client), &mut |path| {
            let shown = path.strip_prefix(root).unwrap_or(path);
            let fixture = shown
                .iter()
                .any(|part| FIXTURES.iter().any(|kept| part == *kept));
            let kept = path
                .extension()
                .is_some_and(|extension| extensions.iter().any(|kept| extension == *kept));
            if fixture || !kept || shown.to_string_lossy().contains(".test.") {
                return Ok(());
            }
            read += 1;
            let text =
                fs::read_to_string(path).with_context(|| format!("reading {}", shown.display()))?;
            violations.extend(dates(&text).into_iter().map(|(line, date)| {
                format!(
                    "{}:{line} states the date {date}; a client reads the protocol date from the \
                     core (`coreProtocolVersion()`, or `protocolVersion()` in the browser)",
                    shown.display()
                )
            }));
            Ok(())
        })?;
        // A moved source tree would otherwise pass as a clean one.
        if read == 0 {
            violations.push(format!("no client source was found under {client}"));
        }
    }
    Ok(())
}

/// Each quoted date in `source`, with its line. A line comment is prose.
fn dates(source: &str) -> Vec<(usize, String)> {
    let quoted = Regex::new(r#"["'`](\d{4}-\d{2}-\d{2})["'`]"#).expect("the pattern compiles");
    source
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            let line = line.trim_start();
            !line.starts_with("//") && !line.starts_with('*')
        })
        .flat_map(|(index, line)| {
            quoted
                .captures_iter(line)
                .map(move |found| (index + 1, found[1].to_owned()))
                .collect::<Vec<_>>()
        })
        .collect()
}

#[cfg(test)]
mod tests;
