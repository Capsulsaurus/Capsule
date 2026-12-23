use serde::{Deserialize, Serialize};

/// The library layout this build reads and writes. 2: a password wrap binds its purpose, and a
/// blob's bytes begin with its header.
pub const CURRENT_LIBRARY_VERSION: u8 = 2;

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
