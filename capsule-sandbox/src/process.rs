//! Running a program with a deadline and bounded output.

use std::io::{Read, Write as _};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{Context as _, Failure, Reason, Result};

/// The most of one stream that is kept. The rest is read and dropped, so the program never blocks.
pub const STREAM_CAP: usize = 64 << 20;

/// What a finished program left.
#[derive(Debug, Clone)]
pub struct Output {
    /// Its exit code, or `None` when a signal ended it.
    pub code: Option<i32>,
    /// What it wrote.
    pub stdout: Vec<u8>,
    /// What it wrote.
    pub stderr: Vec<u8>,
    /// How long it ran.
    pub took: Duration,
}

impl Output {
    /// Standard output as text, with its last line break gone.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim_end().to_owned()
    }

    /// Itself when the exit code is zero, else a failure that names `what`.
    pub fn success(self, reason: Reason, what: &str) -> Result<Self> {
        if self.code == Some(0) {
            return Ok(self);
        }
        let said = String::from_utf8_lossy(&self.stderr);
        let tail: Vec<&str> = said.lines().rev().take(4).collect();
        Err(Failure::new(
            reason,
            format!("{what} failed with exit code {:?}", self.code),
        )
        .with(serde_json::json!({
            "stderr_tail": tail.into_iter().rev().collect::<Vec<_>>().join("\n"),
        })))
    }
}

fn collect(mut from: impl Read + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut part = vec![0; 65536];
        while let Ok(read) = from.read(&mut part) {
            if read == 0 {
                break;
            }
            let room = STREAM_CAP.saturating_sub(kept.len()).min(read);
            kept.extend_from_slice(&part[..room]);
        }
        kept
    })
}

/// Runs `command` with `stdin`, and kills it when `deadline` has passed.
pub fn run(mut command: Command, stdin: &[u8], deadline: Duration) -> Result<Output> {
    let name = command.get_program().to_string_lossy().into_owned();
    let started = Instant::now();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .doing(format!("starting {name}"))?;
    let stdout = collect(child.stdout.take().expect("stdout is piped"));
    let stderr = collect(child.stderr.take().expect("stderr is piped"));
    let mut pipe = child.stdin.take().expect("stdin is piped");
    let input = stdin.to_vec();
    // On a thread of its own: a program may write before it reads. One that ends first closes the
    // pipe, which is not a failure here.
    let writer = thread::spawn(move || {
        let _ = pipe.write_all(&input);
    });
    let code = loop {
        if let Some(status) = child.try_wait().doing(format!("waiting for {name}"))? {
            break status.code();
        }
        if started.elapsed() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Failure::new(
                Reason::Deadline,
                format!("{name} was still running after {} s", deadline.as_secs()),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    };
    let _ = writer.join();
    Ok(Output {
        code,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
        took: started.elapsed(),
    })
}

/// Runs a program of the runner image that has to succeed.
pub fn tool(program: &str, args: &[&str]) -> Result<Output> {
    let mut command = Command::new(program);
    command.args(args);
    run(command, &[], Duration::from_mins(15))?.success(Reason::Internal, program)
}

/// `word` as one argument of a shell, whatever is in it.
pub fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests;
