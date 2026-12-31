//! The `capsule` binary: a thin shim over the [`capsule_cli`] library, which owns
//! the command implementations (so the real-server round-trip can drive them
//! directly). This binary only installs the report of a panic and dispatches. The library starts
//! the log once the command is known.

use std::process::ExitCode;

use capsule_cli::crash;

fn main() -> ExitCode {
    // First, because this may be the process that reads one photo and nothing else.
    capsule_library::decoder::start();
    if let Err(error) = crash::install() {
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
    let ending = crash::guard(|| runtime.block_on(Box::pin(capsule_cli::run())));
    drop(runtime);
    // Said once, whatever the command was, and before what a failed one ends with.
    capsule_cli::tell_heic_notice();
    ending.report()
}
