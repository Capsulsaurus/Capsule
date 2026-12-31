//! The arguments of `capsule export`.

use std::path::PathBuf;

use capsule_library::export::{
    Container, ExportOptions, Folders, Kind, LocationDetail, NameScheme, Quality, Selection,
    Sidecars, Size, Stacks, Version,
};
use clap::{Args, Subcommand, ValueEnum};
use uuid::Uuid;

use super::PathArgs;

/// Declares the spelling of a closed choice of the library's.
macro_rules! choice {
    ($name:ident for $of:ident { $( $(#[$meta:meta])* $variant:ident $(=> $to:ident)?, )+ }) => {
        #[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum $name { $( $(#[$meta])* $variant, )+ }

        impl From<$name> for $of {
            fn from(choice: $name) -> Self {
                match choice { $( $name::$variant => choice!(@ $of $variant $($to)?), )+ }
            }
        }
    };
    (@ $of:ident $variant:ident) => { $of::$variant };
    (@ $of:ident $variant:ident $to:ident) => { $of::$to };
}

choice!(KindArg for Kind {
    /// The imported file, byte for byte, with everything the camera wrote into it.
    Original,
    /// A JPEG that carries nothing but its colour profile.
    Jpeg,
    /// The same as a PNG.
    Png,
    /// The same as JPEG XL.
    Jxl,
});

choice!(QualityArg for Quality {
    /// Small files.
    Low,
    /// Good enough for a screen.
    Medium,
    /// Hard to tell from the original.
    High,
    /// As good as the format gets.
    Maximum,
});

choice!(FoldersArg for Folders {
    /// Everything in one folder.
    None,
    /// One per album.
    Album,
    /// `2024/06`.
    Month,
    /// `2024-06-01`.
    Day,
    /// The album, then `2024/06`.
    AlbumMonth,
    /// The album, then `2024-06-01`.
    AlbumDay,
});

choice!(LocationArg for LocationDetail {
    /// No place.
    Strip,
    /// The place to about a kilometre.
    Coarse,
    /// The place as recorded.
    Full,
});

choice!(ContainerArg for Container {
    /// A folder, which must be empty.
    Folder,
    /// ZIP archives.
    Zip,
    /// Tar archives.
    Tar,
    /// Tar archives compressed with gzip.
    Tgz,
});

/// What an export starts from.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PresetArg {
    /// For somebody else: no imported file name, no labelled region, and a place to about a
    /// kilometre.
    Share,
    /// For yourself: everything, with both kinds of sidecar, in one folder per album.
    Archive,
}

/// How files are named.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NamesArg {
    /// The imported name, or the time the photo was taken where that name may not leave.
    Original,
    /// The first line of the caption.
    Title,
    /// `--prefix` and a number, oldest first.
    Sequential,
    /// The asset id.
    Id,
}

/// Which sidecars are written.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SidecarsArg {
    /// None.
    None,
    /// XMP, which photo software reads.
    Xmp,
    /// JSON.
    Json,
    /// Both.
    Both,
}

/// A field sidecars leave out.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FieldArg {
    /// The caption.
    Caption,
    /// The labels.
    Labels,
    /// The rating.
    Rating,
}

/// How progress is told on standard error.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ProgressArg {
    /// A live line on a terminal, and else a sentence every few seconds
    #[default]
    Plain,
    /// One JSON event per line
    Json,
}

/// The library an export reads, and how its result is printed.
#[derive(Args, Debug)]
pub(crate) struct ExportLibraryArgs {
    /// Path to the Capsule library
    #[arg(long, value_name = "PATH")]
    pub(crate) library: PathBuf,
    /// Read the library passphrase from stdin instead of prompting, so the command
    /// works in scripts and CI where there is no terminal.
    #[arg(long)]
    pub(crate) passphrase_stdin: bool,
    /// Print the result as one JSON document on stdout; progress goes to stderr
    #[arg(long)]
    pub(crate) json: bool,
}

/// How a run behaves, whatever it writes.
#[derive(Args, Debug)]
pub(crate) struct ExportRunArgs {
    /// How progress is told on stderr
    #[arg(long, value_enum, value_name = "HOW", default_value_t)]
    pub(crate) progress: ProgressArg,
    /// Fetch nothing: an original that is not on this device is left out and reported
    #[arg(long)]
    pub(crate) no_fetch: bool,
    /// Fetch over a metered or data-saving connection without being asked
    #[arg(long)]
    pub(crate) spend_data: bool,
    #[command(flatten)]
    pub(crate) path: PathArgs,
}

/// What an export takes and how it is written.
#[derive(Args, Debug)]
pub(crate) struct ExportWhatArgs {
    /// The folder the export is written to, which is made when it is missing. A file that is in
    /// it is not written over. On a drive without hard links, as some exFAT ones, do not add files
    /// while the export runs
    #[arg(long, value_name = "DIR")]
    pub(crate) out: PathBuf,
    /// What the options below start from
    #[arg(long, value_enum, value_name = "PRESET", default_value = "share")]
    pub(crate) preset: PresetArg,
    /// Export this asset (repeatable). The whole library when nothing is chosen
    #[arg(long, value_name = "ASSET_ID", group = "selection")]
    pub(crate) asset: Vec<Uuid>,
    /// Export the assets of this album (repeatable)
    #[arg(long, value_name = "ALBUM_ID", group = "selection")]
    pub(crate) album: Vec<Uuid>,
    /// Export what this search finds
    #[arg(
        long,
        value_name = "QUERY",
        allow_hyphen_values = true,
        group = "selection"
    )]
    pub(crate) search: Option<String>,
    /// Export what was taken from this day on, as the clock there showed it
    #[arg(long, value_name = "DATE", conflicts_with = "selection")]
    pub(crate) from: Option<jiff::civil::Date>,
    /// Export what was taken up to and on this day
    #[arg(long, value_name = "DATE", conflicts_with = "selection")]
    pub(crate) to: Option<jiff::civil::Date>,
    /// Hidden photos too. Photos in the trash are never exported
    #[arg(long)]
    pub(crate) include_hidden: bool,
    /// Use the time and the place as imported, without your corrections
    #[arg(long)]
    pub(crate) as_imported: bool,
    /// What photos are written as. Videos always leave as the original
    #[arg(long = "as", value_enum, value_name = "KIND")]
    pub(crate) kind: Option<KindArg>,
    /// The quality of a JPEG or JPEG XL [default: high]
    #[arg(long, value_enum, value_name = "QUALITY", requires = "kind")]
    pub(crate) quality: Option<QualityArg>,
    /// Make photos at most this long on the longer edge, in pixels
    #[arg(long, value_name = "PIXELS", requires = "kind", group = "size", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) long_edge: Option<u32>,
    /// Make photos at most this wide
    #[arg(long, value_name = "PIXELS", requires = "kind", group = "size", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) width: Option<u32>,
    /// Make photos at most this high
    #[arg(long, value_name = "PIXELS", requires = "kind", group = "size", value_parser = clap::value_parser!(u32).range(1..))]
    pub(crate) height: Option<u32>,
    /// Leave out the clip of a Live Photo
    #[arg(long)]
    pub(crate) still_only: bool,
    /// Export one photo of each stack, the one that stands for it
    #[arg(long)]
    pub(crate) primary_only: bool,
    /// How files are named [default: original]
    #[arg(long, value_enum, value_name = "SCHEME")]
    pub(crate) names: Option<NamesArg>,
    /// What sequential names start with
    #[arg(long, value_name = "TEXT", default_value = "Photo-")]
    pub(crate) prefix: String,
    /// Let the imported file names leave, whatever the preset
    #[arg(long)]
    pub(crate) keep_file_names: bool,
    /// The folders files are put in
    #[arg(long, value_enum, value_name = "FOLDERS")]
    pub(crate) folders: Option<FoldersArg>,
    /// The metadata files written beside each photo
    #[arg(long, value_enum, value_name = "SIDECARS")]
    pub(crate) sidecars: Option<SidecarsArg>,
    /// Leave this out of the sidecars (repeatable)
    #[arg(long, value_enum, value_name = "FIELD")]
    pub(crate) without: Vec<FieldArg>,
    /// Let labelled regions leave, whatever the preset. They are what names a face
    #[arg(long)]
    pub(crate) with_regions: bool,
    /// How much of the place leaves in sidecars. An original keeps what its camera wrote
    #[arg(long, value_enum, value_name = "DETAIL")]
    pub(crate) location: Option<LocationArg>,
    /// What the files are put in [default: zip, or folder for a single file]
    #[arg(long, value_enum, value_name = "CONTAINER")]
    pub(crate) container: Option<ContainerArg>,
    /// The most one archive holds, such as `2GB`, or `none`
    #[arg(long, value_name = "SIZE", default_value = "4GB", value_parser = parse_split)]
    pub(crate) split: Split,
    /// What archives are called, before their number and extension
    #[arg(long, value_name = "TEXT", default_value = "capsule-export")]
    pub(crate) archive_name: String,
}

/// The most one archive holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Split(pub(crate) Option<u64>);

/// Read `4GB`, `500MB` or `none`. Sizes are decimal, as a drive's are.
fn parse_split(text: &str) -> Result<Split, String> {
    if text.eq_ignore_ascii_case("none") {
        return Ok(Split(None));
    }
    let upper = text.to_ascii_uppercase();
    let (number, unit) = if let Some(number) = upper.strip_suffix("GB") {
        (number, 1_000_000_000)
    } else if let Some(number) = upper.strip_suffix("MB") {
        (number, 1_000_000)
    } else {
        return Err("give a size such as 4GB or 500MB, or none".to_owned());
    };
    let bytes = number
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(unit))
        .filter(|bytes| *bytes > 0);
    bytes
        .map(|bytes| Split(Some(bytes)))
        .ok_or_else(|| "give a whole number of GB or MB, 1 or more".to_owned())
}

impl ExportWhatArgs {
    /// The options as the library takes them.
    pub(crate) fn options(&self) -> ExportOptions {
        let selection = if !self.asset.is_empty() {
            Selection::Assets(self.asset.clone())
        } else if !self.album.is_empty() {
            Selection::Albums(self.album.clone())
        } else if let Some(query) = &self.search {
            Selection::Search(query.clone())
        } else if self.from.is_some() || self.to.is_some() {
            Selection::Dates(
                self.from.unwrap_or(jiff::civil::Date::MIN),
                self.to.unwrap_or(jiff::civil::Date::MAX),
            )
        } else {
            Selection::Library
        };
        let mut options = match self.preset {
            PresetArg::Share => ExportOptions::share(selection),
            PresetArg::Archive => ExportOptions::archive(selection),
        };
        options.include_hidden = self.include_hidden;
        if self.as_imported {
            options.version = Version::Original;
        }
        set(&mut options.kind, self.kind);
        set(&mut options.quality, self.quality);
        options.size = match (self.long_edge, self.width, self.height) {
            (Some(limit), ..) => Size::LongEdge(limit),
            (_, Some(limit), _) => Size::Width(limit),
            (.., Some(limit)) => Size::Height(limit),
            _ => Size::Full,
        };
        options.still_only = self.still_only;
        if self.primary_only {
            options.stacks = Stacks::PrimaryOnly;
        }
        match self.names {
            Some(NamesArg::Title) => options.names = NameScheme::Title,
            Some(NamesArg::Sequential) => {
                options.names = NameScheme::Sequential(self.prefix.clone());
            }
            Some(NamesArg::Id) => options.names = NameScheme::Id,
            Some(NamesArg::Original) | None => {}
        }
        options.keep_file_names |= self.keep_file_names;
        set(&mut options.folders, self.folders);
        if let Some(sidecars) = self.sidecars {
            options.sidecars = Sidecars {
                xmp: matches!(sidecars, SidecarsArg::Xmp | SidecarsArg::Both),
                json: matches!(sidecars, SidecarsArg::Json | SidecarsArg::Both),
            };
        }
        for field in &self.without {
            match field {
                FieldArg::Caption => options.fields.caption = false,
                FieldArg::Labels => options.fields.labels = false,
                FieldArg::Rating => options.fields.rating = false,
            }
        }
        options.fields.regions |= self.with_regions;
        set(&mut options.location, self.location);
        set(&mut options.container, self.container);
        options.split = self.split.0;
        options.archive_name.clone_from(&self.archive_name);
        options
    }
}

fn set<T, A: Into<T>>(option: &mut T, given: Option<A>) {
    if let Some(given) = given {
        *option = given.into();
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum ExportCommands {
    /// Write photos and their metadata as ordinary files. A run that is cut off can be resumed
    Run {
        #[command(flatten)]
        library: ExportLibraryArgs,
        #[command(flatten)]
        what: Box<ExportWhatArgs>,
        /// Say what would be written and write nothing
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        run: ExportRunArgs,
    },
    /// Go on with an export that was cut off
    Resume {
        /// The job, as `capsule export list` prints it
        #[arg(value_name = "JOB_ID")]
        job: Uuid,
        #[command(flatten)]
        library: ExportLibraryArgs,
        #[command(flatten)]
        run: ExportRunArgs,
    },
    /// List the exports that were cut off
    List {
        #[command(flatten)]
        library: ExportLibraryArgs,
    },
    /// Give up an export that was cut off. The files it finished stay
    Cancel {
        /// The job, as `capsule export list` prints it
        #[arg(value_name = "JOB_ID")]
        job: Uuid,
        #[command(flatten)]
        library: ExportLibraryArgs,
    },
}
