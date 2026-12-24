//! The arguments of `capsule duplicates`.

use clap::Subcommand;
use uuid::Uuid;

use super::AlbumArgs;

#[derive(Subcommand, Debug)]
pub(crate) enum DuplicatesCommands {
    /// List the photos that are stored more than once
    ///
    /// Only copies of the same file are listed, never photos that look alike.
    List {
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Keep one copy of a photo and put the others in the trash
    ///
    /// The copy you keep takes the labels of the others, their highest rating and their earliest
    /// date, and a caption or place if it has none. It is put in every album the others were in,
    /// so the people in one of those albums see what was written in another.
    Merge {
        /// The copy to keep
        #[arg(long, value_name = "ASSET_ID")]
        keep: Uuid,
        /// The copy to remove (repeatable). Without it, all the others are
        #[arg(long, value_name = "ASSET_ID")]
        remove: Vec<Uuid>,
        /// How many days the removed copies can be restored. Without it, as many as each album
        /// keeps deleted photos
        #[arg(long, value_name = "DAYS", value_parser = clap::value_parser!(i64).range(0..=36500))]
        retain_days: Option<i64>,
        #[command(flatten)]
        args: AlbumArgs,
    },
}
