//! The arguments of `capsule album`.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use uuid::Uuid;

/// The library an album command works on, and how it answers.
#[derive(Args, Debug)]
pub(crate) struct AlbumArgs {
    /// Path to the Capsule library
    #[arg(long, value_name = "PATH")]
    pub(crate) library: PathBuf,
    /// Read the library passphrase from stdin instead of prompting
    #[arg(long)]
    pub(crate) passphrase_stdin: bool,
    /// Print the outcome as one JSON document on stdout
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Subcommand, Debug)]
pub(crate) enum AlbumCommands {
    /// Make an album
    Create {
        /// Its name
        name: String,
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Put photos in another album as well as the one they are in
    ///
    /// The library and the server keep one original. The photo's caption, labels and rating start
    /// the same in the new album and are edited there on their own, and people who see one of the
    /// albums are not told of the other. `capsule push` sends the change.
    Add {
        /// The album to put them in
        #[arg(long, value_name = "ALBUM_ID")]
        album: Uuid,
        /// The photo to put in it (repeatable)
        #[arg(long, value_name = "ASSET_ID", required = true)]
        asset: Vec<Uuid>,
        #[command(flatten)]
        args: AlbumArgs,
    },
}
