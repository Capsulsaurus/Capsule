//! `capsule docs`: where the documentation for this build is.
//! [`capsule_app::docs`] has the address.

/// What `capsule docs --json` prints.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct DocsReport {
    /// This build's version.
    version: &'static str,
    /// The documentation for that version.
    url: String,
}

impl DocsReport {
    /// The report for this build.
    pub(crate) fn current() -> Self {
        Self::for_version(env!("CARGO_PKG_VERSION"))
    }

    fn for_version(version: &'static str) -> Self {
        Self {
            version,
            url: capsule_app::docs::of_version(version),
        }
    }

    /// The documentation's address.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

#[cfg(test)]
mod tests;
