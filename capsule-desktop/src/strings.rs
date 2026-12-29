//! What the app says, from the catalogs under `locales/`, in the user's language.

use capsule_app::pass::{Give, StepFlag, Verb};
use capsule_core::culling::GroupCullState;
use capsule_core::sidecar::CullFlag;
use capsule_i18n::{Bundle, Value, negotiate, supported_locales};

use crate::browse::{Filter, Kind, Photo};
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

impl Strings {
    fn counted(&self, key: &str, count: usize) -> String {
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        self.with(key, &[("count", Value::Int(count))])
    }

    /// What a verb of the culling pass is called on a button and in the list of the keys.
    #[must_use]
    pub fn verb(&self, verb: Verb) -> String {
        self.get(match verb {
            Verb::Pick => "app.culling.action.pick",
            Verb::Neutral => "app.culling.action.unflag",
            Verb::Reject => "app.culling.action.reject",
            Verb::Stars(stars) => return self.stars(stars),
            Verb::Next => "app.culling.action.next",
            Verb::Previous => "app.culling.action.previous",
            Verb::ExpandStack => "app.culling.action.expand_stack",
            Verb::CollapseStack => "app.culling.action.collapse_stack",
            Verb::Undo => "app.culling.action.undo",
            Verb::Sweep => "app.culling.action.sweep",
        })
    }

    /// A flag.
    #[must_use]
    pub fn flag(&self, flag: CullFlag) -> String {
        self.get(match flag {
            CullFlag::Pick => "app.culling.flag.pick",
            CullFlag::Neutral => "app.culling.flag.unflagged",
            CullFlag::Reject => "app.culling.flag.reject",
        })
    }

    /// A number of stars.
    #[must_use]
    pub fn stars(&self, stars: u8) -> String {
        match stars {
            0 => self.get("app.culling.stars.none"),
            stars => self.counted("app.culling.stars.count", stars.into()),
        }
    }

    /// The filter for this many stars or more.
    #[must_use]
    pub fn stars_at_least(&self, stars: u8) -> String {
        self.counted("app.culling.stars.at_least", stars.into())
    }

    /// The filter for photos, or for videos.
    #[must_use]
    pub fn kind(&self, kind: Kind) -> String {
        self.get(match kind {
            Kind::Photo => "app.search.filter.media.photo",
            Kind::Video => "app.search.filter.media.video",
        })
    }

    /// What a verdict gives.
    #[must_use]
    pub fn given(&self, give: Give) -> String {
        match give {
            Give::Flag(flag) => self.flag(flag),
            Give::Stars(stars) => self.stars(stars),
        }
    }

    /// What a photo or a stack was given: its flag, and its stars where it has some.
    #[must_use]
    pub fn graded(&self, flag: StepFlag, stars: u8) -> String {
        let flag = match flag {
            StepFlag::Photo(flag) => self.flag(flag),
            StepFlag::Stack { state, members } => {
                let state = self.get(match state {
                    GroupCullState::AllRejected => "app.culling.stack.all_rejected",
                    GroupCullState::AnyPick => "app.culling.stack.any_pick",
                    GroupCullState::Mixed => "app.culling.stack.mixed",
                });
                let members = self.counted("app.culling.stack.members", members);
                let summary = [
                    ("state", Value::Str(&state)),
                    ("members", Value::Str(&members)),
                ];
                self.with("app.culling.stack.summary", &summary)
            }
        };
        if stars == 0 {
            return flag;
        }
        let stars = self.stars(stars);
        let both = [("flag", Value::Str(&flag)), ("stars", Value::Str(&stars))];
        self.with("app.culling.graded", &both)
    }

    /// What a screen reader says of a photo that the user came to: what it was given, and which it is.
    #[must_use]
    pub fn announcement(&self, graded: &str, position: &str) -> String {
        let both = [
            ("flag", Value::Str(graded)),
            ("position", Value::Str(position)),
        ];
        self.with("app.culling.announcement", &both)
    }

    /// What a filter leaves, a few words for each thing it asks for.
    #[must_use]
    pub fn filter(&self, filter: Filter) -> Vec<String> {
        let flag = filter.flag.map(|flag| self.flag(flag));
        let stars = (filter.stars > 0).then(|| self.stars_at_least(filter.stars));
        let kind = filter.kind.map(|kind| self.kind(kind));
        [flag, stars, kind].into_iter().flatten().collect()
    }

    /// How many photos are selected.
    #[must_use]
    pub fn selected(&self, count: usize) -> String {
        self.counted("app.timeline.selection.count", count)
    }

    /// The question before many photos change.
    #[must_use]
    pub fn change_many(&self, count: usize) -> String {
        self.counted("app.culling.many.title", count)
    }

    /// The question before the rejects go to the trash.
    #[must_use]
    pub fn sweep(&self, count: usize) -> String {
        self.counted("app.culling.sweep.title", count)
    }

    /// How many went there.
    #[must_use]
    pub fn swept(&self, count: usize) -> String {
        self.counted("app.culling.sweep.done", count)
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
