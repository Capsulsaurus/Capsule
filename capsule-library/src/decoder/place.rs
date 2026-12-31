//! Where the program runs: on the computer itself or in a container, each with libraries of its own.

use std::fs;

/// Where the program runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    /// The system's name for itself, such as `Fedora Linux 45 (Silverblue)`. Empty where it has none.
    pub system: String,
    /// The container it runs in, by its name where it has one. A toolbox is one.
    pub container: Option<String>,
}

impl Place {
    /// Look where this process runs.
    #[must_use]
    pub fn here() -> Self {
        let read = |path| fs::read_to_string(path).ok();
        let exists = |path| fs::exists(path).unwrap_or(false);
        let container = read("/run/.containerenv").map(|text| value(&text, "name"));
        let container = container.or_else(|| exists("/.dockerenv").then(String::new));
        let container = container.or_else(|| exists("/.flatpak-info").then(|| "Flatpak".into()));
        Self {
            system: read("/etc/os-release").map_or_else(String::new, |t| value(&t, "PRETTY_NAME")),
            container,
        }
    }
}

/// The value of `key` in lines of `key="value"`.
fn value(text: &str, key: &str) -> String {
    let mut pairs = text.lines().filter_map(|line| line.split_once('='));
    let found = pairs.find(|(name, _)| *name == key);
    found.map_or_else(String::new, |(_, value)| {
        value.trim_matches(['"', '\'']).to_owned()
    })
}

#[cfg(test)]
mod tests;
