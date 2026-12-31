//! `capsule edit-folder`: photos sent out for another program, and what comes back (design/export §
//! Edit Folder). The library does the work, and this module says what it did.

use std::fmt::Write as _;
use std::time::Duration;

use capsule_library::export::edit::{Collected, Kind, Order, Sent};
use capsule_library::export::{Event, OriginalsHere};
use capsule_library::lifecycle::{Places, Workspace};
use capsule_library::places::Languages;
use colored::Colorize as _;
use eyre::Result;
use uuid::Uuid;

use crate::cli::EditFolderCommands;
use crate::failure::Failure;
use crate::import_stop::ImportStopper;
use crate::output::{Report, finish};
use crate::{dataset_store, export, human_bytes, open_gated, open_workspace};

/// Run `capsule edit-folder`.
pub(crate) fn run(command: EditFolderCommands) -> Result<()> {
    match command {
        EditFolderCommands::Send {
            args,
            what,
            include_hidden,
        } => {
            let (ws, gate) = open_gated(&args.library, args.passphrase_stdin)?;
            if include_hidden {
                gate.open(&ws)?;
            }
            let finder = dataset_store()?.geocoder()?;
            let languages = Languages::new::<&str>([])?;
            let places = Places {
                finder: &finder,
                languages: &languages,
            };
            let order = Order {
                selection: what.selection(),
                include_hidden,
                dry_run: args.dry_run,
            };
            ImportStopper::default().listen(args.json);
            let reporter = export::Reporter::new(false);
            let mut hear = |event: Event<'_>| reporter.hear(&event, false);
            let sent =
                ws.send_to_edit(order, &args.folder, places, &mut OriginalsHere, &mut hear)?;
            drop(reporter);
            for remark in &sent.search_remarks {
                eprintln!("{}", format!("About the search: {remark}.").yellow());
            }
            let name = |id: &Uuid| name_of(&ws, id);
            finish(args.json, &sent, |sent| {
                print!("{}", render_sent(sent, &name));
            })
        }
        EditFolderCommands::Collect { args, settle } => {
            let mut ws = open_workspace(&args.library, args.passphrase_stdin)?;
            let wait = || std::thread::sleep(Duration::from_secs(settle));
            let collected = ws.collect_edits(&args.folder, args.dry_run, &wait)?;
            let name = |id: &Uuid| name_of(&ws, id);
            finish(args.json, &collected, |collected| {
                print!("{}", render_collected(collected, &name));
            })
        }
    }
}

/// What the user calls the photo `id`, the name it was imported with, and its id, since two can have
/// one name.
fn name_of(ws: &Workspace, id: &Uuid) -> String {
    let held = ws.asset(id);
    match held.and_then(|asset| asset.sidecar.original_filename.as_deref()) {
        Some(name) => format!("{name:?} ({id})"),
        None => id.to_string(),
    }
}

/// `1 file` or `2 files`.
fn count(number: usize, one: &str) -> String {
    let plural = if number == 1 { "" } else { "s" };
    format!("{number} {one}{plural}")
}

/// What a send did, as lines.
fn render_sent(sent: &Sent, name: &dyn Fn(&Uuid) -> String) -> String {
    let mut out = String::new();
    for refusal in &sent.refused {
        let _ = writeln!(
            out,
            "Left out: {}: {}.",
            name(&refusal.asset),
            refusal.reason
        );
    }
    export::tell_renamed(&mut out, &sent.renamed);
    export::tell_xmp_aside(&mut out, sent.xmp_aside);
    for failure in &sent.failed {
        let _ = writeln!(out, "Failed: {}: {}.", name(&failure.asset), failure.reason);
    }
    for path in &sent.differing {
        let _ = writeln!(
            out,
            "Left as it is: {path:?} is not what the library has now. A collect takes it if it was \
             changed in the folder."
        );
    }
    if sent.dry_run {
        for path in &sent.written {
            let _ = writeln!(out, "  {path}");
        }
    }
    let did = if sent.dry_run { "Would write" } else { "Wrote" };
    let _ = writeln!(
        out,
        "{did} {}, about {}, to {}. {} there before.",
        count(sent.written.len(), "file"),
        human_bytes(sent.bytes),
        sent.folder.display(),
        count(sent.already_there, "photo"),
    );
    out
}

/// What a collect did, as lines.
fn render_collected(collected: &Collected, name: &dyn Fn(&Uuid) -> String) -> String {
    let mut out = String::new();
    let would = if collected.dry_run {
        "Would take"
    } else {
        "Took"
    };
    for file in &collected.collected {
        let as_what = match file.kind {
            Kind::Picture if file.stacked => "a picture of",
            Kind::Picture => "a picture, not stacked because it is in another stack, of",
            Kind::ChangedPhoto => "a changed copy, beside the original, of",
            Kind::Attached => "a file attached to",
        };
        let _ = writeln!(
            out,
            "{would}: {:?}, {as_what} {}.",
            file.path,
            name(&file.photo)
        );
    }
    for path in &collected.deleted {
        let _ = writeln!(out, "Deleted here, not collected again: {path:?}.");
    }
    for path in &collected.unfinished {
        let _ = writeln!(out, "Still written: {path:?}. The next collect takes it.");
    }
    for file in &collected.unmatched {
        let _ = writeln!(out, "Left there: {:?}: {}.", file.path, file.reason);
    }
    for file in &collected.failed {
        let _ = writeln!(out, "Failed: {:?}: {}.", file.path, file.reason);
    }
    let _ = writeln!(
        out,
        "{would} {}. {} unchanged, {} in the library before.",
        count(collected.collected.len(), "file"),
        collected.unchanged,
        collected.already_held,
    );
    out
}

impl Report for Sent {
    fn shortfall(&self) -> Option<Failure> {
        let missing = self.refused.len() + self.failed.len();
        (!self.is_complete()).then(|| {
            Failure::partial(format!(
                "{} not in the edit folder.",
                match missing {
                    1 => "1 photo is".to_owned(),
                    _ => format!("{missing} photos are"),
                }
            ))
        })
    }
}

impl Report for Collected {
    fn shortfall(&self) -> Option<Failure> {
        let apart = self.failed.iter().filter(|file| file.asset.is_some());
        let apart = apart.count();
        let left = self.unfinished.len() + self.unmatched.len() + self.failed.len() - apart;
        let files = |number: usize| match number {
            1 => "1 file was".to_owned(),
            _ => format!("{number} files were"),
        };
        (!self.is_complete()).then(|| {
            let mut said = Vec::new();
            if left > 0 || apart == 0 {
                said.push(format!("{} not collected.", files(left)));
            }
            if apart > 0 {
                said.push(format!(
                    "{} collected and not put with the photo.",
                    files(apart)
                ));
            }
            Failure::partial(said.join(" "))
        })
    }
}

#[cfg(test)]
mod tests;
