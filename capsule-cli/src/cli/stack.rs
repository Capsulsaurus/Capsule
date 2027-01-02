//! The arguments of `capsule stack`.

use clap::{Args, Subcommand};
use uuid::Uuid;

use super::AlbumArgs;

/// Which photos, and whether to do it.
#[derive(Args, Debug)]
pub(crate) struct StackArgs {
    /// A photo (repeatable). Every other file of its stack is changed with it
    #[arg(long, value_name = "ASSET_ID", required = true)]
    pub(crate) asset: Vec<Uuid>,
    /// Print what would change, and change nothing
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Go on although more than 200 photos would change
    #[arg(long)]
    pub(crate) confirm_many: bool,
    #[command(flatten)]
    pub(crate) args: AlbumArgs,
}

#[derive(Subcommand, Debug)]
pub(crate) enum StackCommands {
    /// Hide photos, each with its whole stack, and tell which share links still show them
    Hide {
        #[command(flatten)]
        args: StackArgs,
    },
    /// Show hidden photos again, each with its whole stack
    Unhide {
        #[command(flatten)]
        args: StackArgs,
    },
    /// Move photos to the trash, each with its whole stack
    Trash {
        /// How many days they can be restored. Without it, as many as each album keeps deleted
        /// photos
        #[arg(long, value_name = "DAYS", value_parser = clap::value_parser!(i64).range(0..=36500))]
        retain_days: Option<i64>,
        #[command(flatten)]
        args: StackArgs,
    },
    /// Take photos out of the trash, each with its whole stack
    Restore {
        #[command(flatten)]
        args: StackArgs,
    },
}
