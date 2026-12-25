//! The sandbox tool. `mise run sandbox -- context` prints how to use it.

use std::process::ExitCode;

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .json()
        .init();
    ExitCode::from(capsule_sandbox::cli::main(std::env::args_os()))
}
