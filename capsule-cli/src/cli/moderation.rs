//! The arguments of `capsule moderation`.

use clap::Subcommand;

use super::AlbumArgs;

#[derive(Subcommand, Debug)]
pub(crate) enum ModerationCommands {
    /// Show what the server's operator did to your account, and check that nothing is missing
    ///
    /// Every entry is signed by the server. This library keeps the ones it has seen, so it can tell
    /// when one is changed or left out later. It also reports a photo the server stopped serving
    /// without saying why.
    Record {
        /// Do not ask the server about each photo
        #[arg(long)]
        no_photos: bool,
        #[command(flatten)]
        args: AlbumArgs,
    },
}
