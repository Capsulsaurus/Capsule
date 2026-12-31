//! Asking the user, for a command that may run with nobody there.

use std::io::{BufRead as _, IsTerminal as _};
use std::path::Path;

use capsule_library::lifecycle::Workspace;
use dialoguer::console::Term;
use dialoguer::{Confirm, Password};
use eyre::{Result, eyre};
use zeroize::Zeroizing;

use crate::failure::{Kind, of_kind, usage};
use crate::output::tell;
use crate::read_password;

/// What is said before a library's passphrase is chosen.
const PASSPHRASE_COST: &str = "Choose a passphrase for this library, and keep it somewhere safe. \
     Nobody can reset or change it. Without it, Capsule can't open this library or its keys, and only \
     the photo files themselves are left.";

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

/// The passphrase that opens the library at `library`: one line of stdin with `stdin`, else one
/// prompt, or two where the library has none yet and the answer becomes it.
///
/// # Errors
///
/// No passphrase could be read.
pub(crate) fn library_passphrase(library: &Path, stdin: bool) -> Result<Zeroizing<String>> {
    if !stdin && sets_the_passphrase(library) {
        return new_library_passphrase(false);
    }
    let flag = stdin.then_some("--passphrase-stdin");
    read_password(flag, "Library passphrase".to_owned()).map(Zeroizing::new)
}

/// The passphrase of a library that is to be made: one line of stdin with `stdin`, else asked for
/// twice, after what losing it costs.
///
/// # Errors
///
/// No passphrase could be read.
pub(crate) fn new_library_passphrase(stdin: bool) -> Result<Zeroizing<String>> {
    if stdin {
        return read_password(Some("--passphrase-stdin"), String::new()).map(Zeroizing::new);
    }
    tell(PASSPHRASE_COST);
    new_secret(
        "New library passphrase",
        "Repeat the library passphrase",
        "The passphrases do not match.",
    )
}

/// A secret that is chosen now, typed twice alike.
///
/// # Errors
///
/// No secret could be read.
pub(crate) fn new_secret(prompt: &str, repeat: &str, mismatch: &str) -> Result<Zeroizing<String>> {
    Password::new()
        .with_prompt(prompt)
        .with_confirmation(repeat, mismatch)
        .interact_on(&terminal())
        .map(Zeroizing::new)
        .map_err(|error| not_read(&error))
}

/// Where a secret is asked for: stderr, or the terminal itself where stderr is piped away and somebody
/// still types there, as with `2>&1 | tee`.
pub(crate) fn terminal() -> Term {
    if !std::io::stderr().is_terminal()
        && std::io::stdin().is_terminal()
        && let Some(term) = own_terminal()
    {
        return term;
    }
    Term::stderr()
}

#[cfg(unix)]
fn own_terminal() -> Option<Term> {
    let tty = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/tty");
    let tty = tty.inspect_err(|error| tracing::debug!(%error, "there is no terminal to ask at"));
    let tty = tty.ok()?;
    Some(Term::read_write_pair(tty.try_clone().ok()?, tty))
}

#[cfg(not(unix))]
fn own_terminal() -> Option<Term> {
    None
}

/// Why no secret was read, with what to do without a terminal.
pub(crate) fn not_read(error: &dialoguer::Error) -> eyre::Report {
    let dialoguer::Error::IO(cause) = error;
    if cause.kind() == std::io::ErrorKind::NotConnected {
        return eyre!(
            "Failed to read password: there is no terminal to ask at. Pipe it in and add the option \
             for that, --passphrase-stdin for the passphrase of a library."
        );
    }
    eyre!("Failed to read password: {error}")
}

/// Whether the first passphrase given to the library at `library` becomes its own. Not where there
/// is no library, or one that will not open: opening says so.
pub(crate) fn sets_the_passphrase(library: &Path) -> bool {
    library.join(".library").join("version.cbor").is_file()
        && matches!(Workspace::has_account(library), Ok(false))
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
