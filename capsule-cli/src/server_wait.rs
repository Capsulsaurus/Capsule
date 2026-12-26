//! What a person is told while a server makes a transfer wait: which server, why, and until when.
//! Without it a transfer that waits five minutes for a full disk looks like a program that hangs.

use std::time::Duration;

use jiff::ZonedDateTime;

use crate::i18n::error_message;

/// The line for a wait of `wait` that began at `now`.
pub(crate) fn line(server: &str, reason: &str, now: &ZonedDateTime, wait: Duration) -> String {
    let until = now.saturating_add(jiff::SignedDuration::try_from(wait).unwrap_or_default());
    format!(
        "Waiting for {server} until {}. {reason}",
        until.strftime("%H:%M:%S")
    )
}

/// Why the server is waited for: the words of its stable code, or what is known without one. A
/// `status` of 0 is no answer at all.
pub(crate) fn reason(status: u16, code: Option<&str>) -> String {
    match (code, status) {
        (Some(code), _) => error_message(code),
        (None, 0) => "It did not answer.".to_owned(),
        (None, status) => format!("It answered HTTP {status}."),
    }
}

#[cfg(test)]
mod tests;
