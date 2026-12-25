//! The arguments of `capsule moderation`.

use clap::{Args, Subcommand};
use uuid::Uuid;

use super::AlbumArgs;

/// Whom a block is about.
#[derive(Args, Debug)]
pub(crate) struct BlockArgs {
    /// The account's id
    #[arg(value_name = "USER_ID")]
    pub(crate) user_id: Uuid,
    /// Print the outcome as one JSON document on stdout
    #[arg(long)]
    pub(crate) json: bool,
}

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
    /// Block an account: it can no longer see or add to your albums
    ///
    /// Neither of you can add the other to an album while the block stands. It takes effect on the
    /// server at once. What they already downloaded stays with them, and somebody else's album
    /// that you are both in is not affected.
    Block {
        #[command(flatten)]
        args: BlockArgs,
    },
    /// Lift a block. The account is in your albums again if it still was when you blocked it
    Unblock {
        #[command(flatten)]
        args: BlockArgs,
    },
    /// List the accounts you block
    Blocks {
        /// Print the outcome as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
}
