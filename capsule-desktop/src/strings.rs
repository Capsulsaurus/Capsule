//! What the app says, from the catalogs under `locales/`, in the user's language.

use capsule_i18n::{Bundle, Value, negotiate, supported_locales};

use crate::library::Refusal;

/// The app's strings in one language.
#[derive(Debug, Clone)]
pub struct Strings(Bundle);

impl Strings {
    /// The strings in the first of `languages` that the catalogs have, else in English.
    ///
    /// `languages` is the user's list as the system gives it, best first: `fr_CA.UTF-8`, `fr`, `C`.
    pub fn for_languages<S: AsRef<str>>(languages: impl IntoIterator<Item = S>) -> Self {
        let tags: Vec<String> = languages
            .into_iter()
            .map(|name| language_tag(name.as_ref()))
            .collect();
        let locale = negotiate(&tags.join(","), supported_locales(), "en");
        tracing::debug!(?tags, locale, "language chosen");
        Self(Bundle::for_locale(&locale))
    }

    /// Whether the language is written from right to left.
    #[must_use]
    pub fn is_right_to_left(&self) -> bool {
        self.0.locale() == "ar"
    }

    /// The string at `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> String {
        self.with(key, &[])
    }

    /// The string at `key`, with `args` in their places.
    #[must_use]
    pub fn with(&self, key: &str, args: &[(&str, Value<'_>)]) -> String {
        debug_assert!(self.0.message(key).is_some(), "no string is called {key}");
        self.0.format(key, args)
    }

    /// Why a library is not open, and what to do about it.
    #[must_use]
    pub fn refusal(&self, refusal: &Refusal) -> String {
        let plain = |key| self.get(key);
        match refusal {
            Refusal::WrongPassphrase => plain("app.open_library.refused.wrong_passphrase"),
            Refusal::InUseHere => plain("app.open_library.refused.in_use_here"),
            Refusal::InUse { pid, host } => self.with(
                "app.open_library.refused.in_use",
                &[
                    ("pid", Value::Int(i64::from(*pid))),
                    ("host", Value::Str(host)),
                ],
            ),
            Refusal::NetworkFilesystem { kind } => self.with(
                "app.open_library.refused.network",
                &[("kind", Value::Str(kind))],
            ),
            Refusal::NotEmpty => plain("app.open_library.refused.not_empty"),
            Refusal::NoLibrary => plain("app.open_library.refused.no_library"),
            Refusal::Newer => plain("app.open_library.refused.newer"),
            Refusal::KeysMissing => plain("app.open_library.refused.keys_missing"),
            Refusal::Other(detail) => self.with(
                "app.open_library.refused.other",
                &[("detail", Value::Str(detail))],
            ),
        }
    }
}

/// The BCP 47 tag of a POSIX locale name. The script says which Chinese it is, and the name only
/// implies it.
fn language_tag(name: &str) -> String {
    let name = name.split(['.', '@']).next().unwrap_or(name);
    match name {
        "zh_TW" | "zh_HK" | "zh_MO" => "zh-Hant".to_owned(),
        _ => name.replace('_', "-"),
    }
}

#[cfg(test)]
mod tests;
