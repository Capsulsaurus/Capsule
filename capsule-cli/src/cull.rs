//! `capsule cull`: the arguments and the words of the culling command.
//!
//! What it does is [`capsule_app::cull`], shared with every client. SSoT:
//! [Organization — Culling](https://docs/design/organization/#culling).

pub use capsule_app::cull::{
    Change, CullError, CullRequest, CullSummary, Refused, Select, What, apply,
};
use capsule_core::sidecar::CullFlag;
use colored::Colorize as _;

use crate::cli::{CullFlagArg, CullWhatArgs};
use crate::failure::Failure;
use crate::output::Report;

impl From<CullWhatArgs> for What {
    fn from(args: CullWhatArgs) -> Self {
        // The parser lets only one kind through.
        if !args.asset.is_empty() {
            Self::Assets(args.asset)
        } else if !args.album.is_empty() {
            Self::Albums(args.album)
        } else if let Some(query) = args.search {
            Self::Search(query)
        } else if let Some(run) = args.import_run {
            Self::ImportRun(run)
        } else {
            Self::Dates(args.from, args.to)
        }
    }
}

impl Report for CullSummary {
    fn shortfall(&self) -> Option<Failure> {
        let first = self.refused.first()?;
        Some(Failure::partial(format!(
            "cull: {} photo(s) cannot be changed on this device. {}: {}",
            self.refused.len(),
            first.asset_id,
            first.reason
        )))
    }
}

impl From<CullFlagArg> for CullFlag {
    fn from(arg: CullFlagArg) -> Self {
        match arg {
            CullFlagArg::Pick => Self::Pick,
            CullFlagArg::Neutral => Self::Neutral,
            CullFlagArg::Reject => Self::Reject,
        }
    }
}

/// The name of a flag in prose.
const fn flag_name(flag: CullFlag) -> &'static str {
    match flag {
        CullFlag::Pick => "pick",
        CullFlag::Neutral => "neutral",
        CullFlag::Reject => "reject",
    }
}

/// Print what the invocation did, or would do: the flags, the view, and the sweep.
pub fn render(request: &CullRequest, summary: &CullSummary) {
    let dry = !summary.applied;
    for remark in &summary.remarks {
        println!("{}", format!("Note: {remark}.").yellow());
    }
    if dry {
        for change in &summary.changes {
            let (from, to) = (flag_name(change.from), flag_name(change.to));
            println!("  {}  {from} -> {to}", change.asset_id);
        }
    }
    for flag in [CullFlag::Pick, CullFlag::Neutral, CullFlag::Reject] {
        let count = summary.changes.iter().filter(|c| c.to == flag).count();
        if count > 0 {
            let (did, name) = (if dry { "Would flag" } else { "Flagged" }, flag_name(flag));
            println!("{}", format!("{did} {count} asset(s) as {name}.").green());
        }
    }
    for (count, why) in [
        (summary.already, "had the flag already"),
        (
            summary.kept,
            "kept the flag they have; --overwrite replaces it",
        ),
        (summary.in_trash, "are in the trash, and stay as they are"),
    ] {
        if count > 0 {
            println!("{count} asset(s) {why}.");
        }
    }

    let (pick, neutral, reject) = (
        summary.picks.len(),
        summary.neutrals.len(),
        summary.rejects.len(),
    );
    println!(
        "{}",
        format!("Cull view: {pick} pick, {neutral} neutral, {reject} reject.").cyan()
    );

    if let Some(filter) = request.filter {
        let ids = match filter {
            CullFlag::Pick => &summary.picks,
            CullFlag::Neutral => &summary.neutrals,
            CullFlag::Reject => &summary.rejects,
        };
        let name = flag_name(filter);
        if ids.is_empty() {
            println!("{}", format!("No assets are flagged {name}.").yellow());
        } else {
            println!("{} asset(s) flagged {name}:", ids.len());
            for id in ids {
                println!("  {id}");
            }
        }
    }

    if request.sweep {
        let count = summary.swept.len();
        if count == 0 {
            println!("{}", "No rejected assets to sweep.".yellow());
        } else if dry {
            println!("Would sweep {count} rejected asset(s) to trash:");
            for id in &summary.swept {
                println!("  {id}");
            }
        } else {
            let window = request.retain_days.map_or_else(
                || "for as long as their album keeps deleted photos".to_owned(),
                |days| format!("for {days} day(s)"),
            );
            println!(
                "{}",
                format!("Swept {count} rejected asset(s) to trash; recoverable {window}.").green()
            );
        }
    }
    for refused in &summary.refused {
        println!("Left out: {}: {}.", refused.asset_id, refused.reason);
    }
    if dry {
        println!("Nothing was changed.");
    }
}
