//! What a person is told while a server makes a transfer wait: which server, why, and until when.
//! Without it a transfer that waits five minutes for a full disk looks like a program that hangs.

use std::time::Duration;

use capsule_sdk::events::{TransferEvent, TransferEvents};
use jiff::ZonedDateTime;
use serde::Serialize;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::time::Instant;

use crate::i18n::error_message;
use crate::output::tell;

/// Waiting that adds up to this, and that no line has told of, is worth a line. A shorter pause
/// is over before a person has read about it.
const UNTOLD: Duration = Duration::from_secs(5);

/// How a line reaches the person who runs the command.
pub(crate) type Tell = fn(&str);

/// A [`Tell`] onto stderr, so a `--json` document on stdout stays alone.
pub(crate) fn on_stderr(line: &str) {
    tell(line);
}

/// The waits of one run that had one reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerWaits {
    /// The HTTP status of the answer; `200` when the server failed the upload after taking it.
    pub status: u16,
    /// The answer's stable `error.*` code, when it had one.
    pub code: Option<String>,
    /// How many requests waited.
    pub waits: usize,
    /// How long the run waited, in milliseconds. Time that several transfers waited together
    /// counts once.
    pub waited_ms: u64,
}

/// The waits of a run, folded into what is worth a line and what its report says. The time is the
/// caller's, on any clock that does not go back.
#[derive(Debug, Default)]
pub(crate) struct WaitLog {
    /// The end of the latest wait seen.
    covered: Duration,
    /// The time waited that no line has told of.
    untold: Duration,
    seen: Vec<ServerWaits>,
}

impl WaitLog {
    /// A wait of `wait` begins at `now`. Whether it is worth a line: time that a wait already
    /// running covers adds nothing, so eight transfers that wait together give one.
    pub(crate) fn begin(
        &mut self,
        now: Duration,
        status: u16,
        code: Option<&str>,
        wait: Duration,
    ) -> bool {
        let end = now + wait;
        let added = end.saturating_sub(self.covered.max(now));
        self.covered = self.covered.max(end);
        self.untold += added;
        let added = u64::try_from(added.as_millis()).unwrap_or(u64::MAX);
        match self
            .seen
            .iter_mut()
            .find(|seen| seen.status == status && seen.code.as_deref() == code)
        {
            Some(seen) => {
                seen.waits += 1;
                seen.waited_ms = seen.waited_ms.saturating_add(added);
            }
            None => self.seen.push(ServerWaits {
                status,
                code: code.map(str::to_owned),
                waits: 1,
                waited_ms: added,
            }),
        }
        let worth = self.untold >= UNTOLD;
        if worth {
            self.untold = Duration::ZERO;
        }
        worth
    }
}

/// The waits of a run as they happen, against the real clocks.
pub(crate) struct Watcher {
    server: String,
    origin: Instant,
    log: WaitLog,
}

impl Watcher {
    /// Watch for waits for `server`.
    pub(crate) fn new(server: &str) -> Self {
        Self {
            server: server.to_owned(),
            origin: Instant::now(),
            log: WaitLog::default(),
        }
    }

    /// The line `event` is worth and the wait it tells of, if it is one.
    pub(crate) fn line_for(&mut self, event: &TransferEvent) -> Option<(String, Duration)> {
        let TransferEvent::ServerWaiting {
            status,
            code,
            wait_ms,
            ..
        } = event
        else {
            return None;
        };
        let wait = Duration::from_millis(*wait_ms);
        self.log
            .begin(self.origin.elapsed(), *status, code.as_deref(), wait)
            .then(|| {
                let reason = reason(*status, code.as_deref());
                (
                    line(&self.server, &reason, &ZonedDateTime::now(), wait),
                    wait,
                )
            })
    }
}

/// Run `work`, whose waits for `server` are published on `events`, and give each wait worth a line
/// to `tell`. What `work` returned, and every wait it took.
pub(crate) async fn watch<T>(
    server: &str,
    events: &TransferEvents,
    tell: Option<Tell>,
    work: impl Future<Output = T>,
) -> (T, Vec<ServerWaits>) {
    let mut watcher = Watcher::new(server);
    let mut told = |event: &TransferEvent| {
        if let (Some((line, _)), Some(tell)) = (watcher.line_for(event), tell) {
            tell(&line);
        }
    };
    let Some(mut receiver) = events.subscribe() else {
        return (work.await, Vec::new());
    };
    let mut work = std::pin::pin!(work);
    let done = loop {
        tokio::select! {
            biased;
            done = &mut work => break done,
            event = receiver.recv() => match event {
                Ok(event) => told(&event),
                Err(RecvError::Lagged(missed)) => {
                    tracing::debug!(missed, "server wait: fell behind the transfer events");
                }
                // `events` holds the channel open, so this is never reached.
                Err(RecvError::Closed) => break work.await,
            },
        }
    };
    loop {
        match receiver.try_recv() {
            Ok(event) => told(&event),
            Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
    (done, watcher.log.seen)
}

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
