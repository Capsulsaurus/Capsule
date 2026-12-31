//! The `capsule` binary: a thin shim over the [`capsule_cli`] library, which owns
//! the command implementations (so the real-server round-trip can drive them
//! directly). This binary only installs error reporting + tracing and dispatches. Logs go to
//! stderr: stdout carries only what a command prints, which for `--json` is one document.

use std::io::Write as _;
use std::process::ExitCode;

use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

/// What is logged: what `RUST_LOG` asks for when it is set and reads, else the default of the build.
///
/// A person runs a release build, and the lines a command prints are what it has to say. So its log
/// holds only what went wrong, and `RUST_LOG=info` brings back the account of what it did.
fn log_filter(asked: Option<&str>, debug_build: bool) -> EnvFilter {
    let default = if debug_build { "debug" } else { "warn" };
    asked
        .and_then(|asked| EnvFilter::try_new(asked).ok())
        .unwrap_or_else(|| EnvFilter::new(default))
}

fn main() -> ExitCode {
    // First, because this may be the process that reads one photo and nothing else.
    capsule_library::decoder::start();
    // A failure prints a sentence (`capsule_cli::run`); this is for a panic.
    if let Err(error) = color_eyre::install() {
        eprintln!("Error: {error}");
        return ExitCode::FAILURE;
    }

    let filter_layer = log_filter(
        std::env::var(EnvFilter::DEFAULT_ENV).ok().as_deref(),
        cfg!(debug_assertions),
    );
    // stdout is a data channel: `--json` promises exactly one document there, so every log
    // event goes to stderr, whatever the filter lets through. While the TUI holds the terminal,
    // the layers send events to its log file instead (without colour), so none is drawn over a
    // frame.
    tracing_subscriber::registry()
        .with(filter_layer)
        .with(capsule_cli::tui::log::layers())
        .init();

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("Error: {error}");
            return ExitCode::FAILURE;
        }
    };
    // Every subcommand's state is in this one future, too large for the stack.
    let ending = runtime.block_on(Box::pin(capsule_cli::run()));
    drop(runtime);
    // Said once, whatever the command was, and before what a failed one ends with.
    if let Some(notice) = capsule_cli::heic_notice() {
        // Where nobody can read it, it is no reason to fail.
        drop(writeln!(std::io::stderr(), "{notice}"));
    }
    ending.report()
}

#[cfg(test)]
mod tests;
