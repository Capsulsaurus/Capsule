//! Prints the TUI screens the CLI reference shows, as JSON on stdout.
//!
//! [`capsule_cli::tui::screenshots::capture`] drives the real TUI to each screen over a port
//! that answers with fixed data; this prints its frames cell by cell for `cargo xtask
//! screenshot-tui`, which renders them to SVG. It is the same split as `gen_cli_surface`: the
//! CLI says what it draws, and the tool that writes documentation assets does not link the
//! CLI's codec stack to learn it.
//!
//! Like `capsule`, it prints plain English and is never installed.

use color_eyre::eyre::{Context, Result};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    color_eyre::install()?;
    let shots = capsule_cli::tui::screenshots::capture().await;
    let doc = capsule_cli::tui::screenshots::to_json(&shots);
    let text = serde_json::to_string(&doc).wrap_err("serializing the screens")?;
    println!("{text}");
    Ok(())
}
