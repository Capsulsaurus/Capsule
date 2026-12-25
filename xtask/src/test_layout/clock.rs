//! Keeps unit tests off the clock: testing's rule T2.
//!
//! A unit test takes its time from a constant or an injected clock. The uses that remain are
//! listed in `xtask/test-clock-allowlist.tsv`, each file with its count and its reason. A count
//! must be exact: one use more is a new dependency on the clock, and one use fewer leaves room for
//! the next one, so the list only shrinks.
//!
//! What is counted is what a test file itself writes: `now` on a clock type, and a call or an
//! import of `sleep`. A clock that product code reads for the test is not seen, nor is
//! `<crate>/tests/`, whose tests run real processes.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use eyre::{Result, WrapErr};

use super::{Spanned, Token, line_of, tokenize, walk_source_files};

/// Where the remaining uses are listed, from the repository's root.
const ALLOWLIST: &str = "xtask/test-clock-allowlist.tsv";

/// The types whose `now` reads a clock.
const CLOCK_TYPES: &[&str] = &["Instant", "SystemTime", "Timestamp", "Utc", "Zoned"];

/// Every way the unit tests under `source_dirs` and the allowlist disagree.
pub(super) fn check(root: &Path, source_dirs: &[PathBuf]) -> Result<Vec<String>> {
    let list =
        fs::read_to_string(root.join(ALLOWLIST)).with_context(|| format!("reading {ALLOWLIST}"))?;
    let mut used = BTreeMap::new();
    let mut violations = Vec::new();
    for dir in source_dirs.iter().filter(|dir| dir.is_dir()) {
        walk_source_files(dir, &mut |path| {
            let relative = path.strip_prefix(root).unwrap_or(path);
            if !is_unit_test_file(relative) {
                return Ok(());
            }
            let name = relative.display().to_string();
            let source = fs::read_to_string(path).with_context(|| format!("reading {name}"))?;
            match clock_uses(&source) {
                Ok(lines) if lines.is_empty() => {}
                Ok(lines) => {
                    used.insert(name, lines);
                }
                Err(error) => violations.push(format!("{name}: could not be scanned: {error}")),
            }
            Ok(())
        })?;
    }
    violations.extend(disagreements(&used, &list));
    Ok(violations)
}

/// Whether `path` holds unit tests, or a suite that unit tests share: `tests.rs`,
/// `conformance.rs`, and everything in a directory of either name.
fn is_unit_test_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension == "rs")
        && path
            .with_extension("")
            .components()
            .any(|part| matches!(part, Component::Normal(name) if name == "tests" || name == "conformance"))
}

/// The line of every clock read and every sleep in `source`. Comments and literals are not code.
fn clock_uses(source: &str) -> Result<Vec<usize>, String> {
    let tokens = tokenize(source)?;
    Ok((0..tokens.len())
        .filter(|&index| reads_clock(&tokens, index) || sleeps(&tokens, index))
        .map(|index| line_of(source, tokens[index].offset))
        .collect())
}

/// The name before `::` when the token at `index` is written `name::token`.
fn qualifier<'a>(tokens: &[Spanned<'a>], index: usize) -> Option<&'a str> {
    let before = &tokens[index.checked_sub(3)?..index];
    match (before[0].token, before[1].token, before[2].token) {
        (Token::Ident(name), Token::Punct(':'), Token::Punct(':')) => Some(name),
        _ => None,
    }
}

/// `Timestamp::now`, `Instant::now` and their like, called or named.
fn reads_clock(tokens: &[Spanned<'_>], index: usize) -> bool {
    tokens[index].token == Token::Ident("now")
        && qualifier(tokens, index).is_some_and(|name| CLOCK_TYPES.contains(&name))
}

/// `thread::sleep`, `time::sleep`, `time::sleep_until`, or a bare `sleep` that is imported or
/// called. A method of that name, declared or called, is some port's own.
fn sleeps(tokens: &[Spanned<'_>], index: usize) -> bool {
    if !matches!(tokens[index].token, Token::Ident("sleep" | "sleep_until")) {
        return false;
    }
    if let Some(name) = qualifier(tokens, index) {
        return matches!(name, "thread" | "time");
    }
    let previous = index.checked_sub(1).map(|at| tokens[at].token);
    !matches!(previous, Some(Token::Punct('.') | Token::Ident("fn")))
        && matches!(
            tokens.get(index + 1).map(|next| next.token),
            Some(Token::Punct('(' | ',' | '}'))
        )
}

/// One line for every file whose uses in `used` are not the count `list` gives it, and for every
/// entry of `list` that is malformed.
fn disagreements(used: &BTreeMap<String, Vec<usize>>, list: &str) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut listed: BTreeMap<&str, usize> = BTreeMap::new();
    for (index, line) in list.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let at = index + 1;
        let mut fields = line.splitn(3, '\t');
        let (Some(file), Some(Ok(count)), Some(reason)) = (
            fields.next(),
            fields.next().map(str::parse::<usize>),
            fields.next(),
        ) else {
            wrong.push(format!(
                "{ALLOWLIST}:{at}: not `file<TAB>count<TAB>reason`: {line}"
            ));
            continue;
        };
        if reason.trim().is_empty() {
            wrong.push(format!("{ALLOWLIST}:{at}: {file} has no reason"));
        }
        if listed.insert(file, count).is_some() {
            wrong.push(format!("{ALLOWLIST}:{at}: {file} is listed twice"));
        }
    }
    for (file, lines) in used {
        let allowed = listed.remove(file.as_str()).unwrap_or(0);
        let found = lines.len();
        if found > allowed {
            wrong.push(format!(
                "{file}: {found} uses of the clock, {allowed} listed (lines {lines:?}): take the \
                 time from a constant or an injected clock, or give the reason in {ALLOWLIST}"
            ));
        } else if found < allowed {
            wrong.push(format!(
                "{file}: {found} uses of the clock, {allowed} listed: lower the count in \
                 {ALLOWLIST}"
            ));
        }
    }
    for (file, allowed) in listed {
        wrong.push(format!(
            "{file}: no use of the clock, {allowed} listed: remove it from {ALLOWLIST}"
        ));
    }
    wrong
}

#[cfg(test)]
mod tests;
