//! `capsule duplicates`: finding copies of one file in a library, and keeping one.

use capsule_library::lifecycle::PhotoEntry;
use eyre::{Result, eyre};
use serde::Serialize;
use uuid::Uuid;

use crate::album::{open, print_json};
use crate::cli::DuplicatesCommands;

/// One copy, and where it is.
#[derive(Debug, Serialize)]
struct Copy {
    asset_id: Uuid,
    album_id: Uuid,
}

impl From<&PhotoEntry> for Copy {
    fn from(entry: &PhotoEntry) -> Self {
        Self {
            asset_id: entry.asset_id,
            album_id: entry.album_id,
        }
    }
}

/// One photo that is stored more than once.
#[derive(Debug, Serialize)]
struct Group {
    sha256: String,
    originals: usize,
    copies: Vec<Copy>,
}

/// Run a `capsule duplicates` command.
pub(crate) fn run(command: DuplicatesCommands) -> Result<()> {
    match command {
        DuplicatesCommands::List { args } => {
            let ws = open(&args)?;
            let groups = ws.duplicates();
            if args.json {
                let photos: Vec<Group> = groups
                    .iter()
                    .map(|group| Group {
                        sha256: group.digest.to_hex(),
                        originals: group.originals,
                        copies: group.entries.iter().map(Copy::from).collect(),
                    })
                    .collect();
                return print_json(&serde_json::json!({ "photos": photos }));
            }
            if groups.is_empty() {
                println!("Every photo is stored once.");
            }
            for group in &groups {
                println!("{} copies of one photo:", group.entries.len());
                for entry in &group.entries {
                    let album = ws.album_name(&entry.album_id).unwrap_or("unknown album");
                    println!("  {}  {album}", entry.asset_id);
                }
            }
            Ok(())
        }
        DuplicatesCommands::Merge {
            keep,
            remove,
            retain_days,
            args,
        } => {
            let mut ws = open(&args)?;
            let done = ws
                .merge_duplicates(&keep, &remove, retain_days)
                .map_err(|error| eyre!("{error}"))?;
            if args.json {
                return print_json(&serde_json::json!({
                    "kept": keep,
                    "added": done.added.iter().map(Copy::from).collect::<Vec<_>>(),
                    "removed": done.removed,
                }));
            }
            println!(
                "Kept {keep} and put {} other copies in the trash.",
                done.removed.len()
            );
            Ok(())
        }
    }
}
