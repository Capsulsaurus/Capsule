//! The `capsule` binary: a thin shim over the [`capsule_cli`] library, which owns
//! the command implementations (so the real-server round-trip can drive them
//! directly). This binary only installs the report of a panic and dispatches. The library starts
//! the log once the command is known.

use std::process::ExitCode;

fn main() -> ExitCode {
    // A failure prints a sentence (`capsule_cli::run`); this is for a panic.
    if let Err(error) = color_eyre::install() {
        eprintln!("Error: {error}");
        return ExitCode::FAILURE;
    }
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
    ending.report()
}
