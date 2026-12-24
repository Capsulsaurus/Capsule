//! `capsule-server doctor`: the report on stdout, and what the exit status says.

use std::process::ExitCode;

use capsule_core::doctor::Report;
use color_eyre::eyre::Result;
use serde::Serialize;

use super::{DEFAULT_SCRUB_BUDGET, EXIT_MISCONFIGURED};
use crate::blob::address::{blobs_dir, incoming_dir, quarantine_dir};
use crate::boot;
use crate::config::{Backends, Config};
use crate::ledger::fs::LEDGER_DIR;
use crate::postgres::PostgresError;

/// The version of the `--json` document. A member may be added without raising it.
const SCHEMA: u32 = 1;

/// Run the checks and print what they found.
///
/// Exits 0 when every check ended and nothing needs anybody, 1 on a finding, 2 when the
/// configuration is refused, and 3 when nothing was found but a check did not come to its end.
pub(super) async fn run(
    config: &Config,
    deep: bool,
    budget: Option<u64>,
    json: bool,
) -> Result<ExitCode> {
    // Opening a store creates what is missing of it. A check changes nothing, and a root without
    // its directories is most likely a volume that is not mounted.
    if let Some(root) = &config.blob_root
        && let Some(missing) = [
            blobs_dir(root),
            incoming_dir(root),
            quarantine_dir(root),
            root.join(LEDGER_DIR),
        ]
        .into_iter()
        .find(|directory| !directory.is_dir())
    {
        return Ok(refused(&format!(
            "BLOB_ROOT holds no blob store: {} is not a directory. Mount the volume, or start \
             the server once to create it",
            missing.display()
        )));
    }

    let durable = config.backends == Backends::Durable;
    if durable && let Err(error) = usable(config).await {
        return print(&crate::doctor::without_a_database(&error), json);
    }
    let maintenance = match boot::assemble_maintenance(config).await {
        Ok(maintenance) => maintenance,
        Err(error) => return Ok(refused(&error.to_string())),
    };
    let budget = deep.then(|| budget.unwrap_or(DEFAULT_SCRUB_BUDGET));
    let now = jiff::Timestamp::now();
    print(
        &crate::doctor::examine(&maintenance, durable, budget, now).await,
        json,
    )
}

/// Whether the database answers with the schema this binary was built for. Asked apart from the
/// assembly, which does not say which of the two is wrong.
async fn usable(config: &Config) -> Result<(), PostgresError> {
    let Some(url) = config.database_url.as_ref() else {
        // The configuration demands it, so this is never reached with one missing.
        return Ok(());
    };
    let connection = crate::postgres::connect(url).await?;
    crate::postgres::assert_schema_current(&connection).await
}

fn refused(reason: &str) -> ExitCode {
    eprintln!("capsule-server: {reason}");
    ExitCode::from(EXIT_MISCONFIGURED)
}

fn print(report: &Report, json: bool) -> Result<ExitCode> {
    #[derive(Serialize)]
    struct Document<'a> {
        schema: u32,
        #[serde(flatten)]
        report: &'a Report,
    }
    if json {
        let document = Document {
            schema: SCHEMA,
            report,
        };
        println!("{}", serde_json::to_string_pretty(&document)?);
    } else {
        print!("{report}");
    }
    Ok(ExitCode::from(report.verdict().exit_status()))
}
