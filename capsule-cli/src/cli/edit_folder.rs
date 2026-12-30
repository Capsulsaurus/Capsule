//! The arguments of `capsule edit-folder`.

use std::path::PathBuf;

use capsule_library::export::Selection;
use clap::{Args, Subcommand};
use uuid::Uuid;

/// The folder and the library, and how the result is printed.
#[derive(Args, Debug)]
pub(crate) struct EditFolderArgs {
    /// The edit folder. It can be on a drive that another computer opens
    #[arg(value_name = "DIR")]
    pub(crate) folder: PathBuf,
    /// Path to the Capsule library
    #[arg(long, value_name = "PATH")]
    pub(crate) library: PathBuf,
    /// Read the library passphrase from stdin instead of prompting, so the command
    /// works in scripts and CI where there is no terminal.
    #[arg(long)]
    pub(crate) passphrase_stdin: bool,
    /// Say what would be done and write nothing
    #[arg(long)]
    pub(crate) dry_run: bool,
    /// Print the result as one JSON document on stdout
    #[arg(long)]
    pub(crate) json: bool,
}

/// Which photos are sent.
#[derive(Args, Debug)]
#[group(id = "selection", required = true, multiple = false)]
pub(crate) struct SendWhatArgs {
    /// Send this photo (repeatable)
    #[arg(long, value_name = "ASSET_ID")]
    asset: Vec<Uuid>,
    /// Send the photos of this album (repeatable)
    #[arg(long, value_name = "ALBUM_ID")]
    album: Vec<Uuid>,
    /// Send what this search finds, such as `is:pick`
    #[arg(long, value_name = "QUERY", allow_hyphen_values = true)]
    search: Option<String>,
}

impl SendWhatArgs {
    pub(crate) fn selection(self) -> Selection {
        match self.search {
            Some(query) => Selection::Search(query),
            None if self.album.is_empty() => Selection::Assets(self.asset),
            None => Selection::Albums(self.album),
        }
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum EditFolderCommands {
    /// Copy photos into an edit folder, with their sidecar files and an XMP. Run it again to add
    /// more photos, or to go on after it was cut off. It writes over nothing
    Send {
        #[command(flatten)]
        args: EditFolderArgs,
        #[command(flatten)]
        what: SendWhatArgs,
        /// Hidden photos too. Photos in the trash are never sent
        #[arg(long)]
        include_hidden: bool,
    },
    /// Take finished pictures and changed sidecar files from an edit folder into the library. A
    /// picture is stacked with the photo it was made of. No original is changed, and the files stay
    /// in the folder
    Collect {
        #[command(flatten)]
        args: EditFolderArgs,
        /// How long to watch for files that are still written, which are left for the next time
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = 3,
            value_parser = clap::value_parser!(u64).range(0..=600)
        )]
        settle: u64,
    },
}
