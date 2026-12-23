use std::fs;
use std::io::BufReader;
use std::path::Path;

use capsule_core::sidecar::{LibraryConfigCbor, LibraryVersionCbor};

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

pub fn read_library_config(
    path: &Path,
) -> Result<LibraryConfigCbor, Box<dyn std::error::Error + Send + Sync>> {
    let file = fs::File::open(path)?;
    let cfg = ciborium::de::from_reader(BufReader::new(file))?;
    Ok(cfg)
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
