//! `capsule duplicates`: finding copies of one file in a library, and keeping one.

use capsule_library::lifecycle::{NotTaken, PhotoEntry};
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::album::open;
use crate::cli::DuplicatesCommands;
use crate::output::{Done, print_json, print_json_list};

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

/// What of `copy` was not taken, by name.
fn names(copy: &NotTaken) -> Vec<&'static str> {
    copy.fields.iter().map(|field| field.as_str()).collect()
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
                return print_json_list("photos", &photos);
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
            let done = ws.merge_duplicates(&keep, &remove, retain_days)?;
            if args.json {
                return print_json(&Done(serde_json::json!({
                    "kept": keep,
                    "added": done.added.iter().map(Copy::from).collect::<Vec<_>>(),
                    "removed": done.removed,
                    "not_taken": done.not_taken.iter().map(|copy| serde_json::json!({
                        "asset_id": copy.asset_id,
                        "fields": names(copy),
                    })).collect::<Vec<_>>(),
                })));
            }
            println!(
                "Kept {keep} and put {} other copies in the trash.",
                done.removed.len()
            );
            if !done.not_taken.is_empty() {
                println!(
                    "These say something the kept photo does not. It is on them alone, and gone \
                     when the trash is emptied:"
                );
                for copy in &done.not_taken {
                    println!("  {}  {}", copy.asset_id, names(copy).join(", "));
                }
            }
            Ok(())
        }
    }
}
