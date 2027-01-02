use std::net::SocketAddr;
use std::path::PathBuf;

use capsule_core::domain::{GeoBox, GeoDisc};
use clap::{Args, Subcommand, ValueEnum};
use uuid::Uuid;

use super::{AlbumArgs, ProgressArg};

/// A choice that is on or off.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SwitchArg {
    On,
    Off,
}

impl SwitchArg {
    pub(crate) fn is_on(self) -> bool {
        self == Self::On
    }
}

/// The trinary culling flag as a command-line value (`--filter pick`). Maps onto
/// `capsule_core`'s `CullFlag`; kept separate so the argument surface owns its own spelling.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CullFlagArg {
    /// A keeper.
    Pick,
    /// Not yet culled either way — the never-flagged default.
    Neutral,
    /// Marked for rejection; the set `--sweep` moves to trash.
    Reject,
}

/// Which photos `capsule cull --flag` marks.
#[derive(Args, Debug)]
#[group(id = "what", multiple = true, requires = "flag")]
pub(crate) struct CullWhatArgs {
    /// Mark this photo with --flag (repeatable), and every other file of its stack with it
    #[arg(long, value_name = "ASSET_ID", group = "selection")]
    pub(crate) asset: Vec<Uuid>,
    /// Mark the photos of this album (repeatable)
    #[arg(long, value_name = "ALBUM_ID", group = "selection")]
    pub(crate) album: Vec<Uuid>,
    /// Mark what this search finds, such as `is:neutral is:video`. A search that could not be read
    /// as written marks nothing
    #[arg(
        long,
        value_name = "QUERY",
        allow_hyphen_values = true,
        group = "selection"
    )]
    pub(crate) search: Option<String>,
    /// Mark what an import run added, by the id `capsule imports list` shows
    #[arg(long, value_name = "RUN_ID", group = "selection")]
    pub(crate) import_run: Option<Uuid>,
    /// Mark what was taken from this day on, as the clock there showed it
    #[arg(long, value_name = "DATE", conflicts_with = "selection")]
    pub(crate) from: Option<jiff::civil::Date>,
    /// Mark what was taken up to and on this day
    #[arg(long, value_name = "DATE", conflicts_with = "selection")]
    pub(crate) to: Option<jiff::civil::Date>,
}

/// The exporting service an import reads (`--provider takeout`). Only the providers with a
/// committed source adapter are spellable: `capsule_library::import::ImportProvider` also names
/// iCloud, Immich, and tethered-camera imports, but their adapters are post-v1 and offering the
/// flag before the adapter exists would be a promise the CLI cannot keep.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImportProviderArg {
    /// A Google Photos export produced by Google Takeout: its .zip parts as downloaded, or
    /// the folders they were extracted to.
    Takeout,
}

impl ImportProviderArg {
    /// The provider's name as shown to the user, substituted into the line `capsule import`
    /// prints when it reads a source as that provider's export.
    #[must_use]
    pub(crate) const fn display_name(self) -> &'static str {
        match self {
            Self::Takeout => "Google Takeout",
        }
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum Commands {
    /// Authentication commands
    Auth {
        #[command(subcommand)]
        command: AuthCommands,
    },
    /// Make albums and put photos in them
    Album {
        #[command(subcommand)]
        command: super::AlbumCommands,
    },
    /// Find photos that are stored more than once, and keep one of each
    Duplicates {
        #[command(subcommand)]
        command: super::DuplicatesCommands,
    },
    /// Hide, trash or restore photos, each with everything stacked with it
    Stack {
        #[command(subcommand)]
        command: super::StackCommands,
    },
    /// See what the server's operator did to your account
    Moderation {
        #[command(subcommand)]
        command: super::ModerationCommands,
    },
    /// Make sure that the people you share with are who they seem to be
    Contact {
        #[command(subcommand)]
        command: ContactCommands,
    },
    /// Add, list and remove the devices of this account
    Device {
        #[command(subcommand)]
        command: DeviceCommands,
    },
    /// Import files into a local Capsule library
    Import {
        /// Source file or directory to import. Repeatable: a split Takeout export is imported by
        /// naming every part, or the folder that holds them, in one run, so a media file and a
        /// sidecar that landed in different parts are still paired.
        #[arg(required = true, value_name = "PATH", num_args = 1..)]
        paths: Vec<PathBuf>,
        /// Read the source as an export from this service instead of as a plain directory
        /// tree, so its out-of-band metadata (capture time, GPS, captions, favorites, album
        /// membership) is folded into the imported assets.
        #[arg(long, value_name = "PROVIDER")]
        provider: Option<ImportProviderArg>,
        /// Read another service's export as ordinary files. Without this or `--provider`, an import
        /// that finds the records of a Google Takeout export stops before its first file, because the
        /// photos would lose the dates, places, captions and albums that only the records have
        #[arg(long, conflicts_with = "provider")]
        as_files: bool,
        /// Leave out what matches this pattern, and name each file left out. Repeatable. A pattern
        /// without a `/`, such as `*.mov`, matches the name of a file or folder at any depth; one
        /// with a `/` matches the path below the source, or an absolute path. A folder is left out
        /// with all it holds. `**` crosses folders. The case of letters makes no difference, except
        /// in an absolute path, which means that one folder or file. Quote it, so that the shell does not fill it in
        #[arg(long, value_name = "GLOB")]
        exclude: Vec<String>,
        /// Show what the import would do and import nothing: what would be imported, by extension
        /// and by folder, and which files are duplicates, are left out, cannot be read, have no
        /// date, or can get no preview
        #[arg(long, conflicts_with_all = ["push", "staged", "stream", "stage_log"])]
        dry_run: bool,
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The album the files go into. Without it, the one `capsule album default` shows
        #[arg(long, value_name = "ALBUM_ID")]
        album: Option<Uuid>,
        /// Put each folder right below a source into the album of its name, and make the album if
        /// the library has none. What is in a deeper folder goes with its top folder, and files
        /// right in the source go into the album of `--album`. Two folders of one name share the
        /// album. If the library has several albums of a folder's name, nothing is imported. Name
        /// the folder that holds them all as the source: the files right in it are in no folder.
        /// `--dry-run` shows which folder goes where
        #[arg(long, conflicts_with = "provider")]
        folders_as_albums: bool,
        /// Mark every photo this import adds, such as `pick` for folders that were culled before.
        /// A photo that the library already has keeps its mark
        #[arg(
            long,
            value_name = "FLAG",
            default_value = "neutral",
            hide_default_value = true
        )]
        flag: CullFlagArg,
        /// Move files: delete each source once the server holds it, which needs `--push` or
        /// `--stream`.
        /// Without it every source is kept.
        #[arg(long)]
        r#move: bool,
        /// Move each file into the library in place, by renaming it, so that an import needs no room
        /// for a second copy. No server is needed. The source and the library must be on one file
        /// system. The library then holds the ONLY COPY on this disk, and emptying its trash deletes
        /// it: have another copy of the files first. A duplicate stays where it is, and so does a
        /// file that cannot be moved this way, which is listed with the reason. Close every program
        /// that has the files open. Not for archives, exports of other services, or cameras
        #[arg(long, conflicts_with_all = ["move", "stream", "provider"])]
        relocate: bool,
        /// Re-import files even if they already exist (duplicate override)
        #[arg(long)]
        force: bool,
        /// Do not read a file again that an earlier import read, if its size and modification time
        /// are the same. A re-run is then much faster, but a file whose content changed while both
        /// stayed the same is reported as a duplicate and not imported
        #[arg(long, conflicts_with = "force")]
        skip_unchanged: bool,
        /// Import photos and videos that are damaged too, as they are. Without it, a file that is cut
        /// short or was written twice stays where it is, and the report names its whole copy if it
        /// finds one
        #[arg(long)]
        include_damaged: bool,
        /// Make no previews, only thumbnails. The import needs less time and room, and
        /// `capsule library previews` makes the previews later, for which it reads every photo again
        #[arg(long, conflicts_with = "stream")]
        no_previews: bool,
        /// Read the library passphrase from stdin instead of prompting, so imports
        /// work in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Push the library to the server after importing — sugar for a `capsule push`
        /// run over the same library. The import itself stays offline.
        #[arg(long)]
        push: bool,
        /// Stage the follow-on push (`--push`) in tier order, gating the preview and
        /// original tiers on the connection class.
        #[arg(long)]
        staged: bool,
        /// Import one file at a time, upload it, and release its local original once the server
        /// confirms it holds the file, so the import never needs room for more than its largest
        /// file. Needs a signed-in session. A run that loses its connection pauses; the same
        /// command goes on from there
        #[arg(long, conflicts_with_all = ["push", "staged"])]
        stream: bool,
        /// Write every stage of every imported file to this new file, one JSON object per line:
        /// the asset, the stage, and microseconds since the run began. No file name is written
        #[arg(long, value_name = "FILE")]
        stage_log: Option<PathBuf>,
        /// How progress is told on stderr
        #[arg(long, value_enum, value_name = "HOW", default_value_t)]
        progress: ProgressArg,
        /// Print the run as one JSON document on stdout: the totals, including how many
        /// originals arrived without derivatives and why, and each file's outcome. Not combined
        /// with `--push`; run `capsule push --json` for the push report
        #[arg(long, conflicts_with = "push")]
        json: bool,
    },
    /// See what earlier imports did: which file became which photo. Asks no server
    Imports {
        #[command(subcommand)]
        command: ImportsCommands,
    },
    /// Find cameras on the network, import straight from one over PTP/IP, and manage the
    /// identity cameras pair with
    Camera {
        #[command(subcommand)]
        command: CameraCommands,
    },
    /// Upload a local Capsule library to the server. An asset handed to another device with
    /// `capsule peer delegate` is left to that device while its hand-off is open
    Push {
        /// Path to the Capsule library to push
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so pushes
        /// work in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Report what would be uploaded without opening a single upload session
        #[arg(long)]
        dry_run: bool,
        /// Re-drive every blob regardless of what the server already holds
        #[arg(long)]
        force: bool,
        /// Open the tier sessions in ladder order (index → preview → original), gating
        /// the above-index tiers on the connection class, instead of opening all eagerly
        #[arg(long)]
        staged: bool,
        /// Push only this asset (repeatable); every asset in the library when omitted. Retries
        /// the assets a run reported failed without re-importing them or re-checking the ones
        /// that reached custody
        #[arg(long, value_name = "ASSET_ID")]
        asset: Vec<Uuid>,
        /// Print the run as one JSON document on stdout: the totals and each asset's outcome
        /// (verified, failed with its error, delegated to another device, or planned on a dry
        /// run)
        #[arg(long)]
        json: bool,
        /// Send previews and originals over this connection whatever it costs, this once. Without
        /// it they wait on a metered or data-saving connection, unless 'capsule network set
        /// backup' allows them. Low power and heat still hold them back
        #[arg(long)]
        spend_data: bool,
        #[command(flatten)]
        path: PathArgs,
    },
    /// Download originals from the server into a folder and verify them byte for byte
    ///
    /// Before: sign in with 'capsule auth login', and have a library of the account. On a new
    /// machine 'capsule auth recover' makes one. After: nothing. The files are complete, and the
    /// library is left as it was; 'capsule sync --library' is what fills the library itself.
    ///
    /// Each file is named by its asset id and the usual extension of its type, so a '.jpg' comes
    /// back as '.jpeg'. For the name a photo was imported under, run 'capsule sync --library' and
    /// then 'capsule export', which uses that name where one was recorded.
    Restore {
        /// Path to the Capsule library whose album keys open the originals
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Directory the originals are written to, one file per asset named by its id; an
        /// interrupted run resumes from what it left there
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        /// Restore only the assets of this album
        #[arg(long, value_name = "ALBUM_ID", conflicts_with = "asset")]
        album: Option<Uuid>,
        /// Restore only this asset
        #[arg(long, value_name = "ASSET_ID")]
        asset: Option<Uuid>,
        /// Read the library passphrase from stdin instead of prompting, so restores
        /// work in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the totals and each asset's outcome
        /// (restored, already present, or failed with its error)
        #[arg(long)]
        json: bool,
    },
    /// Ask the server whether it durably holds this library's originals, and keep its signed
    /// answer as evidence
    Verify {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Verify only this asset (repeatable); every asset in the library when omitted
        #[arg(long, value_name = "ASSET_ID")]
        asset: Vec<Uuid>,
        /// Ask for the server's signed verdict, check it under the server's attestation key,
        /// and keep it in the library beside each asset's custody receipts
        #[arg(long)]
        signed: bool,
        /// Have the server re-hash the stored bytes rather than only check they are present;
        /// spends the account's deep-verify budget
        #[arg(long)]
        deep: bool,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the totals and each asset's verdict
        /// (durable, not durable, or failed with its error)
        #[arg(long)]
        json: bool,
    },
    /// Review a local library: flag assets, filter by flag, sweep rejects to trash
    ///
    /// `pick` means reviewed and kept, `reject` means to the trash, and a photo that is `neutral` has
    /// no flag and is still to review. --flag marks many photos at once: those of an album, a
    /// search, a range of days or an import run. It marks only photos without a flag, unless you
    /// add --overwrite. A photo named with --pick, --neutral or --reject gets that flag instead,
    /// whatever it has now and without --overwrite. Flags are written in batches, so a run that was
    /// cut off is finished by running it again.
    Cull {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so culling
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// The flag for the photos that --asset, --album, --search, --import-run, --from and --to
        /// choose
        #[arg(long, value_name = "FLAG", requires = "what")]
        flag: Option<CullFlagArg>,
        #[command(flatten)]
        what: CullWhatArgs,
        /// Let --flag replace a flag a photo has already
        #[arg(long, requires = "flag")]
        overwrite: bool,
        /// Show what would be flagged and what --sweep would move to the trash, and change nothing
        #[arg(long)]
        dry_run: bool,
        /// Go on although more than 200 photos would change
        #[arg(long)]
        confirm_many: bool,
        /// Flag an asset as a keeper (repeatable)
        #[arg(long, value_name = "ASSET_ID")]
        pick: Vec<Uuid>,
        /// Clear an asset's flag back to the never-flagged default (repeatable)
        #[arg(long, value_name = "ASSET_ID")]
        neutral: Vec<Uuid>,
        /// Flag an asset for rejection (repeatable)
        #[arg(long, value_name = "ASSET_ID")]
        reject: Vec<Uuid>,
        /// List the assets carrying one flag instead of only counting them
        #[arg(long, value_name = "FLAG")]
        filter: Option<CullFlagArg>,
        /// Move every rejected asset to trash. The only destructive step, and soft per
        /// retention — swept assets stay restorable until the window elapses.
        #[arg(long)]
        sweep: bool,
        /// Retention window, in days, the sweep's soft delete stamps. Without it, each album's
        /// own: 30 days, or what the album was made with
        #[arg(long, value_name = "DAYS")]
        retain_days: Option<i64>,
        /// Print the run as one JSON document on stdout: how many flags were written (`flagged`) and
        /// which (`changes`), the assets under each flag before any sweep (`picks`, `neutrals`,
        /// `rejects`), and those `swept`. With --dry-run `applied` is false, and the rest is as it
        /// would be
        #[arg(long)]
        json: bool,
    },
    /// List the trash, move assets to it, restore them from it, or empty it
    Trash {
        #[command(subcommand)]
        command: TrashCommands,
    },
    /// Show what an imported asset's signed sidecar records: caption, rating, tags, GPS, timestamps
    Show {
        /// The asset to show: its id, or a prefix of at least 8 hex characters of its SHA-256
        /// content hash — the same digest `shasum -a 256` prints for the source file
        #[arg(value_name = "ASSET")]
        asset: String,
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Show the place name resolved for this language: the same `--language` options, in the
        /// same order, as `capsule places names` was given
        #[arg(
            long = "language",
            value_name = "TAG",
            value_parser = crate::places::parse_language
        )]
        languages: Vec<String>,
        /// Print the asset as one JSON document on stdout: every sidecar field, `null` where
        /// unset, and its provenance history record by record
        #[arg(long)]
        json: bool,
    },
    /// Manage the local library
    Library {
        #[command(subcommand)]
        command: LibraryCommands,
    },
    /// Search a library by name, caption, place, date and more, on this device alone
    Search {
        #[command(subcommand)]
        command: SearchCommands,
    },
    /// Leave with your photos: write them and their metadata as ordinary files or archives
    Export {
        #[command(subcommand)]
        command: super::ExportCommands,
    },
    /// Edit photos in another program: send copies to a folder, and collect what it made
    EditFolder {
        #[command(subcommand)]
        command: super::EditFolderCommands,
    },
    /// Name the places a library's photos were taken, offline
    Places {
        #[command(subcommand)]
        command: PlacesCommands,
    },
    /// Write a library to one encrypted file, check such a file, and restore from it
    Backup {
        #[command(subcommand)]
        command: BackupCommands,
    },
    /// Keep a library's cache within the budget the current connection class allows
    Cache {
        #[command(subcommand)]
        command: CacheCommands,
    },
    /// Show or change what may use a metered or data-saving connection
    Network {
        #[command(subcommand)]
        command: NetworkCommands,
    },
    /// Repair a local library in place, one signed correction per affected asset
    Repair {
        #[command(subcommand)]
        command: RepairCommands,
    },
    /// Add or remove a label on an asset, a region of one, a stack or an album
    Label {
        #[command(subcommand)]
        command: LabelCommands,
    },
    /// Mark or delete a circle or rectangle region on an asset
    Region {
        #[command(subcommand)]
        command: RegionCommands,
    },
    /// Correct an asset's capture time or location; the original's value is always kept
    Edit {
        #[command(subcommand)]
        command: EditCommands,
    },
    /// Change recorded metadata of many assets at once
    Metadata {
        #[command(subcommand)]
        command: MetadataCommands,
    },
    /// Issue and revoke view-only share links on the server
    Share {
        #[command(subcommand)]
        command: ShareCommands,
    },
    /// Take files from people without an account, through upload links
    Drop {
        #[command(subcommand)]
        command: DropCommands,
    },
    /// Follow albums whose home is another server: subscribe with the capability a share
    /// invite carried, list what this account follows, and unsubscribe
    Federation {
        #[command(subcommand)]
        command: FederationCommands,
    },
    /// Hand uploads to another device of this account, or upload ones handed to this device
    Peer {
        #[command(subcommand)]
        command: PeerCommands,
    },
    /// Run the offline end-to-end data-plane showcase (real cryptography, no network)
    Demo {
        /// Working directory for the demo libraries (a temp dir is used if omitted)
        #[arg(long, value_name = "PATH")]
        workdir: Option<PathBuf>,
        /// A real image/file to import (a small synthetic file is used if omitted)
        #[arg(long, value_name = "PATH")]
        image: Option<PathBuf>,
        /// Print the outcome as one JSON document on stdout; the steps go to stderr
        #[arg(long)]
        json: bool,
    },
    /// Sync local and remote data
    #[command(args_conflicts_with_subcommands = true)]
    Sync {
        #[command(subcommand)]
        command: Option<SyncCommands>,
        /// Discard the saved cursor and re-drain the feed from the start. The per-album
        /// anti-rewind floor still applies, so this cannot resurrect stale entries.
        #[arg(long)]
        force: bool,
        /// Perform a dry run without making changes
        #[arg(long)]
        dry_run: bool,
        /// The library to bring up to date. Its keys verify what the server sends. It then takes in
        /// what your other devices added, edited, deleted and restored, and downloads the originals
        /// it lacks. Without it nothing can be verified, so new entries are kept and not listed. When the server has rebuilt this library's index,
        /// the sync also runs `capsule sync reannounce` with it
        #[arg(long, value_name = "PATH")]
        library: Option<PathBuf>,
        /// Read the library passphrase from stdin instead of prompting (with `--library`)
        #[arg(long, requires = "library")]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: how many changes were applied across
        /// how many albums and pages, which assets did not verify and why, what was brought into the
        /// library and what waits or failed, whether the server had rebuilt the index, and the re-announce report when `--library` ran one
        #[arg(long)]
        json: bool,
    },
    /// Show current status, and what needs your attention: a stale sync, a due check of the
    /// recovery secret, storage that is filling up, a quarantine, and files that guests sent.
    /// Exits 9 when something does
    Status {
        /// Path to a Capsule library, to check what only it can tell: the sync, the recovery
        /// secret and the quarantine
        #[arg(long, value_name = "PATH")]
        library: Option<PathBuf>,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long, requires = "library")]
        passphrase_stdin: bool,
        /// Print the status as one JSON document on stdout: the session, the directories, the
        /// server's answer, the local store, and under `alerts` each condition by its class and
        /// the classes that could not be checked
        #[arg(long)]
        json: bool,
    },
    /// Say what is wrong with a library and its account, who has to act on it and what to run.
    /// Repairs nothing. Exits 0 when nothing needs anybody, 1 on a finding, 2 when it was called
    /// wrongly, and 3 when nothing was found but a check could not run or was cut short
    Doctor {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Also hash originals against their signed digests until the budget is spent, and compare
        /// capture times with the originals' own
        #[arg(long)]
        deep: bool,
        /// The most bytes of originals `--deep` hashes (default 1 GiB)
        #[arg(long, value_name = "BYTES", requires = "deep")]
        budget: Option<u64>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the report as one JSON document on stdout: each check with its status and counts,
        /// each finding with its code, class, subject, evidence and command, and whether every
        /// check completed
        #[arg(long)]
        json: bool,
    },
    /// Show how the server signs people in: its identity provider, and whether it accepts
    /// passwords, from its public server-info record
    ServerInfo {
        /// Print the record as one JSON document on stdout: the server's id, whether it has an
        /// identity provider (`oidc`) and whether it refuses passwords (`password_disabled`)
        #[arg(long)]
        json: bool,
    },
    /// Print what the client is doing, for developers: the path it sees, what waits on it and why,
    /// each server's protocol window, and what was transferred. Sends nothing
    Diagnostics {
        /// Read the server's public record first, so its protocol window is shown
        #[arg(long)]
        ask_server: bool,
        #[command(flatten)]
        path: PathArgs,
        /// Print the snapshot as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Say what reads HEIC photos on this computer: the graphics card, or the FFmpeg library
    ///
    /// Capsule reads them with a decoder of the system and has none of its own. A container, such as a
    /// toolbox, has other libraries than the computer it runs on, so run this where Capsule runs. No
    /// library is needed. Exits non-zero when FILE could not be read.
    Decoders {
        /// Also read this photo, as an import would, and say how long it took
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,
        /// Print what was found as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Say which files Capsule makes previews of, which it cannot decode here, and which it does not
    /// recognise
    ///
    /// Looks at the start of each file and imports nothing. No library is needed, and nothing is
    /// compared, so it is much faster than `capsule import --dry-run`. Exits non-zero when a file could
    /// not be read.
    Inspect {
        /// File or folder to look at. Repeatable
        #[arg(required = true, value_name = "PATH", num_args = 1..)]
        paths: Vec<PathBuf>,
        /// Leave out what matches this pattern, as `capsule import --exclude` does. Repeatable
        #[arg(long, value_name = "GLOB")]
        exclude: Vec<String>,
        /// Read every photo and video whole and decode the photos. It finds those that are damaged or in
        /// a variant that is not decoded, and takes about as long as an import
        #[arg(long)]
        decode: bool,
        /// Name every file that would have no preview, and not only the first of each format
        #[arg(long)]
        all: bool,
        /// How progress is told on stderr
        #[arg(long, value_enum, value_name = "HOW", default_value_t)]
        progress: ProgressArg,
        /// Print one JSON document on stdout, with every file
        #[arg(long)]
        json: bool,
    },
    /// List the keys the server signs its receipts with, and which of them a library trusts. A
    /// new key is trusted by itself when the one before it signed it in
    ServerKeys {
        /// Path to the Capsule library whose trust is shown
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Trust this published key although no trusted key signed it in. Compare the id with the
        /// one the server's operator gives you first
        #[arg(long, value_name = "KEY_ID")]
        trust: Option<String>,
        /// Print the keys as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Print the address of the documentation for this version of Capsule
    Docs {
        /// Print the address as one JSON document on stdout: this build's version and the
        /// documentation's `url`
        #[arg(long)]
        json: bool,
    },
    /// List the assets the sync feed has delivered
    List {
        /// Include assets the server has tombstoned (deleted) as well as live ones.
        #[arg(long)]
        include_deleted: bool,
        /// Print the assets as one JSON document on stdout, and the entries of the feed that are
        /// not settled
        #[arg(long)]
        json: bool,
    },
    /// Match metadata for current file
    Match {
        /// Path to the file to match metadata for
        path: PathBuf,
        /// Print the metadata as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Delete the CLI's own directories: its configuration with the session, its data and its cache.
    /// Libraries are never touched
    Reset {
        /// Reset configuration
        #[arg(long)]
        config: bool,
        /// Reset data directory
        #[arg(long)]
        data: bool,
        /// Reset cache directory
        #[arg(long)]
        cache: bool,
        /// Reset all data
        #[arg(long)]
        all: bool,
        /// Delete without asking, for a script
        #[arg(long)]
        yes: bool,
        /// Print the run as one JSON document on stdout: each directory with its `path`, its
        /// `outcome` (`removed`, `absent`, `kept` or `failed`) and the `error`
        #[arg(long)]
        json: bool,
    },
}

/// Every one reads the record this library keeps of its imports. The record is on this computer
/// alone: it is never uploaded, and `capsule backup` leaves it out.
#[derive(Subcommand, Debug)]
pub(crate) enum ImportsCommands {
    /// List the import runs, oldest first, with how many files had each outcome
    List {
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Show one run and every file it came to
    Show {
        /// The run, as `capsule imports list` names it
        #[arg(value_name = "RUN_ID")]
        run: Uuid,
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Print the report of a run again, with every file by name
    ///
    /// An import keeps its report in the library when it ends, also when Ctrl-C stopped it. One that
    /// was killed has none, and `capsule imports show` lists the files it came to.
    Report {
        /// The run, as `capsule imports list` names it. The last one that has a report, if none is
        /// named
        #[arg(value_name = "RUN_ID")]
        run: Option<Uuid>,
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Find the asset a source file became, in every run that came to it.
    ///
    /// The path is compared as it was recorded: absolute, and with no link followed. The file need
    /// not be there any more.
    Find {
        /// Where the file was when it was imported. Repeatable
        #[arg(required = true, value_name = "PATH", num_args = 1..)]
        paths: Vec<PathBuf>,
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Find every source file that had the bytes of an asset, duplicates included
    Paths {
        /// The asset. Repeatable
        #[arg(required = true, value_name = "ASSET_ID", num_args = 1..)]
        assets: Vec<Uuid>,
        #[command(flatten)]
        args: AlbumArgs,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum TrashCommands {
    /// List what is in the trash, most recently deleted first, with the space each asset takes.
    /// Asks no server.
    ///
    /// The size is what purging the asset alone would free: a file that another asset uses too is
    /// not counted. With `--json`, `retention_until` is the end of the window the delete signed, and
    /// `restorable` says whether it is still open by this computer's clock.
    List {
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Delete everything in the trash for good, from this library. Asks no server.
    ///
    /// It names the number of assets and the space they take, and asks first. What it deletes cannot
    /// be restored from this library, whatever is left of its retention window. A snapshot of the
    /// file system, or a source file that was cloned at import, can keep the space in use. If the
    /// library is on a server, `capsule push` sends the change, and the server frees its own copy
    /// once its minimum time has passed.
    ///
    /// A photo from a newer version of Capsule is kept.
    Empty {
        /// Print what would be deleted, and delete nothing
        #[arg(long)]
        dry_run: bool,
        /// Delete without asking, for a script
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        args: AlbumArgs,
    },
    /// Move assets to the trash: sign a delete carrying a retention window and send it to the
    /// server. Soft: each asset stays restorable until its window elapses. With no account signed
    /// in, it is done in the library alone
    Delete {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The asset to move to the trash (repeatable)
        #[arg(long, value_name = "ASSET_ID", required = true)]
        asset: Vec<Uuid>,
        /// Retention window, in days, a fresh delete signs. An asset already in the trash
        /// (for example by `capsule cull --sweep`) is resent with the window it was deleted
        /// with; `--json` reports that window as `retention_until`. Without it, the album's own:
        /// 30 days, or what the album was made with.
        #[arg(long, value_name = "DAYS")]
        retain_days: Option<i64>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the totals and each asset's outcome
        /// (applied, held, local when no account is signed in, or failed with a stable kind and the
        /// server's code)
        #[arg(long)]
        json: bool,
    },
    /// Restore assets from the trash: sign a trash-restore and send it to the server. An asset
    /// whose retention window has closed cannot be restored, and is not retried. With no account
    /// signed in, it is done in the library alone
    Restore {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The asset to restore (repeatable)
        #[arg(long, value_name = "ASSET_ID", required = true)]
        asset: Vec<Uuid>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the totals and each asset's outcome
        /// (applied, held, local when no account is signed in, or failed with a stable kind such as
        /// `retention_elapsed`, the server's code and the retention floor)
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum SyncCommands {
    /// Drop an entry of the feed that is held because nothing can verify it, such as one that
    /// claims to be from a newer version of Capsule and that no version reads. Local only: what
    /// verified is never dropped, and an entry the server serves again is held again. While an entry
    /// from a newer version is held, its photo cannot be edited or purged here. Dropping the last
    /// one allows both again, unless the library itself holds files of the photo from a newer
    /// version
    Forget {
        /// The asset the entry is of, as `capsule sync` and `capsule list` print it
        #[arg(value_name = "ASSET")]
        asset: String,
        /// The entry to drop, by the hash `capsule sync --json` gives; needed only when the asset
        /// has several
        #[arg(long, value_name = "HASH")]
        entry: Option<String>,
        /// Print the dropped entry as one JSON document on stdout: its asset, hash, reason and
        /// detail, how many entries of the asset are still held, and how many of those a newer
        /// version made
        #[arg(long)]
        json: bool,
    },
    /// Give the server back the signed manifests this library holds and its feed no longer
    /// lists, after it rebuilt this library's index. Manifests only: no bytes are uploaded
    Reannounce {
        /// Path to the Capsule library whose manifests are re-announced
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Report what would be re-announced without sending anything
        #[arg(long)]
        dry_run: bool,
        /// Print the run as one JSON document on stdout: the totals and each asset's answer
        /// (restored, already indexed, missing blobs, refused, or planned on a dry run)
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum CameraCommands {
    /// Copy every object off a camera into the library: each is received and hash-checked into
    /// a staging area under the library, then imported like a card reader's files. Nothing on
    /// the camera is changed, and an interrupted run resumes where it stopped
    Import {
        /// The camera's address on the network, as HOST or HOST:PORT (port 15740 when omitted);
        /// the camera shows it on its Wi-Fi or "Remote/PC connection" screen. Without it, the
        /// one camera `capsule camera discover` finds is used, and none or several refuse the run
        #[arg(long, value_name = "HOST[:PORT]")]
        address: Option<String>,
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so imports
        /// work in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the camera, the identity presented to
        /// it, every object received or left on the camera and why, and the import's report
        #[arg(long)]
        json: bool,
    },
    /// List the cameras on the local network that offer PTP/IP, by browsing DNS-SD `_ptp._tcp`
    /// for a bounded window
    Discover {
        /// How long to listen for cameras, in seconds
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = crate::camera_discovery::DEFAULT_WINDOW_SECS,
            value_parser = clap::value_parser!(u64).range(1..=crate::camera_discovery::MAX_WINDOW_SECS),
        )]
        timeout: u64,
        /// Print what answered as one JSON document on stdout: the service type browsed, the
        /// window, and each camera's name, host, address and port
        #[arg(long)]
        json: bool,
    },
    /// Show the identity this client presents to cameras, creating it on first use. A camera
    /// that pairs remembers it, so it stays the same across runs
    Identity {
        /// Rename the identity; the camera-facing GUID is kept, so paired cameras still
        /// recognise this client
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Print the identity as one JSON document on stdout: its GUID and name, and whether
        /// this run created it
        #[arg(long)]
        json: bool,
    },
}

/// The library a search runs in, and how to print the result.
#[derive(clap::Args, Debug)]
pub(crate) struct SearchArgs {
    /// Path to the Capsule library
    #[arg(long, value_name = "PATH")]
    pub(crate) library: PathBuf,
    /// Search inside this view and not in the library
    #[arg(long, value_name = "VIEW")]
    pub(crate) view: Option<GatedViewArg>,
    /// Read the library passphrase from stdin instead of prompting, so the command
    /// works in scripts and CI where there is no terminal.
    #[arg(long)]
    pub(crate) passphrase_stdin: bool,
    /// Print the result as one JSON document on stdout
    #[arg(long)]
    pub(crate) json: bool,
}

/// A view that is searched only when asked for.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatedViewArg {
    /// The hidden photos.
    Hidden,
    /// The trash.
    Trash,
}

impl From<GatedViewArg> for capsule_library::library::GatedView {
    fn from(view: GatedViewArg) -> Self {
        match view {
            GatedViewArg::Hidden => Self::Hidden,
            GatedViewArg::Trash => Self::RecentlyDeleted,
        }
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum SearchCommands {
    /// List the photos a query matches, best first and then newest first, for example
    /// `beach -#work after:2024 is:pick`
    Query {
        /// The query. An empty one matches every photo
        #[arg(value_name = "QUERY", allow_hyphen_values = true)]
        query: String,
        /// The most photos to list; `total` still counts them all
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
        /// Look a place up by its name in this language, as a BCP-47 tag. Repeat it for more
        #[arg(
            long = "language",
            value_name = "TAG",
            value_parser = crate::places::parse_language
        )]
        languages: Vec<String>,
        #[command(flatten)]
        args: SearchArgs,
    },
    /// Suggest the labels, places, albums, cameras and lenses a text may be the start of,
    /// typing errors included
    Suggest {
        /// The first letters
        #[arg(value_name = "TEXT", allow_hyphen_values = true)]
        text: String,
        /// The most names to list
        #[arg(long, value_name = "N", default_value_t = 10)]
        limit: usize,
        #[command(flatten)]
        args: SearchArgs,
    },
    /// Print how a query is read and what would run, without running it
    Explain {
        /// The query
        #[arg(value_name = "QUERY", allow_hyphen_values = true)]
        query: String,
        /// Look a place up by its name in this language, as a BCP-47 tag. Repeat it for more
        #[arg(
            long = "language",
            value_name = "TAG",
            value_parser = crate::places::parse_language
        )]
        languages: Vec<String>,
        #[command(flatten)]
        args: SearchArgs,
    },
    /// List the latest searches, newest first. They are kept on this device only
    Recent {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the result as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Forget the latest searches
    Clear {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the result as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum PlacesCommands {
    /// Look up the name of every place that has none yet, on this device and without a network.
    /// `capsule show` then prints it. An interrupted run goes on where it stopped
    Names {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// A language to name places in, as a BCP-47 tag such as `en` or `zh-Hans`, or `local`
        /// for the place's own. Repeat it for fallbacks, most wanted first; a place with no name
        /// in any of them takes its local one. English when not given
        #[arg(
            long = "language",
            value_name = "TAG",
            value_parser = crate::places::parse_language
        )]
        languages: Vec<String>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the result as one JSON document on stdout; progress goes to stderr
        #[arg(long)]
        json: bool,
    },
    /// Fetch the data that names cities, from placewise's public mirrors. It covers the whole
    /// world with its larger cities and its waters; `--region` adds a country in full detail.
    /// The mirrors see this machine's address and the files it asks for, and nothing of yours.
    /// An interrupted fetch goes on where it stopped
    Fetch {
        /// A country to have in full detail, as its two-letter ISO 3166-1 code, such as `CA`.
        /// Repeat it for more
        #[arg(long = "region", value_name = "CODE")]
        regions: Vec<String>,
        /// A language to have names in, besides English and each place's own. Repeat it for more
        #[arg(
            long = "language",
            value_name = "TAG",
            value_parser = crate::places::parse_language
        )]
        languages: Vec<String>,
        /// Fetch without asking. It is asked otherwise, with the size, because this machine
        /// cannot tell whether its connection is metered
        #[arg(long)]
        yes: bool,
        /// Print the result as one JSON document on stdout; needs `--yes`
        #[arg(long, requires = "yes")]
        json: bool,
    },
    /// List the sources of the place-name data on this machine, with the credit each asks for
    Credits {
        /// Print the list as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum LibraryCommands {
    /// Create a new Capsule library
    ///
    /// This asks for no passphrase. The first command that opens the library's keys, such as
    /// 'capsule import' or 'capsule auth register', has you choose one and type it twice, or takes
    /// the line that --passphrase-stdin gives it. Every later command needs the same one, and nobody
    /// can reset it.
    ///
    /// It refuses a folder that is not empty, and changes nothing in it. That is also so after this
    /// command was cut off: remove the folder, then run it again.
    Init {
        /// Directory for the new library
        path: PathBuf,
        /// Human-readable library name
        #[arg(long, default_value = "My Library")]
        name: String,
        /// Print the new library as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Show library information
    Info {
        /// Path to the library
        path: PathBuf,
        /// Print the information as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Rebuild the SQLite index from sidecar files
    Rebuild {
        /// Path to the library
        path: PathBuf,
        /// How progress is told on stderr
        #[arg(long, value_enum, value_name = "HOW", default_value_t)]
        progress: ProgressArg,
        /// Print the outcome as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Write the library's config again when it is lost or damaged
    ///
    /// '.library/config.cbor' holds the library's name, and when it was last opened and scrubbed.
    /// Without it no command opens the library, though no photo and no key is in it. This writes a
    /// new one and changes nothing else. A config that is sound, or that a newer Capsule wrote, stays
    /// as it is, and the command fails.
    RepairConfig {
        /// Path to the library
        path: PathBuf,
        /// The library's name. Its folder's name by default
        #[arg(long)]
        name: Option<String>,
        /// Print the outcome as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Let this computer open a library without its passphrase
    ///
    /// The key store of the system, such as GNOME Keyring or KWallet, then holds a key that opens the
    /// library, and never the passphrase. Any program you run on this computer, and anyone who can
    /// sign in as you, could then open this library. Hidden photos and the trash still ask for the
    /// passphrase, and so does 'capsule auth rotate-keys'. The library is known by its id, so it can be
    /// moved. Keep the passphrase: another computer needs it.
    Remember {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the library as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Delete what this computer remembers of a library, which then asks for its passphrase again
    ///
    /// Whoever took the key before can still open the library with it. 'capsule auth rotate-keys' ends
    /// that.
    Forget {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH", required_unless_present = "id")]
        library: Option<PathBuf>,
        /// The library's id from 'capsule library remembered', for one that is not here any more
        #[arg(long, value_name = "ID", conflicts_with = "library")]
        id: Option<Uuid>,
        /// Print the outcome as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// List the libraries this computer remembers
    Remembered {
        /// Print the list as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// List the libraries that the app opened on this computer, the last one first
    ///
    /// The app offers them on its first page. The list has the folder and the id of each, and whoever
    /// can read your files can read it. It opens nothing by itself: what this computer remembers is
    /// listed by 'capsule library remembered'. With one of the flags the list is changed and then
    /// shown. No library is touched.
    Recent {
        /// Take the library with this id off the list
        #[arg(long, value_name = "ID", group = "change")]
        remove: Option<Uuid>,
        /// Take every library off the list
        #[arg(long, group = "change")]
        clear: bool,
        /// Whether a list is kept. With 'off' the one there is goes, and none is made
        #[arg(long, value_enum, value_name = "SWITCH", group = "change")]
        keep: Option<SwitchArg>,
        /// Whether the app opens the last library when it starts. It is off until you choose it
        #[arg(long, value_enum, value_name = "SWITCH", group = "change")]
        open_last: Option<SwitchArg>,
        /// Print the list as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Check every asset's files for damage, and with --repair put back what can be
    ///
    /// A damaged sidecar is made again from its sealed metadata. A lost or damaged original is looked
    /// for by its content: under another name in the library, then in the folder of --from, then on
    /// the server. Damaged files are moved to quarantine, and nothing is deleted or replaced. Files in
    /// the media folder that belong to nothing are listed and stay. Exits non-zero while damage is left.
    Check {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Also hash every original against its signed digest, which reads the whole library
        #[arg(long)]
        content: bool,
        /// Repair what is found. Without this flag nothing is changed
        #[arg(long)]
        repair: bool,
        /// With --repair, look for lost and damaged originals in this folder too, whatever they are
        /// called there, and copy them in. The folder is only read
        #[arg(long, value_name = "DIR", requires = "repair")]
        from: Option<PathBuf>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// How progress is told on stderr
        #[arg(long, value_enum, value_name = "HOW", default_value_t)]
        progress: ProgressArg,
        /// Print the report as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Make the thumbnails and previews the library does not have yet
    ///
    /// An import makes both for each photo, and leaves the preview to this command only with
    /// `--no-previews`. It also makes what could not be written then, and what an older version could
    /// not make, such as those of a photo in a format it did not read. What
    /// exists is not made again. It uses all cores. Ctrl-C stops it, and the next run goes on from
    /// there. Exits non-zero when a photo could not be done, or not in full.
    Previews {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// How progress is told on stderr
        #[arg(long, value_enum, value_name = "HOW", default_value_t)]
        progress: ProgressArg,
        /// Print the report as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// List the damaged files set aside, with the reason and where each one is, or delete one
    /// for good
    Quarantine {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Delete this entry for good
        #[arg(long, value_name = "ID")]
        discard: Option<Uuid>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print what is held as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// List a library's timeline, albums or stacks, as the TUI's library browser shows them
    List {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Which view to list
        #[arg(long, value_name = "VIEW", default_value = "timeline")]
        view: LibraryViewArg,
        /// List only timeline assets taken within a distance of a WGS-84 point: metres, or with
        /// an `m` or `km` suffix (e.g. `48.8584,2.2945,5km`). With `--bbox`, both must match
        #[arg(
            long,
            value_name = "LAT,LON,DIST",
            value_parser = crate::place::parse_near,
            allow_hyphen_values = true
        )]
        near: Option<GeoDisc>,
        /// List only timeline assets taken inside a box of WGS-84 degrees: south, west, north,
        /// east. West greater than east crosses the antimeridian
        #[arg(
            long,
            value_name = "S,W,N,E",
            value_parser = crate::place::parse_bbox,
            allow_hyphen_values = true
        )]
        bbox: Option<GeoBox>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the view as one JSON document on stdout: the timeline's assets, every album
        /// with its labels and assets, or every stack with its labels and members
        #[arg(long)]
        json: bool,
    },
}

/// A library browser view as a command-line value (`--view albums`). Maps onto the catalogue's
/// `ListView`; kept separate so the argument surface owns its own spelling.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LibraryViewArg {
    /// The assets in timeline order, newest first: not in trash, not hidden, one per stack.
    Timeline,
    /// Every album, with its labels and the assets it lists.
    Albums,
    /// Every stack, with its labels and its members.
    Stacks,
}

impl From<LibraryViewArg> for crate::tui::library::catalogue::ListView {
    fn from(view: LibraryViewArg) -> Self {
        match view {
            LibraryViewArg::Timeline => Self::Timeline,
            LibraryViewArg::Albums => Self::Albums,
            LibraryViewArg::Stacks => Self::Stacks,
        }
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum CacheCommands {
    /// Evict cached thumbnails, previews and fetched originals, least recently viewed first,
    /// until the cache fits the budget the current connection class allows. Pinned
    /// representations, device-owned originals and the library's own media are never evicted.
    Sweep {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Print the run as one JSON document on stdout: the plan it ran under and each
        /// evicted representation
        #[arg(long)]
        json: bool,
    },
    /// Fetch originals that are not on this device, such as those a sweep evicted, and put each
    /// back in the library once it verifies. A backup needs every original present. A later
    /// sweep may evict them again. Exits non-zero when any original asked for is still absent
    Fetch {
        /// The assets to fetch the originals of; every absent original when none is named
        #[arg(value_name = "ASSET")]
        assets: Vec<Uuid>,
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: each original asked for and where it
        /// ended up
        #[arg(long)]
        json: bool,
        /// Fetch over a metered or data-saving connection without being asked. Without it a
        /// terminal asks, and a run with no terminal fetches nothing and says so
        #[arg(long)]
        spend_data: bool,
        #[command(flatten)]
        path: PathArgs,
    },
    /// Show the cache budget for the current connection class, or change the base budget
    /// every class scales from (2 GiB unless set)
    Budget {
        /// Store this many bytes as the base budget
        #[arg(long, value_name = "BYTES", conflicts_with = "reset")]
        set: Option<u64>,
        /// Clear the stored base budget, returning to the 2 GiB default
        #[arg(long)]
        reset: bool,
        /// Print the plan as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
}

/// What every `capsule backup` command is given.
#[derive(Args, Debug)]
pub(crate) struct BackupArgs {
    /// The backup file
    #[arg(value_name = "FILE")]
    pub(crate) file: PathBuf,
    /// Path to the Capsule library
    #[arg(long, value_name = "PATH")]
    pub(crate) library: PathBuf,
    /// Read the library passphrase from stdin instead of prompting, so the command
    /// works in scripts and CI where there is no terminal.
    #[arg(long)]
    pub(crate) passphrase_stdin: bool,
    /// Read the recovery secret from stdin, on the line after the library passphrase when that is
    /// read from there too
    #[arg(long)]
    pub(crate) recovery_secret_stdin: bool,
    /// Print the outcome as one JSON document on stdout
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Subcommand, Debug)]
pub(crate) enum BackupCommands {
    /// Write every photo of a library, with its keys and history, to one file that only your
    /// recovery secret opens. Takes the recovery secret in force, and writes nothing when an
    /// original is not on this device
    Export(BackupArgs),
    /// Check that a backup file is whole, that every original in it decrypts, and that the metadata
    /// and history of each photo not in the library verify. Changes nothing
    Verify(BackupArgs),
    /// Say what restoring a backup file would do with each photo in it, and with --commit do it. A
    /// photo the library already holds is never changed
    ///
    /// Each photo left as it is, refused, or restored without its metadata is named with the
    /// reason. With --json, `photos` has every photo and its `outcome`: `added`,
    /// `added_without_metadata`, `held`, `older`, `newer`, `divergent`, `purged` or `refused`.
    /// `older` and `newer` say how the copy in the file compares with the one in the library.
    Restore {
        #[command(flatten)]
        args: BackupArgs,
        /// Write the photos. Without this flag nothing is changed.
        #[arg(long)]
        commit: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum RepairCommands {
    /// Re-read each original's EXIF capture time and report every asset whose signed capture
    /// timestamp disagrees with it; with --apply, correct each one as a signed metadata update
    CaptureTime {
        #[command(flatten)]
        args: RepairArgs,
        /// Print the run as one JSON document on stdout: each `affected` asset with the recorded and
        /// the recovered time, those `corrected`, `unreadable` or `in_trash`, and the other counts
        #[arg(long)]
        json: bool,
    },
    /// Read the codec, frame rate and duration of each video that an earlier version imported without
    /// them; with --apply, record them as a signed metadata update that changes nothing else
    VideoInfo {
        #[command(flatten)]
        args: RepairArgs,
        /// Print the run as one JSON document on stdout: each `affected` video with what its original
        /// says, those `corrected`, `refused`, `unreadable`, `not_on_device`, `from_guest` or
        /// `in_trash`, and the other counts
        #[arg(long)]
        json: bool,
    },
}

/// What every `capsule repair` pass takes.
#[derive(Args, Debug)]
pub(crate) struct RepairArgs {
    /// Path to the Capsule library
    #[arg(long, value_name = "PATH")]
    pub library: PathBuf,
    /// Read the library passphrase from stdin instead of prompting, so the command
    /// works in scripts and CI where there is no terminal.
    #[arg(long)]
    pub passphrase_stdin: bool,
    /// Write the corrections. Without this flag the pass only reports what it would
    /// change; each correction is an irreversible signed record on the asset's chain.
    #[arg(long)]
    pub apply: bool,
    /// Correct at most this many affected assets in one --apply run (the report still
    /// covers the whole library); only meaningful with --apply
    #[arg(long, value_name = "COUNT", value_parser = clap::value_parser!(u64).range(1..))]
    pub limit: Option<u64>,
}

/// What the path costs, as `--path-cost` spells it.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathCostArg {
    /// Bulk transfer is acceptable.
    Unmetered,
    /// A byte-counted link: the preview and original tiers wait.
    Metered,
    /// The OS data saver is on: the preview and original tiers wait.
    Constrained,
}

/// The interface the path runs over, as `--path-interface` spells it.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathInterfaceArg {
    /// Ethernet or another wired link.
    Wired,
    /// Wi-Fi.
    Wifi,
    /// A cellular radio.
    Cellular,
    /// Anything else, or unknown.
    Other,
}

/// The power source, as `--power` spells it.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PowerArg {
    /// On external power.
    External,
    /// On battery.
    Battery,
    /// On battery in low-power mode: the bulk tiers wait, on one session.
    LowPower,
}

/// The thermal state, as `--thermal` spells it.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThermalArg {
    /// No thermal pressure.
    Nominal,
    /// Slightly elevated.
    Fair,
    /// High: the bulk tiers wait, on one session.
    Serious,
    /// Critical: nothing is sent.
    Critical,
}

/// What `capsule network` shows and changes.
#[derive(Subcommand, Debug)]
pub(crate) enum NetworkCommands {
    /// Show what each kind of request may do on a metered connection and with the data saver on
    Policy {
        /// Print the rules as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Change what one kind of request may do. Setting the default again undoes a change
    Set {
        /// The kind of request
        #[arg(value_enum, value_name = "CLASS")]
        class: RequestClassArg,
        /// The kind of connection
        #[arg(value_enum, value_name = "COST")]
        cost: CostArg,
        /// What it may do: `deny` keeps background work waiting and refuses the rest
        #[arg(value_enum, value_name = "RULE")]
        rule: RuleArg,
        /// Print the rules afterwards as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
}

/// A kind of request, as the CLI spells it.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum RequestClassArg {
    /// Sign-in, the feed, and every control operation
    Interactive,
    /// The records and thumbnails that publish an asset
    Index,
    /// Thumbnails in view
    Thumbnail,
    /// Previews in view
    Preview,
    /// Originals you ask for
    Original,
    /// What you may look at later
    Prefetch,
    /// Checking many blobs against the server
    Reconciliation,
    /// Sending previews and originals
    Backup,
}

/// A kind of connection that costs something, as the CLI spells it.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum CostArg {
    /// Counted or billed
    Metered,
    /// The system's data saver is on
    DataSaver,
}

/// A rule, as the CLI spells it.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum RuleArg {
    /// Send it
    Allow,
    /// Ask first; the rule for `backup` holds it instead, until `capsule push --spend-data`
    Ask,
    /// Do not send it
    Deny,
}

/// The path a transfer plans from. Each flag overrides what the desktop connection source
/// reports; an omitted flag keeps it.
#[derive(Args, Debug, Clone, Copy, Default)]
pub(crate) struct PathArgs {
    /// What the path costs; on `metered` or `constrained` the push is staged and the preview
    /// and original tiers wait, unless the rule for `backup` allows them
    #[arg(long, value_enum, value_name = "COST")]
    pub(crate) path_cost: Option<PathCostArg>,
    /// The interface the path runs over
    #[arg(long, value_enum, value_name = "INTERFACE")]
    pub(crate) path_interface: Option<PathInterfaceArg>,
    /// The power source; `low-power` holds the preview and original tiers back
    #[arg(long, value_enum, value_name = "POWER")]
    pub(crate) power: Option<PowerArg>,
    /// The thermal state; `serious` holds the preview and original tiers back, `critical` sends
    /// nothing
    #[arg(long, value_enum, value_name = "STATE")]
    pub(crate) thermal: Option<ThermalArg>,
    /// Run as a background task the OS ends this many seconds from now; under a minute holds
    /// the preview and original tiers back
    #[arg(long, value_name = "SECONDS")]
    pub(crate) background_deadline: Option<u64>,
}

impl PathArgs {
    /// The flags as the transfer plan reads them.
    pub(crate) fn flags(&self) -> crate::cache::PathFlags {
        use capsule_sdk::net::path::{PathCost, PathInterface, PowerState, ThermalState};
        crate::cache::PathFlags {
            cost: self.path_cost.map(|cost| match cost {
                PathCostArg::Unmetered => PathCost::Unmetered,
                PathCostArg::Metered => PathCost::Metered,
                PathCostArg::Constrained => PathCost::Constrained,
            }),
            interface: self.path_interface.map(|interface| match interface {
                PathInterfaceArg::Wired => PathInterface::Wired,
                PathInterfaceArg::Wifi => PathInterface::Wifi,
                PathInterfaceArg::Cellular => PathInterface::Cellular,
                PathInterfaceArg::Other => PathInterface::Other,
            }),
            power: self.power.map(|power| match power {
                PowerArg::External => PowerState::External,
                PowerArg::Battery => PowerState::Battery,
                PowerArg::LowPower => PowerState::LowPower,
            }),
            thermal: self.thermal.map(|thermal| match thermal {
                ThermalArg::Nominal => ThermalState::Nominal,
                ThermalArg::Fair => ThermalState::Fair,
                ThermalArg::Serious => ThermalState::Serious,
                ThermalArg::Critical => ThermalState::Critical,
            }),
            background_deadline: self.background_deadline.map(std::time::Duration::from_secs),
        }
    }
}

/// The library an edit opens, and how its outcome is printed: shared by every `label`,
/// `region` and `edit` subcommand.
#[derive(Args, Debug)]
pub(crate) struct EditLibraryArgs {
    /// Path to the Capsule library
    #[arg(long, value_name = "PATH")]
    pub(crate) library: PathBuf,
    /// Read the library passphrase from stdin instead of prompting, so the command
    /// works in scripts and CI where there is no terminal.
    #[arg(long)]
    pub(crate) passphrase_stdin: bool,
    /// Print what the edit did as one JSON document on stdout: the target and its labels,
    /// capture time or location afterwards
    #[arg(long)]
    pub(crate) json: bool,
}

/// What a label edit applies to: exactly one of an asset (or one of its regions), a stack or
/// an album.
#[derive(Args, Debug)]
#[group(required = true, multiple = false, id = "label_target")]
pub(crate) struct LabelTargetArgs {
    /// Label this asset: its id, or a prefix of at least 8 hex characters of its SHA-256
    /// content hash
    #[arg(long, value_name = "ASSET")]
    pub(crate) asset: Option<String>,
    /// Label this stack
    #[arg(long, value_name = "STACK_ID")]
    pub(crate) stack: Option<Uuid>,
    /// Label this album
    #[arg(long, value_name = "ALBUM_ID")]
    pub(crate) album: Option<Uuid>,
}

/// One label edit's arguments.
#[derive(Args, Debug)]
pub(crate) struct LabelArgs {
    /// The label: 1 to 256 bytes once trimmed
    #[arg(value_name = "LABEL")]
    pub(crate) label: String,
    #[command(flatten)]
    pub(crate) target: LabelTargetArgs,
    /// Label this region of the asset instead of the asset itself
    #[arg(long, value_name = "REGION_ID", requires = "asset")]
    pub(crate) region: Option<Uuid>,
    #[command(flatten)]
    pub(crate) library: EditLibraryArgs,
}

#[derive(Subcommand, Debug)]
pub(crate) enum LabelCommands {
    /// Add a label, as a signed edit
    Add(LabelArgs),
    /// Remove a label: every add of it this device has seen
    Remove(LabelArgs),
}

#[derive(Subcommand, Debug)]
pub(crate) enum RegionCommands {
    /// Mark a circle or rectangle region on an asset, in fractions of the image (display
    /// orientation), and print its id
    Add {
        /// The asset: its id, or a prefix of at least 8 hex characters of its content hash
        #[arg(long, value_name = "ASSET")]
        asset: String,
        /// A circle: centre, a fraction of width and height, and radius, a fraction of the
        /// shorter side (min(width, height))
        #[arg(
            long,
            value_name = "CX,CY,R",
            value_parser = crate::edit::parse_circle,
            conflicts_with = "rect",
            required_unless_present = "rect"
        )]
        circle: Option<capsule_core::sidecar::RegionShape>,
        /// A rectangle: top-left corner, width and height, each a fraction of the image
        #[arg(long, value_name = "X,Y,W,H", value_parser = crate::edit::parse_rect)]
        rect: Option<capsule_core::sidecar::RegionShape>,
        /// Give the region this label (repeatable)
        #[arg(long, value_name = "LABEL")]
        label: Vec<String>,
        #[command(flatten)]
        library: EditLibraryArgs,
    },
    /// Delete a region of an asset. Final: another device's edit of it does not bring it back
    Delete {
        /// The region
        #[arg(value_name = "REGION_ID")]
        region: Uuid,
        /// The asset: its id, or a prefix of at least 8 hex characters of its content hash
        #[arg(long, value_name = "ASSET")]
        asset: String,
        #[command(flatten)]
        library: EditLibraryArgs,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum MetadataCommands {
    /// Correct the capture time of many assets as one batch; each original's time is kept beside it
    Time {
        #[command(subcommand)]
        command: MetadataTimeCommands,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum MetadataTimeCommands {
    /// Move every selected asset's time by the same amount, for a camera whose clock was wrong
    Shift {
        /// How much later, or earlier with a minus: '1h 30m', '-2h', '-1d'
        #[arg(value_name = "DURATION", value_parser = crate::metadata_time::parse_shift, allow_hyphen_values = true)]
        by: jiff::SignedDuration,
        #[command(flatten)]
        run: TimeBatchArgs,
    },
    /// Keep every selected asset's wall-clock time and place it in this time zone, for a camera set
    /// to another one. A time recorded in UTC alone keeps its moment and is shown in the zone
    Zone {
        /// An offset (+09:00) or a time zone (Asia/Tokyo)
        #[arg(value_name = "ZONE", value_parser = crate::metadata_time::parse_zone, allow_hyphen_values = true)]
        zone: jiff::tz::TimeZone,
        #[command(flatten)]
        run: TimeBatchArgs,
    },
    /// Give the assets of a batch their earlier times back, as one more batch. An asset dated anew
    /// since is left alone and reported
    Undo {
        /// The batch, as its run printed it; the latest one that is not undone if left out
        #[arg(value_name = "BATCH_ID")]
        batch: Option<Uuid>,
        /// Print what would change and write nothing
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        library: EditLibraryArgs,
    },
}

/// Which assets a batch corrects, and whether it only previews.
#[derive(Args, Debug)]
#[command(group = clap::ArgGroup::new("time_selection").required(true).multiple(true).args(["asset", "album", "from", "to"]))]
pub(crate) struct TimeBatchArgs {
    /// Correct this asset: its id, or a prefix of at least 8 hex characters of its content hash.
    /// Repeat for more
    #[arg(long, value_name = "ASSET", conflicts_with_all = ["album", "from", "to"])]
    pub(crate) asset: Vec<String>,
    /// Correct the assets of this album
    #[arg(long, value_name = "ALBUM_ID")]
    pub(crate) album: Option<Uuid>,
    /// Correct the assets whose clock showed this time or later (2021-07-04 or 2021-07-04T18:30)
    #[arg(long, value_name = "TIME")]
    pub(crate) from: Option<jiff::civil::DateTime>,
    /// Correct the assets whose clock showed a time before this one
    #[arg(long, value_name = "TIME")]
    pub(crate) to: Option<jiff::civil::DateTime>,
    /// Print each asset's time before and after, and write nothing
    #[arg(long)]
    pub(crate) dry_run: bool,
    #[command(flatten)]
    pub(crate) library: EditLibraryArgs,
}

#[derive(Subcommand, Debug)]
pub(crate) enum EditCommands {
    /// Correct an asset's capture time; the original's capture time is kept beside it
    CaptureTime {
        /// The corrected instant, RFC 3339 with an offset (2021-07-04T18:30:00Z)
        #[arg(value_name = "TIME")]
        time: jiff::Timestamp,
        /// The asset: its id, or a prefix of at least 8 hex characters of its content hash
        #[arg(long, value_name = "ASSET")]
        asset: String,
        #[command(flatten)]
        library: EditLibraryArgs,
    },
    /// Correct an asset's location, or record that it has none; the original's location is
    /// kept beside it
    Location {
        /// The asset: its id, or a prefix of at least 8 hex characters of its content hash
        #[arg(long, value_name = "ASSET")]
        asset: String,
        /// Latitude, in degrees
        #[arg(
            long,
            value_name = "DEGREES",
            value_parser = crate::edit::parse_coordinate,
            allow_negative_numbers = true,
            requires = "lon",
            required_unless_present = "clear"
        )]
        lat: Option<f64>,
        /// Longitude, in degrees
        #[arg(
            long,
            value_name = "DEGREES",
            value_parser = crate::edit::parse_coordinate,
            allow_negative_numbers = true,
            requires = "lat"
        )]
        lon: Option<f64>,
        /// The datum the coordinates are in: WGS-84 or GCJ-02 (stored verbatim, never
        /// converted), or BD-09 (folded to GCJ-02 within 1 m, as BD-09 is never stored)
        #[arg(
            long,
            value_name = "DATUM",
            value_parser = crate::edit::parse_datum,
            default_value = "WGS-84"
        )]
        datum: capsule_core::domain::EntryDatum,
        /// Record that the asset has no location
        #[arg(long, conflicts_with_all = ["lat", "lon"])]
        clear: bool,
        #[command(flatten)]
        library: EditLibraryArgs,
    },
    /// Replace an asset's caption
    Caption {
        /// The caption
        #[arg(value_name = "TEXT", required_unless_present = "clear")]
        text: Option<String>,
        /// The asset: its id, or a prefix of at least 8 hex characters of its content hash
        #[arg(long, value_name = "ASSET")]
        asset: String,
        /// Take the caption away
        #[arg(long, conflicts_with = "text")]
        clear: bool,
        #[command(flatten)]
        library: EditLibraryArgs,
    },
    /// Give an asset 0 to 5 stars
    Rating {
        /// How many stars; 0 for none
        #[arg(value_name = "STARS", value_parser = clap::value_parser!(u8).range(0..=5))]
        stars: u8,
        /// The asset: its id, or a prefix of at least 8 hex characters of its content hash
        #[arg(long, value_name = "ASSET")]
        asset: String,
        #[command(flatten)]
        library: EditLibraryArgs,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum FederationCommands {
    /// Subscribe to an album on another server, so this account's server pulls it. The
    /// capability token from the share invite is read from stdin as one line, never from the
    /// command line. Posting one for an album already subscribed renews it
    Subscribe {
        /// The album's home server, which minted the capability (e.g. home.example)
        #[arg(long, value_name = "HOST")]
        issuer: String,
        /// Print the subscription as one JSON document on stdout: whether it was created, and
        /// its peer, album, scope, jti, issue, expiry and subscription instants and liveness
        #[arg(long)]
        json: bool,
    },
    /// List this account's subscriptions to albums on other servers, live or lapsed
    List {
        /// Print the subscriptions as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Stop pulling one album from another server for this account. Succeeds whether or not
    /// the album was subscribed
    Unsubscribe {
        /// The album's home server
        #[arg(value_name = "PEER")]
        peer: String,
        /// The album, as its home server names it
        #[arg(value_name = "ALBUM_ID")]
        album_id: String,
        /// Print the outcome as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// List every asset this account's server pulled for one subscription: each live asset's
    /// id, chain head, timestamp, author and size
    Assets {
        /// The album's home server
        #[arg(value_name = "PEER")]
        peer: String,
        /// The album, as its home server names it
        #[arg(value_name = "ALBUM_ID")]
        album_id: String,
        /// Print the album as one JSON document on stdout: its peer, album id and assets
        #[arg(long)]
        json: bool,
    },
    /// Fetch one pulled asset's encrypted metadata blob, byte for byte as this account's
    /// server pulled it, into a file
    Metadata {
        /// The album's home server
        #[arg(value_name = "PEER")]
        peer: String,
        /// The album, as its home server names it
        #[arg(value_name = "ALBUM_ID")]
        album_id: String,
        /// The asset, as its home server names it
        #[arg(value_name = "ASSET_ID")]
        asset_id: String,
        /// File the blob is written to, replacing any file already there
        #[arg(long, value_name = "PATH")]
        out: PathBuf,
        /// Print the outcome as one JSON document on stdout: the peer, album and asset, the
        /// blob's size and content hash, and the file it was written to
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum ShareCommands {
    /// Issue a view-only share link for an album or one asset, and print the URL to send
    Create {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Share every asset of this album that is neither in the trash nor hidden
        #[arg(
            long,
            value_name = "ALBUM_ID",
            required_unless_present = "asset",
            conflicts_with = "asset"
        )]
        album: Option<Uuid>,
        /// Share this one asset, also when it is hidden
        #[arg(long, value_name = "ASSET_ID")]
        asset: Option<Uuid>,
        /// The album's hidden photos too, in this one link
        #[arg(long, conflicts_with = "asset")]
        include_hidden: bool,
        /// When the link stops opening, as an RFC 3339 timestamp (e.g. 2026-12-31T23:59:59Z)
        #[arg(long, value_name = "TIMESTAMP")]
        expires_at: Option<String>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Protect the link with a passphrase the recipient must enter as well as open the URL
        #[arg(long)]
        protect: bool,
        /// With --protect, read the link passphrase from stdin instead of prompting (the line
        /// after the library passphrase when --passphrase-stdin is also given)
        #[arg(long, requires = "protect")]
        link_passphrase_stdin: bool,
        /// Print the issued link as one JSON document on stdout: its opaque id, URL, how many
        /// assets it covers and how many hidden photos it leaves out, whether it is passphrase-protected, and its expiry
        #[arg(long)]
        json: bool,
    },
    /// Open a share link somebody sent you, and save the files it shows. Needs no account: the
    /// files are decrypted here, and the server that has them learns neither the link's secret nor
    /// its passphrase
    Open {
        /// The whole URL you were sent, with everything after its #. Quote it
        #[arg(value_name = "URL")]
        url: String,
        /// Folder to save the files in; made if missing. A file already there is left alone
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        /// Read the link's passphrase from stdin instead of prompting, if it has one
        #[arg(long)]
        link_passphrase_stdin: bool,
        /// Print the outcome as one JSON document on stdout: what was shared, and each file's asset
        /// id, content type, size, path, and whether it was written
        #[arg(long)]
        json: bool,
    },
    /// Revoke a share link, so its URL stops opening
    Revoke {
        /// The link's opaque id: the 32 hex characters after /s/ in its URL
        #[arg(value_name = "OPAQUE_ID")]
        opaque_id: String,
        /// Print the outcome as one JSON document on stdout: the revoked link's opaque id
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum DropCommands {
    /// List the files people sent you that wait for you to accept them, oldest first
    List {
        /// Path to the Capsule library whose keys open them
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print one JSON document on stdout: the files under `drops`, each with its id, its
        /// name, its type and size as its sender stated them, and whether it opens
        #[arg(long)]
        json: bool,
    },
    /// Accept files people sent you: each becomes an asset of an album, which every member of the
    /// album can open, and is pushed. One cut short is finished by running it again
    Adopt {
        /// The files' ids, from 'capsule drop list'
        #[arg(value_name = "DROP_ID", required_unless_present = "all")]
        drops: Vec<String>,
        /// Accept everything that waits
        #[arg(long, conflicts_with = "drops")]
        all: bool,
        /// Path to the Capsule library to add them to
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The album they go into. Without it, the one `capsule album default` shows
        #[arg(long, value_name = "ALBUM_ID")]
        album: Option<Uuid>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print one JSON document on stdout: under `drops`, the asset each file became, whether
        /// it reached the server, and why one failed
        #[arg(long)]
        json: bool,
    },
    /// Delete files people sent you without accepting them. They are gone for good
    Reject {
        /// The files' ids, from 'capsule drop list'
        #[arg(value_name = "DROP_ID", required = true)]
        drops: Vec<String>,
        /// Delete them without asking
        #[arg(long)]
        yes: bool,
        /// Print one JSON document on stdout: under `drops`, whether each was deleted
        #[arg(long)]
        json: bool,
    },
    /// Send files through an upload link somebody gave you. They are encrypted on this device, and
    /// neither an account nor a library is needed
    Send {
        /// The whole link, with what follows the #
        #[arg(value_name = "URL")]
        url: String,
        /// The files to send
        #[arg(value_name = "FILE", required = true)]
        files: Vec<PathBuf>,
        /// Read the link's passphrase from stdin instead of prompting
        #[arg(long)]
        link_passphrase_stdin: bool,
        /// Print one JSON document on stdout: the link's id and, under `files`, whether each was
        /// sent
        #[arg(long)]
        json: bool,
    },
    /// Issue, list and revoke the links people upload through
    Link {
        #[command(subcommand)]
        command: DropLinkCommands,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum DropLinkCommands {
    /// Issue an upload link, and print the URL to send. Files sent through it are encrypted in the
    /// sender's browser and wait for you to accept them
    Create {
        /// Path to the Capsule library whose keys open what is sent
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// When the link stops taking files, as an RFC 3339 timestamp (e.g. 2026-12-31T23:59:59Z)
        #[arg(long, value_name = "TIMESTAMP")]
        expires_at: Option<String>,
        /// The most bytes the link takes in total, counted encrypted
        #[arg(long, value_name = "BYTES")]
        max_total_bytes: Option<u64>,
        /// The most files the link takes
        #[arg(long, value_name = "COUNT")]
        max_file_count: Option<u32>,
        /// The most bytes one file may have, counted encrypted
        #[arg(long, value_name = "BYTES")]
        max_file_size: Option<u64>,
        /// Close the link after its first file
        #[arg(long)]
        single_use: bool,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Protect the link with a passphrase the sender must type before uploading
        #[arg(long)]
        protect: bool,
        /// With --protect, read the link passphrase from stdin instead of prompting (the line
        /// after the library passphrase when --passphrase-stdin is also given)
        #[arg(long, requires = "protect")]
        link_passphrase_stdin: bool,
        /// Print the issued link as one JSON document on stdout: its opaque id, URL, limits, and
        /// whether it is passphrase-protected
        #[arg(long)]
        json: bool,
    },
    /// List this account's upload links, oldest first, revoked ones included
    List {
        /// Print the links as one JSON array on stdout
        #[arg(long)]
        json: bool,
    },
    /// Revoke an upload link, so it takes no more files. What already arrived stays
    Revoke {
        /// The link's opaque id: the 32 hex characters after /u/ in its URL
        #[arg(value_name = "OPAQUE_ID")]
        opaque_id: String,
        /// Print the outcome as one JSON document on stdout: the revoked link's opaque id
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum PeerCommands {
    /// Look for devices that listen for a peer on the local network, and print the addresses
    /// `--peer` takes. It dials none of them: any device on the network can answer
    Discover {
        /// Seconds to look
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = crate::peer::discover::DEFAULT_WINDOW_SECS,
            value_parser = clap::value_parser!(u64).range(1..=crate::peer::discover::MAX_WINDOW_SECS),
        )]
        timeout: u64,
        /// Print the peers as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Seal assets' uploads for another device of this account to upload later. Each asset is
    /// written to a hand-off file the other device takes with `capsule peer accept`, or with
    /// `--peer` handed over the LAN peering channel to `capsule peer accept --listen`; this
    /// device keeps every original until its own check finds the server holds it
    Delegate {
        /// Path to the Capsule library holding the assets
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The device to hand the uploads to: its id in this account's device directory.
        /// Required with `--out`; with `--peer`, the device the channel verifies must be this one
        #[arg(long, value_name = "DEVICE_ID", required_unless_present = "peer")]
        to: Option<Uuid>,
        /// An asset to hand off (repeatable)
        #[arg(long, value_name = "ASSET_ID", required = true)]
        asset: Vec<Uuid>,
        /// Directory the hand-off files are written to
        #[arg(
            long,
            value_name = "DIR",
            required_unless_present = "peer",
            conflicts_with = "peer"
        )]
        out: Option<PathBuf>,
        /// Hand the uploads over the LAN peering channel instead of files: dial the other
        /// device's `capsule peer accept --listen` at HOST:PORT, verify it over mutual TLS as a
        /// device of this account, and serve it each hand-off to pull and acknowledge over the
        /// same channel. Only a local-network address is dialed
        #[arg(long, value_name = "HOST:PORT")]
        peer: Option<String>,
        /// Hours the other device has to start, and then between one sign of progress and the
        /// next, before the server closes the hand-off and the upload is this device's again
        #[arg(
            long,
            value_name = "HOURS",
            default_value_t = 24,
            value_parser = clap::value_parser!(u64).range(1..=720)
        )]
        deadline_hours: u64,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the delegate, each asset handed off,
        /// with its file or whether the delegate acknowledged it over the channel, and its
        /// content address, and each that was not, with a stable `kind`, the server's `code`
        /// when it gave one, and the detail
        #[arg(long)]
        json: bool,
    },
    /// Take hand-off files another device of this account sealed for this one, then upload
    /// every hand-off this device holds under its own session, deleting each copy once the
    /// server holds it. A hand-off that can never succeed is quarantined: kept, not retried,
    /// listed by `capsule peer status` and deleted only by `capsule peer discard`
    Accept {
        /// Path to this device's Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// A hand-off file to take (repeatable); without one, only the held hand-offs upload
        #[arg(long, value_name = "FILE")]
        from: Vec<PathBuf>,
        /// Also take hand-offs over the LAN peering channel: listen on ADDR (e.g.
        /// `0.0.0.0:7420`) for the other device's `capsule peer delegate --peer`, verify it over
        /// mutual TLS as a device of this account, pull each hand-off it sealed for this device,
        /// and acknowledge each over the same channel once it is persisted. Only local-network
        /// peers are admitted. The address bound is printed on stderr
        #[arg(long, value_name = "ADDR")]
        listen: Option<SocketAddr>,
        /// Seconds `--listen` waits for a peer to connect and verify; a verified session is not
        /// cut by it, but runs to its end at a minimum transfer rate
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = 300,
            value_parser = clap::value_parser!(u64).range(1..),
            requires = "listen"
        )]
        listen_timeout: u64,
        /// Do not tell the local network that a Capsule device is listening here. What it is told
        /// is a random name, the address and the port
        #[arg(long, requires = "listen")]
        no_advertise: bool,
        /// Open the tier sessions in ladder order, gating the above-index tiers on the
        /// connection class, as `capsule push --staged` does
        #[arg(long)]
        staged: bool,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: each hand-off taken with its
        /// acknowledgement (and, over the channel, the peer it came from and whether the peer
        /// took the acknowledgement), each refused, and what became of each held hand-off
        /// (removed, kept, failed and kept, or permanently refused and quarantined), each
        /// failure with a stable `kind`, the server's `code` when it gave one, and the detail
        #[arg(long)]
        json: bool,
    },
    /// Show this device's handed-off assets: take the other device's acknowledgements, take back
    /// uploads that are overdue or whose device was revoked, and release what the server holds.
    /// A delete made after a hand-off is held until the server holds the asset, then sent. Also
    /// lists every hand-off this device quarantined
    Status {
        /// Path to the Capsule library holding the assets
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// An acknowledgement file `capsule peer accept` wrote (repeatable)
        #[arg(long, value_name = "FILE")]
        ack: Vec<PathBuf>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: each delegation with its state, each
        /// refused acknowledgement with a stable `kind` and the detail, each quarantined
        /// hand-off with its file, the stable `kind` of its refusal, the server's `code` when
        /// it gave one, and the detail, and each delete made after a hand-off with the records
        /// between the hand-off and it (held, sent, failed and kept, or refused and not
        /// retried)
        #[arg(long)]
        json: bool,
    },
    /// Delete a quarantined hand-off this device holds for another device. Only a quarantined
    /// copy can be discarded; it may be the account's only copy of the asset, so recover it
    /// first if its origin device is lost
    Discard {
        /// Path to this device's Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The quarantined hand-off's content address, as `capsule peer status` lists it
        #[arg(value_name = "HAND_OFF")]
        hand_off: String,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the discarded hand-off as one JSON document on stdout: its content address,
        /// its asset and the `kind` it had been quarantined for
        #[arg(long)]
        json: bool,
    },
    /// Stop retrying a delete made after a hand-off that `capsule peer status` keeps reporting
    /// as not applied because the library holds neither the asset nor its tombstone. Local
    /// only: the server keeps the asset as it holds it. Refused while the library still holds
    /// the asset's chain, since `capsule peer status` can then send the delete
    ForgetDelete {
        /// Path to the Capsule library holding the assets
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The asset, as `capsule peer status` lists it
        #[arg(value_name = "ASSET_ID")]
        asset: Uuid,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the asset and how many outbox
        /// entries were dropped
        #[arg(long)]
        json: bool,
    },
    /// Send this library's assets to another device of this account over the LAN peering
    /// channel: dial its `capsule peer pull --listen`, verify it over mutual TLS as a device of
    /// this account, and serve it one backup artifact sealed for that session. The other device
    /// skips what it already holds and refuses what it has purged
    Offer {
        /// Path to the Capsule library holding the assets
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The other device's `capsule peer pull --listen` address. Only a local-network
        /// address is dialed
        #[arg(long, value_name = "HOST:PORT")]
        peer: String,
        /// The device the channel must verify; refused if the device at `--peer` is another
        #[arg(long, value_name = "DEVICE_ID")]
        to: Option<Uuid>,
        /// An asset to send (repeatable); without one, every asset in the library is sent
        #[arg(long, value_name = "ASSET_ID")]
        asset: Vec<Uuid>,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the device the channel verified, the
        /// artifact's content address, size and assets, how many bytes the other device pulled,
        /// and each failure with a stable `kind` and the detail
        #[arg(long)]
        json: bool,
    },
    /// Take assets another device of this account sends with `capsule peer offer`: listen on
    /// ADDR, verify the device over mutual TLS, pull its backup artifact and write every asset
    /// that is new or a forward update. An asset this device has purged is refused, and the run
    /// is refused before listening if the purge record cannot be read
    Pull {
        /// Path to this device's Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// The address to listen on (e.g. `0.0.0.0:7420`). Only local-network peers are
        /// admitted. The address bound is printed on stderr
        #[arg(long, value_name = "ADDR")]
        listen: SocketAddr,
        /// Seconds to wait for a peer to connect and verify; a verified session is not cut by
        /// it, but runs to its end at a minimum transfer rate
        #[arg(
            long,
            value_name = "SECONDS",
            default_value_t = 300,
            value_parser = clap::value_parser!(u64).range(1..)
        )]
        listen_timeout: u64,
        /// Do not tell the local network that a Capsule device is listening here. What it is told
        /// is a random name, the address and the port
        #[arg(long)]
        no_advertise: bool,
        /// Read the library passphrase from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the run as one JSON document on stdout: the peer, each artifact pulled, the
        /// assets `applied`, `quarantined` (the peer sent stale state), `tombstoned` (purged
        /// here), `identical` (already held) and `incomplete`, each failure and each refused
        /// connection with a stable `kind` and the detail
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AuthCommands {
    /// Create a Capsule account for a library and sign in
    ///
    /// The library's identity key signs the registration, and the account belongs to that key
    /// from then on. Keep the library: until recovery is set up, nothing else holds the key.
    ///
    /// Before: make the library with 'capsule library init'. After: set recovery up with 'capsule
    /// auth escrow'.
    Register {
        /// Path to the Capsule library the account is for
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Account email (prompted when omitted)
        #[arg(long)]
        email: Option<String>,
        /// Read the password from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        password_stdin: bool,
        /// Read the library passphrase from the next line of stdin instead of prompting. A library
        /// that no command has opened yet has none, and takes this one
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the outcome as one JSON document on stdout; prompts and progress go to stderr
        #[arg(long)]
        json: bool,
    },
    /// Login to Capsule
    Login {
        /// Account email (prompted when omitted)
        #[arg(long)]
        email: Option<String>,
        /// Read the password from stdin instead of prompting, so the command
        /// works in scripts and CI where there is no terminal.
        #[arg(long)]
        password_stdin: bool,
        /// Sign in through the server's identity provider in a browser instead of with a
        /// password. The server must allow loopback redirects (OIDC_ALLOW_LOOPBACK_REDIRECT=true).
        #[arg(long, conflicts_with_all = ["email", "password_stdin"])]
        oidc: bool,
        /// With --oidc, print the sign-in address without opening a browser
        #[arg(long, requires = "oidc")]
        no_browser: bool,
        /// With --oidc, sign in from another device: print an address and a code instead of
        /// using a browser here
        #[arg(
            long,
            requires = "oidc",
            conflicts_with_all = ["no_browser", "email", "password_stdin"]
        )]
        device: bool,
        /// Read the authenticator code from the next line of stdin instead of prompting, when the
        /// account asks for one
        #[arg(long)]
        code_stdin: bool,
        /// Print the outcome as one JSON document on stdout; prompts, progress and, with
        /// --oidc, the sign-in address and code go to stderr
        #[arg(long)]
        json: bool,
    },
    /// Set up recovery for a library: tie it to the signed-in account and store the account's
    /// recovery backup under a new recovery secret. A library that already holds photos can only be
    /// tied to an account that nothing uses yet
    ///
    /// Before: create the account for this library with 'capsule auth register', or sign in with
    /// 'capsule auth login'. An account that another library set up is refused. One that was
    /// registered for this library fits, with photos in it or without.
    ///
    /// After: keep the secret away from this machine, and run 'capsule push' to back your photos
    /// up. On a new machine the secret is what 'capsule auth recover' asks for.
    Escrow {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Replace the account's existing recovery backup; the previous recovery secret stops
        /// working seven days later, or at once with --current-secret
        #[arg(long)]
        replace: bool,
        /// With --replace, prompt for the current recovery secret, so that the new one takes
        /// effect at once
        #[arg(long, requires = "replace")]
        current_secret: bool,
        /// Read the current recovery secret from the next line of stdin instead of prompting
        #[arg(long, requires = "replace", conflicts_with = "current_secret")]
        current_secret_stdin: bool,
        /// Print one JSON line per step on stdout: first `secret`, with the new `recovery_secret`,
        /// which is never shown again. Save it, then write it back as the next line of stdin. The last
        /// line is `stored`. Without a terminal the secret is read back from stdin with or without this
        #[arg(long)]
        json: bool,
    },
    /// Show how the account's recovery backup stands, or stop a change to it
    ///
    /// A new recovery secret stored without the current one waits seven days. Every sync says so,
    /// and --cancel stops it with the current secret.
    Recovery {
        /// Path to the Capsule library, to compare the backup with the one it last saw
        #[arg(long, value_name = "PATH")]
        library: Option<PathBuf>,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long, requires = "library")]
        passphrase_stdin: bool,
        /// Stop the change that waits, and keep the current recovery secret
        #[arg(long, requires = "library")]
        cancel: bool,
        /// Check that you still have the recovery secret, on this device and without sending it
        #[arg(long, requires = "library", conflicts_with = "cancel")]
        check: bool,
        /// Store the backup again from this library's copy, on a server that lost it
        #[arg(long, requires = "library", conflicts_with_all = ["cancel", "check"])]
        restore: bool,
        /// With --cancel or --check, read the recovery secret from the next line of stdin instead
        /// of prompting
        #[arg(long, requires = "library", conflicts_with = "restore")]
        recovery_secret_stdin: bool,
        /// Print the outcome as one JSON document on stdout: the backup in force, how it differs
        /// from the one this library last saw, and the seconds until a change takes effect
        #[arg(long)]
        json: bool,
    },
    /// Write a recovery kit: your account's recovery backup, for you to keep
    ///
    /// The kit replaces the server's copy if the server is lost. It opens nothing without the
    /// recovery secret, so keep the two apart. The command also prints a short part to put on
    /// paper, which brings the account back without its album keys.
    RecoveryKit {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Where to write the kit; the file must not exist
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the outcome as one JSON document on stdout, with the part to print
        #[arg(long)]
        json: bool,
    },
    /// Replace the account's keys, after somebody copied or took one of your devices
    ///
    /// Every other device is removed from the account and signed out, and its copy of the keys
    /// opens nothing that is stored from then on. Photos it could already read stay readable to
    /// it. Push what your other devices hold first: they come back only with 'capsule auth
    /// recover', into a new library. The recovery secret stays the same. A run that stops is
    /// finished by running it again.
    RotateKeys {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Read the recovery secret from the next line of stdin instead of prompting
        #[arg(long)]
        recovery_secret_stdin: bool,
        /// Go on without asking
        #[arg(long)]
        yes: bool,
        /// Print the outcome as one JSON document on stdout; needs `--yes`
        #[arg(long, requires = "yes")]
        json: bool,
    },
    /// End your account for good, when you cannot take it back from somebody who has its keys
    ///
    /// For when a device was taken and you no longer have the recovery secret. With the secret, use
    /// 'capsule auth rotate-keys' instead. Your server and the people you share with take nothing
    /// new from the account afterwards. You can still read, export and delete what it holds.
    /// Nothing takes this back.
    EndAccount {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Go on without asking
        #[arg(long)]
        yes: bool,
        /// Print the outcome as one JSON document on stdout; needs `--yes`
        #[arg(long, requires = "yes")]
        json: bool,
    },
    /// Recover the signed-in account onto this machine from its recovery backup
    ///
    /// Before: sign in with 'capsule auth login'. This makes a new library that has your keys and
    /// albums, and no photos yet. With --kit, sign in afterwards instead, and run 'capsule push'
    /// first, which adds this device to the account.
    ///
    /// After: 'capsule sync --library' brings your photos into the new library. 'capsule restore'
    /// writes only the originals to a folder instead.
    Recover {
        /// Directory for the recovered library; it must not hold a library yet
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Recover from this recovery kit, or its printed part typed into a file, with no server
        #[arg(long, value_name = "FILE")]
        kit: Option<PathBuf>,
        /// Read the recovery secret from the first line of stdin instead of prompting
        #[arg(long)]
        recovery_secret_stdin: bool,
        /// Read the new library passphrase from the next line of stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the outcome as one JSON document on stdout: this device's new id
        #[arg(long)]
        json: bool,
    },
    /// Turn two-factor authentication with an authenticator app on or off
    TwoFactor {
        #[command(subcommand)]
        command: TwoFactorCommands,
    },
    /// Prove your password again on the current session
    ///
    /// Adding a device and replacing the recovery backup ask for a credential presented in the
    /// last few minutes. This presents it without signing out.
    Reauth {
        /// Read the password from stdin instead of prompting
        #[arg(long)]
        password_stdin: bool,
        /// Sign in again through the server's identity provider, in a browser, instead of with a
        /// password. The server must allow loopback redirects (OIDC_ALLOW_LOOPBACK_REDIRECT=true).
        #[arg(long, conflicts_with = "password_stdin")]
        oidc: bool,
        /// With --oidc, print the sign-in address without opening a browser
        #[arg(long, requires = "oidc")]
        no_browser: bool,
        /// Print the outcome as one JSON document on stdout; prompts, progress and, with
        /// --oidc, the sign-in address go to stderr
        #[arg(long)]
        json: bool,
    },
    /// Logout from Capsule
    Logout {
        /// Print the outcome as one JSON document on stdout: whether a session was signed out
        #[arg(long)]
        json: bool,
    },
    /// Show authentication status
    Status {
        /// Print the status as one JSON document on stdout: whether a session is stored, whether
        /// its access token is still fresh, and when that token expires
        #[arg(long)]
        json: bool,
    },
    /// Show the signed-in account's recent security activity, newest first: sign-ins,
    /// sign-outs, revoked sessions, credential changes, enrolled devices and links
    Activity {
        /// The most events to show; the server keeps 90 days and at most 1000
        #[arg(long, value_name = "N")]
        limit: Option<u32>,
        /// Print the events as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum TwoFactorCommands {
    /// Add an authenticator app: every sign-in then asks for a code from it
    ///
    /// Prints an address for the app, and reads the first code it shows: from a prompt, or
    /// without a terminal from the next line of stdin.
    Enable {
        /// Print one JSON line per step on stdout: `enrollment` with the `provisioning_uri`, then
        /// `enabled` once the code on the next line of stdin was right
        #[arg(long)]
        json: bool,
    },
    /// Remove the authenticator app. Needs a code from it
    Disable {
        /// Read the authenticator code from stdin instead of prompting
        #[arg(long)]
        code_stdin: bool,
        /// Print the outcome as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum DeviceCommands {
    /// Add another device to this account, from one that has the library
    ///
    /// Shows a code to enter on the other device with 'capsule device join'. Then both devices show
    /// a safety code: compare them before you confirm. The new device gets the account's keys and
    /// can do all that this one can.
    Add {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print each step as one JSON document per line, and read the safety code the other
        /// device shows from the next line of stdin
        #[arg(long, requires = "passphrase_stdin")]
        json: bool,
    },
    /// List the account's devices, removed ones included
    List {
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the devices as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Remove a device from the account
    ///
    /// From then on the server refuses what it uploads. For a device you still have, or that is
    /// broken. It does not lock out somebody who took or copied the device: for that, run
    /// 'capsule auth rotate-keys'.
    Remove {
        /// The device's id, from 'capsule device list'
        device_id: uuid::Uuid,
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Go on without asking
        #[arg(long)]
        yes: bool,
        /// Print the outcome as one JSON document on stdout; needs `--yes`
        #[arg(long, requires = "yes")]
        json: bool,
    },
    /// Make this machine a device of the signed-in account, with the code another device shows
    Join {
        /// The code 'capsule device add' shows, long or eight digits
        code: String,
        /// Where to create the library: a path that does not exist, or an empty directory
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the new library's passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print each step as one JSON document per line, and read the safety code the other
        /// device shows from the next line of stdin
        #[arg(long, requires = "passphrase_stdin")]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum ContactCommands {
    /// Show the safety number you and another person have in common, and whether you compared it
    ///
    /// Works for people you share an album with.
    Show {
        /// The other account's id
        user_id: uuid::Uuid,
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the outcome as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
    /// Confirm another person's key with the safety number they read to you
    ///
    /// Compare in person or on a call, never through the server you both use. From then on this
    /// library refuses any other key of theirs until you compare again.
    Verify {
        /// The other account's id
        user_id: uuid::Uuid,
        /// The safety number the other person sees, in quotes or without spaces
        number: String,
        /// Path to the Capsule library
        #[arg(long, value_name = "PATH")]
        library: PathBuf,
        /// Read the library passphrase from stdin instead of prompting
        #[arg(long)]
        passphrase_stdin: bool,
        /// Print the outcome as one JSON document on stdout
        #[arg(long)]
        json: bool,
    },
}
