use std::fs;
use std::io::{BufReader, ErrorKind};
use std::path::Path;

use capsule_core::sidecar::{LibraryConfigCbor, LibraryConfigError, LibraryVersionCbor};

use crate::bounded::read_whole;
use crate::library::LibraryError;
use crate::utils::paths::write_durable;

pub fn read_library_version(
    path: &Path,
) -> Result<LibraryVersionCbor, Box<dyn std::error::Error + Send + Sync>> {
    let file = fs::File::open(path)?;
    let v = ciborium::de::from_reader(BufReader::new(file))?;
    Ok(v)
}

pub fn write_library_version(
    path: &Path,
    v: &LibraryVersionCbor,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(v, &mut bytes)?;
    write_durable(path, &bytes)?;
    Ok(())
}

/// Read the config at `path`, and say which way it is not there to be read.
pub fn read_library_config(path: &Path) -> Result<LibraryConfigCbor, LibraryError> {
    let unreadable = |why: &str| LibraryError::ConfigUnreadable {
        path: path.to_owned(),
        why: why.to_owned(),
    };
    let bytes = match read_whole(path) {
        Ok(bytes) if bytes.is_empty() => return Err(unreadable("is empty")),
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Err(unreadable("is missing")),
        Err(e) => return Err(LibraryError::Io(e)),
    };
    LibraryConfigCbor::from_slice(&bytes).map_err(|error| match error {
        LibraryConfigError::Newer { found } => LibraryError::ConfigTooNew {
            path: path.to_owned(),
            found,
        },
        LibraryConfigError::Unreadable(why) => {
            tracing::warn!(path = %path.display(), why, "library config: it does not decode");
            unreadable("is damaged")
        }
    })
}

pub fn write_library_config(
    path: &Path,
    cfg: &LibraryConfigCbor,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(cfg, &mut bytes)?;
    write_durable(path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests;
