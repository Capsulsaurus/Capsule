//! What the app says, from the catalogs under `locales/`, in the user's language.

use capsule_i18n::{Bundle, Value, negotiate, supported_locales};

use crate::browse::Photo;
use crate::library::Refusal;
use crate::link::{self, Account, Left, Status};
use crate::pictures::Unreadable;
use crate::play;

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

impl Strings {
    /// Where a library stands with a server, a sentence for each thing there is to say.
    #[must_use]
    pub fn link_status(&self, status: &Status) -> Vec<String> {
        let named = |key, account: &Account| self.with(key, &account_args(account));
        match status {
            Status::Unlinked(_) => vec![self.get("app.link_library.status.unlinked")],
            Status::Unfinished { account, left } => {
                let mut said = vec![named("app.link_library.status.unfinished", account)];
                said.extend(left.map(|left| self.left(left)));
                said
            }
            Status::Linked(Some(account)) => {
                vec![named("app.link_library.status.linked", account)]
            }
            Status::Linked(None) => vec![self.get("app.link_library.status.linked_unnamed")],
        }
    }

    /// How long there is to finish a link.
    #[must_use]
    pub fn left(&self, left: Left) -> String {
        let count = |key, count| self.with(key, &[("count", Value::Int(count))]);
        match left {
            Left::Days(days) => count("app.link_library.left.days", days),
            Left::Hours(hours) => count("app.link_library.left.hours", hours),
            Left::Nothing => self.get("app.link_library.left.nothing"),
        }
    }

    /// Whose password is asked for.
    #[must_use]
    pub fn whose_password(&self, account: &Account) -> String {
        self.with(
            "app.link_library.resume.description",
            &account_args(account),
        )
    }

    /// Why a library is not linked, and what to do about it.
    #[must_use]
    pub fn link_refusal(&self, refusal: &link::Refusal) -> String {
        let plain = |key| self.get(key);
        let other = |detail: &str| {
            let detail = [("detail", Value::Str(detail))];
            self.with("app.link_library.refused.other", &detail)
        };
        match refusal {
            link::Refusal::BadServer => plain("app.link_library.refused.bad_server"),
            link::Refusal::Unreachable => plain("app.link_library.refused.unreachable"),
            link::Refusal::AddressTaken => plain("app.link_library.refused.address_taken"),
            link::Refusal::WrongPassword => plain("app.link_library.refused.wrong_password"),
            link::Refusal::Expired => plain("app.link_library.refused.expired"),
            link::Refusal::SecondFactor => plain("app.link_library.refused.second_factor"),
            link::Refusal::AccountInUse => plain("app.link_library.refused.account_in_use"),
            link::Refusal::OtherAccount => plain("app.link_library.refused.other_account"),
            // A newer server can have a reason that this app has no words for.
            link::Refusal::Server(code) if self.0.message(code).is_some() => plain(code),
            link::Refusal::Server(detail) | link::Refusal::Other(detail) => other(detail),
            link::Refusal::Interrupted => other(&refusal.to_string()),
        }
    }
}

impl Strings {
    /// How many photos and videos there are.
    #[must_use]
    pub fn photo_count(&self, count: usize) -> String {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        self.with(
            "app.open_library.photo_count",
            &[("count", Value::Int(count))],
        )
    }

    /// Which of `count` photos the one at `at` is, the first being 0.
    #[must_use]
    pub fn position(&self, at: usize, count: usize) -> String {
        let (position, total) = ((at + 1).to_string(), count.to_string());
        self.with(
            "app.culling.position",
            &[
                ("position", Value::Str(&position)),
                ("total", Value::Str(&total)),
            ],
        )
    }

    /// What a screen reader says of a photo: what it is, the `day` it was taken as the user's region
    /// writes it, and where it is among `count`.
    #[must_use]
    pub fn cell(&self, photo: &Photo, day: Option<&str>, at: usize, count: usize) -> String {
        let kind = self.get(if photo.is_video {
            "app.media.video"
        } else {
            "app.media.photo"
        });
        let undated = self.get("app.viewer.grid.undated");
        let (position, total) = ((at + 1).to_string(), count.to_string());
        self.with(
            "app.viewer.grid.cell",
            &[
                ("kind", Value::Str(&kind)),
                ("date", Value::Str(day.unwrap_or(&undated))),
                ("position", Value::Str(&position)),
                ("total", Value::Str(&total)),
            ],
        )
    }

    /// Why there is no picture of a photo.
    #[must_use]
    pub fn unreadable(&self, reason: &Unreadable) -> String {
        match reason {
            Unreadable::Video => self.get("app.viewer.unreadable.video"),
            Unreadable::Format(format) => self.with(
                "app.viewer.unreadable.format",
                &[("format", Value::Str(format))],
            ),
            Unreadable::NotHere => self.get("app.viewer.unreadable.not_here"),
            Unreadable::Other(detail) => self.with(
                "app.viewer.unreadable.other",
                &[("detail", Value::Str(detail))],
            ),
        }
    }

    /// Why a video was not opened in the system's player, and what to do about it.
    #[must_use]
    pub fn unopened(&self, refusal: &play::Refusal) -> String {
        match refusal {
            play::Refusal::NotHere => self.get("app.viewer.unreadable.not_here"),
            play::Refusal::FromGuest => self.get("app.viewer.player.from_guest"),
            play::Refusal::NoPlayer => self.get("app.viewer.player.none"),
            play::Refusal::Other(detail) => self.with(
                "app.viewer.player.failed",
                &[("detail", Value::Str(detail))],
            ),
        }
    }
}

fn account_args(account: &Account) -> [(&str, Value<'_>); 2] {
    [
        ("email", Value::Str(&account.email)),
        ("server", Value::Str(&account.server)),
    ]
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
