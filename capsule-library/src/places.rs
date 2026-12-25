//! Place names from the offline geocoder (SSoT: design/places § Place Names).
//!
//! [`PlaceResolver`] is the seam: it names a whole cell, or says that the cell straddles a
//! boundary, and names one point. [`OfflineGeocoder`] implements it over placewise's packs, which
//! are memory-mapped files and one pack compiled into the program. Nothing here opens a network
//! connection, and no coordinate, cell or name is ever logged or put in an error.
//!
//! Which cells to ask about, and where the answers are kept, is
//! [`Workspace::name_places`](crate::lifecycle::Workspace::name_places).

pub mod datasets;

use std::fmt;
use std::path::Path;

use capsule_core::domain::{GeoBox, GeoDisc, Wgs84Location};
use capsule_core::search::fold;
use capsule_core::sidecar::GpsTerm;
use placewise::pack::ByteSource;
use placewise::pack::pw::{INSTALLED_FRAME_CACHE, Options, Pw};
use placewise::{Answer, Area, FindOptions, Geocoder, LookupOptions, Relation};
use sha2::{Digest as _, Sha256};

/// The pack that has every country's full outlines; without it only the bundled one is used.
const WORLD: &str = "world";

/// The fields a name is made of. Only these decide whether a cell straddles.
const NAME_FIELDS: [&str; 5] = ["country", "admin1", "city", "locality", "water"];

/// How far a cell is widened, in degrees: twice the grid the packs' coordinates are rounded to, so
/// a location on the cell's edge is inside the area whatever the rounding.
const EDGE_DEGREES: f64 = 2e-7;

/// The largest radius a place is given, in kilometres.
const LARGEST_KM: f64 = 500.0;

/// Why a place could not be named.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlaceError {
    /// Not a language tag.
    #[error("{0:?} is not a language tag, such as en or zh-Hans")]
    Language(String),
    /// Not a country's code.
    #[error("{0:?} is not a country code, such as CA")]
    Region(String),
    /// A dataset could not be read.
    #[error("the place-name data cannot be read: {0}")]
    Dataset(String),
    /// The geocoder refused a question. It carries no detail, which could hold a coordinate.
    #[error("the geocoder refused a lookup")]
    Refused,
}

impl From<placewise::pack::Error> for PlaceError {
    fn from(error: placewise::pack::Error) -> Self {
        Self::Dataset(error.to_string())
    }
}

impl From<placewise::Error> for PlaceError {
    fn from(error: placewise::Error) -> Self {
        match error {
            placewise::Error::Pack(error) => error.into(),
            _ => Self::Refused,
        }
    }
}

/// The languages names are wanted in, in order of preference: BCP-47 tags, or `local` for the
/// languages of the place's own region. After the last one the geocoder tries the place's own
/// languages, then English.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Languages(Vec<String>);

impl Languages {
    /// The languages `tags` name, in order and without repeats; English when there are none.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Language`] for text that is not a language tag.
    pub fn new<S: AsRef<str>>(tags: impl IntoIterator<Item = S>) -> Result<Self, PlaceError> {
        let mut languages: Vec<String> = Vec::new();
        for tag in tags {
            let tag = canonical_tag(tag.as_ref())?;
            if !languages.contains(&tag) {
                languages.push(tag);
            }
        }
        if languages.is_empty() {
            languages.push("en".to_owned());
        }
        Ok(Self(languages))
    }
}

/// The tags, comma-separated: how the cache and `--json` spell the languages.
impl fmt::Display for Languages {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join(","))
    }
}

/// `tag` in BCP-47's usual case (`zh-hans-hk` is `zh-Hans-HK`), so one language has one spelling.
fn canonical_tag(tag: &str) -> Result<String, PlaceError> {
    let refused = || PlaceError::Language(tag.to_owned());
    let mut canonical = String::with_capacity(tag.len());
    for (i, part) in tag.trim().split('-').enumerate() {
        if !(1..=8).contains(&part.len()) || !part.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(refused());
        }
        if i == 0 {
            if part.len() < 2 || !part.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Err(refused());
            }
            canonical.push_str(&part.to_ascii_lowercase());
            continue;
        }
        canonical.push('-');
        match part.len() {
            2 => canonical.push_str(&part.to_ascii_uppercase()),
            4 if part.as_bytes()[0].is_ascii_alphabetic() => {
                canonical.push_str(&part[..1].to_ascii_uppercase());
                canonical.push_str(&part[1..].to_ascii_lowercase());
            }
            _ => canonical.push_str(&part.to_ascii_lowercase()),
        }
    }
    Ok(canonical)
}

/// How much the installed data can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Only the pack compiled into the program: countries and their first-level regions.
    Bundled,
    /// Fetched packs.
    Installed,
}

impl Tier {
    /// The tier as the cache and `--json` spell it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bundled => "bundled",
            Self::Installed => "installed",
        }
    }
}

/// What names came from. Two devices with the same dataset show the same names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dataset {
    /// The geocoder.
    pub name: &'static str,
    /// The data release, and a digest of the geocoder's version and the packs in use.
    pub version: String,
    /// How much it can tell.
    pub tier: Tier,
}

/// Where something is, in words.
#[derive(Clone, PartialEq, Eq)]
pub struct PlaceName {
    /// The whole name: `Toronto, Ontario, Canada`, or a sea's or lake's name alone on the water.
    pub label: String,
    /// The country.
    pub country: Option<String>,
    /// The state, province or region.
    pub admin1: Option<String>,
    /// The city; `None` on the water, where the nearest one is somewhere else.
    pub city: Option<String>,
}

/// No name: it says where the user has been, and `Debug` output reaches logs.
impl fmt::Debug for PlaceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PlaceName(redacted)")
    }
}

/// What a resolver says of a whole cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellAnswer {
    /// Every point of it has this name, or none has one (`None`: the open sea, for one).
    Uniform(Option<PlaceName>),
    /// The name may differ inside it.
    Straddles,
}

/// Names cells and points, offline.
pub trait PlaceResolver {
    /// What the names come from.
    fn dataset(&self) -> &Dataset;

    /// The name that holds all over `area`.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when the data cannot be read.
    fn cell(&self, area: GeoBox, languages: &Languages) -> Result<CellAnswer, PlaceError>;

    /// The name of a WGS-84 point; `None` where nothing has one.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when the data cannot be read.
    fn point(
        &self,
        lat: f64,
        lon: f64,
        languages: &Languages,
    ) -> Result<Option<PlaceName>, PlaceError>;
}

/// Finds places by name, offline.
pub trait PlaceFinder {
    /// Where the place `name` is, as a disc of 1 km to 500 km: the best known place of that name.
    /// Given `around`, only one it lies in, and none that is larger than such a disc, as a
    /// country is: the caller has something better to go by. `None` when there is no such place,
    /// or the data cannot look up names, as the bundled one cannot.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when the data cannot be read.
    fn find(
        &self,
        name: &str,
        around: Option<Wgs84Location>,
        languages: &Languages,
    ) -> Result<Option<GpsTerm>, PlaceError>;
}

/// Knows no place.
impl PlaceFinder for () {
    fn find(
        &self,
        _: &str,
        _: Option<Wgs84Location>,
        _: &Languages,
    ) -> Result<Option<GpsTerm>, PlaceError> {
        Ok(None)
    }
}

impl PlaceFinder for OfflineGeocoder {
    fn find(
        &self,
        name: &str,
        around: Option<Wgs84Location>,
        languages: &Languages,
    ) -> Result<Option<GpsTerm>, PlaceError> {
        let mut options = FindOptions::default().languages(languages.0.iter().map(String::as_str));
        if let Some(at) = around {
            options = options.near(at.lat(), at.lon());
        }
        // The geocoder also answers with places of a similar name.
        let wanted = fold(name.split(',').next().unwrap_or(name).trim());
        let found = self.geocoder.find(name, &options)?;
        Ok(found.into_iter().find_map(|entity| {
            let place = &entity.place;
            let is_called = std::iter::once(&place.name)
                .chain(&place.name_en)
                .chain(&place.aliases)
                .chain(place.names.iter().map(|name| &name.text))
                .any(|name| fold(name) == wanted);
            if !is_called {
                return None;
            }
            if let Some(at) = around {
                let edges = entity.bbox;
                let area = GeoBox::new(edges.south, edges.west, edges.north, edges.east).ok()?;
                if entity.radius_km > LARGEST_KM || !area.contains(at) {
                    return None;
                }
            }
            let metres = entity.radius_km.clamp(1.0, LARGEST_KM) * 1000.0;
            GeoDisc::new(entity.point.lat, entity.point.lon, metres)
                .ok()
                .map(GpsTerm::Near)
        }))
    }
}

/// A pack's bytes: compiled into the program, or a memory-mapped file.
type PackBytes = Box<dyn ByteSource + Send + Sync>;

/// placewise over the packs this device holds.
pub struct OfflineGeocoder {
    geocoder: Geocoder<Pw<PackBytes>>,
    dataset: Dataset,
}

impl fmt::Debug for OfflineGeocoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OfflineGeocoder")
            .field("dataset", &self.dataset)
            .finish_non_exhaustive()
    }
}

impl OfflineGeocoder {
    /// Over the pack compiled into the program alone.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when it cannot be read.
    pub fn bundled() -> Result<Self, PlaceError> {
        let pack = pack(Box::new(placewise_world_admin::PACK))?;
        Self::over(vec![pack], Tier::Bundled)
    }

    /// Over the pack files `paths`, which were verified when they were installed. Without the
    /// world pack the others have nothing to stand on, so only the bundled one is used.
    ///
    /// # Errors
    ///
    /// [`PlaceError::Dataset`] when one cannot be read.
    pub fn open<P: AsRef<Path>>(paths: impl IntoIterator<Item = P>) -> Result<Self, PlaceError> {
        let mut packs = paths
            .into_iter()
            .map(|path| pack(Box::new(placewise_files::map_file(path.as_ref())?)))
            .collect::<Result<Vec<_>, PlaceError>>()?;
        // The geocoder reads the world pack first. The rest are sorted, so that one set of packs
        // is one dataset whatever order the directory listed them in.
        packs.sort_by_cached_key(|pack| {
            let (name, _) = identity(pack);
            (name != WORLD, name)
        });
        if packs.first().is_none_or(|pack| identity(pack).0 != WORLD) {
            tracing::debug!(
                packs = packs.len(),
                "places: no world pack; using the bundled one"
            );
            return Self::bundled();
        }
        Self::over(packs, Tier::Installed)
    }

    fn over(packs: Vec<Pw<PackBytes>>, tier: Tier) -> Result<Self, PlaceError> {
        // A new engine can name a place differently over the same data, so it makes a new version.
        let mut digest = Sha256::new_with_prefix(placewise::VERSION);
        let mut release = String::new();
        for (i, pack) in packs.iter().enumerate() {
            let (name, version) = identity(pack);
            digest.update(format!("\n{name} {version}"));
            if i == 0 {
                release = version;
            }
        }
        let dataset = Dataset {
            name: "placewise",
            version: format!("{release}-{}", &hex::encode(digest.finalize())[..8]),
            tier,
        };
        let count = packs.len();
        let geocoder = Geocoder::new(packs)?;
        tracing::info!(version = %dataset.version, packs = count, tier = tier.as_str(), "places: geocoder opened");
        Ok(Self { geocoder, dataset })
    }
}

fn pack(bytes: PackBytes) -> Result<Pw<PackBytes>, PlaceError> {
    let options = Options {
        frame_cache_bytes: INSTALLED_FRAME_CACHE,
        ..Options::default()
    };
    Ok(Pw::open_with(bytes, options)?)
}

/// A pack's name and version, from its manifest.
fn identity(pack: &Pw<PackBytes>) -> (String, String) {
    let text = |key: &str| pack.manifest()[key].as_str().unwrap_or_default().to_owned();
    (text("name"), text("version"))
}

fn options(languages: &Languages) -> LookupOptions {
    LookupOptions::default()
        .near(false)
        .languages(languages.0.iter().map(String::as_str))
}

impl PlaceResolver for OfflineGeocoder {
    fn dataset(&self) -> &Dataset {
        &self.dataset
    }

    fn cell(&self, area: GeoBox, languages: &Languages) -> Result<CellAnswer, PlaceError> {
        let [south, west, north, east] = area.edges();
        let area = Area::rect(
            (south - EDGE_DEGREES).max(-90.0),
            (west - EDGE_DEGREES).max(-180.0),
            (north + EDGE_DEGREES).min(90.0),
            (east + EDGE_DEGREES).min(180.0),
        )
        .map_err(|_| PlaceError::Refused)?;
        let found = self.geocoder.lookup_area(&area, &options(languages))?;
        if found
            .straddles
            .iter()
            .any(|field| NAME_FIELDS.contains(&field.as_str()))
        {
            return Ok(CellAnswer::Straddles);
        }
        Ok(CellAnswer::Uniform(name_of(found.answer)))
    }

    fn point(
        &self,
        lat: f64,
        lon: f64,
        languages: &Languages,
    ) -> Result<Option<PlaceName>, PlaceError> {
        Ok(name_of(self.geocoder.lookup(
            lat,
            lon,
            &options(languages),
        )?))
    }
}

/// The name in an answer.
///
/// On the water the name is the water's own. The geocoder's label there is an English phrase in
/// every language ("On Lac Léman"), and far from land it is "Offshore", which names nothing.
fn name_of(answer: Answer) -> Option<PlaceName> {
    let name = |place: Option<placewise::Place>| place.map(|p| p.name).filter(|n| !n.is_empty());
    let water = answer
        .water
        .filter(|w| matches!(w.relation, Relation::On | Relation::Over))
        .and_then(|w| name(Some(w.place)));
    let (country, admin1) = (name(answer.country), name(answer.admin1));
    if let Some(label) = water {
        return Some(PlaceName {
            label,
            country,
            admin1,
            city: None,
        });
    }
    let city = name(answer.city);
    let named =
        country.is_some() || admin1.is_some() || city.is_some() || answer.locality.is_some();
    (named && !answer.label.is_empty()).then_some(PlaceName {
        label: answer.label,
        country,
        admin1,
        city,
    })
}

#[cfg(test)]
mod tests;
