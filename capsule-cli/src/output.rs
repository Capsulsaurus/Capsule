//! The one place a command prints its `--json` document.
//!
//! Every document is one JSON object on stdout whose `schema` member is [`SCHEMA`]. A consumer
//! ignores members it does not know, so adding one keeps the number. Removing or renaming a
//! member, or changing what one means, raises it for every command at once: one number is one
//! thing for a script to check.

use eyre::Result;
use serde::Serialize;
use serde_json::{Map, Value};

/// The version of every document `capsule --json` prints, the failure line included.
pub(crate) const SCHEMA: u32 = 1;

/// The member that carries [`SCHEMA`].
const SCHEMA_MEMBER: &str = "schema";

/// `value` as the object a command prints, with its `schema` member.
///
/// # Errors
///
/// When `value` does not serialize, or not to an object: an array or a bare value could never
/// gain a member later.
pub(crate) fn document(value: &impl Serialize) -> Result<Value> {
    let Value::Object(mut members) = serde_json::to_value(value)? else {
        return Err(eyre::eyre!("a --json document must be an object"));
    };
    debug_assert!(
        !members.contains_key(SCHEMA_MEMBER),
        "a report may not name a member `{SCHEMA_MEMBER}`"
    );
    members.insert(SCHEMA_MEMBER.to_owned(), Value::from(SCHEMA));
    Ok(Value::Object(members))
}

/// Print `value` as the command's one document on stdout.
///
/// # Errors
///
/// Those of [`document`], and when stdout cannot be written.
pub(crate) fn print_json(value: &impl Serialize) -> Result<()> {
    use std::io::Write as _;
    let text = serde_json::to_string_pretty(&document(value)?)?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{text}")?;
    stdout.flush()?;
    Ok(())
}

/// Print `items` as a document whose one member, `name`, holds them.
///
/// # Errors
///
/// Those of [`print_json`].
pub(crate) fn print_json_list(name: &str, items: &impl Serialize) -> Result<()> {
    let mut members = Map::new();
    members.insert(name.to_owned(), serde_json::to_value(items)?);
    print_json(&members)
}

/// Print one step of a command that talks with its caller, as one line on stdout. The caller
/// reads a line, answers on stdin when the event asks for it, and reads the next.
pub(crate) fn print_event(event: &impl Serialize) {
    use std::io::Write as _;
    let printed = document(event).and_then(|line| {
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{line}")?;
        Ok(stdout.flush()?)
    });
    if let Err(error) = printed {
        tracing::error!(%error, "an event could not be printed");
    }
}

#[cfg(test)]
mod tests;
