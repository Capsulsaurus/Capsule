//! `capsule duplicates`: finding copies of one file in a library, and keeping one.

use capsule_library::lifecycle::{LifecycleError, NotTaken, PhotoEntry, Workspace};
use eyre::Result;
use serde::Serialize;
use uuid::Uuid;

use crate::album::open;
use crate::cli::DuplicatesCommands;
use crate::failure::Failure;
use crate::left_behind::{self, LeftFile};
use crate::output::{Report, finish, print_json_list};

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

/// What of one removed copy was not taken.
#[derive(Debug, Serialize)]
struct Untaken {
    asset_id: Uuid,
    fields: Vec<&'static str>,
}

/// What a merge did.
#[derive(Debug, Serialize)]
struct Merged {
    kept: Uuid,
    added: Vec<Copy>,
    removed: Vec<Uuid>,
    not_taken: Vec<Untaken>,
    /// The files that did not go to the trash with the copy they are attached to.
    left_behind: Vec<LeftFile>,
}

impl Report for Merged {
    fn shortfall(&self) -> Option<Failure> {
        left_behind::sentence(&self.left_behind).map(Failure::partial)
    }
}

fn merge(
    ws: &mut Workspace,
    keep: Uuid,
    remove: &[Uuid],
    retain_days: Option<i64>,
) -> Result<Merged, LifecycleError> {
    let done = ws.merge_duplicates(&keep, remove, retain_days)?;
    let not_taken = done.not_taken.iter().map(|copy| Untaken {
        asset_id: copy.asset_id,
        fields: names(copy),
    });
    Ok(Merged {
        kept: keep,
        added: done.added.iter().map(Copy::from).collect(),
        not_taken: not_taken.collect(),
        left_behind: left_behind::of(ws, &done.removed),
        removed: done.removed,
    })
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
            let merged = merge(&mut ws, keep, &remove, retain_days)?;
            finish(args.json, &merged, |merged| {
                println!(
                    "Kept {keep} and put {} other copies in the trash.",
                    merged.removed.len()
                );
                if !merged.not_taken.is_empty() {
                    println!(
                        "These say something the kept photo does not. It is on them alone, and gone \
                         when the trash is emptied:"
                    );
                    for copy in &merged.not_taken {
                        println!("  {}  {}", copy.asset_id, copy.fields.join(", "));
                    }
                }
                left_behind::show(&merged.left_behind);
            })
        }
    }
}

#[cfg(test)]
mod tests;
