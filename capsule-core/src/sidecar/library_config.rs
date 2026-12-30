//! `.library/config.cbor`: what a library is called, and when it was last opened and scrubbed.

use ciborium::value::Value;
use serde::ser::SerializeMap as _;
use serde::{Serialize, Serializer};
use thiserror::Error;

/// The config version this build writes, and the only one it reads.
pub const LIBRARY_CONFIG_VERSION: u8 = 1;

/// The name of a library and two dates. Nothing in it is needed to read a photo.
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryConfigCbor {
    pub schema_version: u8,
    pub library_name: String,
    pub last_opened_at: i64,
    pub last_scrubbed_at: Option<i64>,
    /// The entries this build does not know, in the order they had. They are written back as they
    /// were, after the ones above (system invariant 2).
    pub unknown: Vec<(Value, Value)>,
}

/// Why a config was not read.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LibraryConfigError {
    /// A newer version wrote it. It has to stay as it is (system invariant 3).
    #[error("version {found} is newer than this build reads ({LIBRARY_CONFIG_VERSION})")]
    Newer {
        /// Its version.
        found: u64,
    },
    /// It is not a config.
    #[error("{0}")]
    Unreadable(String),
}

impl LibraryConfigCbor {
    /// The config of a library called `name` that is opened at `now`, in Unix seconds, for the first
    /// time.
    #[must_use]
    pub fn new(name: &str, now: i64) -> Self {
        Self {
            schema_version: LIBRARY_CONFIG_VERSION,
            library_name: name.to_owned(),
            last_opened_at: now,
            last_scrubbed_at: None,
            unknown: Vec::new(),
        }
    }

    /// Read a config, its version before anything else.
    ///
    /// # Errors
    ///
    /// [`LibraryConfigError`].
    pub fn from_slice(bytes: &[u8]) -> Result<Self, LibraryConfigError> {
        let unreadable = |why: String| LibraryConfigError::Unreadable(why);
        let mut entries = match ciborium::de::from_reader(bytes) {
            Ok(Value::Map(entries)) => entries,
            Ok(_) => return Err(unreadable("it is not a map".to_owned())),
            Err(error) => return Err(unreadable(error.to_string())),
        };
        let mut take = |key: &str| {
            let at = entries
                .iter()
                .position(|(name, _)| name.as_text() == Some(key));
            at.map(|at| entries.remove(at).1)
        };
        let lacks = |key: &str| unreadable(format!("it has no valid `{key}`"));
        let integer = |value: Option<Value>| value.and_then(|value| value.as_integer());

        let found = integer(take("schema_version"))
            .and_then(|version| u64::try_from(version).ok())
            .ok_or_else(|| lacks("schema_version"))?;
        if found > u64::from(LIBRARY_CONFIG_VERSION) {
            return Err(LibraryConfigError::Newer { found });
        }
        if found != u64::from(LIBRARY_CONFIG_VERSION) {
            return Err(lacks("schema_version"));
        }
        let library_name = take("library_name")
            .and_then(|name| name.into_text().ok())
            .ok_or_else(|| lacks("library_name"))?;
        let last_opened_at = integer(take("last_opened_at"))
            .and_then(|at| i64::try_from(at).ok())
            .ok_or_else(|| lacks("last_opened_at"))?;
        let last_scrubbed_at = match take("last_scrubbed_at") {
            None | Some(Value::Null) => None,
            at => Some(
                integer(at)
                    .and_then(|at| i64::try_from(at).ok())
                    .ok_or_else(|| lacks("last_scrubbed_at"))?,
            ),
        };
        Ok(Self {
            schema_version: LIBRARY_CONFIG_VERSION,
            library_name,
            last_opened_at,
            last_scrubbed_at,
            unknown: entries,
        })
    }
}

/// By hand, because a flattened map would be written with another header than before.
impl Serialize for LibraryConfigCbor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(4 + self.unknown.len()))?;
        map.serialize_entry("schema_version", &self.schema_version)?;
        map.serialize_entry("library_name", &self.library_name)?;
        map.serialize_entry("last_opened_at", &self.last_opened_at)?;
        map.serialize_entry("last_scrubbed_at", &self.last_scrubbed_at)?;
        for (key, value) in &self.unknown {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

#[cfg(test)]
mod tests;
