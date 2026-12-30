//! The Info page of an asset over the FFI: the core's one projection
//! ([`AssetInfo`], design/clients § Asset Info Page), typed, for the app to word and format.

use capsule_core::domain::GpsDatum;
use capsule_core::sidecar::info::{
    AssetInfo, InfoContent, InfoField, InfoRow, InfoSection, InfoSectionId, InfoValue,
};
use capsule_i18n::measure::{Length, LengthUnit};
use capsule_library::places::Languages;

use super::workspace::parse_uuid;
use super::*;

/// The core's [`InfoSectionId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiInfoSectionId {
    /// What the user wrote.
    Caption,
    /// When, and what kind of file.
    Capture,
    /// The camera and the exposure.
    Camera,
    /// Where.
    Location,
    /// How the user sorted it.
    Organization,
    /// How the library holds it.
    Library,
}

impl From<InfoSectionId> for FfiInfoSectionId {
    fn from(it: InfoSectionId) -> Self {
        match it {
            InfoSectionId::Caption => Self::Caption,
            InfoSectionId::Capture => Self::Capture,
            InfoSectionId::Camera => Self::Camera,
            InfoSectionId::Location => Self::Location,
            InfoSectionId::Organization => Self::Organization,
            InfoSectionId::Library => Self::Library,
        }
    }
}

/// The core's [`InfoField`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiInfoField {
    /// The caption.
    Caption,
    /// When it was taken.
    CapturedAt,
    /// What the imported capture time was taken from.
    CaptureSource,
    /// Where the offset of the capture time came from.
    CaptureOffset,
    /// Screenshot or screen recording.
    Kind,
    /// The file's media type.
    ContentType,
    /// Its size in pixels.
    Dimensions,
    /// The codec of a video, as its container names it.
    VideoCodec,
    /// The frames per second of a video.
    FrameRate,
    /// How long a video plays.
    Duration,
    /// The camera's maker.
    CameraMake,
    /// The camera.
    CameraModel,
    /// The camera's serial number.
    CameraSerial,
    /// The lens's maker.
    LensMake,
    /// The lens.
    LensModel,
    /// The focal length.
    FocalLength,
    /// The focal length on a 35 mm frame.
    FocalLength35mm,
    /// The f-number.
    Aperture,
    /// How long the shutter was open.
    ExposureTime,
    /// The sensitivity.
    Iso,
    /// The exposure bias.
    ExposureBias,
    /// Whether the flash fired.
    Flash,
    /// Where it was taken.
    Coordinates,
    /// What that place is called.
    Place,
    /// How high.
    Altitude,
    /// How exact the coordinates are.
    Accuracy,
    /// The satellite clock at the fix.
    GpsTime,
    /// Which way the camera faced.
    Direction,
    /// Whether the coordinates may be offset, because the file named no datum inside China.
    DatumUncertain,
    /// The album.
    Album,
    /// The other albums the same photo is in.
    OtherAlbums,
    /// The user's labels.
    Labels,
    /// The labels a model suggested.
    AiTags,
    /// The rating.
    Rating,
    /// The culling flag.
    Cull,
    /// Whether it is hidden from the default views.
    Hidden,
    /// The stack it belongs to.
    Stack,
    /// How many regions the user marked.
    Regions,
    /// The name the original had.
    FileName,
    /// When it entered the library.
    ImportedAt,
    /// The original's SHA-256.
    Hash,
    /// Whether the original is on this device.
    OriginalHere,
    /// Whether it is in trash.
    InTrash,
    /// Whether a placeholder is stored to show before any picture.
    Placeholder,
    /// How many signed records its history holds.
    SignedRecords,
}

impl From<InfoField> for FfiInfoField {
    fn from(it: InfoField) -> Self {
        match it {
            InfoField::Caption => Self::Caption,
            InfoField::CapturedAt => Self::CapturedAt,
            InfoField::CaptureSource => Self::CaptureSource,
            InfoField::CaptureOffset => Self::CaptureOffset,
            InfoField::Kind => Self::Kind,
            InfoField::ContentType => Self::ContentType,
            InfoField::Dimensions => Self::Dimensions,
            InfoField::VideoCodec => Self::VideoCodec,
            InfoField::FrameRate => Self::FrameRate,
            InfoField::Duration => Self::Duration,
            InfoField::CameraMake => Self::CameraMake,
            InfoField::CameraModel => Self::CameraModel,
            InfoField::CameraSerial => Self::CameraSerial,
            InfoField::LensMake => Self::LensMake,
            InfoField::LensModel => Self::LensModel,
            InfoField::FocalLength => Self::FocalLength,
            InfoField::FocalLength35mm => Self::FocalLength35mm,
            InfoField::Aperture => Self::Aperture,
            InfoField::ExposureTime => Self::ExposureTime,
            InfoField::Iso => Self::Iso,
            InfoField::ExposureBias => Self::ExposureBias,
            InfoField::Flash => Self::Flash,
            InfoField::Coordinates => Self::Coordinates,
            InfoField::Place => Self::Place,
            InfoField::Altitude => Self::Altitude,
            InfoField::Accuracy => Self::Accuracy,
            InfoField::GpsTime => Self::GpsTime,
            InfoField::Direction => Self::Direction,
            InfoField::DatumUncertain => Self::DatumUncertain,
            InfoField::Album => Self::Album,
            InfoField::OtherAlbums => Self::OtherAlbums,
            InfoField::Labels => Self::Labels,
            InfoField::AiTags => Self::AiTags,
            InfoField::Rating => Self::Rating,
            InfoField::Cull => Self::Cull,
            InfoField::Hidden => Self::Hidden,
            InfoField::Stack => Self::Stack,
            InfoField::Regions => Self::Regions,
            InfoField::FileName => Self::FileName,
            InfoField::ImportedAt => Self::ImportedAt,
            InfoField::Hash => Self::Hash,
            InfoField::OriginalHere => Self::OriginalHere,
            InfoField::InTrash => Self::InTrash,
            InfoField::Placeholder => Self::Placeholder,
            InfoField::SignedRecords => Self::SignedRecords,
        }
    }
}

/// The facts of one asset, in the order they are shown.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FfiAssetInfo {
    /// The asset.
    pub asset_id: String,
    /// Every section, always all of them.
    pub sections: Vec<FfiInfoSection>,
}

/// One section and its rows.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FfiInfoSection {
    /// Which section.
    pub id: FfiInfoSectionId,
    /// Every row, always all of them.
    pub rows: Vec<FfiInfoRow>,
}

/// One fact.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FfiInfoRow {
    /// What it is about.
    pub field: FfiInfoField,
    /// The value in force, or why there is none.
    pub content: FfiInfoContent,
    /// What the original recorded, when a correction of the user's overrides it.
    pub imported: Option<FfiInfoContent>,
}

/// A value, or why there is none.
#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum FfiInfoContent {
    /// The value.
    Known {
        /// It.
        value: FfiInfoValue,
    },
    /// The user may set it and has not, or has cleared it.
    NotSet,
    /// Its source never recorded it.
    NotRecorded,
}

/// A typed value, in metric units. The names inside are the core's
/// [`InfoValue`]'s.
#[derive(Debug, Clone, PartialEq, uniffi::Enum)]
pub enum FfiInfoValue {
    /// The user's or the file's own words.
    Text {
        /// The words.
        text: String,
    },
    /// Several, sorted.
    Texts {
        /// Each.
        texts: Vec<String>,
    },
    /// One of a closed set of names the app translates.
    Choice {
        /// The name.
        choice: String,
    },
    /// When it was taken, RFC 3339; without an offset, and no moment, when `floating`.
    CaptureTime {
        /// The time.
        time: String,
        /// Whether it names no moment.
        floating: bool,
    },
    /// A moment, RFC 3339.
    Instant {
        /// The moment.
        time: String,
    },
    /// Pixels.
    Dimensions {
        /// Width.
        width: u32,
        /// Height.
        height: u32,
    },
    /// Millimetres, an f-number, seconds, EV or frames per second, by its field.
    Rational {
        /// The numerator.
        numerator: i64,
        /// The denominator, never zero.
        denominator: i64,
    },
    /// Metres, and what they are measured from or mean.
    Metres {
        /// The metres; [`length_in_region`] says how to show them.
        metres: f64,
        /// `sea-level`, `ellipsoid`, `bound`, `one-sigma`, `cep50` or `unspecified`.
        reference: String,
    },
    /// Degrees clockwise from north.
    Bearing {
        /// The degrees.
        degrees: f64,
        /// `true` or `magnetic` north, when the camera said.
        north: Option<String>,
    },
    /// A position, in its own datum.
    Coordinates {
        /// Latitude.
        lat: f64,
        /// Longitude.
        lon: f64,
        /// Whether the datum is GCJ-02 rather than WGS-84.
        gcj02: bool,
        /// `exif`, `manual` or `derived`.
        source: String,
    },
    /// Something with a name and an id.
    Named {
        /// The id.
        id: String,
        /// The name, when it has one.
        name: Option<String>,
    },
    /// A place in a stack.
    StackPlace {
        /// The stack.
        stack_id: String,
        /// `primary`, `member` or `proxy`.
        role: String,
    },
    /// How many.
    Count {
        /// The number.
        count: u64,
    },
    /// Yes or no.
    Flag {
        /// The answer.
        flag: bool,
    },
}

impl From<InfoValue> for FfiInfoValue {
    fn from(value: InfoValue) -> Self {
        match value {
            InfoValue::Text { text } => Self::Text { text },
            InfoValue::Texts { texts } => Self::Texts { texts },
            InfoValue::Choice { choice } => Self::Choice {
                choice: choice.to_owned(),
            },
            InfoValue::CaptureTime { time, floating } => Self::CaptureTime { time, floating },
            InfoValue::Instant { time } => Self::Instant { time },
            InfoValue::Dimensions { width, height } => Self::Dimensions { width, height },
            InfoValue::Rational {
                numerator,
                denominator,
            } => Self::Rational {
                numerator,
                denominator,
            },
            InfoValue::Metres { metres, reference } => Self::Metres {
                metres,
                reference: reference.to_owned(),
            },
            InfoValue::Bearing { degrees, north } => Self::Bearing {
                degrees,
                north: north.map(str::to_owned),
            },
            InfoValue::Coordinates {
                lat,
                lon,
                datum,
                source,
            } => Self::Coordinates {
                lat,
                lon,
                gcj02: datum == GpsDatum::Gcj02,
                source: source.to_owned(),
            },
            InfoValue::Named { id, name } => Self::Named {
                id: id.to_string(),
                name,
            },
            InfoValue::StackPlace { stack_id, role } => Self::StackPlace {
                stack_id: stack_id.to_string(),
                role: role.to_owned(),
            },
            InfoValue::Count { count } => Self::Count { count },
            InfoValue::Flag { flag } => Self::Flag { flag },
        }
    }
}

impl From<InfoContent> for FfiInfoContent {
    fn from(content: InfoContent) -> Self {
        match content {
            InfoContent::Known(value) => Self::Known {
                value: value.into(),
            },
            InfoContent::NotSet => Self::NotSet,
            InfoContent::NotRecorded => Self::NotRecorded,
        }
    }
}

impl From<InfoRow> for FfiInfoRow {
    fn from(row: InfoRow) -> Self {
        Self {
            field: row.field.into(),
            content: row.content.into(),
            imported: row.imported.map(Into::into),
        }
    }
}

impl From<InfoSection> for FfiInfoSection {
    fn from(section: InfoSection) -> Self {
        Self {
            id: section.id.into(),
            rows: section.rows.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<AssetInfo> for FfiAssetInfo {
    fn from(info: AssetInfo) -> Self {
        Self {
            asset_id: info.asset_id.to_string(),
            sections: info.sections.into_iter().map(Into::into).collect(),
        }
    }
}

#[uniffi::export]
impl FfiWorkspace {
    /// The Info page of `asset_id`, or `None` for an asset this workspace does not hold. It
    /// reads the sidecar and the catalog only, so it is complete offline and with no original on
    /// the device. `languages` are the BCP-47 tags to look a cached place name up in; none is
    /// English.
    pub fn asset_info(
        &self,
        asset_id: String,
        languages: Vec<String>,
    ) -> Result<Option<FfiAssetInfo>, FfiError> {
        let asset_id = parse_uuid("asset_id", &asset_id)?;
        let languages = Languages::new(languages).map_err(|e| FfiError::InvalidArgument {
            detail: format!("languages: {e}"),
        })?;
        self.with(|ws| {
            let place = ws
                .place_of(&asset_id, &languages)
                .map_err(|e| FfiError::Workspace {
                    detail: e.to_string(),
                })?;
            Ok(ws
                .asset_info(&asset_id, place.map(|place| place.name.label))
                .map(Into::into))
        })
    }
}

/// A length for a reader: the app formats `value` with `decimals` for the region, and puts it in
/// the message `key` names.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct FfiLength {
    /// How many units, rounded.
    pub value: f64,
    /// How many decimals to show.
    pub decimals: u8,
    /// The catalog key of the unit's message, whose argument is `value`.
    pub key: String,
    /// The unit.
    pub unit: FfiLengthUnit,
}

/// The unit a length is shown in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FfiLengthUnit {
    /// Metres.
    Metre,
    /// Kilometres.
    Kilometre,
    /// Feet.
    Foot,
    /// Miles.
    Mile,
}

/// `metres` in the units `region` (`US`, `en-CA`) reads. For display only: never store, send or
/// parse it.
#[uniffi::export]
#[must_use]
pub fn length_in_region(metres: f64, region: String) -> FfiLength {
    let length = Length::of(metres, &region);
    FfiLength {
        value: length.value,
        decimals: length.decimals,
        key: length.unit.key().to_owned(),
        unit: match length.unit {
            LengthUnit::Metre => FfiLengthUnit::Metre,
            LengthUnit::Kilometre => FfiLengthUnit::Kilometre,
            LengthUnit::Foot => FfiLengthUnit::Foot,
            LengthUnit::Mile => FfiLengthUnit::Mile,
        },
    }
}
