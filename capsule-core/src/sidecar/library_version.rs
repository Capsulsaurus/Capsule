use serde::{Deserialize, Serialize};

/// The library layout this build reads and writes. 2: a password wrap binds its purpose, and a
/// blob's bytes begin with its header. 3: under `media/` a name with one dot is an original, so the
/// sidecar is `{id}.sidecar.cbor` and the create's metadata blob `{id}.create-metadata.bin`. 4: the
/// thumbnails and previews are in `derivatives/`, a tree of its own beside `media/`.
pub const CURRENT_LIBRARY_VERSION: u8 = 4;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryVersionCbor {
    pub version: u8,
}

impl Default for LibraryVersionCbor {
    fn default() -> Self {
        Self {
            version: CURRENT_LIBRARY_VERSION,
        }
    }
}

#[cfg(test)]
mod tests;
