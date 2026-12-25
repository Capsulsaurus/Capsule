//! The closed predicate of a smart album or saved search, and its evaluation
//! (SSoT: [Smart Albums]).
//!
//! A field, an operator and an operand of the wrong type cannot be built or decoded: each field
//! is a [`Term`] variant that holds only the operators it has. What a type cannot say, the sizes,
//! is checked by [`Predicate::validate`].
//!
//! The fields whose data does not exist yet are absent: people, AI tags and recognised text.
//!
//! [Smart Albums]: https://docs/design/organization/smart-albums/

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{GpsTerm, LabelContext};
use crate::content_type::{IMAGE_TYPES, RAW_TYPES, VIDEO_TYPES};
use crate::domain::{CaptureTime, StackType};
use crate::search::fold;
use crate::sidecar::capture_facts::MediaSubtype;
use crate::sidecar::sidecar_v1::{CullFlag, SidecarV1};

/// The most terms in one predicate.
pub const MAX_TERMS: usize = 64;
/// The most levels, a lone term being one.
pub const MAX_DEPTH: usize = 8;
/// The most members of a set operand.
pub const MAX_SET_MEMBERS: usize = 64;
/// The longest text operand or set member, in bytes.
pub const MAX_TEXT_BYTES: usize = 256;
/// The `content_type` operand that stands for every RAW type.
pub const RAW: &str = "raw";

/// Which assets belong. An empty [`All`](Self::All) matches every asset, an empty
/// [`Any`](Self::Any) none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Predicate {
    /// Every one of them matches.
    All(Vec<Self>),
    /// At least one of them matches.
    Any(Vec<Self>),
    /// It does not match.
    Not(Box<Self>),
    /// One field, compared.
    Term(Term),
}

/// One field with its operator and operand.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "field", content = "match")]
pub enum Term {
    /// The effective capture time.
    #[serde(rename = "capture_time")]
    CaptureTime(TimeMatch),
    /// When the asset was imported.
    #[serde(rename = "import_time")]
    ImportTime(TimeMatch),
    /// The media type, or [`RAW`].
    #[serde(rename = "content_type")]
    ContentType(OneOf<String>),
    /// Photo, video or Live Photo.
    #[serde(rename = "media_kind")]
    MediaKind(OneOf<MediaKind>),
    /// Screenshot or screen recording.
    #[serde(rename = "media_subtype")]
    MediaSubtype(OneOf<MediaSubtype>),
    /// The rating; an unrated asset has 0.
    #[serde(rename = "rating")]
    Rating(NumberMatch),
    /// The width in pixels.
    #[serde(rename = "dimensions.width")]
    Width(NumberMatch),
    /// The height in pixels.
    #[serde(rename = "dimensions.height")]
    Height(NumberMatch),
    /// The sensitivity.
    #[serde(rename = "capture_settings.iso")]
    Iso(NumberMatch),
    /// The focal length, as on a 35 mm camera.
    #[serde(rename = "capture_settings.focal_length_35mm")]
    FocalLength35mm(NumberMatch),
    /// The culling flag.
    #[serde(rename = "cull")]
    Cull(Is<CullFlag>),
    /// Whether the asset is hidden. A predicate with this term matches nothing outside a gated
    /// context.
    #[serde(rename = "hidden")]
    Hidden(Is<bool>),
    /// The labels at every level.
    #[serde(rename = "tags_user")]
    Labels(SetMatch<String>),
    /// What the stack the asset is in groups.
    #[serde(rename = "stack_type")]
    StackType(SetMatch<StackType>),
    /// The container album.
    #[serde(rename = "album_id")]
    Album(SetMatch<Uuid>),
    /// The device that imported it.
    #[serde(rename = "device_id")]
    Device(SetMatch<Uuid>),
    /// The caption, and the labels at every level.
    #[serde(rename = "text")]
    Text(TextMatch),
    /// The camera's make and model.
    #[serde(rename = "camera")]
    Camera(TextMatch),
    /// The lens's make and model.
    #[serde(rename = "lens")]
    Lens(TextMatch),
    /// The location.
    #[serde(rename = "gps")]
    Gps(GpsTerm),
    /// Whether it has something.
    #[serde(rename = "presence")]
    Has(Presence),
}

/// Something an asset has or has not. A location is [`GpsTerm::Exists`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    /// A caption that is not empty.
    Caption(bool),
    /// A label at any level.
    TagsUser(bool),
    /// A camera body.
    CameraId(bool),
    /// Any recorded lens or exposure.
    CaptureSettings(bool),
}

/// What kind of thing an asset is to its owner: the still of a Live Photo and its clip are both
/// [`Live`](Self::Live).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    /// A still.
    Photo,
    /// A video.
    Video,
    /// A member of a Live Photo.
    Live,
}

/// The one value of a state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Is<T> {
    /// It is this.
    Is(T),
}

/// A value of a closed set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OneOf<T> {
    /// It is this one.
    Eq(T),
    /// It is one of these.
    In(Vec<T>),
}

/// A number, bounds included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NumberMatch {
    /// This number.
    Eq(u32),
    /// At least this.
    Gte(u32),
    /// At most this.
    Lte(u32),
    /// Between these.
    InRange(u32, u32),
}

/// Membership of a set. Text compares after [`fold`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetMatch<T> {
    /// It has this one.
    Contains(T),
    /// It has one of these.
    ContainsAny(Vec<T>),
    /// It has all of these.
    ContainsAll(Vec<T>),
}

/// Text, compared after [`fold`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextMatch {
    /// It contains this.
    Matches(String),
    /// It is this and no more.
    Eq(String),
}

/// A time against one or two moments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeMatch {
    /// Earlier than this.
    Before(Moment),
    /// At this or later.
    After(Moment),
    /// From the first up to, and not at, the second.
    InRange(Moment, Moment),
}

/// A moment in a predicate. With an offset it is an instant, which a capture time of unknown
/// offset never matches; without one it is what the clock on the wall showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Moment(CaptureTime);

impl Moment {
    /// The wall-clock time `local`.
    #[must_use]
    pub const fn local(local: jiff::civil::DateTime) -> Self {
        Self(CaptureTime::Floating(local))
    }

    /// The clock reading in seconds, for a sorted index of them; `None` for an instant.
    #[must_use]
    pub fn local_seconds(self) -> Option<i64> {
        matches!(self.0, CaptureTime::Floating(_)).then(|| self.0.local_seconds())
    }

    /// Whether `time` is earlier; `None` when the two cannot be compared.
    fn is_after(self, time: &CaptureTime) -> Option<bool> {
        match self.0 {
            CaptureTime::Floating(_) => Some(time.local_seconds() < self.0.local_seconds()),
            CaptureTime::Instant { at, .. } => Some(time.instant_seconds()? < at.as_second()),
        }
    }
}

impl From<Moment> for String {
    fn from(moment: Moment) -> Self {
        moment.0.to_string()
    }
}

impl TryFrom<String> for Moment {
    type Error = PredicateError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if let Ok(date) = text.parse::<jiff::civil::Date>()
            && text.len() == 10
        {
            return Ok(Self::local(date.to_datetime(jiff::civil::Time::midnight())));
        }
        text.parse().map(Self).map_err(|_| PredicateError::Time)
    }
}

/// Why a predicate was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PredicateError {
    /// Too many terms.
    #[error("more than {MAX_TERMS} terms")]
    Terms,
    /// Nested too deeply.
    #[error("nested more than {MAX_DEPTH} deep")]
    Depth,
    /// A set operand is empty or too long.
    #[error("a set must have 1 to {MAX_SET_MEMBERS} members")]
    Members,
    /// A text operand is empty or too long.
    #[error("text must be 1 to {MAX_TEXT_BYTES} bytes")]
    Text,
    /// Not a date or a date and time.
    #[error("not an RFC 3339 date or date and time")]
    Time,
    /// Not a media type an asset can have.
    #[error("not a media type an asset can have")]
    ContentType,
}

/// What a predicate can see of one asset.
#[derive(Debug, Clone, Copy)]
pub struct AssetContext<'a> {
    /// Its sidecar, and the records of its stack and its album.
    pub labels: LabelContext<'a>,
    /// Its container album.
    pub album_id: Uuid,
    /// Whether the Hidden view's gate was passed.
    pub gated: bool,
}

impl Predicate {
    /// Check every bound of the grammar.
    ///
    /// # Errors
    ///
    /// The first bound that does not hold.
    pub fn validate(&self) -> Result<(), PredicateError> {
        if self.depth() > MAX_DEPTH {
            return Err(PredicateError::Depth);
        }
        if self.terms().len() > MAX_TERMS {
            return Err(PredicateError::Terms);
        }
        self.terms().into_iter().try_for_each(Term::validate)
    }

    /// How deeply it nests; a lone term is 1.
    #[must_use]
    pub fn depth(&self) -> usize {
        match self {
            Self::All(of) | Self::Any(of) => 1 + of.iter().map(Self::depth).max().unwrap_or(0),
            Self::Not(of) => 1 + of.depth(),
            Self::Term(_) => 1,
        }
    }

    /// Its terms, in order.
    #[must_use]
    pub fn terms(&self) -> Vec<&Term> {
        match self {
            Self::All(of) | Self::Any(of) => of.iter().flat_map(Self::terms).collect(),
            Self::Not(of) => of.terms(),
            Self::Term(term) => vec![term],
        }
    }

    /// Whether the asset belongs: a pure function of the predicate and the synced data in
    /// `asset`. One that asks about hidden assets matches nothing outside a gated context.
    #[must_use]
    pub fn matches(&self, asset: &AssetContext<'_>) -> bool {
        let asks_for_hidden = || self.terms().iter().any(|t| matches!(t, Term::Hidden(_)));
        (asset.gated || !asks_for_hidden()) && self.holds(asset)
    }

    fn holds(&self, asset: &AssetContext<'_>) -> bool {
        match self {
            Self::All(of) => of.iter().all(|p| p.holds(asset)),
            Self::Any(of) => of.iter().any(|p| p.holds(asset)),
            Self::Not(of) => !of.holds(asset),
            Self::Term(term) => term.holds(asset),
        }
    }
}

impl Term {
    fn validate(&self) -> Result<(), PredicateError> {
        match self {
            Self::ContentType(of) => of.each(|of| {
                let known = [&IMAGE_TYPES[..], &RAW_TYPES, &VIDEO_TYPES]
                    .iter()
                    .any(|types| types.contains(&of.as_str()));
                (known || of == RAW)
                    .then_some(())
                    .ok_or(PredicateError::ContentType)
            }),
            Self::MediaKind(of) => of.each(|_| Ok(())),
            Self::MediaSubtype(of) => of.each(|_| Ok(())),
            Self::Gps(GpsTerm::DatumIn(of)) => members(of),
            Self::Labels(of) => of.each(|label| text(label)),
            Self::StackType(of) => of.each(|_| Ok(())),
            Self::Album(of) | Self::Device(of) => of.each(|_| Ok(())),
            Self::Text(TextMatch::Matches(of) | TextMatch::Eq(of))
            | Self::Camera(TextMatch::Matches(of) | TextMatch::Eq(of))
            | Self::Lens(TextMatch::Matches(of) | TextMatch::Eq(of)) => text(of),
            _ => Ok(()),
        }
    }

    fn holds(&self, asset: &AssetContext<'_>) -> bool {
        let sidecar = asset.labels.sidecar;
        let settings = sidecar.capture_settings.as_ref();
        match self {
            Self::CaptureTime(of) => sidecar
                .effective_capture_time()
                .is_some_and(|at| of.holds(&at)),
            Self::ImportTime(of) => sidecar
                .import_timestamp
                .parse()
                .is_ok_and(|at| of.holds(&at)),
            Self::ContentType(of) => of.holds(|wanted| {
                let actual = sidecar.content_type.as_str();
                wanted == actual || (wanted == RAW && RAW_TYPES.contains(&actual))
            }),
            Self::MediaKind(of) => media_kind(sidecar).is_some_and(|kind| of.holds(|k| *k == kind)),
            Self::MediaSubtype(of) => sidecar
                .media_subtype
                .as_ref()
                .is_some_and(|subtype| of.holds(|s| s == subtype)),
            Self::Rating(of) => of.holds(u32::from(sidecar.rating.get().copied().unwrap_or(0))),
            Self::Width(of) => sidecar
                .dimensions
                .as_ref()
                .is_some_and(|d| of.holds(d.width)),
            Self::Height(of) => sidecar
                .dimensions
                .as_ref()
                .is_some_and(|d| of.holds(d.height)),
            Self::Iso(of) => settings.and_then(|s| s.iso).is_some_and(|n| of.holds(n)),
            Self::FocalLength35mm(of) => settings
                .and_then(|s| s.focal_length_35mm)
                .is_some_and(|n| of.holds(n)),
            Self::Cull(Is::Is(of)) => sidecar.cull.get().copied().unwrap_or_default() == *of,
            Self::Hidden(Is::Is(of)) => sidecar.hidden.get().copied().unwrap_or(false) == *of,
            Self::Labels(of) => of.holds(|label| asset.labels.tags_user_contains(label)),
            Self::StackType(of) => {
                stack_type(sidecar).is_some_and(|stack| of.holds(|wanted| *wanted == stack))
            }
            Self::Album(of) => of.holds(|id| *id == asset.album_id),
            Self::Device(of) => of.holds(|id| *id == sidecar.device_id),
            Self::Text(of) => {
                let labels = asset.labels.all();
                of.holds(
                    sidecar
                        .caption
                        .get()
                        .map(String::as_str)
                        .into_iter()
                        .chain(labels.iter().map(String::as_str)),
                )
            }
            Self::Camera(of) => of.holds(camera_names(sidecar).iter().map(String::as_str)),
            Self::Lens(of) => of.holds(lens_names(sidecar).iter().map(String::as_str)),
            Self::Gps(of) => of.matches(sidecar),
            Self::Has(of) => match *of {
                Presence::Caption(wanted) => {
                    sidecar.caption.get().is_some_and(|c| !c.is_empty()) == wanted
                }
                Presence::TagsUser(wanted) => asset.labels.all().is_empty() != wanted,
                Presence::CameraId(wanted) => sidecar.camera_id.is_some() == wanted,
                Presence::CaptureSettings(wanted) => settings.is_some() == wanted,
            },
        }
    }
}

/// The names of the camera `sidecar` records: the model, the make, and the two together where the
/// model does not already start with the make.
#[must_use]
pub fn camera_names(sidecar: &SidecarV1) -> Vec<String> {
    let make = sidecar
        .capture_settings
        .as_ref()
        .and_then(|s| s.camera_make.as_deref());
    names(make, sidecar.camera_id.as_ref().map(|c| c.model.as_str()))
}

/// The names of the lens `sidecar` records, as [`camera_names`] gives those of the camera.
#[must_use]
pub fn lens_names(sidecar: &SidecarV1) -> Vec<String> {
    let settings = sidecar.capture_settings.as_ref();
    names(
        settings.and_then(|s| s.lens_make.as_deref()),
        settings.and_then(|s| s.lens_model.as_deref()),
    )
}

/// The first is the one to show.
fn names(make: Option<&str>, model: Option<&str>) -> Vec<String> {
    let given = |name: Option<&str>| name.filter(|n| !n.is_empty()).map(str::to_owned);
    let (make, model) = (given(make), given(model));
    let both = match (&make, &model) {
        (Some(make), Some(model)) if !fold(model).starts_with(&fold(make)) => {
            Some(format!("{make} {model}"))
        }
        _ => None,
    };
    both.into_iter().chain(model).chain(make).collect()
}

fn stack_type(sidecar: &SidecarV1) -> Option<StackType> {
    let membership = sidecar.stack_membership.get()?.as_ref()?;
    Some(membership.stack_type)
}

fn media_kind(sidecar: &SidecarV1) -> Option<MediaKind> {
    if stack_type(sidecar) == Some(StackType::LivePhoto) {
        return Some(MediaKind::Live);
    }
    let (kind, _) = sidecar.content_type.split_once('/')?;
    match kind {
        "image" => Some(MediaKind::Photo),
        "video" => Some(MediaKind::Video),
        _ => None,
    }
}

fn members<T>(of: &[T]) -> Result<(), PredicateError> {
    (1..=MAX_SET_MEMBERS)
        .contains(&of.len())
        .then_some(())
        .ok_or(PredicateError::Members)
}

fn text(of: &str) -> Result<(), PredicateError> {
    (1..=MAX_TEXT_BYTES)
        .contains(&of.len())
        .then_some(())
        .ok_or(PredicateError::Text)
}

type Check<T> = fn(&T) -> Result<(), PredicateError>;

impl<T> OneOf<T> {
    fn each(&self, check: Check<T>) -> Result<(), PredicateError> {
        match self {
            Self::Eq(of) => check(of),
            Self::In(of) => members(of).and_then(|()| of.iter().try_for_each(check)),
        }
    }

    fn holds(&self, is: impl Fn(&T) -> bool) -> bool {
        match self {
            Self::Eq(of) => is(of),
            Self::In(of) => of.iter().any(is),
        }
    }
}

impl<T> SetMatch<T> {
    fn each(&self, check: Check<T>) -> Result<(), PredicateError> {
        match self {
            Self::Contains(of) => check(of),
            Self::ContainsAny(of) | Self::ContainsAll(of) => {
                members(of).and_then(|()| of.iter().try_for_each(check))
            }
        }
    }

    fn holds(&self, has: impl Fn(&T) -> bool) -> bool {
        match self {
            Self::Contains(of) => has(of),
            Self::ContainsAny(of) => of.iter().any(has),
            Self::ContainsAll(of) => of.iter().all(has),
        }
    }
}

impl NumberMatch {
    fn holds(self, n: u32) -> bool {
        match self {
            Self::Eq(of) => n == of,
            Self::Gte(of) => n >= of,
            Self::Lte(of) => n <= of,
            Self::InRange(low, high) => (low..=high).contains(&n),
        }
    }
}

impl TextMatch {
    fn holds<'a>(&self, texts: impl IntoIterator<Item = &'a str>) -> bool {
        let mut texts = texts.into_iter().map(fold);
        match self {
            Self::Matches(of) => {
                let of = fold(of);
                // A lone accent folds to nothing, which every text contains.
                !of.is_empty() && texts.any(|text| text.contains(&of))
            }
            Self::Eq(of) => {
                let of = fold(of);
                texts.any(|text| text == of)
            }
        }
    }
}

impl TimeMatch {
    fn holds(self, time: &CaptureTime) -> bool {
        match self {
            Self::Before(end) => end.is_after(time) == Some(true),
            Self::After(start) => start.is_after(time) == Some(false),
            Self::InRange(start, end) => {
                start.is_after(time) == Some(false) && end.is_after(time) == Some(true)
            }
        }
    }
}

#[cfg(test)]
mod tests;
