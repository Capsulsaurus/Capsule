//! The facts of one asset, as every client shows them (design/clients § Asset Info Page).
//!
//! [`AssetInfo::project`] is the only reader of the sidecar an info page needs. It gives the same
//! sections and rows, in the same order, for every asset: a value nobody recorded is a row that
//! says so. Values are typed and in metric units. How a value is worded, and in which units, is
//! the client's, for the reader's region.

use serde::Serialize;
use uuid::Uuid;

use super::gps_capture::{AccuracyKind, DatumAmbiguity, HeightReference, NorthReference};
use super::{CullFlag, Gps, GpsSource, MediaSubtype, SidecarV1, StackRole};
use crate::domain::{CaptureTime, GpsDatum};

/// What the catalog knows of an asset that its sidecar does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogFacts {
    /// The album it is in.
    pub album_id: Uuid,
    /// The album's name.
    pub album_name: Option<String>,
    /// The names of the other albums the same photo is in, or the id of one without a name.
    pub other_albums: Vec<String>,
    /// The cached name of where it was taken.
    pub place: Option<String>,
    /// Whether the original is on this device.
    pub original_here: bool,
    /// Whether it is in trash.
    pub in_trash: bool,
    /// How many signed records its history holds.
    pub signed_records: u64,
}

/// The facts of one asset, in the order they are shown.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssetInfo {
    /// The asset.
    pub asset_id: Uuid,
    /// Every section, always all of them.
    pub sections: Vec<InfoSection>,
}

/// One section and its rows.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InfoSection {
    /// Which section.
    pub id: InfoSectionId,
    /// Every row, always all of them.
    pub rows: Vec<InfoRow>,
}

/// The sections, in their order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InfoSectionId {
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

/// What a row is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InfoField {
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
    #[serde(rename = "focal-length-35mm")]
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

/// One fact.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InfoRow {
    /// What it is about.
    pub field: InfoField,
    /// The value in force, or why there is none.
    #[serde(flatten)]
    pub content: InfoContent,
    /// What the original recorded, when a correction of the user's overrides it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imported: Option<InfoContent>,
}

/// A value, or why there is none.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "state", content = "value", rename_all = "kebab-case")]
pub enum InfoContent {
    /// The value.
    Known(InfoValue),
    /// The user may set it and has not, or has cleared it.
    NotSet,
    /// Its source never recorded it.
    NotRecorded,
}

/// A typed value. Units are in the names; wording is the client's.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum InfoValue {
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
    /// One of a closed set of names the client translates.
    Choice {
        /// The name.
        choice: &'static str,
    },
    /// When it was taken, RFC 3339. Without an offset when nobody recorded one, and then it is
    /// what the clock on the wall showed and names no moment.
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
    /// A fraction: millimetres, an f-number, seconds, EV or frames per second, by its field.
    Rational {
        /// The numerator.
        numerator: i64,
        /// The denominator, never zero.
        denominator: i64,
    },
    /// Metres, and what they are measured from or mean.
    Metres {
        /// The metres.
        metres: f64,
        /// `sea-level`, `ellipsoid`, `bound`, `one-sigma`, `cep50` or `unspecified`.
        reference: &'static str,
    },
    /// Degrees clockwise from north.
    Bearing {
        /// The degrees.
        degrees: f64,
        /// `true` or `magnetic` north, when the camera said.
        north: Option<&'static str>,
    },
    /// A position, in its own datum.
    Coordinates {
        /// Latitude.
        lat: f64,
        /// Longitude.
        lon: f64,
        /// The datum, never converted.
        datum: GpsDatum,
        /// Who said so: `exif`, `manual` or `derived`.
        source: &'static str,
    },
    /// Something with a name and an id.
    Named {
        /// The id.
        id: Uuid,
        /// The name, when it has one.
        name: Option<String>,
    },
    /// A place in a stack.
    StackPlace {
        /// The stack.
        stack_id: Uuid,
        /// `primary`, `member` or `proxy`.
        role: &'static str,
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

fn text(text: impl Into<String>) -> InfoValue {
    InfoValue::Text { text: text.into() }
}

/// A fact the file recorded, or did not.
fn recorded(field: InfoField, value: Option<InfoValue>) -> InfoRow {
    InfoRow {
        field,
        content: value.map_or(InfoContent::NotRecorded, InfoContent::Known),
        imported: None,
    }
}

/// A fact the user sets, or has not.
fn settable(field: InfoField, value: Option<InfoValue>) -> InfoRow {
    InfoRow {
        field,
        content: value.map_or(InfoContent::NotSet, InfoContent::Known),
        imported: None,
    }
}

/// A fact that always has an answer.
fn known(field: InfoField, value: InfoValue) -> InfoRow {
    settable(field, Some(value))
}

fn capture_time(recorded: &str) -> InfoValue {
    InfoValue::CaptureTime {
        time: recorded.to_owned(),
        floating: matches!(recorded.parse(), Ok(CaptureTime::Floating(_))),
    }
}

fn coordinates(gps: &Gps) -> InfoValue {
    InfoValue::Coordinates {
        lat: gps.lat,
        lon: gps.lon,
        datum: gps.datum,
        source: match gps.source {
            GpsSource::Exif => "exif",
            GpsSource::Manual => "manual",
            GpsSource::Derived => "derived",
        },
    }
}

fn sorted(texts: impl IntoIterator<Item = String>) -> Option<InfoValue> {
    let mut texts: Vec<String> = texts.into_iter().collect();
    texts.sort();
    texts.dedup();
    (!texts.is_empty()).then_some(InfoValue::Texts { texts })
}

impl AssetInfo {
    /// Every fact of the asset `sidecar` describes.
    #[must_use]
    pub fn project(sidecar: &SidecarV1, facts: &CatalogFacts) -> Self {
        let section = |id, rows| InfoSection { id, rows };
        Self {
            asset_id: sidecar.uuid,
            sections: vec![
                section(
                    InfoSectionId::Caption,
                    vec![settable(
                        InfoField::Caption,
                        sidecar.caption.get().filter(|c| !c.is_empty()).map(text),
                    )],
                ),
                section(InfoSectionId::Capture, capture(sidecar)),
                section(InfoSectionId::Camera, camera(sidecar)),
                section(InfoSectionId::Location, location(sidecar, facts)),
                section(InfoSectionId::Organization, organization(sidecar, facts)),
                section(InfoSectionId::Library, library(sidecar, facts)),
            ],
        }
    }

    /// The row about `field`. Every asset has every row.
    #[must_use]
    pub fn row(&self, field: InfoField) -> Option<&InfoRow> {
        self.sections
            .iter()
            .flat_map(|section| &section.rows)
            .find(|row| row.field == field)
    }
}

fn capture(sidecar: &SidecarV1) -> Vec<InfoRow> {
    use InfoField as F;
    let mut taken = known(
        F::CapturedAt,
        capture_time(sidecar.effective_capture_timestamp()),
    );
    let video = sidecar.video.as_ref();
    if sidecar.capture_timestamp_user.get().is_some() {
        taken.imported = Some(InfoContent::Known(capture_time(&sidecar.capture_timestamp)));
    }
    vec![
        taken,
        recorded(
            F::CaptureSource,
            sidecar.capture_source.map(|source| InfoValue::Choice {
                choice: source.as_str(),
            }),
        ),
        recorded(
            F::CaptureOffset,
            sidecar.capture_tz.as_ref().map(|tz| InfoValue::Choice {
                choice: tz.source.as_str(),
            }),
        ),
        recorded(
            F::Kind,
            sidecar.media_subtype.map(|kind| InfoValue::Choice {
                choice: match kind {
                    MediaSubtype::Screenshot => "screenshot",
                    MediaSubtype::ScreenRecording => "screen_recording",
                },
            }),
        ),
        known(F::ContentType, text(&sidecar.content_type)),
        recorded(
            F::Dimensions,
            sidecar.dimensions.as_ref().map(|d| InfoValue::Dimensions {
                width: d.width,
                height: d.height,
            }),
        ),
        recorded(
            F::VideoCodec,
            video.and_then(|v| v.codec.as_ref()).map(text),
        ),
        recorded(
            F::FrameRate,
            video
                .and_then(|v| v.frame_rate)
                .filter(|[_, denominator]| *denominator != 0)
                .map(|[numerator, denominator]| InfoValue::Rational {
                    numerator: numerator.into(),
                    denominator: denominator.into(),
                }),
        ),
        recorded(
            F::Duration,
            video
                .and_then(|v| i64::try_from(v.duration_ms?).ok())
                .map(|milliseconds| InfoValue::Rational {
                    numerator: milliseconds,
                    denominator: 1000,
                }),
        ),
    ]
}

fn camera(sidecar: &SidecarV1) -> Vec<InfoRow> {
    use InfoField as F;
    let settings = sidecar.capture_settings.as_ref();
    let words = |field, value: Option<&String>| {
        recorded(field, value.filter(|value| !value.is_empty()).map(text))
    };
    let ratio = |field, value: Option<[i64; 2]>| {
        recorded(
            field,
            value
                .filter(|[_, denominator]| *denominator != 0)
                .map(|[numerator, denominator]| InfoValue::Rational {
                    numerator,
                    denominator,
                }),
        )
    };
    let count = |field, value: Option<u32>| {
        recorded(
            field,
            value.map(|count| InfoValue::Count {
                count: count.into(),
            }),
        )
    };
    let unsigned = |pair: [u32; 2]| pair.map(i64::from);
    vec![
        words(F::CameraMake, settings.and_then(|s| s.camera_make.as_ref())),
        words(
            F::CameraModel,
            sidecar.camera_id.as_ref().map(|camera| &camera.model),
        ),
        words(
            F::CameraSerial,
            sidecar.camera_id.as_ref().map(|camera| &camera.serial),
        ),
        words(F::LensMake, settings.and_then(|s| s.lens_make.as_ref())),
        words(F::LensModel, settings.and_then(|s| s.lens_model.as_ref())),
        ratio(
            F::FocalLength,
            settings.and_then(|s| s.focal_length).map(unsigned),
        ),
        count(
            F::FocalLength35mm,
            settings.and_then(|s| s.focal_length_35mm),
        ),
        ratio(F::Aperture, settings.and_then(|s| s.f_number).map(unsigned)),
        ratio(
            F::ExposureTime,
            settings.and_then(|s| s.exposure_time).map(unsigned),
        ),
        count(F::Iso, settings.and_then(|s| s.iso)),
        ratio(
            F::ExposureBias,
            settings
                .and_then(|s| s.exposure_bias)
                .map(|pair| pair.map(i64::from)),
        ),
        recorded(
            F::Flash,
            settings
                .and_then(|s| s.flash_fired)
                .map(|flag| InfoValue::Flag { flag }),
        ),
    ]
}

fn location(sidecar: &SidecarV1, facts: &CatalogFacts) -> Vec<InfoRow> {
    use InfoField as F;
    // A correction may be "no location". What the camera recorded about its own fix never
    // describes the user's pin, so beside a correction it is shown as what the original said.
    let edited = sidecar.gps_user.get().is_some();
    let position = sidecar.effective_gps().map(coordinates);
    let mut pin = if edited {
        settable(F::Coordinates, position)
    } else {
        recorded(F::Coordinates, position)
    };
    if edited {
        pin.imported = Some(
            sidecar
                .gps
                .as_ref()
                .map_or(InfoContent::NotRecorded, |gps| {
                    InfoContent::Known(coordinates(gps))
                }),
        );
    }
    let of_fix = |field, value: Option<InfoValue>| {
        if edited {
            InfoRow {
                field,
                content: InfoContent::NotRecorded,
                imported: value.map(InfoContent::Known),
            }
        } else {
            recorded(field, value)
        }
    };
    let fix = sidecar.gps_capture.as_ref();
    vec![
        pin,
        recorded(F::Place, facts.place.as_ref().map(text)),
        of_fix(
            F::Altitude,
            fix.and_then(|f| f.alt.as_ref())
                .map(|alt| InfoValue::Metres {
                    metres: alt.m,
                    reference: match alt.reference {
                        HeightReference::Msl => "sea-level",
                        HeightReference::Ellipsoid => "ellipsoid",
                    },
                }),
        ),
        of_fix(
            F::Accuracy,
            fix.and_then(|f| f.accuracy.as_ref())
                .map(|accuracy| InfoValue::Metres {
                    metres: accuracy.m,
                    reference: match accuracy.kind {
                        AccuracyKind::Bound => "bound",
                        AccuracyKind::OneSigma => "one-sigma",
                        AccuracyKind::Cep50 => "cep50",
                        AccuracyKind::Unspecified => "unspecified",
                    },
                }),
        ),
        of_fix(
            F::GpsTime,
            fix.and_then(|f| f.gps_time.clone())
                .map(|time| InfoValue::Instant { time }),
        ),
        of_fix(
            F::Direction,
            fix.and_then(|f| f.direction.as_ref())
                .map(|direction| InfoValue::Bearing {
                    degrees: direction.deg,
                    north: direction.reference.map(|north| match north {
                        NorthReference::True => "true",
                        NorthReference::Magnetic => "magnetic",
                    }),
                }),
        ),
        of_fix(
            F::DatumUncertain,
            sidecar.gps.as_ref().map(|_| InfoValue::Flag {
                flag: fix.is_some_and(|f| {
                    matches!(f.datum_ambiguity, Some(DatumAmbiguity::PossiblyGcj02))
                }),
            }),
        ),
    ]
}

fn organization(sidecar: &SidecarV1, facts: &CatalogFacts) -> Vec<InfoRow> {
    use InfoField as F;
    vec![
        known(
            F::Album,
            InfoValue::Named {
                id: facts.album_id,
                name: facts.album_name.clone(),
            },
        ),
        settable(F::OtherAlbums, sorted(facts.other_albums.iter().cloned())),
        settable(F::Labels, sorted(sidecar.tags_user.value())),
        recorded(
            F::AiTags,
            sorted(sidecar.tags_ai.value().into_iter().map(|tag| tag.tag)),
        ),
        settable(
            F::Rating,
            sidecar.rating.get().map(|stars| InfoValue::Count {
                count: (*stars).into(),
            }),
        ),
        settable(
            F::Cull,
            sidecar.cull.get().map(|flag| InfoValue::Choice {
                choice: match flag {
                    CullFlag::Pick => "pick",
                    CullFlag::Neutral => "neutral",
                    CullFlag::Reject => "reject",
                },
            }),
        ),
        known(
            F::Hidden,
            InfoValue::Flag {
                flag: sidecar.hidden.get().copied().unwrap_or(false),
            },
        ),
        settable(
            F::Stack,
            sidecar
                .stack_membership
                .get()
                .and_then(Option::as_ref)
                .map(|place| InfoValue::StackPlace {
                    stack_id: place.stack_id,
                    role: match place.role {
                        StackRole::Primary => "primary",
                        StackRole::Member => "member",
                        StackRole::Proxy => "proxy",
                    },
                }),
        ),
        known(
            F::Regions,
            InfoValue::Count {
                count: sidecar
                    .regions
                    .values()
                    .filter(|region| region.get().is_some_and(Option::is_some))
                    .count() as u64,
            },
        ),
    ]
}

fn library(sidecar: &SidecarV1, facts: &CatalogFacts) -> Vec<InfoRow> {
    use InfoField as F;
    let flag = |field, flag| known(field, InfoValue::Flag { flag });
    vec![
        recorded(F::FileName, sidecar.original_filename.as_ref().map(text)),
        known(
            F::ImportedAt,
            InfoValue::Instant {
                time: sidecar.import_timestamp.clone(),
            },
        ),
        known(F::Hash, text(sidecar.hash.to_hex())),
        flag(F::OriginalHere, facts.original_here),
        flag(F::InTrash, facts.in_trash),
        flag(F::Placeholder, sidecar.lqip.is_some()),
        known(
            F::SignedRecords,
            InfoValue::Count {
                count: facts.signed_records,
            },
        ),
    ]
}

#[cfg(test)]
mod tests;
