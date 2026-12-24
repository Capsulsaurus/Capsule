//! Asking the user, for a command that may run with nobody there.

use std::io::{BufRead as _, IsTerminal as _};

use dialoguer::Confirm;
use eyre::Result;
use zeroize::Zeroizing;

use crate::failure::{Kind, of_kind, usage};

/// Whether there is a terminal to ask at. A prompt is drawn on stderr and read from the terminal
/// itself, so a piped stdin, which `--passphrase-stdin` has, does not stop it.
pub(crate) fn can_ask() -> bool {
    std::io::stderr().is_terminal()
}

/// Go on when `yes` was given or the user agrees to `prompt`.
///
/// # Errors
///
/// A usage failure where there is no terminal to ask at, before anything is done, and a failure
/// when the user says no: a caller that reads the exit status then knows nothing changed.
pub(crate) fn confirm(yes: bool, prompt: impl Into<String>) -> Result<()> {
    if yes {
        return Ok(());
    }
    if !can_ask() {
        return Err(usage(
            "This needs a confirmation, and there is no terminal to ask at. Give --yes to go on \
             without asking.",
        ));
    }
    if agrees(prompt)? {
        Ok(())
    } else {
        Err(of_kind(Kind::Failed, "Nothing changed."))
    }
}

/// Whether the user, who is at the terminal, says yes to `prompt`.
///
/// # Errors
///
/// A usage failure when no answer can be read, as where there is no terminal: that is not a no.
pub(crate) fn agrees(prompt: impl Into<String>) -> Result<bool> {
    let answer = Confirm::new().with_prompt(prompt).default(false).interact();
    answered(answer)
}

fn answered(answer: dialoguer::Result<bool>) -> Result<bool> {
    answer.map_err(|error| {
        usage(format!(
            "The question could not be answered ({error}). Give --yes to go on without asking."
        ))
    })
}

/// The next line of stdin, without its line ending: a caller's answer to an event line.
pub(crate) fn answer() -> std::io::Result<Zeroizing<String>> {
    let mut line = Zeroizing::new(String::new());
    std::io::stdin().lock().read_line(&mut line)?;
    let end = line.trim_end_matches(['\n', '\r']).len();
    line.truncate(end);
    Ok(line)
}

#[cfg(test)]
mod tests;
