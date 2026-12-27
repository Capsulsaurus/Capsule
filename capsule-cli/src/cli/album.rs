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
        /// How many days the album keeps deleted photos, unless a delete says otherwise. At least
        /// 30, which is the default. It cannot be changed later
        #[arg(long, value_name = "DAYS")]
        keep_deleted_days: Option<u32>,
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
    /// Move photos to another album
    ///
    /// The photo gets a place in the new album and then leaves the one it was in, and the stack it
    /// was in there. The people in the old album are told that it left, and not where to. Nothing
    /// is uploaded again. Run it again if it was interrupted.
    Move {
        /// The album to move them to
        #[arg(long, value_name = "ALBUM_ID")]
        album: Uuid,
        /// The photo to move (repeatable)
        #[arg(long, value_name = "ASSET_ID", required = true)]
        asset: Vec<Uuid>,
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// List the changes that came too late to be told from forged ones, or admit a photo's
    ///
    /// An album moves on to new keys now and then. A photo or an edit signed with the old ones that
    /// arrives afterwards is held, unless a device you still use made it: a device that was taken
    /// off the account could have signed it since. Admitting a photo admits every late change of
    /// it, and needs you to be signed in when a sync holds it back.
    Late {
        /// The photo to admit
        #[arg(long, value_name = "ASSET_ID")]
        admit: Option<Uuid>,
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Show the album that new photos go to, or choose one
    ///
    /// The choice is kept on your server and followed by every device after its next sync, so
    /// choosing needs you to be signed in. It gives nobody access to anything.
    Default {
        /// The album to send new photos to from now on
        #[arg(long, value_name = "ALBUM_ID")]
        set: Option<Uuid>,
        #[command(flatten)]
        args: AlbumArgs,
    },
}
