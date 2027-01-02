//! Where the documentation of a version is.
//!
//! The docs domain keeps each release's docs under `/v/X.Y/`, redirects an exact version there,
//! and shows the unreleased docs for a version it has no release of, so the exact version is
//! always a working address. Nothing is fetched or opened.

/// The documentation site.
const DOCS_ORIGIN: &str = "https://capsule.justinchung.net";

/// The documentation of this build, whose version every crate of the workspace has.
#[must_use]
pub fn current() -> String {
    of_version(env!("CARGO_PKG_VERSION"))
}

/// The documentation of `version`.
#[must_use]
pub fn of_version(version: &str) -> String {
    format!("{DOCS_ORIGIN}/v/{version}/")
}

/// The page that says how to get a decoder of HEIC photos.
#[must_use]
pub fn heic_guide() -> String {
    format!(
        "{}guides/troubleshooting/#heic-photos-have-no-pictures",
        current()
    )
}

#[cfg(test)]
mod tests;
