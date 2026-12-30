use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportMode {
    /// Every source stays, and the library gets a copy of it.
    Copy,
    /// As a copy, and each source may be deleted once the server holds it.
    Move,
    /// Each source is renamed into the library. Nothing is copied and nothing is deleted.
    Relocate,
}

#[cfg(test)]
mod tests;
