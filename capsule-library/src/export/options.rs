//! What one export is asked for. Nothing here is ever kept for the next one.

use capsule_core::media::{RenditionFormat, RenditionSize};
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Which assets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    /// Every asset.
    Library,
    /// These assets.
    Assets(Vec<Uuid>),
    /// Every asset of these albums.
    Albums(Vec<Uuid>),
    /// What a search finds now.
    Search(String),
    /// Those taken on these days, both included, by the clock where they were taken.
    Dates(Date, Date),
}

/// Whose metadata is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Version {
    /// The capture time and the place as imported.
    Original,
    /// As the user corrected them.
    #[default]
    Current,
}

/// What a still is written as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The imported file, byte for byte.
    #[default]
    Original,
    /// A JPEG.
    Jpeg,
    /// A PNG.
    Png,
    /// A JPEG XL file.
    Jxl,
}

/// How much a lossy kind keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    /// 60 of 100.
    Low,
    /// 80.
    Medium,
    /// 90.
    #[default]
    High,
    /// 98.
    Maximum,
}

impl Kind {
    /// The encoder's format, or `None` for the original.
    pub(super) fn format(self, quality: Quality) -> Option<RenditionFormat> {
        let quality = match quality {
            Quality::Low => 60,
            Quality::Medium => 80,
            Quality::High => 90,
            Quality::Maximum => 98,
        };
        match self {
            Self::Original => None,
            Self::Jpeg => Some(RenditionFormat::Jpeg { quality }),
            Self::Png => Some(RenditionFormat::Png),
            Self::Jxl => Some(RenditionFormat::Jxl { quality }),
        }
    }
}

/// The largest a rendition may be, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Size {
    /// As large as the original.
    #[default]
    Full,
    /// The longer edge.
    LongEdge(u32),
    /// The width.
    Width(u32),
    /// The height.
    Height(u32),
}

impl From<Size> for RenditionSize {
    fn from(size: Size) -> Self {
        match size {
            Size::Full => Self::Full,
            Size::LongEdge(limit) => Self::LongEdge(limit),
            Size::Width(limit) => Self::Width(limit),
            Size::Height(limit) => Self::Height(limit),
        }
    }
}

/// Which members of a stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stacks {
    /// Every member.
    #[default]
    All,
    /// The primary alone.
    PrimaryOnly,
}

/// How files are named.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NameScheme {
    /// The imported file name, or the capture time where none is kept.
    #[default]
    Original,
    /// The first line of the caption, or else as `Original`.
    Title,
    /// This prefix and a counter, oldest first.
    Sequential(String),
    /// The asset id.
    Id,
}

/// The folders files are put in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Folders {
    /// None.
    #[default]
    None,
    /// The album.
    Album,
    /// `YYYY/MM`.
    Month,
    /// `YYYY-MM-DD`.
    Day,
    /// The album, then `YYYY/MM`.
    AlbumMonth,
    /// The album, then `YYYY-MM-DD`.
    AlbumDay,
}

impl Folders {
    /// Whether each album has a folder of its own.
    #[must_use]
    pub fn by_album(self) -> bool {
        matches!(self, Self::Album | Self::AlbumMonth | Self::AlbumDay)
    }
}

/// The metadata files written beside each photo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Sidecars {
    /// An XMP file, which photo software reads.
    pub xmp: bool,
    /// A JSON file, which holds a little more.
    pub json: bool,
}

/// The metadata sidecars carry beside the capture time and the place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fields {
    /// The caption, and the title made of its first line.
    pub caption: bool,
    /// The labels.
    pub labels: bool,
    /// The rating.
    pub rating: bool,
    /// The labelled regions, which are what names a face.
    pub regions: bool,
}

/// How much of the place leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationDetail {
    /// Nothing.
    Strip,
    /// To about a kilometre.
    #[default]
    Coarse,
    /// All of it.
    Full,
}

/// What the files are put in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Container {
    /// A folder.
    Folder,
    /// ZIP archives.
    #[default]
    Zip,
    /// POSIX tar archives.
    Tar,
    /// The same, compressed with gzip.
    Tgz,
}

impl Container {
    /// The archive's file extension, or `None` for a folder.
    pub(super) fn extension(self) -> Option<&'static str> {
        match self {
            Self::Folder => None,
            Self::Zip => Some("zip"),
            Self::Tar => Some("tar"),
            Self::Tgz => Some("tar.gz"),
        }
    }
}

/// The options of one export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOptions {
    /// Which assets.
    pub selection: Selection,
    /// Hidden assets too. Trashed ones never leave.
    pub include_hidden: bool,
    /// Whose metadata.
    pub version: Version,
    /// What stills are written as.
    pub kind: Kind,
    /// The quality of a lossy kind.
    pub quality: Quality,
    /// The largest a rendition may be.
    pub size: Size,
    /// Leave out the clip of a Live Photo.
    pub still_only: bool,
    /// Which members of a stack.
    pub stacks: Stacks,
    /// How files are named.
    pub names: NameScheme,
    /// Whether the imported file name may leave.
    pub keep_file_names: bool,
    /// The folders.
    pub folders: Folders,
    /// The sidecars.
    pub sidecars: Sidecars,
    /// What they carry.
    pub fields: Fields,
    /// How much of the place.
    pub location: LocationDetail,
    /// Folder or archive.
    pub container: Container,
    /// What the archives are called, before their number and extension.
    pub archive_name: String,
    /// The most one archive may hold, in bytes.
    pub split: Option<u64>,
}

impl ExportOptions {
    /// The strict preset, for files that go to somebody else.
    #[must_use]
    pub fn share(selection: Selection) -> Self {
        Self {
            selection,
            include_hidden: false,
            version: Version::default(),
            kind: Kind::default(),
            quality: Quality::default(),
            size: Size::default(),
            still_only: false,
            stacks: Stacks::default(),
            names: NameScheme::default(),
            keep_file_names: false,
            folders: Folders::default(),
            sidecars: Sidecars::default(),
            fields: Fields {
                caption: true,
                labels: true,
                rating: true,
                regions: false,
            },
            location: LocationDetail::default(),
            container: Container::default(),
            archive_name: "capsule-export".to_owned(),
            split: Some(4_000_000_000),
        }
    }

    /// The preset that keeps everything, for a user who moves their own library.
    #[must_use]
    pub fn archive(selection: Selection) -> Self {
        let mut options = Self::share(selection);
        options.keep_file_names = true;
        options.fields.regions = true;
        options.location = LocationDetail::Full;
        options.sidecars = Sidecars {
            xmp: true,
            json: true,
        };
        options.folders = Folders::Album;
        options
    }
}
